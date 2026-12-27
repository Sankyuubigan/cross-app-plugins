//! Проверка ключей TokenHarbor: остаток бесплатной квоты и время до сброса.
//!
//! ## Зачем отдельный модуль
//!
//! Ровно та же природа, что у [`crate::openrouter_check`]: провайдер отдаёт
//! ключевой (не модельный) эндпоинт, который заодно сообщает состояние квоты
//! аккаунта. Поэтому проверка встраивается третьим родом в
//! [`crate::key_check::KeyCheckKind`], а не отдельной кнопкой/роутом.
//!
//! ## Контракт платформы (проверено 06.12.2026)
//!
//! `GET https://tokenharbor.ai/api/cli/free-tier` с `Authorization: Bearer`.
//! Эндпоинт живёт на origin, а не под `/v1` каталога, — [`allowance_target_url`]
//! поэтому отрезает `/v1`. Ответ отдаёт **проценты**, не суммы: «how many
//! dollars of allowance are used» платформа не сообщает (дословно в доках
//! «Percentages, not amounts»), поэтому остаток считаем как `100 - used_pct`.
//!
//! Квота **аккаунтная**, а не per-key: ключи одного аккаунта возвращают один
//! блок, а ключи разных аккаунтов — разные проценты и сроки сброса. Шлюз читает
//! каждый ключ отдельно: копировать показания одного ключа всем было бы ложью.
//!
//! Allowance-запросы ограничены платформой **по исходящему адресу**, а не по
//! ключу. [`TokenHarborPacer`] сериализует серию на маршрут, выдерживает срок
//! `Retry-After`/подсказку тела и сохраняет темп для следующей серии (RAM-only).
//! HTTP 429 `rate_limited` означает именно частоту проверок, не исчерпание
//! бесплатной квоты: до чтения allowance вердикт может быть только `unknown`.
//!
//! Окно — 7 дней. `activated = false` означает, что окно ещё не стартовало
//! (первого запроса не было): `*_at` приходят `null`, проценты — 0.

use chrono::{DateTime, Utc};
use cloud_routers_core::config::{AccountKey, GatewayConfig, KeyMode, ProviderConfig};
use cloud_routers_core::keys::KeyQuotaSnapshot;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

use crate::key_check::{
    CheckAuth, CheckPlan, CheckVerdict, KeyCheckKind, KeyCheckResult, KeyCheckSummary,
};

/// Превентивного интервала НЕТ (ТЗ спеца 14.12.2026): успешные запросы не
/// обязаны ждать (владелец: «60 с между успешными — слишком долго»). Пейсер
/// держит только СЕРВЕРНЫЙ срок после 429 (`apply_server_wait`): пока он не
/// истёк, следующий запрос того же маршрута спит. Успех срок не ставит.
pub(crate) const MIN_ALLOWANCE_INTERVAL: Duration = Duration::ZERO;
/// Фолбэк ожидания после 429 без срока ни в заголовке, ни в теле (спец: 25 с —
/// верхняя граница «20–30 с» владельца; платформа сама пишет «try again in 10 s»).
pub(crate) const FALLBACK_ALLOWANCE_WAIT: Duration = Duration::from_secs(25);
/// Конечный бюджет повторных запросов ТОГО ЖЕ ключа (плюс его первая попытка).
pub(crate) const MAX_ALLOWANCE_RETRIES: usize = 2;

/// Интервал фонового обновления снимков квот для `nearest_reset`-провайдеров.
const NEAREST_RESET_REFRESH_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Снимок моложе этого срока считается свежим: фоновый тик не ходит в сеть.
const NEAREST_RESET_FRESH_FOR: Duration = Duration::from_secs(5 * 60);

/// Короткий connect-таймаут квотных проб: мёртвый SOCKS5-слот (порт слушает,
/// handshake виснет) не должен растягивать серию на минуты.
pub(crate) const QUOTA_CHECK_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Общий таймаут одной квотной пробы (connect + handshake + ответ).
pub(crate) const QUOTA_CHECK_TOTAL_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Default)]
struct AllowanceRouteState {
    not_before: Option<Instant>,
}

/// RAM-only пейсер адресного allowance-эндпоинта: хранит только серверный
/// срок следующего разрешённого запроса (`not_before`) на маршрут.
///
/// Владение серией (single-flight, «одна проверка на провайдера») живёт в
/// [`QuotaCheckCoordinator`], а не здесь: пейсер больше не отказывает
/// «уже идёт» и не держит `Mutex` через `.await`/сон. Замок берётся на
/// миллисекунды — прочитать/записать `not_before`.
#[derive(Default)]
pub struct TokenHarborPacer {
    routes: Mutex<HashMap<String, AllowanceRouteState>>,
}

impl TokenHarborPacer {
    /// Подождать серверного срока 429 (если он есть) или заданного тестовым
    /// швом минимального интервала. Превентивного интервала в бою нет.
    async fn wait_turn(&self, route: &str, minimum: Duration) {
        let target = {
            let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
            let state = routes.entry(route.to_string()).or_default();
            let now = Instant::now();
            let target = state.not_before.unwrap_or(now).max(now);
            if target > now {
                Some(target)
            } else if !minimum.is_zero() {
                // Тестовый шов сменил масштаб: минимальный интервал — только
                // если вызывающий явно его задал (в бою ZERO).
                state.not_before = Some(now + minimum);
                None
            } else {
                None
            }
        };
        let Some(target) = target else {
            return;
        };
        tokio::time::sleep_until(target).await;
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(state) = routes.get_mut(route) {
            if !minimum.is_zero() {
                state.not_before = Some(Instant::now() + minimum);
            }
        }
    }

    /// Срок ответа 429 может быть длиннее обычного интервала. Сохраняем его
    /// и для ограниченного повтора, и для следующей серии/нажатия «Обновить».
    fn apply_server_wait(&self, route: &str, wait: Duration) {
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        let state = routes.entry(route.to_string()).or_default();
        let target = Instant::now() + wait;
        state.not_before = Some(state.not_before.map_or(target, |next| next.max(target)));
    }
}

/// Провайдер — TokenHarbor? (base_url содержит `tokenharbor.ai`).
///
/// Регистр не важен: каталог моделей отдаёт `https://tokenharbor.ai/v1`, но
/// пользовательский адрес может быть введён иначе.
pub fn is_tokenharbor_provider(p: &ProviderConfig) -> bool {
    p.base_url.to_ascii_lowercase().contains("tokenharbor.ai")
}

/// URL проверки квоты: origin провайдера + `/api/cli/free-tier`.
///
/// База каталога — `https://tokenharbor.ai/v1` (OpenAI-совместимая), а
/// эндпоинт квоты живёт на origin. Суффикс `/v1` поэтому отрезается — так же,
/// как Gemini-план снимает `/openai` перед дописыванием `/v1beta`.
pub fn allowance_target_url(base_url: &str) -> Result<String, String> {
    let trimmed = cloud_routers_core::config::trim_base_url(base_url);
    if trimmed.is_empty() {
        return Err("у провайдера нет адреса — проверять нечего".to_string());
    }
    let root = trimmed.strip_suffix("/v1").unwrap_or(&trimmed);
    Ok(format!("{root}/api/cli/free-tier"))
}

