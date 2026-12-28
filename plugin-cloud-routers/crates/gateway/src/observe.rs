//! Наблюдатель за потоком ответа: собирает метрики попытки, не меняя байты.
//!
//! ## Зачем отдельный слой
//!
//! [`crate::streamrewrite::StreamFrameRewriter`] решает другую задачу — правит
//! поздние busy-кадры. Смешивать наблюдение и правку в одном типе нельзя:
//! метрика обязана видеть **сырой** ответ апстрима, иначе переписанный код
//! отказа скроет, что именно пришло от провайдера.
//!
//! Порядок обёрток (вердикт эксперта, п. 3):
//!
//! ```text
//! upstream → AttemptObserver → StreamFrameRewriter → TeeBody → client
//! ```
//!
//! ## Границы
//!
//! - Байты не меняются и не задерживаются: в памяти живёт только текущий
//!   неполный кадр (тот же приём, что в `streamrewrite`).
//! - Разбор — только для протоколов, где поток размечен кадрами SSE
//!   ([`VendorProtocol::stream_frames_are_inspectable`]); Kiro (бинарный
//!   EventStream) не разбирается: у него будут только `wall_ms` и исход.
//! - Никаких `.await` внутри разбора — критическая секция не держится.

use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use cloud_routers_core::usage::UsageSample;
use futures_util::Stream;

use crate::metrics::{AttemptOutcomeKind, AttemptRecord, Metrics};
use crate::usage_store::UsageStore;

/// Единый получатель итога попытки: кольцо скорости/стабильности **и**
/// бухгалтерия токенов по ключам.
///
/// Зачем один объект, а не два вызова на каждой ветке: исходы пишутся в трёх
/// местах (`finish`, `record_buffered`, `record_failure`), и ветка, добавленная
/// позже, легко запишет метрику, забыв учёт. Один `record` делает оба действия
/// в одном месте — забыть нельзя, не скомпилируется.
pub struct ObserveSink {
    metrics: Arc<Metrics>,
    usage: Arc<UsageStore>,
}

impl ObserveSink {
    pub fn new(metrics: Arc<Metrics>, usage: Arc<UsageStore>) -> Self {
        Self { metrics, usage }
    }

    /// Записать исход попытки в оба хранилища.
    pub fn record(
        &self,
        provider: &str,
        model: &str,
        key_uid: &str,
        rec: &AttemptRecord,
        limit_hit_unix: Option<u64>,
    ) {
        self.metrics.record(provider, model, rec.clone());
        let sample = UsageSample {
            prompt_tokens: rec.prompt_tokens,
            completion_tokens: rec.completion_tokens,
            cached_tokens: rec.cached_tokens,
            reasoning_tokens: rec.reasoning_tokens,
            failed: rec.outcome.is_fail(),
            limit_hit_unix,
        };
        self.usage.record(provider, key_uid, &sample);
    }
}

/// Контекст попытки для наблюдателя.
///
/// `Clone` — потому что один и тот же контекст нужен и ветке отказа (запись
/// без потока), и ветке успеха (обёртка тела); клонирование дешёвое: `Arc`
/// на sink/адаптер, два `String` и общий флаг лимита.
#[derive(Clone)]
pub struct ObserveCtx {
    pub sink: Arc<ObserveSink>,
    pub provider: String,
    pub model: String,
    /// Стабильная идентичность ключа ([`cloud_routers_core::config::AccountKey::uid`]):
    /// учёт не должен начинаться заново при переименовании `id`.
    pub key_uid: String,
    /// Unix-время первого отказа «лимит/квота» (402/429) в этой попытке.
    /// `0` — не было. `Arc<AtomicU64>`, потому что контекст клонируется, а
    /// флаг должен остаться общим для клона.
    pub limit_hit_unix: Arc<AtomicU64>,
    /// Начало попытки — от него считается `wall_ms`.
    pub started: Instant,
    /// TTFT, уже измеренный пробой (если она дошла до контента).
    pub initial_ttft_ms: Option<u64>,
    /// Ожидание, отсчитанное перед этой попыткой.
    pub wait_ms: u64,
    /// Размечать ли кадры (Kiro — `false`).
    pub inspectable: bool,
    /// Адаптер протокола: что считать контентом и ошибкой — знает только он
    /// ([`VendorProtocol::frame_has_content`]). Наблюдатель не дублирует это
    /// правило: копия разошлась бы с боевым разбором пробы.
    ///
    /// `Arc`, потому что адаптер нужен и циклу попыток (проба, passthrough),
    /// и наблюдателю, который уезжает в тело ответа.
    pub adapter: Arc<dyn crate::protocol::VendorProtocol>,
    /// Флаг провала доставленного клиенту ответа (только у финального
    /// потока/тела, ушедшего клиенту; ретраи его не трогают).
    pub client_flag: Option<crate::client_track::ClientStreamFlag>,
}