/// Сырой ответ `GET /api/cli/free-tier`.
///
/// Все поля — `Option`: отсутствующее поле честнее показать как «нет данных»,
/// чем выдумать ноль. Прочие поля ответа платформа объявила «для старых
/// клиентов, контрактом не являются» — их не разбираем.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TokenHarborAllowance {
    /// Использовано % бесплатной квоты за текущее окно (0–100).
    pub used_pct: Option<f64>,
    /// Бесплатная квота исчерпана (`:free`-модели откажут до `reset_at`).
    pub exhausted: Option<bool>,
    /// Актуальный список доступных `:free` id.
    pub models: Option<Vec<String>>,
    /// Включены ли `:free`-модели для аккаунта (false → 403 независимо от %).
    pub models_enabled: Option<bool>,
    /// Окно уже стартовало (первый запрос был).
    pub activated: Option<bool>,
    /// Начало текущего 7-дневного окна.
    pub period_started_at: Option<String>,
    /// Конец окна — когда квота вернётся в полном объёме.
    pub reset_at: Option<String>,
    /// То же, что `reset_at` (платформа дублирует поле).
    pub period_ends_at: Option<String>,
    /// Есть ли платный Pass.
    pub on_plan: Option<bool>,
    /// Имя Pass-тарифа.
    pub plan_name: Option<String>,
    /// Использовано % Pass-квоты.
    pub plan_used_pct: Option<f64>,
    /// Pass-квота исчерпана.
    pub plan_exhausted: Option<bool>,
}

impl TokenHarborAllowance {
    /// Похож ли разобранный объект на ответ о квоте.
    ///
    /// Нужен потому, что `{"error": "…"}` — тоже валидный JSON и парсится в
    /// структуру из одних `None`. Без этой проверки мусорный/ошибочный 200
    /// выглядел бы как валидный ключ с «нулевой» квотой.
    fn looks_like_allowance(&self) -> bool {
        self.used_pct.is_some()
            || self.exhausted.is_some()
            || self.activated.is_some()
            || self.reset_at.is_some()
            || self.models.is_some()
    }
}

/// Распарсить тело ответа. `None` — не JSON, не объект о квоте либо пустой
/// объект: ответ не о квоте (HTML-страница релея, `{"error": …}` и т.п.).
pub fn parse_allowance(body: &str) -> Option<TokenHarborAllowance> {
    let parsed: TokenHarborAllowance = serde_json::from_str(body).ok()?;
    parsed.looks_like_allowance().then_some(parsed)
}

/// Ответ именно о частоте allowance-проверок, а не о квоте аккаунта.
pub(crate) fn is_check_rate_limited(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.get("error")?.as_str().map(str::to_string))
        .is_some_and(|error| error == "rate_limited")
}

/// Авторитет серверного срока: `Retry-After`, затем подсказка тела через общий
/// core-парсер, и только затем фолбэк 25 с.
///
/// `Retry-After: 0` — не срок: истёкшая дата/секунды не глушат подсказку тела
/// («try again in 10 s»), поэтому нулевой заголовок отбрасывается.
pub(crate) fn allowance_wait(retry_after: Option<&str>, body: &str) -> Duration {
    let header = cloud_routers_core::keys::parse_retry_after(retry_after).filter(|d| !d.is_zero());
    cloud_routers_core::keys::FailureKind::KeyRateLimit
        .retry_after_with_body(header, body)
        .unwrap_or(FALLBACK_ALLOWANCE_WAIT)
}

/// Классификация ответа TokenHarbor: 200 «валиден» только с распарсиваемым
/// блоком квоты — мусорный 200 ключ не осуждает. Rate limit самого диагностического
/// эндпоинта не доказывает лимит квоты: до разбора allowance вердикт `Unknown`.
pub fn classify_tokenharbor(status: Option<u16>, body: &str) -> CheckVerdict {
    match status {
        Some(200) if parse_allowance(body).is_some() => CheckVerdict::Valid,
        Some(401 | 403) => CheckVerdict::Invalid,
        _ => CheckVerdict::Unknown,
    }
}

/// Разобрать ISO 8601 из ответа платформы (`2026-12-09T11:14:00+00:00`).
pub fn parse_reset(reset_at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(reset_at.trim())
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// Текст «сколько осталось до сброса» — ГЛАВНАЯ величина для пользователя.
///
/// Формат — дни и часы («2 дн 5 ч»); меньше суток — часы и минуты; меньше
/// часа — минуты. `now` передаётся параметром: функция чистая и тестируемая
/// без подмены системных часов.
pub fn format_time_left_from(reset: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = reset.signed_duration_since(now).num_seconds();
    if secs <= 0 {
        return "сброс просрочен".to_string();
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days} дн {hours} ч")
    } else if hours > 0 {
        format!("{hours} ч {mins} мин")
    } else {
        // Хотя бы минута: «0 мин» при 20 оставшихся секундах читается как
        // «уже сброшено», хотя это не так.
        format!("{} мин", mins.max(1))
    }
}

/// «Сколько осталось до сброса» по строке `reset_at`.
pub fn format_time_left(reset_at: &str, now: DateTime<Utc>) -> String {
    match parse_reset(reset_at) {
        Some(reset) => format_time_left_from(reset, now),
        None => "сброс неизвестен".to_string(),
    }
}

/// Готовый блок для дашборда: проценты + абсолютное время сброса.
///
/// `reset_at` и `server_now` уходят в UI вместе: тикающий отсчёт считается
/// клиентом от **серверного** среза (`reset_at - server_now`), а не от
/// клиентских часов, — расхождение часов не сдвигает цифру.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TokenHarborAllowanceDto {
    /// Использовано процентов (округлено, 0–100).
    pub used_pct: u8,
    /// Осталось процентов — `100 - used_pct`.
    pub remaining_pct: u8,
    /// Бесплатная квота исчерпана.
    pub exhausted: bool,
    /// Окно стартовало (иначе `*_at` нет, отсчёт показывать не от чего).
    pub activated: bool,
    /// Включены ли `:free`-модели у аккаунта.
    pub models_enabled: bool,
    /// Доступные сейчас `:free` id.
    pub models: Vec<String>,
    /// Конец окна (ISO 8601) или `None`, если окно не начато.
    pub reset_at: Option<String>,
    /// Серверное «сейчас» на момент ответа (ISO 8601).
    pub server_now: String,
    /// Готовый текст «2 дн 5 ч» (срез на момент ответа).
    pub time_left_text: String,
}

/// Срок сброса окна: `reset_at`, а при его отсутствии — дублирующее
/// `period_ends_at`. Единый источник правды для DTO и снимка квоты.
fn effective_reset_at(raw: &TokenHarborAllowance) -> Option<&str> {
    raw.reset_at.as_deref().or(raw.period_ends_at.as_deref())
}

/// Использовано процентов (округлено, 0–100) — SSOT для DTO и снимка.
fn rounded_used_pct(raw: &TokenHarborAllowance) -> u8 {
    raw.used_pct.unwrap_or(0.0).clamp(0.0, 100.0).round() as u8
}

fn system_time_from_utc(dt: DateTime<Utc>) -> SystemTime {
    let secs = dt.timestamp();
    let nanos = dt.timestamp_subsec_nanos() as u64;
    if secs >= 0 {
        UNIX_EPOCH + Duration::from_secs(secs as u64) + Duration::from_nanos(nanos)
    } else {
        // Для отрицательного timestamp() секунды уже округлены вниз (например,
        // -1.5 с → -2 с + 500 мс).
        UNIX_EPOCH - Duration::from_secs(secs.unsigned_abs()) + Duration::from_nanos(nanos)
    }
}

/// Снимок квоты для ядра (`NearestReset`) из сырого ответа платформы.
pub(crate) fn snapshot_from_allowance(
    raw: &TokenHarborAllowance,
    observed_at: DateTime<Utc>,
) -> KeyQuotaSnapshot {
    KeyQuotaSnapshot {
        reset_at: effective_reset_at(raw)
            .and_then(parse_reset)
            .map(system_time_from_utc),
        exhausted: raw.exhausted.unwrap_or(false),
        models_enabled: raw.models_enabled.unwrap_or(true),
        used_pct: Some(rounded_used_pct(raw)),
        observed_at: system_time_from_utc(observed_at),
    }
}