/// Собранное наблюдателем состояние попытки.
#[derive(Debug, Default, Clone)]
pub struct Observed {
    pub ttft_ms: Option<u64>,
    pub gen_ms: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub prompt_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    /// Reasoning-токены: подмножество `completion_tokens`, не прибавляется.
    pub reasoning_tokens: Option<u64>,
    /// Поздний error-кадр: клиент получил частичный ответ, но это отказ.
    pub error_frame: bool,
    /// Пришёл ли хоть один содержательный кадр.
    pub saw_content: bool,
    /// Пришла ли штатная метка конца потока (адаптер:
    /// [`VendorProtocol::frame_is_stream_end`](crate::protocol::VendorProtocol::frame_is_stream_end)).
    /// Вместе с `saw_content` и без `error_frame` — поток завершён честно
    /// (P10, спец B37).
    pub saw_stream_end: bool,
}

/// Передать исход потока во флаг клиента по текущему состоянию разбора
/// (P10, спец B37).
///
/// - `error_frame` — немедленно `failed` (не ждём `finish()`): ошибка сильнее
///   последующего `[DONE]`, `mark_failed` sticky;
/// - штатная метка конца пришла ПОСЛЕ контента и без ошибок — `completed_ok`
///   (пустой `[DONE]` без контента успехом не считается).
///
/// Свободная функция (а не метод наблюдателя), чтобы тесты могли прогнать
/// ровно тот же предикат без асинхронного потока.
pub fn sync_client_flag(
    state: &Observed,
    client_flag: Option<&crate::client_track::ClientStreamFlag>,
) {
    let Some(flag) = client_flag else {
        return;
    };
    if state.error_frame {
        flag.mark_failed();
    } else if state.saw_stream_end && state.saw_content {
        flag.mark_completed_ok();
    }
}

impl Observed {
    /// Исход попытки.
    ///
    /// `inspectable == false` (Kiro, бинарный EventStream) — отказ не доказан:
    /// кадры не разбираются, «контента не было» здесь означает «мы не смотрели»,
    /// а не «апстрим молчал». Записывать это отказом значило бы обвинять
    /// провайдера в том, чего мы не измеряли.
    fn outcome(&self, inspectable: bool) -> AttemptOutcomeKind {
        if self.error_frame {
            return AttemptOutcomeKind::Fail;
        }
        if !inspectable || self.saw_content {
            return AttemptOutcomeKind::Success;
        }
        AttemptOutcomeKind::Fail
    }
}