/// Достроить DTO из сырого ответа на момент `now`.
pub fn allowance_dto(raw: &TokenHarborAllowance, now: DateTime<Utc>) -> TokenHarborAllowanceDto {
    let used_pct = rounded_used_pct(raw);
    let reset_at = effective_reset_at(raw).map(str::to_string);
    let time_left_text = match reset_at.as_deref() {
        Some(r) => format_time_left(r, now),
        None => "окно ещё не начато".to_string(),
    };
    TokenHarborAllowanceDto {
        used_pct,
        remaining_pct: 100 - used_pct,
        exhausted: raw.exhausted.unwrap_or(false),
        activated: raw.activated.unwrap_or(false),
        models_enabled: raw.models_enabled.unwrap_or(true),
        models: raw.models.clone().unwrap_or_default(),
        reset_at,
        server_now: now.to_rfc3339(),
        time_left_text,
    }
}

/// План проверки TokenHarbor: один `GET {origin}/api/cli/free-tier` на ключ.
///
/// `models = vec!["allowance"]` — маркер цели, а не модель: цикл `zip` в
/// [`crate::key_check::run_plan`] требует пары (модель, URL), а эндпоинт
/// ключевой.
pub fn build_tokenharbor_plan(
    provider: &ProviderConfig,
    config: &GatewayConfig,
) -> Result<CheckPlan, String> {
    let target = allowance_target_url(&provider.base_url)?;
    let via_relay = provider.relay_id.is_some();
    let proxy = crate::key_check::resolve_plan_route(provider, config)?;
    Ok(CheckPlan {
        kind: KeyCheckKind::TokenHarborAllowance,
        models: vec!["allowance".into()],
        via_relay,
        proxy,
        target_urls: vec![target],
    })
}

/// Кто запустил серию проверки квот (`quota_check.trigger` в API и
/// `series_started.trigger` в NDJSON).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckTrigger {
    Manual,
    Background,
}

/// Наблюдаемый статус серии проверки квот провайдера (`GET /api/config`
/// → `providers[].quota_check`). Читается мгновенно: не ждёт сеть/сон.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct QuotaCheckStatus {
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<CheckTrigger>,
    pub done: usize,
    pub total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Подписка на серию: replay уже случившихся событий + живой канал.
pub struct CheckSubscription {
    /// `true` — подключились к идущей серии, новый запуск не создавался.
    pub attached: bool,
    pub replay: Vec<CheckStreamEvent>,
    pub rx: tokio::sync::broadcast::Receiver<CheckStreamEvent>,
}

struct ActiveSeries {
    trigger: CheckTrigger,
    started_at: DateTime<Utc>,
    done: usize,
    total: usize,
    via_relay: bool,
    /// Только `key_done` текущей серии — replay для подключившихся позже.
    completed_events: Vec<CheckStreamEvent>,
    tx: tokio::sync::broadcast::Sender<CheckStreamEvent>,
}

#[derive(Default)]
struct ProviderSeriesState {
    active: Option<ActiveSeries>,
    last_finished_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
}

/// SSOT владения сериями проверки квот TokenHarbor: одна активная серия на
/// провайдера, живёт в отдельной серверной задаче (не в HTTP-стриме).
/// Открытие/закрытие вкладки серию не отменяет; повторный ручной клик
/// подключается к идущей серии (attach), фон при активной серии пропускается.
#[derive(Default)]
pub struct QuotaCheckCoordinator {
    providers: Mutex<HashMap<String, ProviderSeriesState>>,
}

impl QuotaCheckCoordinator {
    /// Мгновенный снимок статуса (без ожидания сети/сна серии).
    pub fn status(&self, provider_id: &str) -> QuotaCheckStatus {
        let map = self.providers.lock().unwrap_or_else(|p| p.into_inner());
        let Some(st) = map.get(provider_id) else {
            return QuotaCheckStatus::default();
        };
        match &st.active {
            Some(active) => QuotaCheckStatus {
                running: true,
                trigger: Some(active.trigger),
                done: active.done,
                total: active.total,
                started_at: Some(active.started_at.to_rfc3339()),
                last_finished_at: st.last_finished_at.map(|t| t.to_rfc3339()),
                last_error: st.last_error.clone(),
            },
            None => QuotaCheckStatus {
                running: false,
                trigger: None,
                done: 0,
                total: 0,
                started_at: None,
                last_finished_at: st.last_finished_at.map(|t| t.to_rfc3339()),
                last_error: st.last_error.clone(),
            },
        }
    }

    /// Начать серию либо подключиться к идущей (single-flight attach).
    /// Решение и подписка — под одним lock: события не теряются и не дублируются.
    pub fn start_or_attach(
        self: &Arc<Self>,
        state: &crate::app::AppState,
        provider: &ProviderConfig,
        trigger: CheckTrigger,
    ) -> CheckSubscription {
        let pid = provider.id.clone();
        let mut map = self.providers.lock().unwrap_or_else(|p| p.into_inner());
        let st = map.entry(pid.clone()).or_default();
        if let Some(active) = st.active.as_ref() {
            let rx = active.tx.subscribe();
            let mut replay = Vec::with_capacity(active.completed_events.len() + 1);
            replay.push(CheckStreamEvent::SeriesStarted {
                total: active.total,
                via_relay: active.via_relay,
                attached: Some(true),
                trigger: Some(active.trigger),
                done: Some(active.done),
            });
            replay.extend(active.completed_events.iter().cloned());
            return CheckSubscription {
                attached: true,
                replay,
                rx,
            };
        }
        let total = provider
            .keys
            .iter()
            .filter(|k| k.is_active && !k.key.trim().is_empty())
            .count();
        let via_relay = provider.relay_id.is_some();
        let (tx, rx) = tokio::sync::broadcast::channel(256);
        st.active = Some(ActiveSeries {
            trigger,
            started_at: Utc::now(),
            done: 0,
            total,
            via_relay,
            completed_events: Vec::new(),
            tx: tx.clone(),
        });
        drop(map);
        let coord = Arc::clone(self);
        let state_owned = state.clone();
        let provider_owned = provider.clone();
        let pid_owned = pid.clone();
        tokio::spawn(async move {
            let guard = SeriesFinalizeGuard {
                coord: Arc::clone(&coord),
                provider_id: pid_owned.clone(),
                finished: false,
            };
            let mut sink = CoordSink {
                coord: Arc::clone(&coord),
                provider_id: pid_owned.clone(),
                tx,
                terminated: false,
            };
            let result = match trigger {
                CheckTrigger::Manual => {
                    crate::key_check::check_provider_keys_streamed(
                        &state_owned,
                        &provider_owned,
                        None,
                        &mut sink,
                    )
                    .await
                }
                CheckTrigger::Background => {
                    crate::key_check::check_tokenharbor_provider_quiet(
                        &state_owned,
                        &provider_owned,
                        &mut sink,
                    )
                    .await
                }
            };
            if !sink.terminated {
                match &result {
                    Ok(summary) => sink.emit(CheckStreamEvent::SeriesDone {
                        summary: summary.clone(),
                    }),
                    Err(error) => sink.emit(CheckStreamEvent::SeriesError {
                        error: error.clone(),
                    }),
                }
            }
            if trigger == CheckTrigger::Background {
                if let Err(error) = &result {
                    state_owned.events().host_warn(format!(
                        "фоновая проверка квоты TokenHarbor «{}» не удалась: {}",
                        provider_owned.name, error
                    ));
                }
            }
            let last_error = result.as_ref().err().cloned();
            guard.finish(last_error);
            drop(sink);
            // Warm-start (фаза B): серия завершилась — снимки уже в
            // `KeyRotation.quota`, сбрасываем их на диск. Ошибка не валит
            // шлюз: следующая успешная серия перепишет файл целиком.
            if let Err(e) = save_quota_snapshots(&state_owned) {
                state_owned
                    .events()
                    .host_warn(format!("снимки квот не записаны на диск: {e}"));
            }
        });
        CheckSubscription {
            attached: false,
            replay: Vec::new(),
            rx,
        }
    }

    /// Запуск фоновой тихой серии, только если серия провайдера не идёт.
    /// Возвращает `false`, когда уже идёт ручная/фоновая (молчаливый пропуск).
    pub fn try_start_background(
        self: &Arc<Self>,
        state: &crate::app::AppState,
        provider: &ProviderConfig,
    ) -> bool {
        let sub = self.start_or_attach(state, provider, CheckTrigger::Background);
        !sub.attached
    }
}

/// Финализация серии при обычном завершении ИЛИ панике задачи: `active`
/// обязан сброситься, иначе провайдер навсегда останется «running».
struct SeriesFinalizeGuard {
    coord: Arc<QuotaCheckCoordinator>,
    provider_id: String,
    finished: bool,
}

impl SeriesFinalizeGuard {
    fn finish(mut self, last_error: Option<String>) {
        self.finished = true;
        self.apply(last_error);
    }

    fn apply(&self, last_error: Option<String>) {
        let mut map = self.coord.providers.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(st) = map.get_mut(&self.provider_id) {
            st.last_finished_at = Some(Utc::now());
            st.last_error = last_error;
            st.active = None;
        }
    }
}

impl Drop for SeriesFinalizeGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.apply(Some("серия проверки прервана".to_string()));
        }
    }
}

/// Sink серии: под ОДНИМ lock обновляет прогресс координатора и рассылает
/// событие подписчикам (broadcast::send синхронен и не блокирует).
struct CoordSink {
    coord: Arc<QuotaCheckCoordinator>,
    provider_id: String,
    tx: tokio::sync::broadcast::Sender<CheckStreamEvent>,
    terminated: bool,
}

impl CheckEventSink for CoordSink {
    fn emit(&mut self, event: CheckStreamEvent) {
        if matches!(
            event,
            CheckStreamEvent::SeriesDone { .. } | CheckStreamEvent::SeriesError { .. }
        ) {
            self.terminated = true;
        }
        let mut map = self.coord.providers.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(st) = map.get_mut(&self.provider_id) {
            if let Some(active) = st.active.as_mut() {
                if matches!(event, CheckStreamEvent::KeyDone { .. }) {
                    active.done += 1;
                    active.completed_events.push(event.clone());
                }
            }
        }
        let _ = self.tx.send(event);
    }
}

/// Дождаться завершения серии по подписке (нестриминговый API): replay
/// пропускаем, читаем живой канал до `series_done`/`series_error`/закрытия.
pub async fn await_series(sub: CheckSubscription) -> Result<KeyCheckSummary, String> {
    let CheckSubscription {
        mut replay,
        mut rx,
        ..
    } = sub;
    for event in replay.drain(..) {
        if let CheckStreamEvent::SeriesDone { summary } = event {
            return Ok(summary);
        }
        if let CheckStreamEvent::SeriesError { error } = event {
            return Err(error);
        }
    }
    loop {
        match rx.recv().await {
            Ok(CheckStreamEvent::SeriesDone { summary }) => return Ok(summary),
            Ok(CheckStreamEvent::SeriesError { error }) => return Err(error),
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                return Err("серия проверки завершилась без результата".to_string());
            }
        }
    }
}

// ── Фаза B: персистентность снимков квот (warm-start) ───────────────────
//
// Снимки живут в `KeyRotation.quota` (runtime-SSOT), а на диск сбрасываются
// в ОТДЕЛЬНЫЙ runtime-файл `<data_dir>/quota-snapshots.json` — не в
// `gateway.json`: конфиг — ручная правка пользователя, снимки — ephemera
// платформы. Запись атомарная (tmp → fsync → rename через
// `core::store::write_atomic`), формат версионированный. При загрузке записи
// удалённых провайдеров/ключей молча отбрасываются, битый файл не валит старт.

/// Имя runtime-файла снимков (в `data_dir`, рядом с метриками и usage).
const QUOTA_SNAPSHOTS_FILE: &str = "quota-snapshots.json";
/// Версия формата: несовпадающая версия — warn и пустая карта, а не мусор.
const QUOTA_SNAPSHOTS_VERSION: u32 = 1;

/// Одна запись файла: снимок ключа провайдера.
#[derive(Debug, Serialize, Deserialize)]
struct QuotaSnapshotEntry {
    provider_id: String,
    key_uid: String,
    quota: KeyQuotaSnapshot,
}

/// Корневой формат `<quota-snapshots.json>`.
#[derive(Debug, Serialize, Deserialize)]
struct QuotaSnapshotsFile {
    version: u32,
    snapshots: Vec<QuotaSnapshotEntry>,
}

/// Путь runtime-файла снимков квот.
pub fn quota_snapshots_path(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join(QUOTA_SNAPSHOTS_FILE)
}

/// Warm-start: прочитать снимки с диска в `KeyRotation.quota`. Отсутствие
/// файла — норма (первый запуск); битый/чужой версии — warn и пусто. Записи
/// пар `(provider_id, key_uid)`, которых больше нет в конфиге, отбрасываются.
pub fn load_quota_snapshots(state: &crate::app::AppState) {
    let path = quota_snapshots_path(state.data_dir());
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            log::warn!(
                "снимки квот не прочитаны ({}): {}",
                path.display(),
                e
            );
            return;
        }
    };
    let file: QuotaSnapshotsFile = match serde_json::from_str(&raw) {
        Ok(file) => file,
        Err(e) => {
            log::warn!(
                "снимки квот не прочитаны ({}): файл повреждён ({e}); начинаем с пустых",
                path.display()
            );
            return;
        }
    };
    if file.version != QUOTA_SNAPSHOTS_VERSION {
        log::warn!(
            "снимки квот не прочитаны ({}): версия формата {} не поддерживается",
            path.display(),
            file.version
        );
        return;
    }
    let config = state.config();
    let known: HashSet<(String, String)> = config
        .providers
        .iter()
        .flat_map(|p| {
            p.keys
                .iter()
                .map(move |k| (p.id.clone(), k.uid.clone()))
        })
        .collect();
    let entries = file
        .snapshots
        .into_iter()
        .filter(|e| known.contains(&(e.provider_id.clone(), e.key_uid.clone())));
    state
        .rotation()
        .restore_quota_snapshots(entries.map(|e| (e.provider_id, e.key_uid, e.quota)));
}

/// Сбросить снимки квот TokenHarbor на диск (после завершения серии).
/// Только TokenHarbor-провайдеры: другие рода проверок снимков не пишут.
pub fn save_quota_snapshots(state: &crate::app::AppState) -> Result<(), String> {
    let config = state.config();
    let mut snapshots = Vec::new();
    for p in config.providers.iter() {
        if crate::key_check::key_check_kind(p) != Some(KeyCheckKind::TokenHarborAllowance) {
            continue;
        }
        for (uid, quota) in state.rotation().provider_quota_snapshots(&p.id) {
            snapshots.push(QuotaSnapshotEntry {
                provider_id: p.id.clone(),
                key_uid: uid,
                quota,
            });
        }
    }
    let file = QuotaSnapshotsFile {
        version: QUOTA_SNAPSHOTS_VERSION,
        snapshots,
    };
    let json = serde_json::to_string_pretty(&file)
        .map_err(|e| format!("сериализация снимков квот: {e}"))?;
    let path = quota_snapshots_path(state.data_dir());
    cloud_routers_core::store::write_atomic(&path, &json)
        .map_err(|e| format!("Не удалось записать {}: {e}", path.display()))
}