/// Разбор одного кадра SSE: обновляет `Observed`.
///
/// Содержательность кадра определяет адаптер протокола — то же правило, что
/// использует проба начала потока: иначе метрика считала бы контентом то, что
/// проба контентом не считает.
pub fn inspect_frame(
    frame: &[u8],
    state: &mut Observed,
    first_frame_at: &mut Option<Instant>,
    adapter: &dyn crate::protocol::VendorProtocol,
) {
    // Метка конца потока (P10): у OpenAI это сырой `data: [DONE]` — не JSON,
    // поэтому проверяется до `sse_payload`, который `[DONE]` отбрасывает.
    if adapter.frame_is_stream_end(frame) {
        state.saw_stream_end = true;
    }
    let Some(payload) = crate::protocol::sse_payload(frame) else {
        return;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
        return;
    };
    // Ошибка в потоке после начала ответа: для стабильности это отказ, даже
    // если часть контента уже ушла клиенту.
    if value.get("error").is_some() {
        state.error_frame = true;
    }
    // `usage` может прийти отдельным кадром (`choices: []`) или внутри
    // последнего кадра с `finish_reason`. Промежуточные кадры OpenAI шлют
    // `"usage": null` — это НЕ затирание, поэтому мержим только Some.
    if let Some(usage) = value.get("usage").filter(|u| !u.is_null()) {
        merge_usage(usage, state);
    }
    if adapter.frame_has_content(frame) {
        state.saw_content = true;
        if first_frame_at.is_none() {
            *first_frame_at = Some(Instant::now());
        }
    }
}