/// NDJSON-событие серии проверки TokenHarbor (ТЗ спеца, вариант б).
///
/// Транспорт — `POST /api/providers/:id/keys/check?stream=1`, тело — NDJSON
/// по одному JSON-объекту на строку. С `/api/events` не смешиваем: журнал —
/// свободный текст, а здесь типизированный DTO по ключам.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum CheckStreamEvent {
    /// Серия началась: сколько ключей предстоит проверить.
    ///
    /// Поля `attached`/`trigger`/`done` заполнены только в replay-событии
    /// подписчика, подключившегося к уже идущей серии (single-flight attach):
    /// `attached: true` — это подключение к чужому запуску, а не старт нового.
    SeriesStarted {
        total: usize,
        via_relay: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        attached: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        trigger: Option<CheckTrigger>,
        #[serde(skip_serializing_if = "Option::is_none")]
        done: Option<usize>,
    },
    /// Началась работа по ключу (0-based index в серии).
    KeyStarted {
        uid: String,
        index: usize,
        total: usize,
    },
    /// Платформа ограничила частоту: этот же ключ повторится через wait_secs.
    KeyRetryWait {
        uid: String,
        wait_secs: u64,
        attempt: usize,
        max_retries: usize,
    },
    /// Результат по ключу готов — UI рисует плашку СРАЗУ, не дожидаясь конца.
    KeyDone { result: KeyCheckResult },
    /// Серия завершена: полная сводка (для обратной совместимости с UI).
    SeriesDone { summary: KeyCheckSummary },
    /// Серию прервала ошибка подготовки (нет ключей, клиент собран и т.п.).
    SeriesError { error: String },
}

/// Куда серия публикует события. Обычный (нестриминговый) путь — `NoopSink`:
/// поведение `run_paced_plan` байт-в-байт как раньше. `pub` (не pub(crate)),
/// потому что [`crate::key_check::check_provider_keys_streamed`] публичен.
pub trait CheckEventSink: Send {
    fn emit(&mut self, event: CheckStreamEvent);
}

/// Sink, который ничего не делает.
pub(crate) struct NoopSink;

impl CheckEventSink for NoopSink {
    fn emit(&mut self, _event: CheckStreamEvent) {}
}

/// Последовательная серия allowance для одного маршрута. Отдельный контур не
/// смешивает retry семантику диагностики с проверками моделей других провайдеров:
/// полученные ответы не переспрашиваются, а 429 повторяет только текущий ключ.
///
/// Обычный (нестриминговый) путь. Стриминговый путь вызывает
/// [`run_paced_plan_events`] с реальным sink напрямую; эта обёртка нужна
/// обычным вызовам и тестам.
#[allow(dead_code)] // обычный путь идёт через _events+NoopSink; обёртка — для тестов
pub(crate) async fn run_paced_plan(
    state: &crate::app::AppState,
    provider: &ProviderConfig,
    plan: CheckPlan,
    minimum_interval: Duration,
) -> Result<KeyCheckSummary, String> {
    run_paced_plan_events(
        state,
        provider,
        plan,
        minimum_interval,
        &mut NoopSink,
        false,
    )
    .await
}