/// Нормализация `usage` от разных вендоров.
///
/// Формы (проверено по дампам и документации провайдеров):
/// - OpenAI/DeepSeek/sandbase/New-API: `completion_tokens` (**уже включает**
///   `reasoning_tokens` — суммировать второй раз нельзя), `prompt_tokens`,
///   `prompt_tokens_details.cached_tokens`;
/// - Anthropic: `output_tokens`; `input_tokens + cache_read_input_tokens +
///   cache_creation_input_tokens` (`input_tokens` кэш НЕ включает);
/// - Gemini native: `candidatesTokenCount` + `thoughtsTokenCount`,
///   `promptTokenCount`, `cachedContentTokenCount`.
///
/// Мерж только по `Some`: Anthropic разбивает вход (`message_start`) и выход
/// (`message_delta`) на разные кадры, и второе событие не должно обнулять
/// первое.
fn merge_usage(usage: &serde_json::Value, state: &mut Observed) {
    if let Some(v) = usage.get("completion_tokens").and_then(|v| v.as_u64()) {
        state.completion_tokens = Some(v);
    } else if let Some(v) = usage.get("output_tokens").and_then(|v| v.as_u64()) {
        state.completion_tokens = Some(v);
    } else {
        let candidates = usage
            .get("candidatesTokenCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let thoughts = usage
            .get("thoughtsTokenCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if candidates + thoughts > 0 {
            state.completion_tokens = Some(candidates + thoughts);
        }
    }

    if let Some(v) = usage.get("prompt_tokens").and_then(|v| v.as_u64()) {
        state.prompt_tokens = Some(v);
    } else if let Some(v) = usage.get("promptTokenCount").and_then(|v| v.as_u64()) {
        state.prompt_tokens = Some(v);
    } else if usage.get("input_tokens").is_some() {
        let input = usage
            .get("input_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let cache_read = usage
            .get("cache_read_input_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let cache_creation = usage
            .get("cache_creation_input_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if input + cache_read + cache_creation > 0 {
            state.prompt_tokens = Some(input + cache_read + cache_creation);
        }
    }

    let cached = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            usage
                .get("prompt_cache_hit_tokens")
                .and_then(|v| v.as_u64())
        })
        .or_else(|| {
            usage
                .get("cache_read_input_tokens")
                .and_then(|v| v.as_u64())
        })
        .or_else(|| {
            usage
                .get("cachedContentTokenCount")
                .and_then(|v| v.as_u64())
        });
    if let Some(v) = cached {
        state.cached_tokens = Some(v);
    }

    // Reasoning — подмножество выхода, отдельно хранится только для разбивки.
    // OpenAI/DeepSeek: `completion_tokens_details.reasoning_tokens`; Gemini:
    // `thoughtsTokenCount` (уже прибавлен к completion выше, здесь — только
    // для показа, второй раз не суммируем).
    let reasoning = usage
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(|v| v.as_u64())
        .or_else(|| usage.get("thoughtsTokenCount").and_then(|v| v.as_u64()));
    if let Some(v) = reasoning {
        state.reasoning_tokens = Some(v);
    }
}

/// Tee-обёртка потока: считает TTFT/токены/исход, байты отдаёт без изменений.
pub struct AttemptObserver<S> {
    inner: S,
    ctx: ObserveCtx,
    buf: Vec<u8>,
    scanned: usize,
    first_frame_at: Option<Instant>,
    observed: Observed,
    finished: bool,
}

impl<S> AttemptObserver<S> {
    pub fn new(inner: S, ctx: ObserveCtx) -> Self {
        let observed = Observed {
            ttft_ms: ctx.initial_ttft_ms,
            ..Observed::default()
        };
        // TTFT, измеренный пробой, — это время от старта попытки до первого
        // содержательного кадра. Ставим якорь на этот момент, иначе кадр из
        // `prefix` разобрался бы «сейчас» и генерация получилась бы нулевой
        // (проба уже прочитала контент, пока наблюдатель ещё не существовал).
        let first_frame_at = ctx
            .initial_ttft_ms
            .map(|ms| ctx.started + std::time::Duration::from_millis(ms));
        Self {
            inner,
            ctx,
            buf: Vec::new(),
            scanned: 0,
            first_frame_at,
            observed,
            finished: false,
        }
    }

    /// Скормить уже прочитанный пробой `prefix` (он идёт первым в потоке).
    pub fn with_prefix(mut self, prefix: &[u8]) -> Self {
        self.push_bytes(prefix);
        self
    }

    fn push_bytes(&mut self, chunk: &[u8]) {
        if !self.ctx.inspectable {
            return;
        }
        self.buf.extend_from_slice(chunk);
        self.drain_frames();
    }

    fn drain_frames(&mut self) {
        loop {
            let Some(end) = crate::streamprobe::frame_end(&self.buf[self.scanned..]) else {
                break;
            };
            let end_abs = self.scanned + end;
            let frame = self.buf[self.scanned..end_abs].to_vec();
            self.scanned = end_abs;
            inspect_frame(
                &frame,
                &mut self.observed,
                &mut self.first_frame_at,
                self.ctx.adapter.as_ref(),
            );
            // P10 (спец B37): error-кадр — сразу `failed`, метка конца с
            // контентом и без ошибок — `completed_ok` (без ожидания `finish`).
            sync_client_flag(&self.observed, self.ctx.client_flag.as_ref());
        }
        // Убираем разобранную часть, чтобы буфер не рос на длинном потоке.
        if self.scanned > 0 {
            self.buf.drain(..self.scanned);
            self.scanned = 0;
        }
    }

    /// Записать попытку в метрики ровно один раз.
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        // Незакрытый хвост без `\n\n` — всё равно разбираем: usage-кадр мог
        // прийти последним чанком без завершающей пустой строки.
        if self.ctx.inspectable && !self.buf.is_empty() {
            let trailing = std::mem::take(&mut self.buf);
            inspect_frame(
                &trailing,
                &mut self.observed,
                &mut self.first_frame_at,
                self.ctx.adapter.as_ref(),
            );
            sync_client_flag(&self.observed, self.ctx.client_flag.as_ref());
        }
        let wall_ms = self.ctx.started.elapsed().as_millis() as u64;
        let ttft_ms = self.observed.ttft_ms.or_else(|| {
            self.first_frame_at
                .map(|t| t.saturating_duration_since(self.ctx.started).as_millis() as u64)
        });
        // Генерация = первый содержательный кадр → конец потока. Меряем
        // реальные `Instant`, а не «сколько прожил наблюдатель»: TTFT от пробы
        // отсчитывается от её собственного старта, поэтому пара (ttft, gen) в
        // записи всегда согласована по времени.
        let gen_ms = self
            .first_frame_at
            .map(|first| Instant::now().saturating_duration_since(first).as_millis() as u64);
        let outcome = self.observed.outcome(self.ctx.inspectable);
        if outcome.is_fail() {
            if let Some(flag) = &self.ctx.client_flag {
                flag.mark_failed();
            }
        }
        let record = AttemptRecord {
            at_ms: crate::metrics::now_ms(),
            outcome,
            ttft_ms,
            gen_ms,
            wall_ms,
            wait_ms: self.ctx.wait_ms,
            completion_tokens: self.observed.completion_tokens,
            prompt_tokens: self.observed.prompt_tokens,
            cached_tokens: self.observed.cached_tokens,
            reasoning_tokens: self.observed.reasoning_tokens,
        };
        self.ctx.sink.record(
            &self.ctx.provider,
            &self.ctx.model,
            &self.ctx.key_uid,
            &record,
            self.ctx.take_limit_hit(),
        );
    }
}