/// Та же серия, но с публикацией NDJSON-событий в `sink`.
///
/// Пейсер только вежлив к upstream (`not_before`); владение серией —
/// в [`QuotaCheckCoordinator`], отмена стрима подписчика серию не убивает.
pub(crate) async fn run_paced_plan_events(
    state: &crate::app::AppState,
    provider: &ProviderConfig,
    plan: CheckPlan,
    minimum_interval: Duration,
    sink: &mut dyn CheckEventSink,
    quiet: bool,
) -> Result<KeyCheckSummary, String> {
    let target = plan
        .target_urls
        .first()
        .cloned()
        .ok_or_else(|| "TokenHarbor: в плане нет allowance-эндпоинта".to_string())?;
    let config = state.config();
    let default_client = reqwest::Client::builder()
        .connect_timeout(QUOTA_CHECK_CONNECT_TIMEOUT)
        .timeout(QUOTA_CHECK_TOTAL_TIMEOUT)
        .build()
        .map_err(|e| {
            format!(
                "не удалось собрать HTTP-клиент: {}",
                crate::neterr::chain_text(&e)
            )
        })?;
    let mut candidates = crate::key_check::build_check_candidates(
        provider,
        &config,
        &target,
        default_client,
    )?;
    if provider.relay_id.is_none() {
        if let Some(spec) = plan.proxy.as_ref() {
            if let Some(first) = candidates.first_mut() {
                first.route = crate::upstream::ResolvedRoute {
                    slot_id: None,
                    combo_name: None,
                    route: crate::upstream::Route::Proxied {
                        url: target.clone(),
                        proxy: spec.clone(),
                    },
                };
                first.client = crate::app::build_check_proxy_client(spec)?;
                first.route_key = first.route.route_key();
            }
        }
    }
    // Сортировка по SSOT деградации (route_health): здоровые слоты первыми,
    // деградированные — в конце, менее давно упавшие раньше (остаток паузы
    // меньше). Стабильно: равные сохраняют исходный порядок.
    let mut keyed: Vec<(u8, u64, usize, crate::key_check::CheckCandidate)> = candidates
        .into_iter()
        .enumerate()
        .map(|(index, candidate)| match state.route_health().degraded_info(&candidate.route_key) {
            Some((remaining, _)) => (1u8, remaining.as_millis() as u64, index, candidate),
            None => (0u8, 0u64, index, candidate),
        })
        .collect();
    keyed.sort_by_key(|(rank, remaining_ms, index, _)| (*rank, *remaining_ms, *index));
    let candidates: Vec<crate::key_check::CheckCandidate> = keyed
        .into_iter()
        .map(|(_, _, _, candidate)| candidate)
        .collect();
    // Мёртвые по транспорту слоты (порт слушает, соединение виснет): на
    // остальных ключах серии их не дёргаем. HTTP-ответ (401/403/429/5xx)
    // означает живой слот и сюда не попадает.
    let mut dead_slots: HashSet<String> = HashSet::new();
    // Порядок падений: первый элемент — наименее давно упавший (fallback,
    // когда мертвы все слоты).
    let mut dead_order: Vec<String> = Vec::new();
    // Пейсер — на фактический маршрут кандидата (только срок 429).
    let pacer_key = |route_key: &str| {
        format!(
            "{target}|{}|{:?}|{route_key}",
            plan.via_relay,
            plan.proxy.as_ref().map(|p| p.describe()),
        )
    };
    let mut candidate_idx: usize = 0;
    let keys: Vec<AccountKey> = provider
        .keys
        .iter()
        .filter(|k| k.is_active && !k.key.trim().is_empty())
        .cloned()
        .collect();
    if keys.is_empty() {
        let error = format!(
            "у провайдера «{}» нет активных ключей для проверки",
            provider.name
        );
        sink.emit(CheckStreamEvent::SeriesError {
            error: error.clone(),
        });
        return Err(error);
    }
    let total = keys.len();
    sink.emit(CheckStreamEvent::SeriesStarted {
        total,
        via_relay: plan.via_relay,
        attached: None,
        trigger: None,
        done: None,
    });

    let mut results = Vec::with_capacity(keys.len());
    let mut halted = false;
    let mut changed = false;
    let mut warned_all_degraded = false;
    for (index, item) in keys.iter().enumerate() {
        sink.emit(CheckStreamEvent::KeyStarted {
            uid: item.uid.clone(),
            index,
            total,
        });
        let masked = crate::logbuf::mask_secret(&item.key);
        if halted {
            let skipped = KeyCheckResult {
                uid: item.uid.clone(),
                key_id: item.id.clone(),
                name: item.name.clone(),
                masked,
                model: "allowance".to_string(),
                status: None,
                verdict: CheckVerdict::Unknown,
                detail: "не проверялся: серия остановлена после повторных ограничений частоты allowance-проверок".to_string(),
                openrouter: None,
                allowance: None,
                sandbase_quota: None,
                infron_quota: None,
            };
            sink.emit(CheckStreamEvent::KeyDone {
                result: skipped.clone(),
            });
            results.push(skipped);
            continue;
        }
        let mut retries = 0;
        let response = loop {
            // Текущий слот мёртв по транспорту — уводим на живой; если живых
            // нет, пробуем наименее давно упавший (fallback, без дальнейших
            // переключений на этом ключе).
            let mut forced_fallback = false;
            if dead_slots.contains(&candidates[candidate_idx].route_key) {
                if let Some(next) = (0..candidates.len())
                    .find(|&i| !dead_slots.contains(&candidates[i].route_key))
                {
                    candidate_idx = next;
                } else if let Some(oldest) = dead_order.first().cloned() {
                    if let Some(pos) =
                        candidates.iter().position(|c| c.route_key == oldest)
                    {
                        candidate_idx = pos;
                    }
                    forced_fallback = true;
                }
            }
            let candidate = &candidates[candidate_idx];
            let guard = match state.route_health().try_acquire_route(&candidate.route_key) {
                crate::route_health::RoutePick::Ready(g) => g,
                crate::route_health::RoutePick::Degraded { remaining, reason } => {
                    if candidate_idx + 1 < candidates.len() {
                        candidate_idx += 1;
                        continue;
                    }
                    // Все слоты деградированы: одна попытка через наименее
                    // давно упавший (он первый в отсортированном списке
                    // деградированных) — без half-open guard, чтобы не
                    // оставить серию без единого запроса.
                    let first_degraded = (0..candidates.len())
                        .find(|&i| state.route_health().is_degraded(&candidates[i].route_key));
                    match first_degraded {
                        Some(index) if candidate_idx != index => {
                            candidate_idx = index;
                            continue;
                        }
                        Some(_) => {
                            if !warned_all_degraded {
                                warned_all_degraded = true;
                                state.events().host_warn(format!(
                                    "проверка квоты TokenHarbor: все слоты деградированы, пробую «{}» (пауза {} с, {reason})",
                                    candidate.route_key,
                                    remaining.as_secs()
                                ));
                            }
                            None
                        }
                        None => {
                            break crate::key_check::CheckResponse {
                                status: None,
                                body: format!(
                                    "маршрут «{}» временно недоступен: {reason} (пауза {} с)",
                                    candidate.route_key,
                                    remaining.as_secs()
                                ),
                                retry_after: None,
                                transport: true,
                            };
                        }
                    }
                }
            };
            let pace_key = pacer_key(&candidate.route_key);
            state
                .tokenharbor_pacer()
                .wait_turn(&pace_key, minimum_interval)
                .await;
            let response = crate::key_check::send_one(
                &candidate.client,
                candidate.route.request_url(),
                candidate.route.is_relay(),
                candidate.route.target_url(),
                candidate.route.relay_token(),
                reqwest::Method::GET,
                CheckAuth::Bearer,
                None,
                &item.key,
            )
            .await;
            let kind = response.status.and_then(|status| {
                cloud_routers_core::keys::classify_with_retry_after_via_relay(
                    status,
                    &response.body,
                    &provider.busy_error_codes,
                    &config.retry.quota_error_markers,
                    response
                        .retry_after
                        .as_deref()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .map(Duration::from_secs),
                    candidate.route.is_relay(),
                )
            });
            let relay_upstream_failed =
                candidate.route.is_relay() && response.body.contains("upstream fetch failed");
            let channel_down = matches!(
                kind,
                Some(
                    cloud_routers_core::keys::FailureKind::RelayDown
                        | cloud_routers_core::keys::FailureKind::CdnBlocked
                )
            ) || relay_upstream_failed;
            if kind == Some(cloud_routers_core::keys::FailureKind::RelayDown) {
                if let Some(g) = guard {
                    g.release();
                }
                state.route_health().note_relay_platform_down(
                    &candidate.route_key,
                    &provider.id,
                    "платформа релея отказала (RelayDown)",
                );
            } else if channel_down {
                if let Some(g) = guard {
                    g.release();
                }
            } else if response.status.is_some() {
                let recovered = match guard {
                    Some(g) => g.settle_success(),
                    None => state.route_health().note_success(&candidate.route_key),
                };
                state.note_route_success(&candidate.route_key, recovered);
            } else if response.transport {
                match guard {
                    Some(g) => g.settle_transport_error(&provider.id, &response.body),
                    None => {
                        state.note_route_transport_error(
                            &candidate.route_key,
                            &provider.id,
                            &response.body,
                        );
                    }
                }
                // Транспортный отказ (без HTTP-ответа) — слот мёртв для
                // остальных ключей серии; HTTP-ответ (401/403/429/5xx)
                // сюда не попадает: слот живой.
                if response.status.is_none() {
                    dead_slots.insert(candidate.route_key.clone());
                    dead_order.retain(|r| r != &candidate.route_key);
                    dead_order.push(candidate.route_key.clone());
                }
            }
            let switchable = channel_down || response.transport || response.status.is_none();
            if switchable
                && candidate_idx + 1 < candidates.len()
                && !forced_fallback
                && !warned_all_degraded
            {
                candidate_idx += 1;
                continue;
            }
            if response.status == Some(429) && is_check_rate_limited(&response.body) {
                let wait = allowance_wait(response.retry_after.as_deref(), &response.body);
                let pace_key = pacer_key(&candidate.route_key);
                state.tokenharbor_pacer().apply_server_wait(&pace_key, wait);
                if retries < MAX_ALLOWANCE_RETRIES {
                    retries += 1;
                    if !quiet {
                        state.events().host_info(format!(
                            "ключ {} {}: платформа ограничила частоту allowance-проверок; повторю этот же ключ через {} с",
                            provider.id,
                            item.id,
                            wait.as_secs()
                        ));
                    }
                    sink.emit(CheckStreamEvent::KeyRetryWait {
                        uid: item.uid.clone(),
                        wait_secs: wait.as_secs(),
                        attempt: retries,
                        max_retries: MAX_ALLOWANCE_RETRIES,
                    });
                    continue;
                }
                break response;
            }
            break response;
        };

        let now = chrono::Utc::now();
        let raw = parse_allowance(&response.body);
        let allowance = raw.as_ref().map(|raw| allowance_dto(raw, now));
        let verdict = classify_tokenharbor(response.status, &response.body);
        if verdict == CheckVerdict::Valid {
            if let Some(raw) = raw.as_ref() {
                let snapshot = snapshot_from_allowance(raw, now);
                let old = state.rotation().quota_snapshot(&provider.id, &item.uid);
                let differs = old.as_ref().map_or(true, |old| {
                    old.reset_at != snapshot.reset_at
                        || old.exhausted != snapshot.exhausted
                        || old.models_enabled != snapshot.models_enabled
                        || old.used_pct != snapshot.used_pct
                });
                if differs {
                    changed = true;
                }
                state
                    .rotation()
                    .record_key_quota(&provider.id, &item.uid, snapshot);
            }
        }
        let exhausted_rate_limit =
            response.status == Some(429) && is_check_rate_limited(&response.body);
        let detail = if exhausted_rate_limit {
            "платформа ограничила частоту allowance-проверок; подождите и попробуйте ещё раз"
                .to_string()
        } else if verdict == CheckVerdict::Valid {
            String::new()
        } else {
            response.body.chars().take(300).collect()
        };
        let status = response.status;
        let result = KeyCheckResult {
            uid: item.uid.clone(),
            key_id: item.id.clone(),
            name: item.name.clone(),
            masked: masked.clone(),
            model: "allowance".to_string(),
            status,
            verdict: verdict.clone(),
            detail: detail.clone(),
            openrouter: None,
            allowance,
            sandbase_quota: None,
            infron_quota: None,
        };
        // Результат по ключу публикуем СРАЗУ: UI показывает плашку, не
        // дожидаясь конца серии (требование владельца).
        sink.emit(CheckStreamEvent::KeyDone {
            result: result.clone(),
        });
        results.push(result);
        if exhausted_rate_limit {
            halted = true;
            state.events().host_error(format!(
                "ключ {} {}: квота не прочитана — {}",
                provider.id, item.id, detail
            ));
        } else if !quiet {
            state.events().host_info(format!(
                "ключ {} {} ({}): {}",
                provider.id,
                item.id,
                masked,
                match verdict {
                    CheckVerdict::Valid => "квота прочитана".to_string(),
                    CheckVerdict::Invalid =>
                        format!("ключ отвергнут (HTTP {})", status.unwrap_or(0)),
                    _ => format!("квота не прочитана (HTTP {})", status.unwrap_or(0)),
                }
            ));
        }
    }
    let valid = results
        .iter()
        .filter(|r| r.verdict == CheckVerdict::Valid)
        .count();
    let limited = results
        .iter()
        .filter(|r| r.verdict == CheckVerdict::ValidLimited)
        .count();
    let invalid = results
        .iter()
        .filter(|r| r.verdict == CheckVerdict::Invalid)
        .count();
    let unknown = results
        .iter()
        .filter(|r| r.verdict == CheckVerdict::Unknown)
        .count();
    let summary_text = format!(
        "проверка ключей «{}» (allowance): валидных {valid}, в лимите {limited}, невалидных {invalid}, неизвестно {unknown}",
        provider.name
    );
    if !quiet {
        state.events().host_info(summary_text);
    } else if changed {
        state.events().host_info(format!("фоновая {summary_text}"));
    } else if invalid > 0 || limited > 0 || unknown > 0 {
        state.events().host_warn(format!("фоновая {summary_text}"));
    }
    let summary = KeyCheckSummary {
        models: plan.models,
        via_relay: plan.via_relay,
        free_usage: None,
        results,
    };
    sink.emit(CheckStreamEvent::SeriesDone {
        summary: summary.clone(),
    });
    Ok(summary)
}

fn has_stale_nearest_reset_snapshot(
    state: &crate::app::AppState,
    provider: &ProviderConfig,
) -> bool {
    provider
        .keys
        .iter()
        .filter(|k| k.is_active && !k.key.trim().is_empty())
        .any(
            |k| match state.rotation().quota_snapshot(&provider.id, &k.uid) {
                None => true,
                Some(snapshot) => snapshot
                    .observed_at
                    .elapsed()
                    .map(|age| age >= NEAREST_RESET_FRESH_FOR)
                    .unwrap_or(true),
            },
        )
}

async fn refresh_nearest_reset_providers_once(state: &crate::app::AppState) {
    if state.is_draining() {
        return;
    }
    let config = state.config();
    let targets: Vec<ProviderConfig> = config
        .providers
        .iter()
        .filter(|p| {
            is_tokenharbor_provider(p)
                && p.is_enabled
                && p.key_mode == KeyMode::NearestReset
                && p.keys
                    .iter()
                    .any(|k| k.is_active && !k.key.trim().is_empty())
        })
        .cloned()
        .collect();
    for provider in targets {
        if state.is_draining() {
            break;
        }
        if !has_stale_nearest_reset_snapshot(state, &provider) {
            continue;
        }
        // Одна серия на провайдера: идёт ручная/фоновая — молча пропускаем тик.
        state.quota_checks().try_start_background(state, &provider);
    }
}

/// Один внеплановый тик фонового обновления (например, при переключении
/// провайдера в `nearest_reset`). Ошибки только логируются.
pub async fn refresh_nearest_reset_once(state: crate::app::AppState) {
    refresh_nearest_reset_providers_once(&state).await;
}