impl<S, E> Stream for AttemptObserver<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    type Item = Result<Bytes, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                this.push_bytes(&chunk);
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(e))) => {
                // Обрыв потока — отказ провайдера/канала. Флаг клиента — сразу:
                // обрыв сильнее любой ранее пришедшей метки конца (P10).
                this.observed.error_frame = true;
                if let Some(flag) = &this.ctx.client_flag {
                    flag.mark_failed();
                }
                this.finish();
                Poll::Ready(Some(Err(e)))
            }
            Poll::Ready(None) => {
                this.finish();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S> Drop for AttemptObserver<S> {
    fn drop(&mut self) {
        // Клиент закрыл соединение в середине потока. Если контент уже шёл —
        // это `Cancelled` (не вина провайдера). Если поток не разбирался
        // (Kiro), «контента не было» мы не знаем — тоже `Cancelled`.
        if self.finished {
            return;
        }
        self.finished = true;
        let wall_ms = self.ctx.started.elapsed().as_millis() as u64;
        let outcome = if self.observed.saw_content || !self.ctx.inspectable {
            AttemptOutcomeKind::Cancelled
        } else {
            AttemptOutcomeKind::Fail
        };
        let ttft_ms = self.observed.ttft_ms.or_else(|| {
            self.first_frame_at
                .map(|t| t.saturating_duration_since(self.ctx.started).as_millis() as u64)
        });
        let record = AttemptRecord {
            at_ms: crate::metrics::now_ms(),
            outcome,
            ttft_ms,
            gen_ms: None,
            wall_ms,
            wait_ms: self.ctx.wait_ms,
            completion_tokens: self.observed.completion_tokens,
            prompt_tokens: self.observed.prompt_tokens,
            cached_tokens: self.observed.cached_tokens,
            reasoning_tokens: self.observed.reasoning_tokens,
        };
        self.ctx.sink.record(
            &self.ctx.provider,
            &self.ctx.model,
            &self.ctx.key_uid,
            &record,
            self.ctx.take_limit_hit(),
        );
    }
}

/// Записать попытку, тело которой прочитано целиком (не поток).
///
/// `usage` ищется в JSON тела: нестримовые ответы OpenAI-совместимых
/// провайдеров кладут его на верхний уровень.
impl ObserveCtx {
    /// Ответ пришёл целиком (не поток): исход и `usage` — из тела.
    /// `content_type` нужен адаптеру для единого предиката пустоты
    /// (`response_is_empty`); тесты могут передавать `""`.
    pub fn record_buffered(&self, body: &[u8]) {
        self.record_buffered_with_type("", body);
    }

    /// То же с явным `content-type` ответа (боевой нестримовый путь).
    pub fn record_buffered_with_type(&self, content_type: &str, body: &[u8]) {
        let mut state = Observed::default();
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
            if value.get("error").is_some() {
                state.error_frame = true;
            }
            if let Some(usage) = value.get("usage").filter(|u| !u.is_null()) {
                merge_usage(usage, &mut state);
            }
        }
        // Единый источник правды: та же проверка, что решает failover в proxy.
        if !self.inspectable || !self.adapter.response_is_empty(content_type, body) {
            state.saw_content = true;
        }
        let outcome = state.outcome(self.inspectable);
        if outcome.is_fail() {
            if let Some(flag) = &self.client_flag {
                flag.mark_failed();
            }
        }
        let record = AttemptRecord {
            at_ms: crate::metrics::now_ms(),
            outcome,
            ttft_ms: None,
            gen_ms: None,
            wall_ms: self.started.elapsed().as_millis() as u64,
            wait_ms: self.wait_ms,
            completion_tokens: state.completion_tokens,
            prompt_tokens: state.prompt_tokens,
            cached_tokens: state.cached_tokens,
            reasoning_tokens: state.reasoning_tokens,
        };
        self.sink.record(
            &self.provider,
            &self.model,
            &self.key_uid,
            &record,
            self.take_limit_hit(),
        );
    }

    /// Попытка не дошла до тела: отказ с уже известным временем.
    ///
    /// Одна строка на каждую ветку цикла ретраев — иначе ветка, добавленная
    /// позже, молча выпадет из статистики.
    pub fn record_failure(&self, kind: AttemptOutcomeKind, wall_ms: u64) {
        self.sink.record(
            &self.provider,
            &self.model,
            &self.key_uid,
            &AttemptRecord::failure(kind, wall_ms, self.wait_ms),
            self.take_limit_hit(),
        );
    }

    /// Отметить, что апстрим ответил «лимит/квота» (402/429). В учёт уйдёт
    /// время **первого** такого отказа за день — по нему видно, на каком
    /// объёме провайдер сказал «хватит» (дневная квота может быть не
    /// опубликована, как у Zro).
    pub fn note_limit_hit(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = self.limit_hit_unix.compare_exchange(
            0,
            now.max(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    /// Забрать отметку лимита (обнуляя её): попытка учитывается один раз.
    fn take_limit_hit(&self) -> Option<u64> {
        match self.limit_hit_unix.swap(0, Ordering::Relaxed) {
            0 => None,
            ts => Some(ts),
        }
    }

    /// Разметка кадров известна только после ответа (content-type) — флаг
    /// уточняется уже на месте, контекст создаётся до ответа.
    pub fn with_inspectable(mut self, inspectable: bool) -> Self {
        self.inspectable = inspectable;
        self
    }

    /// TTFT, уже измеренный пробой: она прочитала первый содержательный кадр
    /// до наблюдателя, и без этого якоря генерация получилась бы нулевой.
    pub fn with_initial_ttft(mut self, ttft_ms: Option<u64>) -> Self {
        self.initial_ttft_ms = ttft_ms;
        self
    }

    /// Привязать флаг провала доставленного клиенту ответа: если исход этой
    /// попытки/потока — отказ, входящий запрос будет учтён как `failed`.
    pub fn with_client_flag(mut self, flag: crate::client_track::ClientStreamFlag) -> Self {
        self.client_flag = Some(flag);
        self
    }

    /// Обернуть поток наблюдателем (байты не меняются).
    pub fn observer<S>(self, inner: S) -> AttemptObserver<S> {
        AttemptObserver::new(inner, self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::OpenAiProtocol;

    fn frame(json: &str) -> Vec<u8> {
        format!("data: {json}\n\n").into_bytes()
    }

    /// Разбор кадра так, как его делает боевой наблюдатель.
    fn inspect(json: &str, state: &mut Observed, first: &mut Option<Instant>) {
        inspect_frame(&frame(json), state, first, &OpenAiProtocol);
    }

    #[test]
    fn openai_usage_completion_tokens_already_include_reasoning() {
        // sandbase: completion_tokens=330 уже включает reasoning_tokens=115.
        let mut st = Observed::default();
        let mut first = None;
        inspect(
            r#"{"choices":[{"delta":{"content":"x"},"finish_reason":"stop"}],"usage":{"completion_tokens":330,"completion_tokens_details":{"reasoning_tokens":115},"prompt_tokens":21800,"prompt_tokens_details":{"cached_tokens":20096},"total_tokens":22130}}"#,
            &mut st,
            &mut first,
        );
        assert_eq!(
            st.completion_tokens,
            Some(330),
            "reasoning не суммируется повторно"
        );
        assert_eq!(st.prompt_tokens, Some(21800));
        assert_eq!(st.cached_tokens, Some(20096));
        assert!(st.saw_content);
    }

    #[test]
    fn null_usage_does_not_erase_previous() {
        let mut st = Observed::default();
        let mut first = None;
        inspect(
            r#"{"usage":{"completion_tokens":10,"prompt_tokens":20}}"#,
            &mut st,
            &mut first,
        );
        inspect(r#"{"choices":[],"usage":null}"#, &mut st, &mut first);
        assert_eq!(st.completion_tokens, Some(10));
        assert_eq!(st.prompt_tokens, Some(20));
    }

    #[test]
    fn anthropic_input_includes_both_cache_buckets() {
        let mut st = Observed::default();
        let mut first = None;
        // message_start: вход + кэш; message_delta: только выход.
        inspect(
            r#"{"type":"message_start","usage":{"input_tokens":100,"cache_read_input_tokens":900,"cache_creation_input_tokens":50}}"#,
            &mut st,
            &mut first,
        );
        inspect(
            r#"{"type":"message_delta","usage":{"output_tokens":42}}"#,
            &mut st,
            &mut first,
        );
        assert_eq!(
            st.prompt_tokens,
            Some(1050),
            "input не включает кэш — суммируем"
        );
        assert_eq!(st.completion_tokens, Some(42));
        assert_eq!(st.cached_tokens, Some(900));
    }

    #[test]
    fn gemini_candidates_plus_thoughts() {
        let mut st = Observed::default();
        let mut first = None;
        inspect(
            r#"{"usage":{"promptTokenCount":500,"candidatesTokenCount":120,"thoughtsTokenCount":80,"cachedContentTokenCount":300}}"#,
            &mut st,
            &mut first,
        );
        assert_eq!(st.completion_tokens, Some(200));
        assert_eq!(st.prompt_tokens, Some(500));
        assert_eq!(st.cached_tokens, Some(300));
    }

    #[test]
    fn error_frame_marks_failure_even_after_content() {
        let mut st = Observed::default();
        let mut first = None;
        inspect(
            r#"{"choices":[{"delta":{"content":"hi"}}]}"#,
            &mut st,
            &mut first,
        );
        inspect(
            r#"{"error":{"message":"model failed mid-stream","code":"upstream_stream_error"}}"#,
            &mut st,
            &mut first,
        );
        assert!(st.saw_content);
        assert!(st.error_frame);
        assert_eq!(st.outcome(true), AttemptOutcomeKind::Fail);
    }

    #[test]
    fn empty_stream_without_content_is_failure() {
        let mut st = Observed::default();
        let mut first = None;
        inspect(
            r#"{"choices":[{"delta":{},"finish_reason":null}]}"#,
            &mut st,
            &mut first,
        );
        assert!(!st.saw_content);
        assert_eq!(st.outcome(true), AttemptOutcomeKind::Fail);
        // Kiro (бинарный EventStream): кадры не разбираются — «контента не
        // было» не доказано, отказом не считаем.
        assert_eq!(st.outcome(false), AttemptOutcomeKind::Success);
    }

    #[test]
    fn buffered_response_usage_is_parsed() {
        let m = Arc::new(Metrics::new());
        let dir = std::env::temp_dir().join(format!(
            "cr-observe-usage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("tmp");
        let usage = UsageStore::load(&dir);
        let ctx = ObserveCtx {
            sink: Arc::new(ObserveSink::new(m.clone(), usage.clone())),
            provider: "p".into(),
            model: "m".into(),
            key_uid: "uid-key".into(),
            limit_hit_unix: Arc::new(AtomicU64::new(0)),
            started: Instant::now(),
            initial_ttft_ms: None,
            wait_ms: 0,
            inspectable: false,
            adapter: Arc::new(OpenAiProtocol),
            client_flag: None,
        };
        let body = br#"{"choices":[{"message":{"content":"ok"}}],"usage":{"completion_tokens":12,"prompt_tokens":34,"prompt_tokens_details":{"cached_tokens":10}}}"#;
        ctx.record_buffered(body);
        let s = m.series("p", "m");
        assert_eq!(s.attempts, 1);
        assert_eq!(s.fails, 0);

        // Бухгалтерия — тот же funnel: токены разложены по ключу.
        let ledger = usage.snapshot();
        let totals = ledger
            .days
            .values()
            .next()
            .and_then(|d| d.providers.get("p"))
            .and_then(|p| p.keys.get("uid-key"))
            .expect("учёт попытки");
        assert_eq!(totals.total_tokens(), 46);
        assert_eq!(totals.cached_tokens, 10);
        assert_eq!(totals.uncached_tokens(), 36);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Пустой non-stream length: провайдер сжёг бюджет в пустоту при 200 —
    /// в метрику Fail (verdict §5.2/§5.3, только метрика: passthrough байт
    /// клиенту не меняется, failover на этом пути по-прежнему нет).
    #[test]
    fn buffered_empty_length_is_failure() {
        let m = Arc::new(Metrics::new());
        let dir = std::env::temp_dir().join(format!(
            "cr-observe-empty-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("tmp");
        let usage = UsageStore::load(&dir);
        let ctx = ObserveCtx {
            sink: Arc::new(ObserveSink::new(m.clone(), usage.clone())),
            provider: "p".into(),
            model: "m".into(),
            key_uid: "uid-key".into(),
            limit_hit_unix: Arc::new(AtomicU64::new(0)),
            started: Instant::now(),
            initial_ttft_ms: None,
            wait_ms: 0,
            inspectable: true,
            adapter: Arc::new(OpenAiProtocol),
            client_flag: None,
        };
        let body = br#"{"choices":[{"message":{"content":"","reasoning_content":""},"finish_reason":"length"}],"usage":{"completion_tokens":50,"prompt_tokens":10}}"#;
        ctx.record_buffered(body);
        let s = m.series("p", "m");
        assert_eq!(s.attempts, 1);
        assert_eq!(s.fails, 1, "пустой length обязан быть Fail в метрике");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Пустой non-stream SandBase-200 (`content:""`, `stop`, completion 0,
    /// живой дамп 19.12.2026): общий предикат `response_is_empty` обязан
    /// засчитать попытку Fail ровно один раз — а не дважды (метрика + прокси).
    #[test]
    fn buffered_empty_sandbase_stop_is_single_failure() {
        let m = Arc::new(Metrics::new());
        let dir = std::env::temp_dir().join(format!(
            "cr-observe-empty-sb-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("tmp");
        let usage = UsageStore::load(&dir);
        let ctx = ObserveCtx {
            sink: Arc::new(ObserveSink::new(m.clone(), usage.clone())),
            provider: "p".into(),
            model: "m".into(),
            key_uid: "uid-key".into(),
            limit_hit_unix: Arc::new(AtomicU64::new(0)),
            started: Instant::now(),
            initial_ttft_ms: None,
            wait_ms: 0,
            inspectable: true,
            adapter: Arc::new(OpenAiProtocol),
            client_flag: None,
        };
        let body = br#"{"choices":[{"message":{"content":"","role":"assistant"},"finish_reason":"stop"}],"usage":{"completion_tokens":0,"prompt_tokens":10}}"#;
        ctx.record_buffered_with_type("application/json", body);
        let s = m.series("p", "m");
        assert_eq!(s.attempts, 1, "пустой 200 — ровно одна попытка в метрике");
        assert_eq!(s.fails, 1, "пустой stop-200 обязан быть Fail в метрике");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