/// Фоновый цикл обновления снимков квот TokenHarbor для провайдеров в режиме
/// `nearest_reset`: первый тик сразу (в отдельной задаче) и далее раз в 10 мин.
///
/// Запускается ТОЛЬКО из боевого старта (`main.rs` / `runner.rs`), не из
/// `server::build()` и не из `AppState::new()`: иначе тесты/библиотечные
/// встраивания получали бы скрытую сетевую задачу.
pub async fn run_nearest_reset_refresher(
    state: crate::app::AppState,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
) {
    loop {
        refresh_nearest_reset_providers_once(&state).await;
        tokio::select! {
            _ = &mut shutdown => break,
            _ = tokio::time::sleep(NEAREST_RESET_REFRESH_INTERVAL) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(base: &str) -> ProviderConfig {
        ProviderConfig {
            id: "th".into(),
            name: "Token Harbor".into(),
            base_url: base.into(),
            ..Default::default()
        }
    }

    fn sample() -> &'static str {
        r#"{"plan_name":"Office Pass","on_plan":true,"plan_used_pct":37,
            "plan_exhausted":false,"used_pct":12,"exhausted":false,
            "activated":true,"period_started_at":"2026-11-05T09:12:44.512+00:00",
            "period_ends_at":"2026-11-12T09:12:44.512+00:00",
            "reset_at":"2026-11-12T09:12:44.512+00:00",
            "models":["deepseek-v4.1-flash:free","mimo-v2.6-flash:free"],
            "models_enabled":true}"#
    }

    fn dt(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn detects_provider_by_base_url() {
        assert!(is_tokenharbor_provider(&provider(
            "https://tokenharbor.ai/v1"
        )));
        assert!(is_tokenharbor_provider(&provider(
            "https://TokenHarbor.ai/v1"
        )));
        assert!(!is_tokenharbor_provider(&provider(
            "https://openrouter.ai/api/v1"
        )));
        assert!(!is_tokenharbor_provider(&provider(
            "https://tokenharbor.space/v1"
        )));
    }

    #[test]
    fn target_url_lives_on_origin_not_v1() {
        assert_eq!(
            allowance_target_url("https://tokenharbor.ai/v1").unwrap(),
            "https://tokenharbor.ai/api/cli/free-tier"
        );
        // Хвостовой слэш снимается trim_base_url, адрес без /v1 не ломается.
        assert_eq!(
            allowance_target_url("https://tokenharbor.ai/v1/").unwrap(),
            "https://tokenharbor.ai/api/cli/free-tier"
        );
        assert_eq!(
            allowance_target_url("https://tokenharbor.ai").unwrap(),
            "https://tokenharbor.ai/api/cli/free-tier"
        );
        assert!(allowance_target_url("   ").is_err());
    }

    #[test]
    fn parses_full_allowance() {
        let a = parse_allowance(sample()).expect("валидный ответ обязан разобраться");
        assert_eq!(a.used_pct, Some(12.0));
        assert_eq!(a.exhausted, Some(false));
        assert_eq!(a.activated, Some(true));
        assert_eq!(a.models_enabled, Some(true));
        assert_eq!(a.models.as_ref().map(Vec::len), Some(2));
        assert_eq!(a.on_plan, Some(true));
    }

    #[test]
    fn rejects_non_allowance_json() {
        // Ошибка платформы — тоже JSON: не должен выглядеть как «квота 0%».
        assert!(parse_allowance(r#"{"error":"unauthorized"}"#).is_none());
        assert!(parse_allowance("{}").is_none());
        assert!(parse_allowance("<html>relay</html>").is_none());
        assert!(parse_allowance("").is_none());
    }

    #[test]
    fn dto_counts_remaining_percent() {
        let a = parse_allowance(sample()).unwrap();
        let dto = allowance_dto(&a, dt("2026-11-05T10:00:00+00:00"));
        assert_eq!(dto.used_pct, 12);
        assert_eq!(dto.remaining_pct, 88);
        assert!(!dto.exhausted);
        assert!(dto.activated);
        assert!(dto.models_enabled);
        assert_eq!(dto.models.len(), 2);
        assert_eq!(
            dto.reset_at.as_deref(),
            Some("2026-11-12T09:12:44.512+00:00")
        );
    }

    #[test]
    fn dto_clamps_out_of_range_percent() {
        let raw = TokenHarborAllowance {
            used_pct: Some(140.0),
            ..Default::default()
        };
        assert_eq!(allowance_dto(&raw, Utc::now()).used_pct, 100);
        let raw = TokenHarborAllowance {
            used_pct: Some(-7.0),
            ..Default::default()
        };
        let dto = allowance_dto(&raw, Utc::now());
        assert_eq!(dto.used_pct, 0);
        assert_eq!(dto.remaining_pct, 100);
    }

    #[test]
    fn snapshot_from_allowance_uses_reset_and_clamps_percent() {
        let now = dt("2026-11-05T10:00:00+00:00");
        let raw = parse_allowance(sample()).unwrap();
        let snap = snapshot_from_allowance(&raw, now);
        assert_eq!(
            snap.reset_at,
            Some(system_time_from_utc(dt("2026-11-12T09:12:44.512+00:00")))
        );
        assert!(!snap.exhausted);
        assert!(snap.models_enabled);
        assert_eq!(snap.used_pct, Some(12));
        assert_eq!(snap.observed_at, system_time_from_utc(now));

        // Fallback на period_ends_at, если reset_at отсутствует.
        let fallback = TokenHarborAllowance {
            period_ends_at: Some("2026-11-12T09:12:44+00:00".into()),
            used_pct: Some(140.0),
            exhausted: Some(true),
            models_enabled: Some(false),
            ..Default::default()
        };
        let snap = snapshot_from_allowance(&fallback, now);
        assert_eq!(
            snap.reset_at,
            Some(system_time_from_utc(dt("2026-11-12T09:12:44+00:00")))
        );
        assert!(snap.exhausted);
        assert!(!snap.models_enabled);
        assert_eq!(snap.used_pct, Some(100));

        // Неактивированное окно и отрицательный процент.
        let idle = TokenHarborAllowance {
            activated: Some(false),
            used_pct: Some(-7.0),
            ..Default::default()
        };
        let snap = snapshot_from_allowance(&idle, now);
        assert_eq!(snap.reset_at, None);
        assert_eq!(snap.used_pct, Some(0));
        assert!(snap.models_enabled);
        assert!(!snap.exhausted);
    }

    #[test]
    fn dto_without_window_says_not_started() {
        let raw = TokenHarborAllowance {
            used_pct: Some(0.0),
            activated: Some(false),
            ..Default::default()
        };
        let dto = allowance_dto(&raw, Utc::now());
        assert!(!dto.activated);
        assert_eq!(dto.reset_at, None);
        assert_eq!(dto.time_left_text, "окно ещё не начато");
    }

    #[test]
    fn time_left_in_days_and_hours() {
        let now = dt("2026-12-06T19:00:00+00:00");
        // 2 дня 5 часов ровно.
        assert_eq!(
            format_time_left("2026-12-09T00:00:00+00:00", now),
            "2 дн 5 ч"
        );
        // 5 часов 30 минут.
        assert_eq!(
            format_time_left("2026-12-07T00:30:00+00:00", now),
            "5 ч 30 мин"
        );
        // 45 минут.
        assert_eq!(format_time_left("2026-12-06T19:45:00+00:00", now), "45 мин");
        // Меньше минуты — не «0 мин».
        assert_eq!(format_time_left("2026-12-06T19:00:20+00:00", now), "1 мин");
        // Прошедший сброс — честный текст, не отрицательные дни.
        assert_eq!(
            format_time_left("2026-12-01T00:00:00+00:00", now),
            "сброс просрочен"
        );
        // Невалидная дата.
        assert_eq!(format_time_left("не дата", now), "сброс неизвестен");
    }

    #[test]
    fn classifies_statuses() {
        assert_eq!(
            classify_tokenharbor(Some(200), sample()),
            CheckVerdict::Valid
        );
        assert_eq!(
            classify_tokenharbor(Some(401), r#"{"error":"unauthorized"}"#),
            CheckVerdict::Invalid
        );
        assert_eq!(
            classify_tokenharbor(
                Some(403),
                r#"{"error":"email_verification_required","message":"…"}"#
            ),
            CheckVerdict::Invalid
        );
        assert_eq!(
            classify_tokenharbor(Some(429), r#"{"error":"rate_limited"}"#),
            CheckVerdict::Unknown,
            "частота самой проверки не есть квота аккаунта"
        );
        assert_eq!(
            classify_tokenharbor(Some(500), r#"{"error":"lookup_failed"}"#),
            CheckVerdict::Unknown
        );
        // Мусорный 200 ключ не осуждает.
        assert_eq!(
            classify_tokenharbor(Some(200), "<html></html>"),
            CheckVerdict::Unknown
        );
        // Сеть упала.
        assert_eq!(classify_tokenharbor(None, "timeout"), CheckVerdict::Unknown);
    }

    #[test]
    fn allowance_wait_uses_header_then_body_then_fallback_25s() {
        let hint = r#"{"error":"rate_limited","message":"try again in 10 s"}"#;
        assert_eq!(allowance_wait(Some("3"), hint), Duration::from_secs(3));
        assert_eq!(allowance_wait(None, hint), Duration::from_secs(10));
        assert_eq!(
            allowance_wait(None, r#"{"error":"rate_limited","retryAfterSeconds":7}"#),
            Duration::from_secs(7)
        );
        assert_eq!(
            allowance_wait(None, r#"{"error":"rate_limited"}"#),
            FALLBACK_ALLOWANCE_WAIT
        );
        assert_eq!(FALLBACK_ALLOWANCE_WAIT, Duration::from_secs(25));
        // Ложный Retry-After: 0 не глушит подсказку тела.
        assert_eq!(allowance_wait(Some("0"), hint), Duration::from_secs(10));
        assert!(
            allowance_wait(Some("Wed, 21 Oct 2099 07:28:00 GMT"), hint) > Duration::from_secs(60),
            "HTTP-дата проходит через общий core-парсер"
        );
        assert!(!is_check_rate_limited(r#"{"error":"quota_exhausted"}"#));
    }

    #[tokio::test]
    async fn pacer_waits_server_wait_and_keeps_it_for_next_series() {
        let pacer = Arc::new(TokenHarborPacer::default());
        let started = Instant::now();
        pacer.apply_server_wait("origin|proxy", Duration::from_millis(120));
        pacer.wait_turn("origin|proxy", Duration::ZERO).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(100),
            "wait_turn обязан спать серверный срок, прошло {elapsed:?}"
        );
        // Другой маршрут срок 429 не наследует.
        let started_other = Instant::now();
        pacer.wait_turn("origin|other", Duration::ZERO).await;
        assert!(started_other.elapsed() < Duration::from_millis(50));
        // Повторный 429 не укорачивает уже назначенный срок.
        pacer.apply_server_wait("origin|proxy2", Duration::from_millis(200));
        pacer.apply_server_wait("origin|proxy2", Duration::from_millis(10));
        let started_p2 = Instant::now();
        pacer.wait_turn("origin|proxy2", Duration::ZERO).await;
        assert!(started_p2.elapsed() >= Duration::from_millis(150));
    }
}
