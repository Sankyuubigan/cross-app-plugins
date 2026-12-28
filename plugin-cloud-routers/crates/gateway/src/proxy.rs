//! Прокси инференса: `POST /v1/chat/completions`.
//!
//! ## Инвариант «нет ретрая после первого байта»
//!
//! Это единственное место, где легко сделать тихую ошибку. Когда шлюз отдаёт
//! SSE-поток, байты уходят клиенту (IDE) непрерывно. Если апстрим оборвался на
//! середине, повтор запроса другим ключом дал бы клиенту **второй** ответ,
//! склеенный с первым: две строки, два `finish_reason`, оборванный JSON.
//!
//! Поэтому ретрай живёт **строго вокруг** `send()` и проверки статуса, а как
//! только получен неретраибельный ответ, управление уходит в
//! [`build_passthrough_response`] и обратно не возвращается. Структурная
//! гарантия, а не проверка «если что» — её нельзя случайно сломать добавлением
//! `if` в другом месте.
//!
//! ## Что считается ретраибельным
//!
//! Только отказы, где виноват ключ или канал, а не запрос:
//! транспорт, `429`, `5xx`, `401/403`. Ошибки самого запроса (`400`, `404`,
//! `422`) возвращаются клиенту как есть: повтор с другим ключом дал бы тот же
//! ответ и только задержал ошибку.
//!
//! ## Порядок ключей
//!
//! `KeyRotation::pick_key` — fill-first / primary-sticky: один активный ключ на
//! провайдера, переход на следующий только по отказу; кулдауны не сбрасываются
//! (`reset_if_all_sleeping` удалён). Если живых ключей нет — ждём ближайший
//! кулдаун асинхронно, а терминальные ключи (мёртв/квота) дают ошибку сразу.

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use cloud_routers_core::config::RetryConfig;
use cloud_routers_core::config::{
    trim_base_url, AccountKey, AmbiguousRetryPolicy, ComboConfig, ComboRetryOverrides,
    GatewayConfig, ProviderConfig,
};
use cloud_routers_core::keys::{
    backoff_delay_seeded, busy_kind_for_codes, classify_failure_with_body, extract_error_meta,
    parse_rate_limit_reset, parse_retry_after, positive_jitter, prefer_second_level_bucket,
    FailureKind, MemberKeysStatus,
};
use cloud_routers_core::member_health::{MemberFailure, RequestShape};
use cloud_routers_core::models::{resolve_combo, resolve_user_combo};
use futures_util::StreamExt;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::app::AppState;
use crate::client_track::{ClientRequestGuard, ClientStreamFlag};
use crate::metrics::AttemptOutcomeKind;

/// Максимальный размер тела запроса.
///
/// Стандартный лимит axum — 2 МБ, чего не хватает: запросы с картинками приходят
/// как base64 внутри JSON и легко переваливают за мегабайт. Обрезать такой
/// запрос молча нельзя — клиент получил бы внятную ошибку вместо работы.
pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Сколько раз повторить ту же модель после `404 model_unavailable`, когда
/// другого участника у запроса нет.
///
/// Для обычного провайдера 404 — «модели нет», повтор бесполезен. Но
/// мета-роутеры (foglare) отвечают 404, когда их внутренний выбор бэкенда не
/// нашёл живой апстрим: это транзиентное состояние. Живой замер 04.12.2026,
/// 8 одинаковых запросов подряд: 4×200, 2×404, 1×502, 1×400 — то есть повтор
/// поднимает шанс с ~50% до ~88% при двух повторах. Ключ при этом не
/// наказывается: 404 — не его вина.
const MODEL_UNAVAILABLE_RETRIES: u32 = 2;

/// Пауза перед повтором после `model_unavailable`: даёт мета-роутеру выбрать
/// другой бэкенд, не превращая отказ в busy-loop.
const MODEL_UNAVAILABLE_RETRY_PAUSE: Duration = Duration::from_secs(1);

/// Сколько раз за один запрос можно снять параметры, названные провайдером в
/// `400 Unsupported parameter(s): …`, и повторить тот же upstream-запрос.
///
/// Два раунда, а не один: sandbase-валидатор (22.12.2026) перечислил сначала
/// `enable_thinking` и `reasoning`, а некоторые валидаторы отчитываются
/// порциями — вторая попытка закрывает и такой случай. Дальше не продолжаем:
/// каждый новый раунд — это лишний сетевой запрос с тем же ответом.
const UNSUPPORTED_PARAM_RETRIES: u32 = 2;

/// Пауза перед повтором, когда канал занят своими же запросами
/// (`model_concurrency`, очередь допуска). Короткая: занятость отпускает за
/// секунды, а в связке этот повтор вовсе не делается — идём к следующему.
const CHANNEL_BUSY_RETRY_PAUSE: Duration = Duration::from_secs(2);

/// Порог «долгой» паузы ключей для раннего отказа клиенту.
///
/// Короткие паузы (до 5 минут) ждём даже при исчерпанном запасе попыток: это не
/// «вечное ожидание», а обычный минутный лимит, за который апстрим успевает
/// ответить. Всё, что дольше (дневные/суточные квоты), отдаём клиенту сразу —
/// вместе с `Retry-After` и человеческим сроком возврата.
const MIN_FAIL_FAST_WAIT: Duration = Duration::from_secs(300);

/// Максимальный карантин участника, который связка готова переждать.
///
/// Если все участники спят, а ближайший вернётся в пределах минуты, дешевле
/// подождать его и ответить, чем отдать 429. Дольше — честный 429 с
/// `Retry-After`: клиент сам решит, повторять ли запрос (владелец, 09.12.2026).
const ALL_QUARANTINED_WAIT_MAX: Duration = Duration::from_secs(60);

/// Сколько выровненных дожимов разрешено на один запрос.
///
/// Один: после него либо участник ответил, либо отдаём 429. Повторные дожимы
/// превратили бы запрос в бесконечное ожидание «пока кто-нибудь не вернётся».
const ALL_QUARANTINED_WAITS: u32 = 1;

/// Максимальная пауза маршрута, которую связка готова переждать сама.
///
/// Degraded маршрута — это не карантин участника: все пригодные участники
/// пропущены, потому что их **общий** маршрут мёртв 15–30 с. Если пауза
/// короткая (≤15 с), дешевле подождать один раз и пустить half-open пробу,
/// чем отдавать клиенту 503 сразу. Дольше — честный быстрый 503 «транспорт
/// временно недоступен»: клиент повторит сам, когда пауза истечёт.
const ROUTE_DEGRADED_WAIT_MAX: Duration = Duration::from_secs(15);

/// Сколько раз один запрос может переждать Degraded маршрута. Один: после
/// ожидания проба либо жива (маршрут ожил), либо пауза продлена — и второй
/// сон подряд превратил бы запрос в ожидание без предела.
const ROUTE_DEGRADED_WAITS: u32 = 1;

/// Верхний потолок одной попытки в пользовательской связке (SSOT с probe_cap_for_budget).
const COMBO_ATTEMPT_HARD_CAP: Duration = Duration::from_secs(60);
/// Нижняя осмысленная граница попытки (всегда дополнительно режется по остатку бюджета).
const MIN_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
// Порог «тяжёлого» тела запроса для одиночного пути (`RouteBudget::Sole`) —
// SSOT в `RetryConfig::ambiguous_no_retry_above_bytes` (P0, спец B23 WP4);
// у связки своё per-combo переопределение в `ComboRetryOverrides`.

/// Тело ошибки в формате OpenAI API.
///
/// Формат обязателен: IDE (Cursor, Cline, Roo) парсят тело ошибки и показывают
/// пользователю `error.message`. Наша произвольная строка превратилась бы в
/// «неизвестная ошибка».
pub fn openai_error(status: StatusCode, message: impl Into<String>, kind: &str) -> Response {
    let body = json!({
        "error": {
            "message": message.into(),
            "type": kind,
            "param": serde_json::Value::Null,
            "code": serde_json::Value::Null,
        }
    });
    (status, axum::Json(body)).into_response()
}

/// Ошибка 503 на время graceful-обновления шлюза.
///
/// `Retry-After` обязателен: без него клиент не знает, что пауза короткая, и
/// показывает обрыв вместо «повторить». Уже начатые ответы drain не трогает —
/// 503 видит только новый запрос.
pub(crate) fn draining_response() -> Response {
    let mut response = openai_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Шлюз обновляется: текущие ответы дорабатывают, приём новых возобновится \
         сразу после перезапуска. Повторите запрос через пару секунд.",
        "gateway_updating",
    );
    response.headers_mut().insert(
        header::RETRY_AFTER,
        axum::http::HeaderValue::from_static("5"),
    );
    response
}

/// Ошибка 404 для неизвестной модели.
///
/// В тексте перечислены известные комбо: клиенту полезно знать, что список
/// пуст из-за неверного id, а не из-за пустой конфигурации.
fn unknown_model(model: &str, known: &[String]) -> Response {
    let hint = if known.is_empty() {
        "в шлюзе нет ни одного настроенного провайдера с обнаруженными моделями".to_string()
    } else {
        format!("доступные модели: {}", known.join(", "))
    };
    openai_error(
        StatusCode::NOT_FOUND,
        format!("Модель «{}» не найдена. {}", model, hint),
        "invalid_request_error",
    )
}

/// Точка входа обработчика `POST /v1/chat/completions`.
///
/// Drain-гейт и учёт активного запроса живут в middleware
/// [`crate::server::drain_gate`] — единая точка для всех `/v1/*`. Здесь
/// остаётся только маршрутизация; счётчик в обработчике привёл бы к двойному
/// учёту одного запроса.
pub async fn chat_completions(
    axum::extract::State(state): axum::extract::State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Учёт входящего запроса по источнику — ЕДИНСТВЕННАЯ точка счёта
    // (`UsageDay.clients`): ретраи и перебор участников комбо сюда не попадают.
    let client_uid = {
        let config = state.config();
        crate::client_id::resolve_client_uid(&config, &headers)
    };
    let flag = ClientStreamFlag::new();
    let guard = ClientRequestGuard::new(state.usage(), client_uid);
    let response = chat_completions_route(state.clone(), headers, body, flag.clone()).await;
    crate::client_track::finish_response(response, flag, guard)
}

/// Маршрутизация запроса без учёта drain-состояния (см. [`chat_completions`]).
async fn chat_completions_route(
    state: AppState,
    headers: HeaderMap,
    body: Bytes,
    client_flag: ClientStreamFlag,
) -> Response {
    let payload: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                format!("Тело запроса не является корректным JSON: {}", e),
                "invalid_request_error",
            )
        }
    };
    let Some(model) = payload
        .get("model")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
    else {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "В запросе отсутствует поле \"model\"",
            "invalid_request_error",
        );
    };
    if model.trim().is_empty() {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "Поле \"model\" пустое",
            "invalid_request_error",
        );
    }

    let config = state.config();
    // Форма запроса считается ОДИН раз из сырого тела (ТЗ спеца 19.12.2026,
    // этап 4): размер — это `body.len()`, а не повторная сериализация payload;
    // картинки и схема tools — из уже разобранного JSON. Дальше форма только
    // читается: связка, `route_provider` и память совместимости видят одну
    // и ту же шкалу.
    let shape = RequestShape {
        body_bytes: body.len() as u64,
        has_images: request_has_images(&payload),
        tools_hash: tools_schema_hash(&payload),
    };
    // Метка запроса для gateway.log (заголовок `x-request-id`): см. `reqtag`.
    let tag = crate::reqtag::from_headers(&headers);
    let known: Vec<String> = cloud_routers_core::models::list_all_combos(&config)
        .into_iter()
        .map(|c| c.name)
        .collect();

    // Пользовательская связка проверяется первой: имя без `/` не пересекается
    // с форматом «провайдер/модель» (инвариант валидации конфига), а сама
    // связка — явное намерение пользователя, а не выведенный каталог.
    if let Some(combo) = resolve_user_combo(&config, &model) {
        let mut disconnect = DisconnectLogGuard::new(state.clone(), model.clone());
        let response = crate::reqtag::with_tag(
            tag,
            route_user_combo(
                &state,
                &headers,
                &payload,
                &shape,
                &config,
                combo,
                client_flag,
            ),
        )
        .await;
        // Ответ сформирован — это не обрыв клиента; Drop не должен логировать.
        disconnect.completed = true;
        return response;
    }

    let resolved = resolve_combo(&config.providers, &model);

    // Клонируем провайдера сразу: дальше цикл ретрая работает без блокировки
    // конфигурации, иначе деактивация ключа внутри цикла встала бы в deadlock
    // на RwLock.
    let provider: ProviderConfig = match resolved.as_ref() {
        Some((p, _)) => (*p).clone(),
        None => return unknown_model(&model, &known),
    };
    // `resolve_combo` вернул id модели из списка обнаруженных — тот же самый,
    // что прислал клиент, но с тем же временем жизни, что и конфигурация.
    let upstream_model = match resolved {
        Some((_, m)) => m.to_string(),
        None => return unknown_model(&model, &known),
    };

    // Одиночный провайдер переходить «дальше» не может: любой исход — ответ.
    let mut disconnect = DisconnectLogGuard::new(state.clone(), model.clone());
    let response = route_provider(
        &state,
        &headers,
        &payload,
        &shape,
        &config,
        provider,
        upstream_model,
        None,
        &model,
        0,
        None,
        None,
        // У единственного пути нет failover: `max_total_secs` — бюджет
        // перехода МЕЖДУ участниками связки, а не срок жизни запроса.
        // Обрывать единственный путь по времени failover нельзя: клиент ждёт
        // дольше 120 с (живой замер: 289 с), а поздний кадр `upstream_busy`
        // должен быть пойман пробой. Но и вечное ожидание недопустимо: потолок
        // `sole_max_total_secs` режет ТОЛЬКО фазу до первого содержательного
        // байта (F1); начатая генерация не ограничивается.
        RouteBudget::sole_with_deadline(sole_deadline(&config.retry)),
        // Одиночный путь пробу не берёт: Degraded его не блокирует жёстче
        // обычного, но HTTP-успех/транспортный отказ внутри лечат маршрут.
        None,
        None,
        client_flag,
    );
    // Метка действует и внутри цикла ретрая: его сообщения («пауза 15 с
    // (попытка 2/20)») уходят в gateway.log с `[id задачи]`.
    disconnect.completed = true;
    crate::reqtag::with_tag(tag, response).await.into_response()
}

/// Лог обрыва клиентского соединения до отдачи ответа.
///
/// Axum/Hyper отменяет future обработчика, когда клиент закрыл соединение;
/// обычный `Drop` — единственная точка, где это ещё можно заметить (в т.ч.
/// во время длинной паузы ретрая при `stream:false`). Штатное завершение
/// помечается `completed = true` до возврата ответа.
struct DisconnectLogGuard {
    state: AppState,
    model: String,
    started: Instant,
    completed: bool,
}

impl DisconnectLogGuard {
    fn new(state: AppState, model: String) -> Self {
        Self {
            state,
            model,
            started: Instant::now(),
            completed: false,
        }
    }
}

impl Drop for DisconnectLogGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        self.state.events().warn(format!(
            "запрос «{}» прерван клиентом до отдачи ответа через {} с",
            self.model,
            self.started.elapsed().as_secs()
        ));
    }
}

/// Итог одной попытки маршрутизации на провайдера (по набору его ключей).
///
/// Кроме вида исхода попытка несёт **вердикт об участнике** ([`MemberVerdict`]):
/// именно он решает, ставить ли участнику карантин. Знание обязано жить в исходе,
/// а не выводиться вызывающим кодом из HTTP-кода: классификация отказа уже
/// сделана внутри (`keys::FailureKind`), и второй её вариант снаружи разъехался
/// бы с первым при первой же правке.
/// Причина переключения слота комбо релеев.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelaySwitch {
    /// Не переключать: ответ получен либо отказ не про канал.
    No,
    /// Доказано, что запрос не дошёл до провайдера (маршрутный транспорт,
    /// RelayDown, CdnBlocked, worker `upstream fetch failed`): тот же ключ безопасен.
    SafeSameKey,
    /// Тело могло дойти до провайдера (таймаут заголовков, обрыв чтения 2xx):
    /// не дублировать тем же ключом при наличии другого пригодного ключа.
    AmbiguousDelivery,
    /// Неоднозначная доставка, но повтор запрещён (P0, спец B37/R73):
    /// политика `fail_fast`, тяжёлое тело >= порога или исчерпанный бюджет.
    /// Клиент получает структурированный 504, новых обращений к апстриму нет.
    AmbiguousFailFast,
}

/// Локальная (в рамках одного запроса клиента) память неоднозначных доставок.
/// Глобальный `KeyRotation` за таймаут не наказывается.
#[derive(Default)]
struct AmbiguousDeliveryState {
    keys_by_provider: HashMap<String, HashSet<String>>,
    same_key_retried: HashSet<String>,
    /// Последний неоднозначный ключ провайдера — именно он повторяется в
    /// единственной аварийной попытке без запасного ключа.
    last_ambiguous_by_provider: HashMap<String, String>,
}

impl AmbiguousDeliveryState {
    fn key_is_ambiguous(&self, provider_id: &str, key_id: &str) -> bool {
        self.keys_by_provider
            .get(provider_id)
            .is_some_and(|set| set.contains(key_id))
    }

    fn mark_key(&mut self, provider_id: &str, key_id: &str) {
        self.keys_by_provider
            .entry(provider_id.to_string())
            .or_default()
            .insert(key_id.to_string());
        self.last_ambiguous_by_provider
            .insert(provider_id.to_string(), key_id.to_string());
    }

    /// Разрешить единственный аварийный повтор тем же ключом (провайдер без
    /// запасного ключа). Возвращает true только при первом вызове для провайдера.
    fn allow_same_key_retry(&mut self, provider_id: &str) -> bool {
        self.same_key_retried.insert(provider_id.to_string())
    }
}

fn lock_ambiguous(
    ambiguous: &Arc<Mutex<AmbiguousDeliveryState>>,
) -> std::sync::MutexGuard<'_, AmbiguousDeliveryState> {
    ambiguous.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ключи провайдера для очередной попытки: исключаем локально неоднозначные.
/// Если для провайдера уже разрешён единственный аварийный повтор — берём
/// именно последний неоднозначный ключ.
fn keys_for_attempt(
    provider_id: &str,
    keys: &[AccountKey],
    ambiguous: &Arc<Mutex<AmbiguousDeliveryState>>,
) -> Vec<AccountKey> {
    let amb = lock_ambiguous(ambiguous);
    if amb.same_key_retried.contains(provider_id) {
        if let Some(retry_key) = amb.last_ambiguous_by_provider.get(provider_id) {
            return keys
                .iter()
                .filter(|k| &k.id == retry_key)
                .cloned()
                .collect();
        }
    }
    keys.iter()
        .filter(|k| !amb.key_is_ambiguous(provider_id, &k.id))
        .cloned()
        .collect()
}

/// Есть ли у провайдера другой пригодный (не в ambiguous и не в кулдауне) ключ.
fn has_other_eligible_key(
    state: &AppState,
    provider: &ProviderConfig,
    allowed_keys: Option<&[String]>,
    upstream_model: &str,
    ambiguous: &Arc<Mutex<AmbiguousDeliveryState>>,
) -> bool {
    if !matches!(
        provider.auth,
        cloud_routers_core::protocol::ProviderAuth::ApiKeys
    ) {
        return false;
    }
    let others: Vec<AccountKey> = {
        let amb = lock_ambiguous(ambiguous);
        provider
            .keys
            .iter()
            .filter(|k| !amb.key_is_ambiguous(&provider.id, &k.id))
            .cloned()
            .collect()
    };
    if others.is_empty() {
        return false;
    }
    matches!(
        state.rotation().probe_member_keys(
            &provider.id,
            &others,
            allowed_keys,
            Some(upstream_model),
        ),
        MemberKeysStatus::Ready
    )
}

struct AttemptOutcome {
    kind: AttemptKind,
    verdict: MemberVerdict,
    response: Response,
    /// Нужно ли переигрывать исход на следующем слоте комбо релеев.
    relay_switch: RelaySwitch,
    /// Краткая причина переключения для журнала.
    switch_reason: Option<&'static str>,
}

/// Вид исхода: что связка делает с ответом.
///
/// Различает «ответ отдан клиенту» от «участник исчерпан»: цепочка связки
/// переходит к следующему участнику только при исчерпании ключей, при
/// конфигурационной ошибке провайдера и когда провайдер не отдаёт эту модель.
/// Повтор после передачи байтов клиенту невозможен по определению (инвариант
/// модуля), а 4xx-ошибки запроса легли бы одинаково на любого участника —
/// переход к нему только задержал бы честный ответ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptKind {
    /// Ответ апстрима передан клиенту (успех или честная ошибка запроса).
    Final,
    /// Все кандидаты ключей отказали — связка идёт к следующему участнику;
    /// ответ здесь — последняя ошибка (её же получает клиент, если участников
    /// больше нет).
    Exhausted,
    /// Провайдер не готов маршрутизировать (ошибка построения запроса —
    /// конфигурация провайдера, а не запроса) — связка идёт дальше.
    Broken,
    /// Модель недоступна у ЭТОГО провайдера (`404 model is unavailable`).
    /// Ключ жив, запрос валиден — ответ даст только другой участник связки,
    /// поэтому для связки это исчерпание, а не финальный ответ.
    MemberUnavailable,
}

/// Что попытка сообщает о самом участнике связки.
///
/// Три состояния, а не `Option`: «сбой не про участника» и «участник не смог» —
/// разные вещи, и разница решает, ставить карантин или нет. Явный `Neutral`
/// заставляет каждую ветку выбрать состояние осознанно, а не забыть его.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberVerdict {
    /// Сбой не про участника: клиентская ошибка, конфигурация, отмена,
    /// keep-alive-ответ, исчерпанный бюджет перехода. Памяти не оставляем.
    Neutral,
    /// Участник отдал ответ клиенту — карантин снимается, серия обнуляется.
    Served,
    /// Участник не смог принять запрос — класс для карантина участника и
    /// срок, который назвал апстрим (`Retry-After`): он — нижняя граница
    /// карантина, а не потолок (ТЗ спеца 19.12.2026, этап 4).
    Failed {
        class: MemberFailure,
        retry_after: Option<Duration>,
    },
}

/// Маркер ответа: он синтезирован шлюзом, обращения к апстриму не было.
///
/// Связке нужно отличать «участник отказал» от «участника даже не спросили»
/// (все ключи в кулдауне, нет доступных ключей, исчерпан бюджет): во втором
/// случае нельзя подменять реальную ошибку предыдущей позиции выдуманной и
/// нельзя считать участника испробованным (это отменило бы ожидание карантина
/// у остальных). Маркер живёт в расширениях ответа — сигнатуру `route_provider`
/// менять не нужно.
#[derive(Debug, Clone, Copy)]
struct NoUpstreamAttempt;

impl AttemptOutcome {
    /// Ответ отдан клиенту; об участнике ничего не утверждаем.
    fn settled(response: Response) -> Self {
        Self {
            kind: AttemptKind::Final,
            verdict: MemberVerdict::Neutral,
            response,
            relay_switch: RelaySwitch::No,
            switch_reason: None,
        }
    }

    /// Участник отдал ответ: единственная точка, где снимается карантин.
    fn served(response: Response) -> Self {
        Self {
            kind: AttemptKind::Final,
            verdict: MemberVerdict::Served,
            response,
            relay_switch: RelaySwitch::No,
            switch_reason: None,
        }
    }

    /// Участник исчерпан без причины, относимой к участнику (нет доступных
    /// ключей по конфигурации, исчерпан бюджет перехода, отмена клиентом).
    fn exhausted(response: Response) -> Self {
        Self {
            kind: AttemptKind::Exhausted,
            verdict: MemberVerdict::Neutral,
            response,
            relay_switch: RelaySwitch::No,
            switch_reason: None,
        }
    }

    /// Участника даже не спросили: ответ — синтетическая ошибка шлюза.
    /// Карантина нет, `last` предыдущей позиции такой исход не перетирает.
    fn skipped(mut response: Response) -> Self {
        response.extensions_mut().insert(NoUpstreamAttempt);
        Self::exhausted(response)
    }

    /// Было ли обращение к апстриму в рамках этой попытки.
    fn upstream_attempted(&self) -> bool {
        self.response
            .extensions()
            .get::<NoUpstreamAttempt>()
            .is_none()
    }

    /// Участник исчерпан по конкретной причине — она и ставит карантин.
    fn exhausted_by(reason: MemberFailure, response: Response) -> Self {
        Self::exhausted_by_with_retry_after(reason, None, response)
    }

    /// То же, но с `Retry-After` апстрима: срок входит в карантин как
    /// нижняя граница (`mark_failure_with_retry_after`).
    fn exhausted_by_with_retry_after(
        reason: MemberFailure,
        retry_after: Option<Duration>,
        response: Response,
    ) -> Self {
        Self {
            kind: AttemptKind::Exhausted,
            verdict: MemberVerdict::Failed {
                class: reason,
                retry_after,
            },
            response,
            relay_switch: RelaySwitch::No,
            switch_reason: None,
        }
    }

    /// Конфигурация провайдера сломана (нет URL релея, сломан маршрут):
    /// участник ни при чём, и запроса к апстриму не было.
    fn broken(mut response: Response) -> Self {
        response.extensions_mut().insert(NoUpstreamAttempt);
        Self {
            kind: AttemptKind::Broken,
            verdict: MemberVerdict::Neutral,
            response,
            relay_switch: RelaySwitch::No,
            switch_reason: None,
        }
    }

    /// Участник не отдаёт эту модель или эту форму запроса.
    fn member_unavailable_by(reason: MemberFailure, response: Response) -> Self {
        Self {
            kind: AttemptKind::MemberUnavailable,
            verdict: MemberVerdict::Failed {
                class: reason,
                retry_after: None,
            },
            response,
            relay_switch: RelaySwitch::No,
            switch_reason: None,
        }
    }

    /// Участник отверг сам запрос, но это не свойство участника: карантина
    /// нет, связка просто идёт дальше. Так обрабатывается `413` — размер
    /// запроса не делает провайдера хуже для всех остальных чатов.
    fn member_unavailable(response: Response) -> Self {
        Self {
            kind: AttemptKind::MemberUnavailable,
            verdict: MemberVerdict::Neutral,
            response,
            relay_switch: RelaySwitch::No,
            switch_reason: None,
        }
    }

    /// Пометить исход причиной переключения слота комбо релеев.
    fn with_relay_switch(mut self, switch: RelaySwitch, reason: Option<&'static str>) -> Self {
        self.relay_switch = switch;
        self.switch_reason = reason;
        self
    }

    /// Ответ наружу — единственный способ достать `Response` из исхода.
    fn into_response(self) -> Response {
        self.response
    }
}

/// Бюджет маршрутизации **одного запроса клиента**, общий для участников
/// связки.
///
/// Дедлайн — это бюджет **фазы failover**, а не срок жизни запроса: он
/// ограничивает время, которое запрос может потратить на перебор участников.
/// В связке дедлайн получают **все** участники, включая последнего: привилегии
/// «мне переходить некуда, поэтому жду сколько угодно» нет. Иначе исчерпанный
/// общий бюджет первых участников компенсировался бы бесконечным ожиданием
/// последнего (до `max_attempts` × `max_delay_ms`), и мягкое обновление шлюза
/// не могло дождаться `inflight == 0` (живой баг 07.12.2026: чат на связке
/// висел дольше drain-окна, обновление проходило только после ручного «Стоп»).
///
/// Без дедлайна остаётся только **единственный** путь — запрос не к связке
/// (`RouteBudget::sole()`): там нет фазы failover, и обрыв по таймеру
/// гарантировал бы отказ, хотя апстрим мог ответить позже (живой случай
/// 02.12.2026: поздний `upstream_busy` в 200-SSE). Границы единственного
/// пути — `max_attempts` и отмена клиентом.
///
/// `max_total_secs=0` по-прежнему означает «без лимита» (явная настройка).
/// Эффективный бюджет повторов связки (P0, спец B37/R73): SSOT, собранный
/// из глобального `retry` и per-combo `ComboRetryOverrides`. Живёт в
/// `RouteBudget::ComboMember`, чтобы расчёт дедлайна попытки, пробы и политики
/// неоднозначной доставки читал один источник правды.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EffectiveRetryBudget {
    /// Бюджет фазы failover связки, секунды (0 — без лимита).
    pub(crate) max_total_secs: u64,
    /// Потолок одной попытки связки, секунды (заменяет константу 60 с).
    pub(crate) attempt_hard_cap_secs: u64,
    /// Явный потолок пробы первого кадра SSE для связки (None — проба по
    /// провайдеру/модели, как раньше).
    pub(crate) probe_hard_cap_secs: Option<u64>,
    /// Был ли `attempt_hard_cap_secs` задан явно, а не дефолтными 60 с.
    pub(crate) attempt_cap_explicit: bool,
    /// Политика повторов после неоднозначной доставки.
    pub(crate) ambiguous_retry: AmbiguousRetryPolicy,
    /// Порог тяжёлого тела: >= N байт при неоднозначности — всегда fail_fast
    /// (0 — выключено).
    pub(crate) ambiguous_no_retry_above_bytes: usize,
}

impl EffectiveRetryBudget {
    /// Дефолтный эффективный бюджет без per-combo переопределений.
    fn from_global(global: &RetryConfig) -> Self {
        Self {
            max_total_secs: global.max_total_secs,
            attempt_hard_cap_secs: COMBO_ATTEMPT_HARD_CAP.as_secs(),
            probe_hard_cap_secs: None,
            attempt_cap_explicit: false,
            ambiguous_retry: AmbiguousRetryPolicy::AllowOtherKey,
            ambiguous_no_retry_above_bytes: global.ambiguous_no_retry_above_bytes,
        }
    }
}

/// Единый SSOT эффективного бюджета связки (P0, спец B37/R73): глобальные
/// `retry.*` + опциональные per-combo переопределения. Глобальный
/// `retry.max_total_secs` при этом не меняется.
pub(crate) fn effective_combo_budget(
    global: &RetryConfig,
    combo: Option<&ComboRetryOverrides>,
) -> EffectiveRetryBudget {
    let mut budget = EffectiveRetryBudget::from_global(global);
    let Some(combo) = combo else {
        return budget;
    };
    if let Some(secs) = combo.max_total_secs {
        budget.max_total_secs = secs;
    }
    if let Some(secs) = combo.attempt_hard_cap_secs {
        budget.attempt_hard_cap_secs = secs;
        budget.attempt_cap_explicit = true;
    }
    if let Some(secs) = combo.probe_hard_cap_secs {
        budget.probe_hard_cap_secs = Some(secs);
    }
    if let Some(policy) = combo.ambiguous_retry {
        budget.ambiguous_retry = policy;
    }
    if let Some(bytes) = combo.ambiguous_no_retry_above_bytes {
        budget.ambiguous_no_retry_above_bytes = bytes;
    }
    budget
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum RouteBudget {
    /// Запрос идёт **не** по связке: заменять исход нечем. Дедлайн есть только
    /// у фазы до первого содержательного байта (`sole_max_total_secs`), и он
    /// не обрывает уже начатую генерацию — проверяется только между попытками.
    Sole {
        /// `None` — `sole_max_total_secs=0` (явная настройка «без лимита»).
        deadline: Option<Instant>,
    },
    /// Участник пользовательской связки — **любой**, включая последнего.
    ///
    /// Участник связки не имеет привилегий: keep-alive ему запрещён (он
    /// подменяет исход участника), ждать чужой кулдаун нельзя, повторять
    /// transient нельзя, а дедлайн общий на всех (см. `retry_deadline`).
    /// Позиция и «есть ли следующий участник» здесь **не хранятся** (ТЗ спеца
    /// 09.12.2026): решение «идти к следующему или отдать последнюю ошибку»
    /// принимает `route_user_combo` — там, где вся цепочка и видна.
    ComboMember {
        /// Абсолютный дедлайн фазы failover. `None` — `max_total_secs=0`
        /// (явная настройка «без лимита»); генерацию он не ограничивает.
        deadline: Option<Instant>,
        /// Эффективный бюджет повторов связки (глобальный `retry` +
        /// per-combo переопределения) — SSOT для дедлайнов попытки/пробы и
        /// политики неоднозначной доставки.
        retry: EffectiveRetryBudget,
    },
}

impl RouteBudget {
    /// Бюджет единственного пути без лимита ожидания (`sole_max_total_secs=0`).
    ///
    /// В маршрутизации не нужен: там единственный путь собирается через
    /// `sole_with_deadline(sole_deadline(&config.retry))`, который даёт `None`
    /// при выключенном лимите. Оставлен для тестов инвариантов бюджета.
    #[cfg(test)]
    fn sole() -> Self {
        Self::Sole { deadline: None }
    }

    /// Бюджет единственного пути с потолком фазы до первого содержательного
    /// байта. Повторять некуда, поэтому по истечении — честная ошибка клиенту.
    fn sole_with_deadline(deadline: Option<Instant>) -> Self {
        Self::Sole { deadline }
    }

    /// Бюджет участника связки. Литерала структуры больше нет: признак
    /// «это связка» невозможно забыть в новой точке маршрутизации.
    ///
    /// Позиция не передаётся намеренно: все участники связки равны, а выбор
    /// «следующий участник или последняя ошибка» делает `route_user_combo`.
    pub(crate) fn combo_member_with(
        deadline: Option<Instant>,
        retry: EffectiveRetryBudget,
    ) -> Self {
        Self::ComboMember { deadline, retry }
    }

    /// Бюджет участника связки с дефолтными настройками (для тестов чистых
    /// функций бюджета). Боевой путь обязан звать `combo_member_with`.
    #[cfg(test)]
    fn combo_member(deadline: Option<Instant>) -> Self {
        Self::ComboMember {
            deadline,
            retry: EffectiveRetryBudget::from_global(&RetryConfig::default()),
        }
    }

    /// Запрос обслуживает пользовательская связка (любой её участник).
    fn in_combo(&self) -> bool {
        matches!(self, Self::ComboMember { .. })
    }

    /// Дедлайн фазы failover; `None` — без лимита (единственный путь или
    /// `max_total_secs=0` / `sole_max_total_secs=0`).
    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Sole { deadline } => *deadline,
            Self::ComboMember { deadline, .. } => *deadline,
        }
    }

    /// Сколько осталось до конца бюджета; `None` — бюджет без лимита.
    fn remaining(&self) -> Option<Duration> {
        self.deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    /// Ограничить паузу остатком бюджета. `None` — бюджет уже исчерпан:
    /// спать бессмысленно, надо отдавать последнюю ошибку.
    fn clamp_wait(&self, wait: Duration) -> Option<Duration> {
        match self.remaining() {
            None => Some(wait),
            Some(remaining) if remaining.is_zero() => None,
            Some(remaining) => Some(wait.min(remaining)),
        }
    }
}

/// Дедлайн фазы failover связки (общий на всех её участников).
///
/// Считается от входа в запрос: иначе каждый участник получал бы свой полный
/// бюджет, и связка из трёх участников растягивалась бы на три раза дольше.
#[cfg(test)]
fn retry_deadline(retry: &RetryConfig) -> Option<Instant> {
    (retry.max_total_secs > 0).then(|| Instant::now() + Duration::from_secs(retry.max_total_secs))
}

/// Абсолютный срок одной попытки до коммита ответа клиенту.
///
/// `remaining_relay_slots` — число пригодных (валидных и с ProbePermit::Allowed)
/// слотов комбо релеев от текущей позиции до конца цепочки, включая текущий (>= 1).
pub(crate) fn attempt_deadline_for(
    budget: RouteBudget,
    now: Instant,
    in_relay_chain: bool,
    remaining_relay_slots: usize,
    stream_requested: bool,
) -> Option<Instant> {
    let deadline = budget.deadline()?;
    let left = deadline.saturating_duration_since(now);
    if left.is_zero() {
        return Some(deadline);
    }
    let cap = match budget {
        // Поправка ТЗ №3: для ComboMember не дробим 120с на 30/24/10/6 —
        // не обрываем медленно думающие модели (prefill 150–200К токенов).
        // Потолок одной попытки — min(остаток, attempt_hard_cap_secs связки)
        // в обоих режимах stream (P0, R73: явный per-combo потолок без
        // скрытого left/2).
        RouteBudget::ComboMember { retry, .. } => {
            left.min(Duration::from_secs(retry.attempt_hard_cap_secs))
        }
        RouteBudget::Sole { .. } => {
            if !stream_requested {
                left
            } else if in_relay_chain && remaining_relay_slots >= 2 {
                (left / (remaining_relay_slots as u32))
                    .max(MIN_ATTEMPT_TIMEOUT)
                    .min(left)
            } else {
                left
            }
        }
    };
    Some(now + cap)
}

/// Ограничение пред-ответной фазы одним абсолютным сроком.
///
/// `sole_deadline` передаётся только для одиночного пути без комбо релеев:
/// по нему таймаут отличает исчерпание `sole_max_total_secs` от обычного
/// истечения попытки слота/участника.
async fn run_with_deadline<T, F>(
    attempt_deadline: Option<Instant>,
    phase: &'static str,
    sole_deadline: Option<Instant>,
    fut: F,
) -> Result<T, PreResponseError>
where
    F: std::future::Future<Output = Result<T, reqwest::Error>>,
{
    let started = Instant::now();
    let left = match attempt_deadline {
        Some(deadline) => {
            let left = deadline.saturating_duration_since(started);
            if left.is_zero() {
                return Err(PreResponseError::Timeout {
                    phase,
                    waited: Duration::ZERO,
                    sole_budget_expired: sole_deadline.is_some_and(|d| started >= d),
                });
            }
            left
        }
        None => return fut.await.map_err(PreResponseError::Reqwest),
    };
    match tokio::time::timeout(left, fut).await {
        Ok(result) => result.map_err(PreResponseError::Reqwest),
        Err(_) => Err(PreResponseError::Timeout {
            phase,
            waited: started.elapsed(),
            sole_budget_expired: sole_deadline.is_some_and(|d| Instant::now() >= d),
        }),
    }
}

/// Потолок ожидания единственного пути: фаза до первого содержательного байта.
///
/// Отдельно от `max_total_secs`: у одиночного пути нет перехода, и обрыв по
/// таймеру failover означал бы отказ при живом апстриме. `0` — без лимита.
fn sole_deadline(retry: &RetryConfig) -> Option<Instant> {
    (retry.sole_max_total_secs > 0)
        .then(|| Instant::now() + Duration::from_secs(retry.sole_max_total_secs))
}

/// Честный таймаут одиночного пути: провайдер не ответил за отведённое время.
///
/// Не путать с ошибкой ключа/провайдера: ключ здоров, запрос просто не получил
/// ответа. Текст называет настройку, чтобы владелец знал, где менять.
fn sole_timeout(model: &str, secs: u64) -> Response {
    openai_error(
        StatusCode::GATEWAY_TIMEOUT,
        format!(
            "Провайдер не прислал ответа за {} с: это предел ожидания одиночного пути (`sole_max_total_secs`). Запрос «{}» не получил ни одного содержательного байта — ключ и провайдер не считаются сломанными.",
            secs, model
        ),
        "request_timeout",
    )
}

/// Код фазы неоднозначной доставки для структурированного 504 (P0, R73).
fn ambiguous_phase_code(phase: &str) -> &'static str {
    if phase.contains("чтени") {
        "reading_body"
    } else if phase.contains("проб") || phase.contains("перв") {
        "waiting_first_frame"
    } else {
        "waiting_headers"
    }
}

/// Причина запрета повтора после неоднозначной доставки (P0, R73).
///
/// `None` — повтор разрешён (действует прежняя логика `AllowOtherKey`).
fn ambiguous_fail_fast_reason(
    budget: RouteBudget,
    sole_budget_expired: bool,
    payload_len: usize,
    config: &GatewayConfig,
) -> Option<String> {
    match budget {
        RouteBudget::ComboMember { deadline, retry } => {
            if retry.ambiguous_retry == AmbiguousRetryPolicy::FailFast {
                return Some("политика связки ambiguous_retry=fail_fast".to_string());
            }
            if retry.ambiguous_no_retry_above_bytes > 0
                && payload_len >= retry.ambiguous_no_retry_above_bytes
            {
                return Some(format!(
                    "тело запроса {} байт >= порога {} байт — повтор после неоднозначной доставки запрещён",
                    payload_len, retry.ambiguous_no_retry_above_bytes
                ));
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Some(format!("бюджет failover {} с исчерпан", retry.max_total_secs));
            }
            if let Some(left) = deadline.map(|d| d.saturating_duration_since(Instant::now())) {
                if left < MIN_ATTEMPT_TIMEOUT {
                    return Some(format!(
                        "остаток бюджета связки {} с < минимума {} с — повтор не отправляется",
                        left.as_secs(),
                        MIN_ATTEMPT_TIMEOUT.as_secs()
                    ));
                }
            }
            None
        }
        RouteBudget::Sole { deadline } => {
            if sole_budget_expired || deadline.is_some_and(|d| Instant::now() >= d) {
                return Some(format!(
                    "исчерпан лимит ожидания одиночного пути (`sole_max_total_secs` = {} с)",
                    config.retry.sole_max_total_secs
                ));
            }
            // P0 (спец B23 WP4): порог — из глобального `RetryConfig`, а не
            // хардкод константы: единый SSOT для одиночного пути.
            let threshold = config.retry.ambiguous_no_retry_above_bytes;
            if threshold > 0 && payload_len >= threshold {
                return Some(format!(
                    "тело запроса {} байт >= порога {} байт — повтор после неоднозначной доставки запрещён",
                    payload_len, threshold
                ));
            }
            None
        }
    }
}

/// Структурированный 504 при неоднозначной доставке и запрете повтора
/// (P0, спец B37/R73): клиент видит, что тело могло дойти до апстрима и
/// что повтор не отправлялся.
pub(crate) fn ambiguous_timeout_response(
    provider_id: &str,
    phase: &str,
    waited: Duration,
    budget: RouteBudget,
    keys_tried: &[String],
    reason: &str,
    config: &GatewayConfig,
) -> Response {
    let waited_secs = (waited.as_secs_f64() * 10.0).round() / 10.0;
    // P0 (спец B23 WP4): у одиночного пути нет «потолка попытки связки» —
    // его потолок и есть `sole_max_total_secs` (0 — без лимита). Не подменяем
    // его константой COMBO_ATTEMPT_HARD_CAP: клиент 504 видит честную цифру.
    let attempt_cap_secs = match budget {
        RouteBudget::ComboMember { retry, .. } => retry.attempt_hard_cap_secs,
        RouteBudget::Sole { .. } => config.retry.sole_max_total_secs,
    };
    // `None` (null в JSON) — бюджета без лимита (`deadline = None`), а не
    // «осталось 0 с»: клиент обязан различать «без лимита» и «исчерпан».
    let budget_left_secs: Option<u64> = budget.remaining().map(|left| left.as_secs());
    let budget_left_text = match budget_left_secs {
        Some(secs) => format!("{secs} с"),
        None => "без лимита".to_string(),
    };
    let message = format!(
        "Провайдер «{}» не ответил за {:.1} с (фаза «{}», потолок попытки {} с, остаток бюджета {}): {}. Доставка запроса неоднозначна — повтор не отправляется, чтобы не выполнить запрос дважды.",
        provider_id,
        waited.as_secs_f64(),
        phase,
        attempt_cap_secs,
        budget_left_text,
        reason
    );
    let body = json!({
        "error": {
            "message": message,
            "type": "timeout_error",
            "param": serde_json::Value::Null,
            "code": "request_timeout",
            "delivery_status": "ambiguous",
            "phase": ambiguous_phase_code(phase),
            "waited_secs": waited_secs,
            "attempt_cap_secs": attempt_cap_secs,
            "budget_left_secs": budget_left_secs,
            "retried_after_ambiguous": false,
            "keys_tried": keys_tried,
        }
    });
    (StatusCode::GATEWAY_TIMEOUT, axum::Json(body)).into_response()
}


/// Ошибка пред-ответной фазы попытки (до первого байта ответа клиенту).
enum PreResponseError {
    Reqwest(reqwest::Error),
    Timeout {
        phase: &'static str,
        waited: Duration,
        sole_budget_expired: bool,
    },
}

impl PreResponseError {
    fn describe(&self) -> String {
        match self {
            Self::Reqwest(e) => crate::neterr::describe(e),
            Self::Timeout { phase, waited, .. } => {
                format!("таймаут фазы «{phase}» через {:.1} с", waited.as_secs_f64())
            }
        }
    }
}

/// Отложенная метрика отказа слота комбо релеев: пишется ровно один раз,
/// когда цепочка окончательно не смогла обслужить запрос.
struct DeferredFailure {
    ctx: crate::observe::ObserveCtx,
    kind: AttemptOutcomeKind,
    elapsed_ms: u64,
}

impl DeferredFailure {
    fn record(self) {
        self.ctx.record_failure(self.kind, self.elapsed_ms);
    }
}

/// Исход попытки слота вместе с отложенной метрикой для комбо релеев.
struct InnerOutcome {
    outcome: AttemptOutcome,
    deferred_failure: Option<DeferredFailure>,
}

/// Маршрутизация запроса по пользовательской связке: участники в порядке
/// приоритета конфига, при исчерпании участника — переход к следующему, с
/// журналом до и после каждого перехода (тишина между переходами = ложь).
///
/// Участник пропускается с `warn`-записью, если его провайдер удалён/выключен
/// или модель больше не обнаружена: конфиг мог измениться после сохранения
/// связки, и молча отправить запрос «в никуда» нельзя, но и ронять всю связку
/// из-за одного участника не нужно — на это и fallback.
/// Есть ли после позиции `idx` хотя бы один потенциально пригодный участник.
///
/// «Потенциально пригодный» = провайдер есть в конфигурации, включён и модель у
/// него всё ещё обнаружена. Карантин намеренно **не** учитывается: участник,
/// который сейчас в коротком кулдауне, всё равно даёт смысл пропустить текущего
/// — ожидание `ALL_QUARANTINED_WAIT_MAX` обработает это дальше.
///
/// Нужен пропуску по размеру (`413`): синтетика «переходим к следующему»
/// законна только тогда, когда идти действительно есть куда.
fn has_suitable_member_after(config: &GatewayConfig, combo: &ComboConfig, idx: usize) -> bool {
    combo.members.iter().skip(idx + 1).any(|m| {
        // «Модель обнаружена у провайдера» — общий предикат с отчётом о
        // повисших ссылках (`ComboMember::model_discovered`): прокси и журнал
        // не разъезжаются.
        m.model_discovered(&config.providers)
            && config
                .provider(&m.provider_id)
                .is_some_and(|p| p.is_enabled)
    })
}

/// Подсказка каталога `GET /models`: принимает ли модель картинки
/// (`DiscoveredModel::supports_images`). `None` — каталог молчит о модальности
/// (не считаем текстовой и идём в апстрим, как раньше).
fn catalog_supports_images(
    config: &GatewayConfig,
    provider_id: &str,
    model_id: &str,
) -> Option<bool> {
    config
        .provider(provider_id)?
        .models
        .iter()
        .find(|m| m.id == model_id)?
        .supports_images
}

async fn route_user_combo(
    state: &AppState,
    headers: &HeaderMap,
    payload: &serde_json::Value,
    shape: &RequestShape,
    config: &GatewayConfig,
    combo: &ComboConfig,
    client_flag: ClientStreamFlag,
) -> Response {
    state.events().info(format!(
        "связка «{}»: цепочка {}",
        combo.name,
        combo
            .members
            .iter()
            .map(|m| format!("{}/{}", m.provider_id, m.model_id))
            .collect::<Vec<_>>()
            .join(" → ")
    ));
    let total = combo.members.len();
    // Один бюджет фазы failover на всю цепочку. Второй участник не должен
    // получать новые 120 секунд после того, как первый уже потратил свои (иначе
    // N участников = N бюджетов, и «связка» превращается в многосерийное
    // ожидание). Дедлайн общий для ВСЕХ участников, включая последнего:
    // привилегии «переходить некуда — жду сколько угодно» нет. Если бюджет
    // исчерпан до последнего участника, он не вызывается — отдаём последнюю
    // ошибку, а не растягиваем запрос на десятки минут и drain при обновлении.
    let eff_retry = effective_combo_budget(&config.retry, combo.retry.as_ref());
    let deadline = (eff_retry.max_total_secs > 0)
        .then(|| Instant::now() + Duration::from_secs(eff_retry.max_total_secs));
    state.events().info(format!(
        "связка «{}»: эффективный бюджет failover {} с, потолок попытки {} с, политика неоднозначной доставки {:?}",
        combo.name,
        eff_retry.max_total_secs,
        eff_retry.attempt_hard_cap_secs,
        eff_retry.ambiguous_retry
    ));
    // Первый проход цикла всегда выполняется и инициализирует значение.
    let mut last: Option<Response>;
    let mut aligned_waits = 0u32;
    // Degraded-маршруты, встреченные в ЭТОМ проходе: (остаток паузы, ключ
    // маршрута, последняя причина). Если пригодные участники пропущены ВСЕ по
    // маршруту — короткий остаток ждём один раз и пускаем half-open пробу;
    // длинный отдаёт быстрый 503 «транспорт недоступен» (см. финал цикла).
    let mut route_waits = 0u32;
    // Значение ставит сброс в начале КАЖДОГО прохода loop (ниже) — объявление
    // без начального значения: иначе первый сброс считался бы мёртвым присваиванием.
    let mut route_block: Option<(Duration, String, String)>;
    let ambiguous = Arc::new(Mutex::new(AmbiguousDeliveryState::default()));
    loop {
        last = None;
        // Сброс на каждый проход: ожидание маршрута относится к этому проходу.
        route_block = None;
        // Ближайший к возврату участник среди пропущенных по карантину.
        // Нужен только если ни один участник не был даже попробован: тогда
        // есть смысл подождать его, а не отдавать 429 сразу.
        let mut nearest: Option<(Duration, &str, &str, MemberFailure)> = None;
        let mut attempted = false;
        for (idx, member) in combo.members.iter().enumerate() {
            // Мягкое обновление: уже начатый участник — «текущий запрос» и
            // дорабатывает; переход на следующего — новый запрос к LLM, при drain
            // он не начинается. Без этого ошибка на 5-й позиции из 10 вела бы к
            // перебору до конца, drain ждал бы минуты, обновление «висело».
            if idx > 0 && state.is_draining() {
                state.events().warn(format!(
                    "связка «{}»: идёт мягкое обновление шлюза — переход к участнику {}/{} отменён, отдаём последнюю ошибку",
                    combo.name,
                    idx + 1,
                    total
                ));
                break;
            }
            let Some(provider) = config.provider(&member.provider_id).cloned() else {
                state.events().warn(format!(
                    "связка «{}»: участник {}/{} — провайдера «{}» нет в конфигурации, пропущен",
                    combo.name, member.provider_id, member.model_id, member.provider_id
                ));
                continue;
            };
            if !provider.is_enabled {
                state.events().warn(format!(
                    "связка «{}»: участник {}/{} — провайдер «{}» выключен, пропущен",
                    combo.name, member.provider_id, member.model_id, member.provider_id
                ));
                continue;
            }
            if !member.model_discovered(&config.providers) {
                state.events().warn(format!(
                    "связка «{}»: участник {}/{} — модель «{}» больше не обнаружена у провайдера «{}», пропущен",
                    combo.name, member.provider_id, member.model_id, member.model_id, member.provider_id
                ));
                continue;
            }
            // Карантин участника проверяется ДО обращения к апстриму: смысл
            // карантина в том, чтобы нездоровый участник не получал трафика
            // вовсе. Привилегии «последний — значит пробуем несмотря ни на что»
            // больше нет: участник с карантином в 238 с не должен получать
            // запрос только потому, что он последний в списке (владелец,
            // 09.12.2026). Если все в карантине — ждём ближайшего недолго либо
            // отдаём честный 429 с `Retry-After`.
            if let Some(cooling) = state
                .member_health()
                .cooling(&member.provider_id, &member.model_id)
            {
                state
                    .member_health()
                    .note_skip(&member.provider_id, &member.model_id);
                state.events().warn(format!(
                    "связка «{}»: участник {}/{} («{}») в карантине ещё {} с ({}) — к апстриму не обращаемся",
                    combo.name,
                    idx + 1,
                    total,
                    member.provider_id,
                    cooling.remaining.as_secs().max(1),
                    cooling.class.label()
                ));
                if nearest.map_or(true, |(remaining, ..)| cooling.remaining < remaining) {
                    nearest = Some((
                        cooling.remaining,
                        member.provider_id.as_str(),
                        member.model_id.as_str(),
                        cooling.class,
                    ));
                }
                continue;
            }
            // ── Здоровье маршрута (RouteHealth, ТЗ спеца 14.12.2026) ───────
            // Degraded маршрута — это НЕ карантин участника: общий транспорт
            // (SOCKS/релей) мёртв для всех, и штрафовать каждого участника
            // по отдельности минутными карантинами — каскад инцидента A.
            // Маршрут здоров → штатно. Пауза ещё идёт или идёт чужая проба →
            // пропуск БЕЗ MemberHealth, запоминаем остаток для финала.
            // Пауза истекла → ровно одна half-open проба на маршрут; guard
            // держим до конца попытки route_provider.
            let route_key = crate::route_health::route_key_for_provider(&provider, config);
            let relay_combo_name = match crate::upstream::provider_relay_slots(&provider, config) {
                Ok(Some((_, Some(name)))) => Some(name),
                _ => None,
            };
            let is_relay_combo = relay_combo_name.is_some();
            if let Some(combo_relay_name) = relay_combo_name.as_deref() {
                // Провайдер за комбо релеев: пропускаем участника, только если
                // ВСЕ слоты сейчас недоступны по `probe_permit` (активная пауза
                // или чужая half-open проба). Истёкшая пауза даёт Allowed —
                // иначе связка навсегда залипала бы в 503 и не пробовала слот.
                let keys = crate::route_health::route_keys_for_provider(&provider, config);
                let mut blocked: Vec<(String, Duration, String)> = Vec::new();
                for k in &keys {
                    match state.route_health().probe_permit(k) {
                        crate::route_health::ProbePermit::Allowed => {}
                        crate::route_health::ProbePermit::WaitUntil(until) => {
                            let remaining = until.saturating_duration_since(Instant::now());
                            let (_, reason) = state
                                .route_health()
                                .degraded_info(k)
                                .unwrap_or((remaining, String::new()));
                            blocked.push((
                                k.clone(),
                                remaining,
                                if reason.is_empty() {
                                    "транспорт временно недоступен".to_string()
                                } else {
                                    reason
                                },
                            ));
                        }
                        crate::route_health::ProbePermit::Probing => {
                            let (_, reason) = state
                                .route_health()
                                .degraded_info(k)
                                .unwrap_or((Duration::ZERO, String::new()));
                            blocked.push((
                                k.clone(),
                                Duration::ZERO,
                                if reason.is_empty() {
                                    "идёт half-open проба другим запросом".to_string()
                                } else {
                                    format!("идёт half-open проба другим запросом ({reason})")
                                },
                            ));
                        }
                    }
                }
                if !keys.is_empty() && blocked.len() == keys.len() {
                    let remaining = blocked
                        .iter()
                        .map(|(_, r, _)| *r)
                        .min()
                        .unwrap_or(Duration::ZERO);
                    let reason = blocked
                        .iter()
                        .map(|(k, _, r)| format!("{k}: {r}"))
                        .collect::<Vec<_>>()
                        .join("; ");
                    state.events().warn(format!(
                        "связка «{}»: участник {}/{} («{}») пропущен по комбо релеев «{combo_relay_name}»: все слоты недоступны ({reason}), пауза ещё {} — без карантина участника",
                        combo.name,
                        idx + 1,
                        total,
                        member.provider_id,
                        human_duration(remaining),
                    ));
                    if route_block.as_ref().map_or(true, |(r, ..)| remaining < *r) {
                        route_block = Some((
                            remaining,
                            format!("комбо релеев «{combo_relay_name}»"),
                            reason,
                        ));
                    }
                    continue;
                }
            } else {
                match state.route_health().probe_permit(&route_key) {
                    crate::route_health::ProbePermit::Allowed => {
                        // Healthy — пробы нет; истёкшая пауза — пробу захватим
                        // непосредственно перед попыткой (ниже), чтобы ранние
                        // пропуски по размеру/бюджету её не держали.
                    }
                    crate::route_health::ProbePermit::WaitUntil(until) => {
                        let remaining = until.saturating_duration_since(Instant::now());
                        let (_, reason) = state
                            .route_health()
                            .degraded_info(&route_key)
                            .unwrap_or((remaining, String::new()));
                        state.events().warn(format!(
                            "связка «{}»: участник {}/{} («{}») пропущен по маршруту «{}»: транспорт временно недоступен ({reason}), пауза ещё {} — без карантина участника",
                            combo.name,
                            idx + 1,
                            total,
                            member.provider_id,
                            route_key,
                            human_duration(remaining),
                        ));
                        if route_block.as_ref().map_or(true, |(r, ..)| remaining < *r) {
                            route_block = Some((remaining, route_key.clone(), reason));
                        }
                        continue;
                    }
                    crate::route_health::ProbePermit::Probing => {
                        let (remaining, reason) = state
                            .route_health()
                            .degraded_info(&route_key)
                            .unwrap_or((Duration::ZERO, String::new()));
                        state.events().warn(format!(
                            "связка «{}»: участник {}/{} («{}») пропущен по маршруту «{}»: идёт half-open проба другим запросом ({reason}) — без карантина участника",
                            combo.name,
                            idx + 1,
                            total,
                            member.provider_id,
                            route_key,
                        ));
                        // Остаток неизвестен (проба может оживить раньше конца
                        // паузы) — для ожидания берём 0: повторный проход после
                        // сна всё равно проверит permit заново.
                        if route_block.is_none() {
                            route_block = Some((remaining, route_key.clone(), reason));
                        }
                        continue;
                    }
                }
            }
            // ── Pre-flight ключей (ТЗ спеца 19.12.2026, этап 3) ────────────
            // Ротация — SSOT по кулдаунам ключей. Если идти некуда, попытку не
            // начинаем: `route_provider` вернул бы синтетику, а связка — ERROR
            // и лишний карантин участника (рассинхрон 6 ч KeyRotation против
            // 30 мин MemberHealth). `AllCooling` с не-терминальной причиной
            // попадает в `nearest`: честное ожидание ближайшего пробуждения.
            if matches!(
                provider.auth,
                cloud_routers_core::protocol::ProviderAuth::ApiKeys
            ) {
                match state.rotation().probe_member_keys(
                    &member.provider_id,
                    &provider.keys,
                    member.key_ids.as_deref(),
                    Some(&member.model_id),
                ) {
                    MemberKeysStatus::Ready => {}
                    MemberKeysStatus::NoEligibleKeys => {
                        state.events().warn(format!(
                            "связка «{}»: участник {}/{} («{}») пропущен — нет доступных ключей, к апстриму не обращаемся",
                            combo.name,
                            idx + 1,
                            total,
                            member.provider_id
                        ));
                        if last.is_none() {
                            last = Some(openai_error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                format!(
                                    "У участника «{}» нет доступных ключей",
                                    member.provider_id
                                ),
                                "insufficient_quota",
                            ));
                        }
                        continue;
                    }
                    MemberKeysStatus::AllCooling {
                        remaining,
                        terminal,
                        kind,
                    } => {
                        state.events().warn(format!(
                            "связка «{}»: участник {}/{} («{}») пропущен — все ключи в кулдауне ещё {} ({}){}",
                            combo.name,
                            idx + 1,
                            total,
                            member.provider_id,
                            human_duration(remaining),
                            kind.map(|k| k.label()).unwrap_or("причина неизвестна"),
                            if terminal { ", ждать бессмысленно" } else { "" },
                        ));
                        // Терминальный сон (ключ мёртв/квота) — не повод ждать:
                        // в `nearest` он не попадает, остаётся синтетика.
                        if !terminal {
                            let class = match kind {
                                Some(
                                    FailureKind::KeyDead
                                    | FailureKind::KeyExhausted
                                    | FailureKind::QuotaExceededUnhinted
                                    | FailureKind::ModelQuotaExhausted,
                                ) => MemberFailure::KeysExhausted,
                                Some(FailureKind::ChannelBusy) => MemberFailure::ChannelBusy,
                                _ => MemberFailure::ProviderTransient,
                            };
                            if nearest.map_or(true, |(r, ..)| remaining < r) {
                                nearest = Some((
                                    remaining,
                                    member.provider_id.as_str(),
                                    member.model_id.as_str(),
                                    class,
                                ));
                            }
                        }
                        if last.is_none() {
                            last = Some(openai_error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                format!(
                                    "У участника «{}» все ключи в кулдауне",
                                    member.provider_id
                                ),
                                "insufficient_quota",
                            ));
                        }
                        continue;
                    }
                }
            }
            // ── Совместимость с формой запроса (E3 + ТЗ спеца 19.12.2026) ──
            // Участник мог уже отвергать этот размер (`413`), картинки или
            // конкретную схему tools (`guided_decoding`/`structural_tag`).
            // Это свойство ЗАПРОСА, а не участника: пропуск — решение о
            // ЦЕПОЧКЕ (ТЗ спеца Q3+Q7), поэтому он только здесь и только
            // когда дальше есть куда идти. Участник, оставшийся единственным
            // пригодным, обязан сходить в апстрим: лимит мог вырасти, а
            // синтетика «переходим к следующему» не имеет права подменять
            // клиенту реальный `413`/`400`.
            if has_suitable_member_after(config, combo, idx) {
                if let Some(rejection) = state.member_health().shape_rejection(
                    &member.provider_id,
                    &member.model_id,
                    shape,
                ) {
                    state.events().warn(format!(
                        "связка «{}»: участник {}/{} («{}») пропущен без попытки — {}; дальше есть пригодный участник",
                        combo.name,
                        idx + 1,
                        total,
                        member.provider_id,
                        rejection.label()
                    ));
                    // Пропуск без обращения к апстриму не подменяет реальную
                    // ошибку предыдущей позиции (как и прежде: синтетика нужна
                    // только если показать клиенту больше нечего).
                    if last.is_none() {
                        last = Some(openai_error(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            format!(
                                "Участник «{}» уже отвергал такую форму запроса — переходим к следующему.",
                                member.provider_id
                            ),
                            "payload_too_large",
                        ));
                    }
                    continue;
                }
                // Каталог `GET /models` сообщил, что модель text-only
                // (`Some(false)`): запрос с картинкой пропускаем без сетевой
                // попытки — картинки не вырезаем, свойство запроса, как и
                // выше. Проверка ПОСЛЕ `shape_rejection`: реальный
                // `404 image input` остаётся источником истины и перекрывает
                // каталог (даже если в каталоге `true`). Синтетика — только
                // для показа клиенту, если реальной ошибки ещё нет; карантина
                // участнику нет (модальность — не поломка).
                if shape.has_images
                    && catalog_supports_images(config, &member.provider_id, &member.model_id)
                        == Some(false)
                {
                    state.events().warn(format!(
                        "связка «{}»: участник {}/{} («{}») не принимает картинки по каталогу — пропуск без попытки; дальше есть пригодный участник",
                        combo.name, idx + 1, total, member.provider_id
                    ));
                    if last.is_none() {
                        last = Some(openai_error(
                            StatusCode::BAD_REQUEST,
                            format!(
                                "Участник «{}» не принимает картинки по данным каталога — переходим к следующему.",
                                member.provider_id
                            ),
                            "invalid_request_error",
                        ));
                    }
                    continue;
                }
            }
            // Бюджет перехода исчерпан — следующего участника НЕ спрашиваем. Иначе он
            // выходил бы из цикла без попыток и синтетической ошибкой «не осталось
            // ключей» перетирал реальный отказ предыдущей позиции.
            if last.is_some() && deadline.is_some_and(|d| Instant::now() >= d) {
                state.events().warn(format!(
                    "связка «{}»: бюджет failover {} с исчерпан (осталось 0 с) — участники {}/{}–{}/{} не вызываются, отдаём ошибку предыдущей позиции",
                    combo.name,
                    eff_retry.max_total_secs,
                    idx + 1,
                    total,
                    total,
                    total
                ));
                break;
            }
            // Живая отметка «позиция N сейчас работает» для дашборда. Гард
            // живёт до конца попытки; при `Served` переезжает в тело ответа
            // (`attach`), иначе умирает здесь вместе с исходом участника —
            // в том числе при обрыве клиентом во время стрима.
            let combo_guard = state.combo_activity().begin_arc(
                &combo.name,
                crate::comboactivity::ComboMemberRef {
                    provider_id: member.provider_id.clone(),
                    model_id: member.model_id.clone(),
                    position: idx + 1,
                },
            );
            // Разрешённое подмножество ключей — ДО первой попытки: диагностика
            // «какие ключи были разрешены» не должна восстанавливаться по косвенным
            // признакам после отказа.
            state.events().info(format!(
                "связка «{}»: попытка {}/{} — провайдер «{}» модель «{}», разрешённые ключи: {}",
                combo.name,
                idx + 1,
                total,
                member.provider_id,
                member.model_id,
                member
                    .key_ids
                    .as_ref()
                    .map(|ids| ids.join(", "))
                    .unwrap_or_else(|| "все активные".to_string())
            ));
            // Единственная half-open проба маршрута: захватываем НЕПОСРЕДСТВЕННО
            // перед попыткой, чтобы ранние пропуски (размерный лимит, исчерпанный
            // бюджет) не держали пробу вхолостую. Guard живёт в route_provider
            // до конца попытки; RAII-Drop без settle освободит пробу следующему.
            let probe_guard: ProbeGuardArg = if is_relay_combo {
                // Комбо релеев: здоровье/проба каждого слота — внутри wrapper.
                None
            } else {
                state.route_health().try_acquire_probe(&route_key)
            };
            let outcome = route_provider(
                state,
                headers,
                payload,
                shape,
                config,
                provider,
                member.model_id.clone(),
                member.key_ids.as_deref(),
                &combo.name,
                0,
                None,
                None,
                {
                    // Участник связки не спит, не повторяет transient и не
                    // отдаёт `200 keep-alive`: исход возвращается связке сразу,
                    // а она решает — идти дальше или отдать последнюю ошибку.
                    // Дедлайн одинаков для всех: позиции равны (ТЗ спеца Q1–Q7),
                    // поэтому бюджет несёт только «это связка» + дедлайн и
                    // эффективный per-combo бюджет повторов (P0, R73).
                    RouteBudget::combo_member_with(deadline, eff_retry)
                },
                probe_guard,
                Some(ambiguous.clone()),
                client_flag.clone(),
            )
            .await;
            // «Испробован» — только если участник реально сходил в апстрим:
            // позиция без доступных ключей не должна отменять ожидание короткого
            // карантина у остальных (флаг `attempted` ниже).
            let upstream_attempted = outcome.upstream_attempted();
            if upstream_attempted {
                attempted = true;
            }
            // Единственная точка маппинга «вердикт попытки → память участника»:
            // успех снимает карантин и обнуляет серию, отказ с классом — ставит
            // карантин. Именно здесь, а не в цикле попыток: карантин — свойство
            // участника связки, а не отдельного ключа, и решение о пропуске
            // принимается тоже в этой функции (см. выше).
            match outcome.verdict {
                MemberVerdict::Served => {
                    // Та же воронка: «комбо обслужил участник Y» живёт рядом
                    // с памятью карантина, отдельной точки записи нет.
                    state.combo_activity().note_served(
                        &combo.name,
                        crate::comboactivity::ComboMemberRef {
                            provider_id: member.provider_id.clone(),
                            model_id: member.model_id.clone(),
                            position: idx + 1,
                        },
                    );
                    if state
                        .member_health()
                        .note_success(&member.provider_id, &member.model_id)
                    {
                        state.events().info(format!(
                            "связка «{}»: участник {}/{} («{}») ответил — карантин снят, серия отказов обнулена",
                            combo.name,
                            idx + 1,
                            total,
                            member.provider_id
                        ));
                    }
                }
                MemberVerdict::Failed { class, retry_after } => {
                    let len = state.member_health().mark_failure_with_retry_after(
                        &member.provider_id,
                        &member.model_id,
                        class,
                        retry_after,
                    );
                    state.events().warn(format!(
                        "связка «{}»: участник {}/{} («{}») — {}: карантин {} с{}",
                        combo.name,
                        idx + 1,
                        total,
                        member.provider_id,
                        class.label(),
                        len.as_secs().max(1),
                        retry_after
                            .map(|ra| format!(" (Retry-After {} с — нижняя граница)", ra.as_secs()))
                            .unwrap_or_default()
                    ));
                }
                MemberVerdict::Neutral => {}
            }
            match outcome.kind {
                // Гард переезжает в тело ответа: «сейчас работает» живёт
                // до последнего байта стрима (или обрыва клиентом).
                AttemptKind::Final => {
                    // P0, R73: fail-fast после неоднозначной доставки — финальный
                    // структурированный 504. Если хвост связки остался, честно
                    // перечисляем участников, которые не вызываются: обещаний
                    // «переход к следующему» быть не должно.
                    if outcome.relay_switch == RelaySwitch::AmbiguousFailFast && idx + 1 < total {
                        let reason = if deadline.is_some_and(|d| Instant::now() >= d) {
                            format!(
                                "бюджет failover {} с исчерпан (осталось 0 с)",
                                eff_retry.max_total_secs
                            )
                        } else {
                            "повтор после неоднозначной доставки запрещён".to_string()
                        };
                        state.events().warn(format!(
                            "связка «{}»: участник {}/{} («{}») — {}; участники {}/{}–{}/{} не вызываются",
                            combo.name,
                            idx + 1,
                            total,
                            member.provider_id,
                            reason,
                            idx + 2,
                            total,
                            total,
                            total
                        ));
                    }
                    return combo_guard.attach_to(outcome.response);
                }
                AttemptKind::Exhausted | AttemptKind::Broken | AttemptKind::MemberUnavailable => {
                    // Причина отказа участника — из вердикта попытки, а не из
                    // HTTP-кода: классификация сделана внутри цикла, и здесь она
                    // только читается. Без причины в журнале «переход к следующему»
                    // не отличить от «провайдер не отдаёт модель».
                    let why = match outcome.verdict {
                        MemberVerdict::Failed { class, .. } => format!(" ({})", class.label()),
                        MemberVerdict::Neutral | MemberVerdict::Served => String::new(),
                    };
                    // Пропуск без обращения к апстриму не подменяет реальную
                    // ошибку предыдущей позиции. Если реальной ошибки ещё нет —
                    // синтетика нужна: иначе клиенту нечего показать.
                    if upstream_attempted || last.is_none() {
                        last = Some(outcome.response);
                    }
                    if idx + 1 < total {
                        // Сначала честно проверяем, сможет ли следующий участник
                        // вообще начаться: drain и дедлайн важнее лога о переходе.
                        if state.is_draining() {
                            state.events().warn(format!(
                                "связка «{}»: участник {}/{} («{}») не принял запрос{} — идёт мягкое обновление шлюза, участники {}/{}–{}/{} не вызываются, отдаём последнюю ошибку",
                                combo.name,
                                idx + 1,
                                total,
                                member.provider_id,
                                why,
                                idx + 2,
                                total,
                                total,
                                total
                            ));
                            break;
                        }
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            state.events().warn(format!(
                                "связка «{}»: участник {}/{} («{}») не принял запрос{} — бюджет failover {} с исчерпан (осталось 0 с), участники {}/{}–{}/{} не вызываются, отдаём последнюю ошибку",
                                combo.name,
                                idx + 1,
                                total,
                                member.provider_id,
                                why,
                                eff_retry.max_total_secs,
                                idx + 2,
                                total,
                                total,
                                total
                            ));
                            break;
                        }
                        let left = deadline
                            .map(|d| human_duration(d.saturating_duration_since(Instant::now())))
                            .unwrap_or_else(|| "без лимита".to_string());
                        state.events().warn(format!(
                            "связка «{}»: участник {}/{} («{}») не принял запрос{} — переход к следующему (участники {}/{}–{}/{}), осталось бюджета {}",
                            combo.name,
                            idx + 1,
                            total,
                            member.provider_id,
                            why,
                            idx + 2,
                            total,
                            total,
                            total,
                            left
                        ));
                    }
                }
            }
        }
        if attempted {
            break;
        }
        // Все пригодные пропущены по Degraded маршруту (ни одного «попробован»):
        // короткий остаток паузы пережидаем один раз в пределах failover-дедлайна
        // и пускаем half-open пробу следующим проходом; длинный — быстрый 503
        // «транспорт недоступен» с последней причиной, а не карантинная ошибка
        // ни в чём не виноватого участника.
        if let Some((route_remaining, route_key, route_reason)) = &route_block {
            if *route_remaining <= ROUTE_DEGRADED_WAIT_MAX && route_waits < ROUTE_DEGRADED_WAITS {
                let budget_wait = match deadline {
                    Some(d) => {
                        let left = d.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            None
                        } else {
                            Some((*route_remaining + Duration::from_secs(1)).min(left))
                        }
                    }
                    None => Some(*route_remaining + Duration::from_secs(1)),
                };
                if let Some(wait) = budget_wait {
                    route_waits += 1;
                    state.events().warn(format!(
                        "связка «{}»: все пригодные участники пропущены по маршруту «{}» ({route_reason}); пауза ещё {} — ждём и пускаем half-open пробу один раз",
                        combo.name,
                        route_key,
                        human_duration(wait),
                    ));
                    if state.is_draining() {
                        break;
                    }
                    tokio::time::sleep(wait).await;
                    if state.is_draining() {
                        break;
                    }
                    continue;
                }
            }
            state.events().error(format!(
                "связка «{}»: все пригодные участники пропущены по маршруту «{}»: транспорт временно недоступен ({route_reason}) — отдаём 503",
                combo.name, route_key,
            ));
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Транспорт «{route_key}» временно недоступен: {route_reason}"),
                "upstream_connection_error",
            );
        }
        let Some((remaining, provider_id, model_id, class)) = nearest else {
            // Ни одного пригодного участника (все ссылаются на отсутствующих
            // или выключенных провайдеров) — ниже отдадим configuration_error.
            break;
        };
        // Все в карантине: ждать имеет смысл только недолго и только один раз.
        if aligned_waits < ALL_QUARANTINED_WAITS && remaining <= ALL_QUARANTINED_WAIT_MAX {
            aligned_waits += 1;
            let wait = remaining + Duration::from_secs(1);
            state.events().warn(format!(
                "связка «{}»: все участники в карантине; ближайший — «{}»/«{}» ({}), ждём {} и повторяем связку один раз",
                combo.name,
                provider_id,
                model_id,
                class.label(),
                human_duration(wait)
            ));
            if state.is_draining() {
                break;
            }
            tokio::time::sleep(wait).await;
            if state.is_draining() {
                break;
            }
            continue;
        }
        state.events().warn(format!(
            "связка «{}»: все участники в карантине; ближайший — «{}»/«{}» ({}) вернётся через {} — отдаём 429, а не ждём впустую",
            combo.name,
            provider_id,
            model_id,
            class.label(),
            human_duration(remaining)
        ));
        return combo_quarantine_error(
            combo.name.as_str(),
            provider_id,
            model_id,
            class,
            remaining,
        );
    }
    state.events().error(format!(
        "запрос «{}» по связке «{}» не выполнен: отказали все пригодные участники",
        combo.name, combo.name
    ));
    if state.is_draining() && last.is_none() {
        return draining_response();
    }
    last.unwrap_or_else(|| {
        openai_error(
            StatusCode::BAD_GATEWAY,
            format!(
                "У связки «{}» нет ни одного пригодного участника: все ссылаются на отсутствующих или выключенных провайдеров",
                combo.name
            ),
            "configuration_error",
        )
    })
}

/// Half-open проба Degraded-маршрута, захваченная связкой для этой попытки.
///
/// Живёт в [`route_provider_inner`] до конца запроса (RAII): HTTP-успех
/// снимает пробу как оживление маршрута, транспортный отказ — как продление
/// паузы, любой другой выход — Drop без settle освободит пробу следующему
/// запросу. Одиночный путь пробу не берёт вовсе (`None`): он не блокируется
/// Degraded жёстче обычного, но его HTTP-успех всегда лечит маршрут.
type ProbeGuardArg = Option<crate::route_health::ProbeGuard>;

/// Единый обработчик отказов до коммита ответа клиенту: `req.execute()`
/// (заголовки не пришли) и чтение нестримового тела `2xx` (заголовки пришли,
/// тело нет). Возвращает `Some(outcome)` для завершения попытки слота или
/// `None`, если одиночному пути можно продолжить цикл с последней ошибкой.
#[allow(clippy::too_many_arguments)]
fn handle_pre_response_error(
    state: &AppState,
    config: &GatewayConfig,
    provider_id: &str,
    key_id: &str,
    route_key: &str,
    route_note: &str,
    is_relay: bool,
    error: PreResponseError,
    read_failed: bool,
    requested_model: &str,
    payload_len: usize,
    keys_tried: &[String],
    budget: RouteBudget,
    in_relay_chain: bool,
    attempt_started: Instant,
    observed_attempt: &crate::observe::ObserveCtx,
    probe_guard: &mut ProbeGuardArg,
    provider_transient_streak: &mut u32,
    deferred_failure: &mut Option<DeferredFailure>,
    last: &mut Option<Response>,
) -> Option<AttemptOutcome> {
    let elapsed_ms = attempt_started.elapsed().as_millis() as u64;
    let mut route_transport = false;
    let mut log_reason = String::new();
    let mut response_message = String::new();
    let status;
    let code: &'static str;
    let mut sole_budget_expired = false;
    let mut is_timeout = false;
    let mut relay_switch = RelaySwitch::SafeSameKey;
    let mut switch_reason: Option<&'static str> = None;
    // Фаза/фактическое ожидание для структурированного 504 (P0, R73):
    // честный ответ клиенту, если повтор после неоднозначной доставки
    // запрещён политикой/бюджетом/размером тела. Обе ветки match ниже
    // назначают значения — дефолта нет, чтобы забытая ветка не смолчала.
    let failure_phase: &'static str;
    let failure_waited: Duration;

    match &error {
        PreResponseError::Reqwest(e) => {
            route_transport = crate::neterr::is_route_transport_error(e);
            failure_waited = attempt_started.elapsed();
            failure_phase = if read_failed {
                "чтение тела ответа 2xx"
            } else {
                "ожидание заголовков ответа"
            };
            let timeout_not_connect = e.is_timeout() && !e.is_connect();
            if read_failed || timeout_not_connect {
                relay_switch = RelaySwitch::AmbiguousDelivery;
                switch_reason = Some(if read_failed {
                    "обрыв чтения ответа (доставка неоднозначна)"
                } else {
                    "таймаут заголовков (доставка неоднозначна)"
                });
            } else {
                relay_switch = RelaySwitch::SafeSameKey;
                switch_reason = Some(if route_transport { "транспорт" } else { "ошибка запроса" });
            }
            let failure_reason = crate::neterr::describe(e);
            if route_transport {
                match probe_guard.take() {
                    Some(guard) => guard.settle_transport_error(provider_id, &failure_reason),
                    None => {
                        state.note_route_transport_error(&route_key, provider_id, &failure_reason);
                    }
                }
            }
            log_reason = failure_reason;
            if read_failed {
                response_message = format!("Не удалось прочитать ответ апстрима: {log_reason}");
                status = StatusCode::BAD_GATEWAY;
                code = "upstream_read_error";
            } else {
                response_message = transport_unreachable_message(is_relay, route_note, provider_id, e);
                status = StatusCode::BAD_GATEWAY;
                code = "upstream_connection_error";
            }
        }
        PreResponseError::Timeout {
            phase,
            waited,
            sole_budget_expired: expired,
        } => {
            is_timeout = true;
            sole_budget_expired = *expired;
            failure_phase = *phase;
            failure_waited = *waited;
            relay_switch = RelaySwitch::AmbiguousDelivery;
            switch_reason = Some("таймаут заголовков (доставка неоднозначна)");
            if let Some(guard) = probe_guard.take() {
                guard.release();
            }
            let actual_waited = attempt_started.elapsed();
            let secs = actual_waited.as_secs_f64().max(waited.as_secs_f64());
            let combo_budget_expired = budget.in_combo()
                && budget.deadline().is_some_and(|d| Instant::now() >= d);
            let reason = if sole_budget_expired {
                format!(
                    "исчерпан лимит ожидания одиночного пути (`sole_max_total_secs` = {} с)",
                    config.retry.sole_max_total_secs
                )
            } else if combo_budget_expired {
                "исчерпан общий бюджет failover связки".to_string()
            } else {
                "исчерпан лимит времени одной попытки (доставка неоднозначна)".to_string()
            };
            log_reason = format!("таймаут фазы «{phase}» через {:.1} с ({reason})", secs);
            response_message = format!(
                "Провайдер «{}» (ключ {}, {}) не ответил за {:.1} с на фазе «{phase}»: {reason}. Ключ и провайдер не считаются сломанными.",
                provider_id, key_id, route_note, secs
            );
            status = StatusCode::GATEWAY_TIMEOUT;
            code = "request_timeout";
        }
    }

    // P0, спец B37/R73: при неоднозначной доставки повтор запрещён, если
    // политика связки fail_fast, тело тяжёлое или бюджет уже не позволяет
    // осмысленную попытку. Причина вычисляется один раз и объясняет 504.
    let fail_fast_reason = if relay_switch == RelaySwitch::AmbiguousDelivery {
        ambiguous_fail_fast_reason(budget, sole_budget_expired, payload_len, config)
    } else {
        None
    };

    // Метрика: в комбо релеев откладываем до окончательного провала цепочки,
    // чтобы не записать Fail за промежуточный слот, если следующий слот ответит.
    if in_relay_chain {
        *deferred_failure = Some(DeferredFailure {
            ctx: observed_attempt.clone(),
            kind: AttemptOutcomeKind::Fail,
            elapsed_ms,
        });
    } else {
        observed_attempt.record_failure(AttemptOutcomeKind::Fail, elapsed_ms);
    }
    state.dump().transport_error(
        requested_model,
        provider_id,
        key_id,
        &log_reason,
        elapsed_ms,
    );
    // Ключ не кулдауним: сбой транспорта/таймаут до ответа — не вина ключа.
    *provider_transient_streak = provider_transient_streak.saturating_add(1);
    let suffix = if in_relay_chain {
        " — слот комбо релеев недоступен, решение о переходе принимает комбо релеев"
    } else if relay_switch == RelaySwitch::AmbiguousDelivery && fail_fast_reason.is_some() {
        " — доставка неоднозначна, повтор запрещён (структурированный 504)"
    } else if relay_switch == RelaySwitch::AmbiguousDelivery {
        " — доставка неоднозначна, ключ исключается локально в этом запросе (глобального кулдауна нет)"
    } else if budget.in_combo() {
        " — в связке не повторяем, отдаём класс отказа участника"
    } else {
        ", повторяем тем же ключом"
    };
    state.events().error(format!(
        "ключ {} провайдера «{}» ({}): {} ({}){}",
        key_id,
        provider_id,
        route_note,
        if read_failed {
            "ошибка чтения ответа"
        } else if is_timeout {
            "таймаут ожидания ответа"
        } else {
            "транспортная ошибка"
        },
        log_reason,
        suffix
    ));

    if let Some(reason) = fail_fast_reason {
        state.events().warn(format!(
            "провайдер «{}»: доставка неоднозначна — повтор не отправляется: {reason}",
            provider_id
        ));
        let waited = attempt_started.elapsed().max(failure_waited);
        return Some(
            AttemptOutcome::settled(ambiguous_timeout_response(
                provider_id,
                failure_phase,
                waited,
                budget,
                keys_tried,
                &reason,
                config,
            ))
            .with_relay_switch(
                RelaySwitch::AmbiguousFailFast,
                Some("повтор после неоднозначной доставки запрещён"),
            ),
        );
    }

    if sole_budget_expired && !in_relay_chain {
        return Some(AttemptOutcome::settled(sole_timeout(
            requested_model,
            config.retry.sole_max_total_secs,
        )));
    }

    *last = Some(openai_error(status, response_message.clone(), code));
    if budget.in_combo() || in_relay_chain || relay_switch == RelaySwitch::AmbiguousDelivery {
        let class = if route_transport && relay_switch == RelaySwitch::SafeSameKey {
            MemberFailure::Transport
        } else {
            MemberFailure::ProviderTransient
        };
        // P0 (спец B23 WP4): вырожденной ветки «в связке ? relay_switch :
        // relay_switch» больше нет — исход-переключение один для обоих путей
        // (для одиночного пути внутренний цикл обязан увидеть неоднозначность
        // и выбрать другой ключ).
        let out = AttemptOutcome::exhausted_by(
            class,
            openai_error(status, response_message, code),
        );
        return Some(out.with_relay_switch(relay_switch, switch_reason));
    }
    None
}

/// Прогнать запрос через одного провайдера: сборка кандидатов, цикл попыток,
/// честная ошибка в конце.
///
/// Единая точка логики попыток для обоих форматов запросов: per-provider комбо
/// (`resolve_combo`) и участники пользовательской связки (`route_user_combo`).
/// Двух копий цикла быть не должно — правила ретраев разъехались бы при
/// первой же правке.
///
/// `allowed_keys` — подмножество ключей участника связки: `Some(ids)` — только
/// эти ключи (в порядке массива), `None` — все активные ключи провайдера.
/// `attempts_used` — сколько обращений к апстриму уже сделано (вложенный
/// keep-alive-цикл продолжает бюджет, а не начинает 20 заново).
/// `wait_notify` — канал SSE keep-alive: пока шлюз спит, в него уходят
/// комментарии `: gateway retry N/M waiting Xs`.
/// `pre_wait` — пауза, уже назначенная внешним контуром (SSE keep-alive
/// вернул клиенту 200 и передал ожидание сюда): спим ДО первой попытки,
/// иначе клиент получил бы поток и тишину вместо работающего backoff.
/// `budget` — бюджет фазы failover запроса клиента (дедлайн перехода между
/// участниками связки + наличие неиспробованных участников). Дедлайн общий для
/// всех участников связки, включая последнего; без дедлайна только
/// единственный путь — см. [`RouteBudget`].
#[allow(clippy::too_many_arguments)]
fn route_provider<'a>(
    state: &'a AppState,
    headers: &'a HeaderMap,
    payload: &'a serde_json::Value,
    shape: &'a RequestShape,
    config: &'a GatewayConfig,
    provider: ProviderConfig,
    upstream_model: String,
    allowed_keys: Option<&'a [String]>,
    requested_model: &'a str,
    attempts_used: usize,
    wait_notify: Option<tokio::sync::mpsc::Sender<Bytes>>,
    pre_wait: Option<Duration>,
    budget: RouteBudget,
    probe_guard: ProbeGuardArg,
    ambiguous: Option<Arc<Mutex<AmbiguousDeliveryState>>>,
    client_flag: ClientStreamFlag,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = AttemptOutcome> + Send + 'a>> {
    // Тип future стёрт намеренно: цикл попыток может вернуть SSE keep-alive,
    // который внутри себя снова запускает цикл. Конкретные типы future в такой
    // рекурсии зацикливаются, а `BoxFuture` их разрывает — и при этом честно
    // требует `Send`, потому что внутренний цикл живёт в tokio::spawn.
    //
    // Проба (если есть) живёт ВНУТРИ inner одной переменной и settled'ится
    // там же по ФАКТУ HTTP-ответа/транспортного отказа. Wrapper в outer
    // только страхует: если inner вышел без обращения к апстриму, проба
    // освобождается без settle (Drop/release).
    Box::pin(async move {
        let ambiguous = ambiguous
            .unwrap_or_else(|| Arc::new(Mutex::new(AmbiguousDeliveryState::default())));
        // Комбо релеев: каждый слот — отдельный кандидат. Провайдер-клон
        // привязывается к ОДНОМУ слоту, поэтому цикл попыток/классификации
        // работает так же, как для одиночного слота (маршрут, health,
        // заголовки воркера). Переход на следующий слот — только по отказу
        // канала (`relay_switchable`), обычные 4xx/5xx/429 слот не меняют.
        let chain: Option<(String, Vec<(String, String)>, Vec<String>)> =
            match crate::upstream::provider_relay_slots(&provider, config) {
                Ok(Some((slots, Some(combo_name)))) if !slots.is_empty() => {
                    let mut filtered: Vec<(String, String)> = Vec::new();
                    let mut invalid: Vec<String> = Vec::new();
                    for slot in slots {
                        match crate::upstream::validate_relay_slot(slot) {
                            Ok(()) => filtered.push((
                                slot.id.clone(),
                                crate::route_health::route_key_for_slot(slot),
                            )),
                            Err(e) => {
                                state.events().warn(format!(
                                    "комбо релеев «{combo_name}»: слот «{}» пропущен — негодная конфигурация: {e}",
                                    slot.id
                                ));
                                invalid.push(format!("«{}»: негодная конфигурация — {e}", slot.id));
                            }
                        }
                    }
                    if filtered.is_empty() {
                        let detail = format!(
                            "Комбо релеев «{combo_name}»: ни один слот не годен — {}",
                            invalid.join("; ")
                        );
                        return AttemptOutcome::broken(openai_error(
                            StatusCode::BAD_GATEWAY,
                            detail,
                            "configuration_error",
                        ));
                    }
                    Some((combo_name.to_string(), filtered, invalid))
                }
                _ => None,
            };
        let Some((combo_name, chain, mut reasons)) = chain else {
            return route_provider_inner(
                state,
                headers,
                payload,
                shape,
                config,
                provider,
                upstream_model,
                allowed_keys,
                requested_model,
                attempts_used,
                wait_notify,
                pre_wait,
                budget,
                probe_guard,
                false,
                None,
                1,
                ambiguous.clone(),
                client_flag.clone(),
            )
            .await
            .outcome;
        };
        let total = chain.len();
        let in_relay_chain = total > 1;
        // Внешний guard для комбо не нужен: здоровье ведётся по каждому слоту.
        if let Some(g) = probe_guard {
            g.release();
        }
        let mut last_fail: Option<AttemptOutcome> = None;
        let mut last_deferred: Option<DeferredFailure> = None;
        let mut all_transport = true;
        let mut ambiguous_stop = false;
        for (i, (slot_id, route_key)) in chain.iter().enumerate() {
            if i > 0 {
                let skipped: Vec<String> = chain[i..]
                    .iter()
                    .map(|(id, _)| format!("«{id}»"))
                    .collect();
                if state.is_draining() {
                    let msg = format!(
                        "слоты {} не вызываются: шлюз останавливается (осталось бюджета {})",
                        skipped.join(", "),
                        budget
                            .deadline()
                            .map(|d| human_duration(d.saturating_duration_since(Instant::now())))
                            .unwrap_or_else(|| "без лимита".to_string())
                    );
                    state
                        .events()
                        .warn(format!("комбо релеев «{combo_name}»: {msg}"));
                    reasons.push(msg);
                    break;
                }
                if budget.deadline().is_some_and(|d| Instant::now() >= d) {
                    let msg = format!(
                        "слоты {} не вызываются: исчерпан бюджет перехода (осталось бюджета 0 с)",
                        skipped.join(", ")
                    );
                    state
                        .events()
                        .warn(format!("комбо релеев «{combo_name}»: {msg}"));
                    reasons.push(msg);
                    break;
                }
            }
            // Сколько слотов от текущего до конца ещё допущены к попытке
            // (`ProbePermit::Allowed`), включая текущий. Считаем ДО
            // `try_acquire_route`: он временно помечает текущий слот как
            // пробуемый, и permit для него стал бы Probing.
            let remaining_relay_slots = chain[i..]
                .iter()
                .filter(|(_, rk)| {
                    matches!(
                        state.route_health().probe_permit(rk),
                        crate::route_health::ProbePermit::Allowed
                    )
                })
                .count()
                .max(1);
            let slot_guard = match state.route_health().try_acquire_route(route_key) {
                crate::route_health::RoutePick::Ready(g) => g,
                crate::route_health::RoutePick::Degraded { remaining, reason } => {
                    let why = format!("маршрут «{route_key}» деградировал: {reason}");
                    state.events().warn(format!(
                        "комбо релеев «{}»: слот «{}» ({}/{}) пропущен — {} (пауза {})",
                        combo_name,
                        slot_id,
                        i + 1,
                        total,
                        why,
                        human_duration(remaining)
                    ));
                    reasons.push(format!(
                        "«{slot_id}»: {} (пауза {})",
                        why,
                        human_duration(remaining)
                    ));
                    continue;
                }
            };
            let mut slot_provider = provider.clone();
            slot_provider.relay_id = Some(slot_id.clone());
            // Живая отметка «шаг N сейчас работает» для карточки комбо релеев.
            // Тот же трекер, что у комбо моделей (SSOT): гард живёт до конца
            // попытки, при финальном ответе переезжает в тело стрима.
            let relay_guard = state.relay_activity().begin_arc(
                &combo_name,
                crate::comboactivity::RelaySlotRef {
                    slot_id: slot_id.clone(),
                    position: i + 1,
                },
            );
            let InnerOutcome {
                outcome,
                deferred_failure,
            } = route_provider_inner(
                state,
                headers,
                payload,
                shape,
                config,
                slot_provider,
                upstream_model.clone(),
                allowed_keys,
                requested_model,
                attempts_used,
                wait_notify.clone(),
                pre_wait,
                budget,
                slot_guard,
                in_relay_chain,
                Some(combo_name.as_str()),
                remaining_relay_slots,
                ambiguous.clone(),
                client_flag.clone(),
            )
            .await;
            if matches!(
                outcome.relay_switch,
                RelaySwitch::No | RelaySwitch::AmbiguousFailFast
            ) {
                if outcome.relay_switch == RelaySwitch::AmbiguousFailFast && i + 1 < total {
                    // P0, R73: повтор запрещён (fail_fast/бюджет/тяжёлое тело) —
                    // обещания «следующий слот возьмёт другой ключ» быть не
                    // должно, честно пишем, какие слоты не вызываются.
                    let skipped: Vec<String> = chain[i + 1..]
                        .iter()
                        .map(|(id, _)| format!("«{id}»"))
                        .collect();
                    let left = budget
                        .deadline()
                        .map(|d| human_duration(d.saturating_duration_since(Instant::now())))
                        .unwrap_or_else(|| "без лимита".to_string());
                    state.events().warn(format!(
                        "комбо релеев «{combo_name}»: слот «{slot_id}» — неоднозначная доставка, повтор запрещён; слоты {} не вызываются (осталось бюджета {})",
                        skipped.join(", "),
                        left
                    ));
                }
                // Финальный ответ этого слота: «последним ответил» пишем в той
                // же воронке, что и у комбо моделей, а гард держим до последнего
                // байта — иначе «сейчас работает» погасло бы на первом чанке.
                // Отложенные метрики прошлых слотов НЕ пишем: запрос не провален
                // цепочкой, финальный ответ (успех или ошибка провайдера) не
                // должен пачкать метрики модели чужими отказами канала.
                if outcome.kind == AttemptKind::Final {
                    // P0, R73: fail-fast 504 — это провал цепочки, а не ответ
                    // слота: отложенная метрика обязана записаться здесь, иначе
                    // отказ исчезнет из счётчиков (умолчание запрещено).
                    if outcome.relay_switch == RelaySwitch::AmbiguousFailFast {
                        if let Some(df) = deferred_failure {
                            df.record();
                        }
                    }
                    if matches!(outcome.verdict, MemberVerdict::Served) {
                        state.relay_activity().note_served(
                            &combo_name,
                            crate::comboactivity::RelaySlotRef {
                                slot_id: slot_id.clone(),
                                position: i + 1,
                            },
                        );
                    }
                    // Гард переезжает в тело ответа, сам исход сохраняет вид
                    // и вердикт: обёртка не меняет решение связки.
                    let AttemptOutcome {
                        kind,
                        verdict,
                        response,
                        relay_switch,
                        switch_reason,
                    } = outcome;
                    return AttemptOutcome {
                        kind,
                        verdict,
                        response: relay_guard.attach_to(response),
                        relay_switch,
                        switch_reason,
                    };
                }
                return outcome;
            }
            let mut stop_ambiguous = false;
            if outcome.relay_switch == RelaySwitch::AmbiguousDelivery {
                let has_next_slot = i + 1 < total;
                if has_next_slot
                    && has_other_eligible_key(
                        state,
                        &provider,
                        allowed_keys,
                        &upstream_model,
                        &ambiguous,
                    )
                {
                    state.events().warn(format!(
                        "провайдер «{}»: доставка предыдущей попытки неоднозначна — есть запасной ключ, следующий слот возьмёт другой ключ (глобального кулдауна нет)",
                        provider.id
                    ));
                } else if has_next_slot
                    && lock_ambiguous(&ambiguous).allow_same_key_retry(&provider.id)
                {
                    state.events().warn(format!(
                        "провайдер «{}»: доставка предыдущей попытки неоднозначна; запасного ключа нет — делаем единственную повторную попытку на следующем слоте (возможен 429)",
                        provider.id
                    ));
                } else {
                    stop_ambiguous = true;
                }
            }
            let (class, summary) = match outcome.verdict {
                MemberVerdict::Failed { class, .. } => {
                    (class, outcome.switch_reason.unwrap_or(class.label()))
                }
                _ => (
                    MemberFailure::ProviderTransient,
                    outcome.switch_reason.unwrap_or("отказ канала"),
                ),
            };
            if class != MemberFailure::Transport {
                all_transport = false;
            }
            reasons.push(format!("«{slot_id}»: {}", summary));
            last_fail = Some(outcome);
            if deferred_failure.is_some() {
                last_deferred = deferred_failure;
            }
            if stop_ambiguous {
                ambiguous_stop = true;
                break;
            }
            if i + 1 >= total {
                break;
            }
            let skipped: Vec<String> = chain[i + 1..]
                .iter()
                .map(|(id, _)| format!("«{id}»"))
                .collect();
            if state.is_draining() {
                let msg = format!(
                    "слот «{slot_id}» недоступен ({summary}) — идёт мягкое обновление шлюза, слоты {} не вызываются (осталось бюджета {})",
                    skipped.join(", "),
                    budget
                        .deadline()
                        .map(|d| human_duration(d.saturating_duration_since(Instant::now())))
                        .unwrap_or_else(|| "без лимита".to_string())
                );
                state
                    .events()
                    .warn(format!("комбо релеев «{combo_name}»: {msg}"));
                reasons.push(msg);
                break;
            }
            if budget.deadline().is_some_and(|d| Instant::now() >= d) {
                let msg = format!(
                    "слот «{slot_id}» недоступен ({summary}) — исчерпан бюджет перехода (осталось бюджета 0 с), слоты {} не вызываются",
                    skipped.join(", ")
                );
                state
                    .events()
                    .warn(format!("комбо релеев «{combo_name}»: {msg}"));
                reasons.push(msg);
                break;
            }
            let next_allowed = chain[i + 1..]
                .iter()
                .find(|(_, rk)| {
                    matches!(
                        state.route_health().probe_permit(rk),
                        crate::route_health::ProbePermit::Allowed
                    )
                })
                .map(|(id, _)| id);
            if let Some(next_id) = next_allowed {
                let left = budget
                    .deadline()
                    .map(|d| human_duration(d.saturating_duration_since(Instant::now())))
                    .unwrap_or_else(|| "без лимита".to_string());
                state.events().warn(format!(
                    "комбо релеев «{}»: слот «{}» ({}/{}) недоступен ({}) — переходим к следующему слоту «{}» (осталось бюджета {})",
                    combo_name,
                    slot_id,
                    i + 1,
                    total,
                    summary,
                    next_id,
                    left
                ));
            }
        }
        // Все слоты исчерпаны/пропущены: отложенная метрика отказа канала
        // пишется ровно один раз — только на окончательном провале цепочки.
        if let Some(deferred) = last_deferred.take() {
            deferred.record();
        }
        state.events().warn(format!(
            "комбо релеев «{combo_name}»: все слоты недоступны — {}",
            if reasons.is_empty() {
                "нет живых слотов".to_string()
            } else {
                reasons.join("; ")
            }
        ));
        if let Some(mut outcome) = last_fail {
            if ambiguous_stop {
                // Доставка неоднозначна и запасного ключа/слота больше нет:
                // честно отдаём 504 request_timeout, не подменяя синтетическим 502.
                return outcome;
            }
            if budget.in_combo() {
                // Все попытки упали до HTTP — честный Transport; смешанные
                // причины (RelayDown/CdnBlocked/upstream fetch) — ProviderTransient.
                let class = if all_transport && !reasons.is_empty() {
                    MemberFailure::Transport
                } else {
                    MemberFailure::ProviderTransient
                };
                match outcome.verdict {
                    MemberVerdict::Failed { class: c, .. } if c == class => {}
                    _ => {
                        outcome = AttemptOutcome::exhausted_by(class, outcome.into_response());
                    }
                }
                return outcome;
            }
            let detail = format!(
                "Комбо релеев «{}»: все слоты недоступны — {}",
                combo_name,
                if reasons.is_empty() {
                    "нет живых слотов".to_string()
                } else {
                    reasons.join("; ")
                }
            );
            return AttemptOutcome::exhausted(openai_error(
                StatusCode::BAD_GATEWAY,
                detail,
                "upstream_connection_error",
            ));
        }
        let detail = format!(
            "Комбо релеев «{}»: ни один слот не доступен сейчас — {}",
            combo_name,
            if reasons.is_empty() {
                "все слоты на паузе".to_string()
            } else {
                reasons.join("; ")
            }
        );
        let resp = openai_error(
            StatusCode::BAD_GATEWAY,
            detail,
            "upstream_connection_error",
        );
        if budget.in_combo() {
            AttemptOutcome::skipped(resp)
        } else {
            AttemptOutcome::exhausted(resp)
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn route_provider_inner(
    state: &AppState,
    headers: &HeaderMap,
    payload: &serde_json::Value,
    shape: &RequestShape,
    config: &GatewayConfig,
    provider: ProviderConfig,
    upstream_model: String,
    allowed_keys: Option<&[String]>,
    requested_model: &str,
    attempts_used: usize,
    wait_notify: Option<tokio::sync::mpsc::Sender<Bytes>>,
    pre_wait: Option<Duration>,
    budget: RouteBudget,
    probe_guard: ProbeGuardArg,
    in_relay_chain: bool,
    relay_combo_name: Option<&str>,
    remaining_relay_slots: usize,
    ambiguous: Arc<Mutex<AmbiguousDeliveryState>>,
    client_flag: ClientStreamFlag,
) -> InnerOutcome {
    let mut deferred_failure = None;
    let outcome = route_provider_inner_impl(
        state,
        headers,
        payload,
        shape,
        config,
        provider,
        upstream_model,
        allowed_keys,
        requested_model,
        attempts_used,
        wait_notify,
        pre_wait,
        budget,
        probe_guard,
        in_relay_chain,
        relay_combo_name,
        remaining_relay_slots,
        &mut deferred_failure,
        ambiguous,
        client_flag,
    )
    .await;
    InnerOutcome {
        outcome,
        deferred_failure,
    }
}

#[allow(clippy::too_many_arguments)]
async fn route_provider_inner_impl(
    state: &AppState,
    headers: &HeaderMap,
    payload: &serde_json::Value,
    shape: &RequestShape,
    config: &GatewayConfig,
    provider: ProviderConfig,
    upstream_model: String,
    allowed_keys: Option<&[String]>,
    requested_model: &str,
    attempts_used: usize,
    wait_notify: Option<tokio::sync::mpsc::Sender<Bytes>>,
    pre_wait: Option<Duration>,
    budget: RouteBudget,
    probe_guard: ProbeGuardArg,
    in_relay_chain: bool,
    relay_combo_name: Option<&str>,
    remaining_relay_slots: usize,
    deferred_failure: &mut Option<DeferredFailure>,
    ambiguous: Arc<Mutex<AmbiguousDeliveryState>>,
    client_flag: ClientStreamFlag,
) -> AttemptOutcome {
    let adapter = match crate::protocol::adapter_for(provider.protocol) {
        Ok(a) => a,
        // Конфигурация этого провайдера сломана (нет URL релея, сломан
        // маршрут) — запрос ни при чём: другой участник связки может быть
        // настроен верно. У одиночного провайдера Broken — просто ответ.
        Err(e) => {
            return AttemptOutcome::broken(openai_error(
                StatusCode::BAD_GATEWAY,
                e,
                "configuration_error",
            ))
        }
    };

    // Размерный лимит участника (E3, 09.12.2026) здесь больше **не** проверяется:
    // пропуск по `rejected_above` — решение о ЦЕПОЧКЕ («есть куда идти?»), а не
    // об участнике, поэтому оно живёт в `route_user_combo` рядом с проверкой
    // карантина (ТЗ спеца 09.12.2026, Q3+Q7). `route_provider` не знает своей
    // позиции вовсе: на последней позиции синтетика «переходим к следующему»
    // подменила бы клиенту реальный `413`.

    // ── Кандидаты ────────────────────────────────────────────────────────────
    // API-ключи: ротация с кулдаунами (прежнее поведение). OAuth и «без ключа»:
    // один фиксированный credential, ротации нет. У keyless он пустой, и
    // адаптер не ставит заголовок Authorization вовсе.
    let provider_id = provider.id.clone();
    // Маршрут этого провайдера одним ключом — единый с TokenHarborPacer и
    // связкой (прокси-спека → `proxy:<describe>`, релей → `relay:<id>`).
    // Транспортный отказ до HTTP идёт сюда, а не в карантин участника:
    // общий SOCKS мёртв для всех, и штрафовать каждого участника по отдельности
    // до 300 с — каскад инцидента A (ТЗ спеца, RouteHealth).
    let route_key = crate::route_health::route_key_for_provider(&provider, config);
    // Half-open проба Degraded-маршрута (только связка): живёт одной переменной
    // `probe_guard` до конца попытки. HTTP-ответ settled'ит её как оживление,
    // транспортный отказ — как продление паузы; любой иной выход (ранний
    // return, keep-alive проксирует её дальше) — RAII-Drop освободит пробу.
    let mut probe_guard = probe_guard;
    let fixed_credential: Option<(String, String)> = match &provider.auth {
        cloud_routers_core::protocol::ProviderAuth::ApiKeys => None,
        cloud_routers_core::protocol::ProviderAuth::None => {
            Some(("keyless".to_string(), String::new()))
        }
        cloud_routers_core::protocol::ProviderAuth::OAuth { .. } => {
            match credential_for(&state, &provider).await {
                Ok(c) => Some(("oauth".to_string(), c)),
                Err(e) => {
                    return AttemptOutcome::skipped(openai_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        e,
                        "insufficient_quota",
                    ))
                }
            }
        }
    };
    // Кандидаты больше не вычисляются заранее: fill-first выбирает ключ на
    // каждой итерации (активный, если жив; иначе первый здоровый). Это
    // единственный способ не потерять прогретый prompt-cache и не перебрать
    // все ключи при общем сбое провайдера.
    let has_eligible = fixed_credential.is_some()
        || provider.keys.iter().any(|k| {
            k.is_active
                && !k.key.trim().is_empty()
                && match allowed_keys {
                    Some(ids) => ids.iter().any(|id| id == &k.id),
                    None => true,
                }
        });
    if !has_eligible {
        let total = provider.keys.len();
        let active = provider.keys.iter().filter(|k| k.is_active).count();
        let reason = match allowed_keys {
            Some(ids) => format!(
                "У участника «{}» связки «{}» нет доступных ключей: разрешённые [{}], неактивны или в кулдауне. У провайдера всего {}, включено {}.",
                provider_id,
                requested_model,
                if ids.is_empty() { "список пуст".to_string() } else { ids.join(", ") },
                total,
                active
            ),
            None => format!(
                "У провайдера «{}» нет доступных ключей (всего {}, включено {}). Добавьте ключ или включите его в настройках шлюза.",
                provider_id, total, active
            ),
        };
        return AttemptOutcome::skipped(openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            reason,
            "insufficient_quota",
        ));
    }

    let stream_requested = payload
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let max_attempts = config.retry.max_attempts.max(1) as usize;
    let mut attempts_used = attempts_used;
    let mut last: Option<Response> = None;
    // Последний отказ провайдера в текстовом виде: нужен для раннего отказа
    // клиенту, когда ждать бессмысленно (тело ответа уже израсходовано).
    let mut last_detail: Option<String> = None;
    // `Retry-After` последнего отказа — срок провайдера как есть. В кулдаун
    // ключа он входит с потолком класса, а клиенту отдаётся без обрезки.
    let mut last_retry_after: Option<Duration> = None;
    let mut attempted: Vec<String> = Vec::new();
    // Тело запроса в дамп — один раз на запрос (первая попытка): между
    // попытками ключей тело не меняется, дублирование сделало бы файл враньём.
    let mut request_dumped = false;
    // Два подряд ProviderTransient = плохо провайдеру: не перебираем k3..kN,
    // уходим в паузу внутри ЭТОГО запроса (вердикт эксперта Q4: глобального
    // `provider_until` больше нет — ошибка одного запроса не блокирует другие).
    let mut provider_transient_streak: u32 = 0;
    let mut provider_backoff: Option<std::time::Instant> = None;
    // Два РАЗНЫХ ключа подряд с неподсказанным `429 quota_exceeded` в одном
    // запросе = общий сбой апстрима/релея, а не вымершие аккаунты (ТЗ спеца
    // 10.12.2026): остальные ключи пула не жжём, останавливаем перебор.
    let mut unhinted_quota_streak: u32 = 0;
    // Повторы одной и той же модели после `model_unavailable` (см.
    // `MODEL_UNAVAILABLE_RETRIES`). Счётчик локальный: следующий запрос клиента
    // начинает с нуля и не наследует чужие отказы.
    let mut model_unavailable_retries: u32 = 0;
    // Таргетный повтор после `400 Reasoning is mandatory` (P5, 09.12.2026):
    // один раз снимаем отключающие thinking-флаги и отправляем тот же запрос
    // заново. `stripped_payload` — клон, который уходит апстриму после этого;
    // исходный `payload` не трогаем (нужен дампу, сессии и другим участникам).
    let mut reasoning_retried = false;
    // Таргетный повтор после `400 Unsupported parameter(s): …` (sandbase,
    // 22.12.2026): провайдер сам называет поля, которые не принимает, —
    // снимаем их и повторяем; без этого sandbase просто выпадал из связки.
    let mut unsupported_param_retries: u32 = 0;
    let mut stripped_payload: Option<serde_json::Value> = None;
    // P11: лог снятия известных неподдерживаемых полей — один раз за запрос,
    // а не на каждой попытке/ключе.
    let mut param_cache_strip_logged = false;
    // Ожидание, отсчитанное ПЕРЕД текущей попыткой. Попадает в запись метрики:
    // без него провайдер, пять раз поспавший по 60 с, выглядел бы быстрым —
    // ретраи сделали бы его скорость бесплатной.
    let mut current_wait_ms: u64 = pre_wait.map(|w| w.as_millis() as u64).unwrap_or(0);

    // Ожидание, назначенное внешним keep-alive-контуром: клиент уже получил
    // 200 и комментарии, здесь надо реально выспаться перед первой попыткой.
    if let Some(wait) = pre_wait {
        if !wait.is_zero() {
            // Пауза не может выйти за бюджет failover: клиент уже получил
            // 200 keep-alive, и «ещё 120 секунд» сверх бюджета — это тот же
            // четырнадцатиминутный вызов, только другим путём.
            let Some(wait) = budget.clamp_wait(wait) else {
                state.events().warn(format!(
                    "запрос {}: бюджет failover {} с исчерпан до возобновления ретраев — отдаём ошибку",
                    requested_model, config.retry.max_total_secs
                ));
                return AttemptOutcome::skipped(openai_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!(
                        "Запрос «{}» не уложился в бюджет failover {} с",
                        requested_model, config.retry.max_total_secs
                    ),
                    "request_timeout",
                ));
            };
            current_wait_ms = wait.as_millis() as u64;
            state.events().warn(format!(
                "запрос {}: пауза {} с перед возобновлением ретраев (попытка {}/{})",
                requested_model,
                wait.as_secs().max(1),
                attempts_used + 1,
                max_attempts
            ));
            // Мягкое обновление: пауза перед ретраем — не «текущий запрос»,
            // не спим и не держим inflight.
            if state.is_draining() {
                state.events().warn(format!(
                    "запрос {}: мягкое обновление — пауза перед ретраем отменена",
                    requested_model
                ));
                return AttemptOutcome::skipped(draining_response());
            }
            match sleep_with_notify(
                wait,
                wait_notify.as_ref(),
                attempts_used + 1,
                max_attempts,
                || state.is_draining(),
            )
            .await
            {
                WaitOutcome::Elapsed => {}
                WaitOutcome::ClientGone => {
                    return AttemptOutcome::skipped(cancelled_response(requested_model))
                }
                WaitOutcome::Draining => {
                    state.events().warn(format!(
                        "запрос {}: мягкое обновление — пауза перед ретраем отменена",
                        requested_model
                    ));
                    return AttemptOutcome::skipped(draining_response());
                }
            }
        }
    }
    let session = session_key(headers, payload, requested_model);

    loop {
        if attempts_used >= max_attempts {
            state.events().warn(format!(
                "запрос {}: достигнут лимит попыток {}/{} — отдаём последнюю ошибку",
                requested_model, attempts_used, max_attempts
            ));
            break;
        }
        // ── Мягкое обновление: ретраи и переходы по связке не начинаем ────
        // Drain разрешает только УЖЕ текущий запрос к LLM доработать. Ретрай
        // (новый запрос к апстриму) и переход на следующего участника — это
        // не «текущий запрос», поэтому при drain не выполняются: клиент
        // получает последнюю ошибку, `inflight` падает за секунды, обновление
        // проходит без ручного «Стоп» в чате.
        if attempts_used > 0 && state.is_draining() {
            state.events().warn(format!(
                "запрос {}: идёт мягкое обновление шлюза — ретрай {}/{} не начинаем, отдаём последнюю ошибку",
                requested_model,
                attempts_used + 1,
                max_attempts
            ));
            break;
        }
        // Дедлайн — бюджет фазы failover связки; проверяется ДО выбора ключа:
        // после его исчерпания новая попытка участника не начинается, связка
        // переходит к следующему (а последний не вызывается — отдаётся
        // последняя ошибка). Дедлайна нет только у единственного пути
        // (`RouteBudget::sole()`, не связка) — его границы: `max_attempts` и
        // отмена клиентом, а не таймер.
        if let Some(remaining) = budget.remaining() {
            if remaining.is_zero() {
                // У связки исчерпан бюджет failover — отдаём последнюю ошибку
                // участника. У одиночного пути кончился потолок ожидания:
                // повторять нечем, честный таймаут вместо «вечного ожидания»
                // (F1). Начатая генерация сюда не доходит — проверка между
                // попытками.
                if !budget.in_combo() {
                    state.events().warn(format!(
                        "запрос {}: {} с ожидания без ответа — предел одиночного пути исчерпан",
                        requested_model, config.retry.sole_max_total_secs
                    ));
                    return AttemptOutcome::settled(sole_timeout(
                        requested_model,
                        config.retry.sole_max_total_secs,
                    ));
                }
                state.events().warn(format!(
                    "запрос {}: бюджет failover {} с исчерпан — отдаём последнюю ошибку",
                    requested_model, config.retry.max_total_secs
                ));
                break;
            }
        }

        // ── Общий backoff провайдера в рамкам ЭТОГО запроса ──────────────
        // После двух transient-отказов подряд внутри текущего запроса не
        // перебираем k3..kN, а ждём. Решение живёт только в этом вызове:
        // глобальный `provider_until` блокировал параллельные запросы по
        // чужой ошибке (вердикт эксперта Q4).
        if let Some(until) = provider_backoff {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                provider_backoff = None;
            } else {
                let wait = retry_wait(
                    attempts_used + 1,
                    &config.retry,
                    Some(remaining),
                    state.rotation().next_seed(),
                );
                if wait.is_zero() {
                    provider_backoff = None;
                } else if budget.in_combo() {
                    // Не ждём чужой backoff внутри связки: transient-отказ — это
                    // отказ ПРОВАЙДЕРА, а не ключа, и пауза 15→120 с здесь ничего
                    // не решает. Участник связки честно сообщает свой класс
                    // отказа, а «идти дальше или отдать последнюю ошибку» решает
                    // `route_user_combo` (ТЗ спеца 09.12.2026: позиции равны).
                    state.events().warn(format!(
                        "провайдер «{}»: внутри запроса backoff {} с, но запрос идёт по связке — не ждём, отдаём класс отказа участника",
                        provider_id,
                        wait.as_secs().max(1),
                    ));
                    return AttemptOutcome::exhausted_by(
                        MemberFailure::ProviderTransient,
                        last.unwrap_or_else(|| {
                            openai_error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                format!(
                                    "Провайдер «{}» дважды подряд ответил transient-отказом",
                                    provider_id
                                ),
                                "insufficient_quota",
                            )
                        }),
                    );
                } else {
                    let Some(wait) = budget.clamp_wait(wait) else {
                        if !budget.in_combo() {
                            return AttemptOutcome::settled(sole_timeout(
                                requested_model,
                                config.retry.sole_max_total_secs,
                            ));
                        }
                        state.events().warn(format!(
                            "запрос {}: бюджет failover {} с исчерпан на backoff провайдера «{}»",
                            requested_model, config.retry.max_total_secs, provider_id
                        ));
                        break;
                    };
                    state.events().warn(format!(
                        "провайдер «{}»: два transient-отказа подряд — пауза {} с, ключи не трогаем",
                        provider_id,
                        wait.as_secs().max(1)
                    ));
                    // Мягкое обновление: ожидание — это ретрай, а не «текущий
                    // запрос». Не спим (в т.ч. не уходим в 200 keep-alive,
                    // который держал бы inflight минутами).
                    if state.is_draining() {
                        state.events().warn(format!(
                            "запрос {}: мягкое обновление — пауза провайдера «{}» отменена, отдаём последнюю ошибку",
                            requested_model, provider_id
                        ));
                        break;
                    }
                    if stream_requested && wait_notify.is_none() && !budget.in_combo() {
                        // Keep-alive — только у ЕДИНСТВЕННОГО пути: там клиенту
                        // нечем заменить исход, и 200 «ждём» честен. Участнику
                        // связки он запрещён: 200 подменяет исход участника,
                        // связка считает его финальным и не переходит дальше,
                        // а клиент ждёт до `max_attempts` (см. `in_combo`).
                        return keepalive_retry_response(
                            state,
                            headers,
                            payload,
                            shape,
                            config,
                            provider,
                            upstream_model,
                            allowed_keys,
                            requested_model,
                            attempts_used,
                            wait,
                            max_attempts,
                            budget,
                            probe_guard,
                            ambiguous.clone(),
                            client_flag.clone(),
                        )
                        .await;
                    }
                    match sleep_with_notify(
                        wait,
                        wait_notify.as_ref(),
                        attempts_used + 1,
                        max_attempts,
                        || state.is_draining(),
                    )
                    .await
                    {
                        WaitOutcome::Elapsed => {}
                        WaitOutcome::ClientGone => {
                            return AttemptOutcome::exhausted(cancelled_response(requested_model))
                        }
                        WaitOutcome::Draining => {
                            return AttemptOutcome::exhausted(draining_response())
                        }
                    }
                    current_wait_ms = wait.as_millis() as u64;
                    attempts_used += 1;
                    provider_transient_streak = 0;
                    provider_backoff = None;
                    continue;
                }
            }
        }

        // ── Выбор ключа ──────────────────────────────────────────────────
        let (key_id, api_key) = if provider_transient_streak >= 2 {
            // Общий сбой провайдера внутри текущего запроса: фиксируем
            // локальную паузу и уходим на её ожидание в начало цикла.
            let min_cd = state.rotation().min_cooldown_remaining_for(
                &provider_id,
                &provider.keys,
                allowed_keys,
                Some(&upstream_model),
            );
            // `Retry-After` апстрима — нижняя граница паузы (ТЗ спеца
            // 19.12.2026): для `ProviderTransient` кулдаун ключа в
            // `KeyRotation` не пишется, поэтому `min_cd` здесь всегда был
            // `None`, и срок провайдера терялся. Берём максимум обоих.
            let min_cd = match (min_cd, last_retry_after) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let wait = retry_wait(
                attempts_used + 1,
                &config.retry,
                min_cd,
                state.rotation().next_seed(),
            );
            if wait.is_zero() {
                provider_transient_streak = 0;
                continue;
            }
            provider_backoff = Some(std::time::Instant::now() + wait);
            if budget.in_combo() {
                // Пауза остаётся в силе для одиночных запросов этого вызова,
                // но связке ждать незачем: участник сообщает свой класс отказа,
                // решение «дальше» — за `route_user_combo`.
                state.events().warn(format!(
                    "провайдер «{}»: два transient-отказа подряд — пауза {} с, но запрос идёт по связке — не ждём, отдаём класс отказа участника",
                    provider_id,
                    wait.as_secs().max(1)
                ));
                return AttemptOutcome::exhausted_by(
                    MemberFailure::ProviderTransient,
                    last.unwrap_or_else(|| {
                        openai_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            format!(
                                "Провайдер «{}» дважды подряд ответил transient-отказом",
                                provider_id
                            ),
                            "insufficient_quota",
                        )
                    }),
                );
            }
            state.events().warn(format!(
                "провайдер «{}»: два transient-отказа подряд — пауза {} с, остальные ключи не перебираем",
                provider_id,
                wait.as_secs().max(1)
            ));
            provider_transient_streak = 0;
            continue;
        } else if let Some((label, cred)) = fixed_credential.as_ref() {
            // OAuth или публичный API без ключа: ротации нет, но
            // transient-отказ (503/занятость/обрыв) лечится повтором того же
            // credential — это единственный доступный способ. Нетранзиентные
            // классы (400, мёртвый ключ) выходят из цикла раньше, поэтому
            // ориентир здесь — streak: он держится только после transient.
            if attempts_used > 0 && provider_transient_streak == 0 {
                break;
            }
            (label.clone(), cred.clone())
        } else {
            // Локальный фильтр неоднозначных доставок этого запроса. Если
            // запасного ключа не было и уже разрешён один аварийный повтор —
            // keys_for_attempt вернёт именно последний неоднозначный ключ.
            let keys_for_pick = keys_for_attempt(&provider_id, &provider.keys, &ambiguous);
            if keys_for_pick.is_empty() {
                let response = last.unwrap_or_else(|| {
                    openai_error(
                        StatusCode::GATEWAY_TIMEOUT,
                        format!(
                            "Провайдер «{}»: доставка предыдущих попыток неоднозначна, других пригодных ключей нет — повтор отменён",
                            provider_id
                        ),
                        "request_timeout",
                    )
                });
                return if attempted.is_empty() {
                    AttemptOutcome::skipped(response)
                } else {
                    AttemptOutcome::exhausted(response)
                };
            }
            match state.rotation().pick_key_for(
                &provider_id,
                &keys_for_pick,
                allowed_keys,
                Some(&upstream_model),
                provider.key_mode,
                Some(&session),
            ) {
                Some(id) => {
                    let Some(key) = keys_for_pick.iter().find(|k| k.id == id) else {
                        continue;
                    };
                    (key.id.clone(), key.key.clone())
                }
                None => {
                    // Все подходящие ключи спят. Если причина — мёртвый
                    // ключ/квота, ждать бессмысленно: сразу честная ошибка.
                    if state.rotation().all_keys_terminal_for(
                        &provider_id,
                        &keys_for_pick,
                        allowed_keys,
                        Some(&upstream_model),
                    ) {
                        // Точный уровень и причина (ТЗ спеца 19.12.2026, этап 4):
                        // мёртвые ключи — ERROR (нужен человек), квота/кулдаун —
                        // WARN (пройдёт само). Причину даёт тот же SSOT
                        // `key_status`, что и решение о терминальности.
                        match state.rotation().probe_member_keys(
                            &provider_id,
                            &keys_for_pick,
                            allowed_keys,
                            Some(&upstream_model),
                        ) {
                            MemberKeysStatus::AllCooling {
                                kind: Some(FailureKind::KeyDead),
                                ..
                            } => {
                                state.events().error(format!(
                                    "провайдер «{}»: все ключи мертвы (401/403) для модели «{}» — без повторов",
                                    provider_id, upstream_model
                                ));
                            }
                            MemberKeysStatus::AllCooling { kind, .. } => {
                                let reason = match kind {
                                    Some(FailureKind::KeyExhausted) => "квота ключей исчерпана",
                                    Some(FailureKind::ModelQuotaExhausted) => {
                                        "модель в квотном кулдауне"
                                    }
                                    Some(FailureKind::QuotaExceededUnhinted) => {
                                        "мягкий лимит quota_exceeded"
                                    }
                                    Some(FailureKind::KeyRateLimit) => "лимит RPM/TPM",
                                    _ => "кулдаун",
                                };
                                state.events().warn(format!(
                                    "провайдер «{}»: все ключи в кулдауне ({}) для модели «{}» — без повторов",
                                    provider_id, reason, upstream_model
                                ));
                            }
                            _ => {
                                state.events().warn(format!(
                                    "провайдер «{}»: нет подходящих ключей для модели «{}» — без повторов",
                                    provider_id, upstream_model
                                ));
                            }
                        }
                        let response = last.unwrap_or_else(|| {
                            openai_error(
                                StatusCode::PAYMENT_REQUIRED,
                                format!(
                                    "У провайдера «{}» все ключи мертвы или исчерпали квоту для модели «{}»",
                                    provider_id, upstream_model
                                ),
                                "insufficient_quota",
                            )
                        });
                        // Баг №1 ТЗ спеца 10.12.2026: если в ЭТОМ вызове к
                        // апстриму не ходили (все ключи уже спали до запроса),
                        // это не отказ участника, а пропуск. `exhausted_by`
                        // помечал позицию «испробованной», перетирал ошибку
                        // предыдущего участника синтетикой 402 и накручивал
                        // карантин MemberHealth без единой новой ошибки.
                        // ТЗ спеца 19.12.2026 (этап 3): таймер карантина
                        // `KeysExhausted` (300 с ×2, потолок 30 мин) рассинхронен
                        // с кулдауном KeyRotation (6 ч) — SSOT остаётся за
                        // ротацией, поэтому исход `Neutral` в обоих случаях.
                        return if attempted.is_empty() {
                            AttemptOutcome::skipped(response)
                        } else {
                            AttemptOutcome::exhausted(response)
                        };
                    }
                    // В связке ждать чужой кулдаун нельзя: пока этот участник спит,
                    // следующий мог бы уже отдать ответ, а решение «дальше» принимает
                    // `route_user_combo` (все позиции связки равны — ТЗ спеца 09.12.2026).
                    // Keep-alive здесь особенно вреден: он отдаёт клиенту 200, связка
                    // считает исход финальным и до следующего участника не доходит вовсе.
                    if budget.in_combo() {
                        state.events().warn(format!(
                            "провайдер «{}»: все ключи в кулдауне, запрос идёт по связке — не ждём, отдаём класс отказа участника",
                            provider_id,
                        ));
                        let response = last.unwrap_or_else(|| {
                            openai_error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                format!("У провайдера «{}» все ключи в кулдауне", provider_id),
                                "insufficient_quota",
                            )
                        });
                        // Сетевой попытки не было: это не отказ участника, а
                        // пропуск. `Neutral`/`skipped` обязателен — иначе
                        // карантин эскалировал бы от чужого кулдауна ключа
                        // (15 → 300 с) без единой новой ошибки апстрима.
                        return if attempted.is_empty() {
                            AttemptOutcome::skipped(response)
                        } else {
                            AttemptOutcome::exhausted_by(MemberFailure::ProviderTransient, response)
                        };
                    }
                    let min_cd = state.rotation().min_cooldown_remaining_for(
                        &provider_id,
                        &keys_for_pick,
                        allowed_keys,
                        Some(&upstream_model),
                    );
                    // Долгая пауза: ждать бессмысленно, если даже первый
                    // проснувшийся ключ не успеет к концу запаса попыток.
                    // Раньше цикл спал 120 с × 20 ≈ 40 минут и только потом
                    // отдавал ошибку (живой случай LLMTR 07.12.2026: free-квота
                    // до 08.12 15:56 UTC). Клиенту — сразу отказ с Retry-After
                    // и человеческим сроком возврата.
                    let remaining_attempts = max_attempts.saturating_sub(attempts_used);
                    let capacity = Duration::from_millis(config.retry.max_delay_ms.max(1))
                        .saturating_mul(remaining_attempts.min(u32::MAX as usize) as u32);
                    if let Some(cd) = min_cd {
                        if cd > capacity.max(MIN_FAIL_FAST_WAIT) {
                            state.events().warn(format!(
                                "провайдер «{}»: пауза ключей {} больше запаса повторов ({} на {} попыток) — не ждём, отдаём ошибку клиенту",
                                provider_id,
                                human_duration(cd),
                                human_duration(capacity),
                                remaining_attempts
                            ));
                            return {
                                let response = cooldown_error(
                                    &provider_id,
                                    cd,
                                    last_retry_after,
                                    last_detail.as_deref(),
                                );
                                if attempted.is_empty() {
                                    AttemptOutcome::skipped(response)
                                } else {
                                    AttemptOutcome::exhausted(response)
                                }
                            };
                        }
                    }
                    let wait = retry_wait(
                        attempts_used + 1,
                        &config.retry,
                        min_cd,
                        state.rotation().next_seed(),
                    );
                    if wait.is_zero() {
                        let response = last.unwrap_or_else(|| {
                            openai_error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                format!("У провайдера «{}» нет доступных ключей", provider_id),
                                "insufficient_quota",
                            )
                        });
                        return if attempted.is_empty() {
                            AttemptOutcome::skipped(response)
                        } else {
                            AttemptOutcome::exhausted(response)
                        };
                    }
                    // Пауза не может выйти за бюджет failover: иначе дедлайн
                    // проверялся бы только ДО сна, а сон был бы длиннее
                    // остатка (120 с при остатке 3 с — тот же перерасход).
                    let Some(wait) = budget.clamp_wait(wait) else {
                        if !budget.in_combo() {
                            return AttemptOutcome::settled(sole_timeout(
                                requested_model,
                                config.retry.sole_max_total_secs,
                            ));
                        }
                        state.events().warn(format!(
                            "запрос {}: бюджет failover {} с исчерпан на кулдауне ключей провайдера «{}»",
                            requested_model, config.retry.max_total_secs, provider_id
                        ));
                        break;
                    };
                    state.events().warn(format!(
                        "провайдер «{}»: все ключи в кулдауне — пауза {} (попытка {}/{})",
                        provider_id,
                        human_duration(wait),
                        attempts_used + 1,
                        max_attempts
                    ));
                    // Мягкое обновление: ожидание кулдауна — новый ретрай, не
                    // «текущий запрос»; не спим и не уходим в keep-alive.
                    if state.is_draining() {
                        state.events().warn(format!(
                            "запрос {}: мягкое обновление — ожидание кулдауна ключей «{}» отменено, отдаём последнюю ошибку",
                            requested_model, provider_id
                        ));
                        break;
                    }
                    if stream_requested && wait_notify.is_none() && !budget.in_combo() {
                        // Участнику связки keep-alive запрещён и здесь: связка
                        // обязана отдать исход участника (см. `in_combo`).
                        return keepalive_retry_response(
                            state,
                            headers,
                            payload,
                            shape,
                            config,
                            provider,
                            upstream_model,
                            allowed_keys,
                            requested_model,
                            attempts_used,
                            wait,
                            max_attempts,
                            budget,
                            probe_guard,
                            ambiguous.clone(),
                            client_flag.clone(),
                        )
                        .await;
                    }
                    match sleep_with_notify(
                        wait,
                        wait_notify.as_ref(),
                        attempts_used + 1,
                        max_attempts,
                        || state.is_draining(),
                    )
                    .await
                    {
                        WaitOutcome::Elapsed => {}
                        WaitOutcome::ClientGone => {
                            return AttemptOutcome::exhausted(cancelled_response(requested_model))
                        }
                        WaitOutcome::Draining => {
                            return AttemptOutcome::exhausted(draining_response())
                        }
                    }
                    // Ожидание проснувшегося ключа — такая же попытка бюджета:
                    // иначе при длинном кулдауне цикл ждал бы бесконечно и
                    // вечно печатал «retry 1/20» (дефект, поймал тест
                    // all_keys_cooling_down_stream_gets_keepalive_then_error_frame).
                    current_wait_ms = wait.as_millis() as u64;
                    attempts_used += 1;
                    continue;
                }
            }
        };

        attempts_used += 1;
        attempted.push(key_id.clone());

        // Анти-бан: не больше `max_inflight_per_key` одновременных запросов к
        // одному ключу. Пропуск держится до конца тела ответа (attach_permits).
        let key_permit = state
            .key_permit(&provider_id, &key_id, config.retry.max_inflight_per_key)
            .await;

        // Лимит одновременных запросов к каналу модели (`max_concurrency`).
        // В связке занятый канал не ждём: свой же параллельный чат не повод
        // стоять в очереди, когда рядом есть следующий участник. Пропуск —
        // без карантина: занятость локальная и отпускает за миллисекунды.
        let model_permit = match provider.max_concurrency.filter(|n| *n > 0) {
            Some(limit) if budget.in_combo() => {
                match state.try_model_permit(&provider_id, &upstream_model, limit) {
                    Some(permit) => Some(permit),
                    None => {
                        state.events().warn(format!(
                            "провайдер «{}»: канал модели «{}» занят собственным лимитом одновременных запросов ({}) — участник пропущен без ожидания",
                            provider_id, upstream_model, limit
                        ));
                        return AttemptOutcome::skipped(with_retry_after(
                            openai_error(
                                StatusCode::TOO_MANY_REQUESTS,
                                format!(
                                    "Участник «{}» занят: не больше {} одновременных запросов к модели «{}»",
                                    provider_id, limit, upstream_model
                                ),
                                "rate_limit_exceeded",
                            ),
                            StatusCode::TOO_MANY_REQUESTS,
                            Some(Duration::from_secs(5)),
                        ));
                    }
                }
            }
            Some(limit) => {
                state
                    .model_permit(&provider_id, &upstream_model, limit)
                    .await
            }
            None => None,
        };

        // Payload этой попытки: обычно исходный, но после 400 «reasoning is
        // mandatory» уходит очищенный клон (см. `strip_disabling_thinking_fields`).
        let base_payload = stripped_payload.as_ref().unwrap_or(&payload);
        // P11 (спец B37, D2): поля, уже известные как неподдерживаемые для
        // пары (провайдер, модель), снимаем ДО отправки — без лишнего
        // 400-раунда. Источник: RAM-кэш + статический список провайдера.
        let known_unsupported = state.param_cache().known_for(
            &provider_id,
            &upstream_model,
            &provider.unsupported_params,
        );
        let cached_payload =
            crate::param_cache::strip_known_unsupported(base_payload, &known_unsupported);
        if let Some((_, removed)) = cached_payload.as_ref() {
            if !param_cache_strip_logged {
                param_cache_strip_logged = true;
                state.events().info(format!(
                    "ключ {} провайдера «{}»: сняты известные неподдерживаемые поля [{}] до отправки (кэш/конфиг)",
                    key_id,
                    provider_id,
                    removed.join(", "),
                ));
            }
        }
        let attempt_payload = cached_payload
            .as_ref()
            .map(|(cleaned, _)| cleaned)
            .unwrap_or(base_payload);
        // Размер тела (P0, R73): тяжёлый запрос при неоднозначной доставке
        // не повторяется — риск двойной оплаты/прогона.
        let payload_len = match serde_json::to_vec(attempt_payload) {
            Ok(bytes) => bytes.len(),
            Err(e) => {
                state
                    .events()
                    .warn(format!("размер тела запроса не посчитан: {e}"));
                0
            }
        };
        let up = match adapter.chat_request(
            &provider,
            &config,
            &api_key,
            &headers,
            attempt_payload,
            &upstream_model,
        ) {
            Ok(u) => u,
            // Построение запроса упало на серверной конфигурации (нет URL
            // релея, сломан маршрут), а не на запросе клиента: конфигурация
            // провайдера не починится следующим ключом — выход из цикла.
            Err(e) => {
                return AttemptOutcome::broken(openai_error(
                    StatusCode::BAD_GATEWAY,
                    e,
                    "configuration_error",
                ))
            }
        };
        let req = match build_reqwest(&state, &up) {
            Ok(r) => r,
            // Сборка запроса упала на конфигурации сервера (битый прокси-клиент),
            // а не на запросе клиента: ретраи другим ключом не починят её.
            Err(e) => {
                return AttemptOutcome::broken(openai_error(
                    StatusCode::BAD_GATEWAY,
                    e,
                    "configuration_error",
                ))
            }
        };
        if !request_dumped {
            request_dumped = true;
            // Query не пишется: у части провайдеров ключ живёт в query-параметре
            // (срезает сам дампер, см. bodydump::strip_query).
            let url = up.primary_route().request_url();
            let stream = payload
                .get("stream")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            state.dump().request(
                requested_model,
                &provider_id,
                &key_id,
                url,
                stream,
                &up.body,
            );
        }
        let route_note = up.primary_route().describe(relay_combo_name);
        state.events().info(format!(
            "запрос {} (сессия {}) → провайдер «{}» модель «{}» ключ {} ({})",
            requested_model, session, provider_id, upstream_model, key_id, route_note
        ));

        let attempt_started = Instant::now();
        let attempt_deadline = attempt_deadline_for(
            budget,
            attempt_started,
            in_relay_chain,
            remaining_relay_slots,
            stream_requested,
        );
        // Только одиночный путь без комбо релеев различает «исчерпан
        // sole_max_total_secs» от обычного срока попытки слота/участника.
        let sole_deadline = if !budget.in_combo() && !in_relay_chain {
            budget.deadline()
        } else {
            None
        };
        // Контекст метрик попытки. Собирается до запроса: каждая ветка ниже
        // пишет в него исход, и ветка, добавленная позже, не выпадет из
        // статистики молча — её просто не скомпилируют без `record`.
        // Учёт токенов адресуется `uid` ключа, а не `id`: `id` — человеческий
        // ярлык и у старых конфигов может совпасть у двух ключей. У keyless и
        // OAuth-провайдеров списка ключей нет — там роль ключа играет сам `id`.
        let key_uid = provider
            .keys
            .iter()
            .find(|k| k.id == key_id)
            .map(|k| k.uid.clone())
            .unwrap_or_else(|| key_id.clone());
        let observed_attempt = crate::observe::ObserveCtx {
            sink: state.observe_sink(),
            provider: provider_id.clone(),
            model: upstream_model.clone(),
            key_uid,
            limit_hit_unix: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            started: attempt_started,
            initial_ttft_ms: None,
            wait_ms: current_wait_ms,
            inspectable: false,
            adapter: Arc::from(
                crate::protocol::adapter_for(provider.protocol)
                    .unwrap_or_else(|_| Box::new(crate::protocol::OpenAiProtocol)),
            ),
            // Флаг входящего запроса привязывается только к ответу, который
            // реально ушёл клиенту (ниже, на точках сборки).
            client_flag: None,
        };
        // P10–P11 (спец B37, D1b): флаг ИСХОДА ЭТОЙ ПОПЫТКИ. Буферизованный
        // ответ читается целиком до отдачи клиенту, исход известен сразу, но
        // попытка может быть промежуточной (ошибка/пустой 200 → перебор
        // ключей и участников). Отмечаем локальный флаг и переносим его на
        // флаг запроса только когда именно этот ответ возвращается клиенту
        // (`Passthrough::Ready` с `body_hint` — буферизованный). Потоковый
        // ответ уходит клиенту сам — его наблюдатель держит флаг запроса.
        let attempt_flag = crate::client_track::ClientStreamFlag::new();
        let response = match run_with_deadline(
            attempt_deadline,
            "ожидание заголовков ответа",
            sole_deadline,
            req.execute(),
        )
        .await
        {
            Ok(r) => r,
            Err(error) => {
                if let Some(outcome) = handle_pre_response_error(
                    &state,
                    &config,
                    &provider_id,
                    &key_id,
                    &route_key,
                    &route_note,
                    up.primary_route().is_relay(),
                    error,
                    false,
                    requested_model,
                    payload_len,
                    &attempted,
                    budget,
                    in_relay_chain,
                    attempt_started,
                    &observed_attempt,
                    &mut probe_guard,
                    &mut provider_transient_streak,
                    deferred_failure,
                    &mut last,
                ) {
                    if outcome.relay_switch == RelaySwitch::AmbiguousDelivery {
                        lock_ambiguous(&ambiguous).mark_key(&provider_id, &key_id);
                        if !in_relay_chain {
                            if has_other_eligible_key(
                                &state,
                                &provider,
                                allowed_keys,
                                &upstream_model,
                                &ambiguous,
                            ) {
                                state.events().warn(format!(
                                    "провайдер «{}»: таймаут/обрыв после отправки ключа {} — доставка неоднозначна, переключаемся на другой ключ (без глобального кулдауна)",
                                    provider_id, key_id
                                ));
                                provider_transient_streak = 0;
                                continue;
                            }
                            if lock_ambiguous(&ambiguous).allow_same_key_retry(&provider_id) {
                                state.events().warn(format!(
                                    "провайдер «{}»: доставка предыдущей попытки неоднозначна; запасного ключа нет — делаем единственную повторную попытку на следующем слоте (возможен 429)",
                                    provider_id
                                ));
                                // streak НЕ сбрасываем: он удерживает повтор
                                // того же credential (fixed) и остаётся < 2,
                                // чтобы выбор ключа не ушёл в паузу провайдера.
                                continue;
                            }
                        }
                    }
                    return outcome;
                }
                continue;
            }
        };

        let status = response.status();
        match classify_failure_with_body(
            status.as_u16(),
            "",
            &provider.busy_error_codes,
            &config.retry.quota_error_markers,
        ) {
            Some(kind) => {
                // ── Отказ, который имеет смысл повторить ────────────────────
                // Срок берём из заголовков: `Retry-After` авторитетнее, иначе
                // `X-RateLimit-Reset*` (E5). Заголовки читаем ДО `text()`:
                // после чтения тела ответ уже не отдаст их.
                // `Retry-After: 0` (истёкшая дата) — не срок: он не должен
                // глушить валидный `X-RateLimit-Reset` (баг №2 ТЗ спеца).
                let retry_after_header = parse_retry_after(
                    response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok()),
                )
                .filter(|d| !d.is_zero());
                let retry_after_reset = if retry_after_header.is_some() {
                    None
                } else {
                    rate_limit_reset_header(response.headers())
                };
                let retry_after = retry_after_header.or(retry_after_reset);
                let mut retry_source = if retry_after_header.is_some() {
                    RetrySource::HeaderRetryAfter
                } else if retry_after_reset.is_some() {
                    RetrySource::HeaderReset
                } else {
                    RetrySource::None
                };
                let whitelisted_headers = format_whitelisted_rate_headers(response.headers());
                let detail = match run_with_deadline(
                    attempt_deadline,
                    "чтение тела ответа ошибки",
                    sole_deadline,
                    response.text(),
                )
                .await
                {
                    Ok(text) => text,
                    Err(error) => {
                        state.events().warn(format!(
                            "ключ {} провайдера «{}» ({}): не удалось прочитать тело ответа HTTP {} ({}) — классифицируем по статусу и заголовкам",
                            key_id,
                            provider_id,
                            route_note,
                            status.as_u16(),
                            error.describe()
                        ));
                        String::new()
                    }
                };
                // Тело уже прочитано — классифицируем по паре статус+тело:
                // 403 insufficient_user_quota (New-API) — исчерпанный ключ,
                // 429 upstream_busy — нестабильность провайдера.
                // Срок из заголовков несём классификатору: голый
                // `quota_exceeded` со сроком — жёсткая квота, без — мягкая
                // эскалация (ТЗ спеца 10.12.2026). Классификатор без срока
                // вернул бы мягкую корзину и для ответа со сроком.
                let via_relay = up.primary_route().is_relay();
                let kind = cloud_routers_core::keys::classify_with_retry_after_via_relay(
                    status.as_u16(),
                    &detail,
                    &provider.busy_error_codes,
                    &config.retry.quota_error_markers,
                    retry_after,
                    via_relay,
                )
                .unwrap_or(kind);
                // Воркер релея жив, но не достучался до провайдера: 502 с
                // `upstream fetch failed` — это отказ канала/слота, а не ключа.
                let relay_upstream_failed =
                    via_relay && detail.contains("upstream fetch failed");
                // Здоровье маршрута: ЛЮБОЙ HTTP-ответ, кроме RelayDown,
                // доказывает, что канал жив. RelayDown (платформа релея или
                // воркер без токена/env) — немедленная Degraded-пауза слота.
                if kind == FailureKind::RelayDown {
                    if let Some(guard) = probe_guard.take() {
                        guard.release();
                    }
                    state.route_health().note_relay_platform_down(
                        &route_key,
                        &provider_id,
                        "платформа релея отказала (RelayDown)",
                    );
                } else {
                    let recovered = match probe_guard.take() {
                        Some(guard) => guard.settle_success(),
                        None => state.route_health().note_success(&route_key),
                    };
                    state.note_route_success(&route_key, recovered);
                }
                // Срок ожидания — единая точка: заголовок `Retry-After` или
                // подсказка в теле (`retryAfterSeconds`, «resets at HH:MM UTC»).
                // Дальше он идёт в кулдаун ключа, карантин участника, журнал и
                // `Retry-After` клиенту — иначе сроки разъедутся (sandbase:
                // тело просило ждать до 00:00, а ключ спал фиксированные 6 ч).
                let retry_after_from_body = kind.retry_after_with_body(retry_after, &detail);
                if retry_after.is_none() && retry_after_from_body.is_some() {
                    retry_source = RetrySource::Body;
                }
                let retry_after = retry_after_from_body;
                // Диагностика 4xx: форма запроса, голова ответа и — с
                // 10.12.2026 — источник срока: иначе «21600» в журнале нельзя
                // отличить от дефолта шлюза. Текст промптов сюда не попадает —
                // только метаданные (вердикт Q3) и whitelist заголовков.
                if status.is_client_error() {
                    log_4xx_diagnostic(
                        state,
                        status,
                        &provider_id,
                        &upstream_model,
                        &key_id,
                        &detail,
                        payload,
                        RetryDiagnostic {
                            source: retry_source,
                            raw: retry_after,
                            whitelisted_headers: &whitelisted_headers,
                        },
                    );
                }
                // Модель недоступна у этого провайдера: запрос валиден, ключ
                // жив, другие ключи получат тот же 404 — их не перебираем.
                //
                // Но 404 не всегда постоянен: у мета-роутеров (foglare) это
                // «сейчас не нашёл живой бэкенд». Живой замер 04.12.2026:
                // 8 одинаковых запросов подряд — 4×200, 2×404, 1×502, 1×400.
                // Поэтому на одиночном пути (не связке: альтернативы нет)
                // повторяем ту же модель пару раз с короткой паузой.
                // В связке повтор не нужен: `MemberUnavailable` сразу отдаётся
                // связке, и следующий участник ответит быстрее, чем три
                // таймаута foglare.
                if kind == FailureKind::ModelUnavailable {
                    observed_attempt.record_failure(
                        AttemptOutcomeKind::ModelUnavailable,
                        attempt_started.elapsed().as_millis() as u64,
                    );
                    state.dump().response(
                        requested_model,
                        &provider_id,
                        &key_id,
                        status.as_u16(),
                        attempt_started.elapsed().as_millis() as u64,
                        false,
                        detail.as_bytes(),
                        detail.len() as u64,
                        true,
                    );
                    let response = upstream_error_response(
                        status,
                        &provider_id,
                        &key_id,
                        &detail,
                        kind,
                        retry_after,
                    );
                    if !budget.in_combo()
                        && !state.is_draining()
                        && model_unavailable_retries < MODEL_UNAVAILABLE_RETRIES
                        && attempts_used < max_attempts
                    {
                        model_unavailable_retries += 1;
                        state.events().warn(format!(
                            "ключ {} провайдера «{}» ({}): модель «{}» недоступна (HTTP {}) — временный отказ роутера, повтор {}/{}",
                            key_id,
                            provider_id,
                            route_note,
                            upstream_model,
                            status.as_u16(),
                            model_unavailable_retries,
                            MODEL_UNAVAILABLE_RETRIES
                        ));
                        match sleep_with_notify(
                            MODEL_UNAVAILABLE_RETRY_PAUSE,
                            wait_notify.as_ref(),
                            attempts_used,
                            max_attempts,
                            || state.is_draining(),
                        )
                        .await
                        {
                            WaitOutcome::Elapsed => {}
                            WaitOutcome::ClientGone => {
                                return AttemptOutcome::exhausted(cancelled_response(
                                    requested_model,
                                ))
                            }
                            WaitOutcome::Draining => {
                                return AttemptOutcome::exhausted(draining_response())
                            }
                        }
                        last = Some(response);
                        continue;
                    }
                    state.events().warn(format!(
                        "ключ {} провайдера «{}» ({}): модель «{}» недоступна (HTTP {}) — участник исчерпан{}, ключ не виноват",
                        key_id,
                        provider_id,
                        route_note,
                        upstream_model,
                        status.as_u16(),
                        if model_unavailable_retries > 0 {
                            format!(" после {} повторов", model_unavailable_retries)
                        } else {
                            String::new()
                        }
                    ));
                    return AttemptOutcome::member_unavailable_by(
                        MemberFailure::ModelUnavailable,
                        response,
                    );
                }
                // Ошибка запроса: другой ключ даст тот же ответ — сразу клиенту.
                if kind == FailureKind::BadRequest {
                    // sandbase (22.12.2026): `400 Validation: Unsupported
                    // parameter(s): `enable_thinking`, `reasoning`` — провайдер
                    // сам называет top-level поля, которые не поддерживает.
                    // Это конфликт совместимости, а не битый промпт клиента:
                    // снимаем ровно названные (из безопасного семейства
                    // thinking-параметров) и повторяем тот же запрос.
                    if unsupported_param_retries < UNSUPPORTED_PARAM_RETRIES
                        && attempts_used < max_attempts
                    {
                        if let Some((stripped, removed)) =
                            strip_unsupported_parameters(attempt_payload, &detail)
                        {
                            unsupported_param_retries += 1;
                            stripped_payload = Some(stripped);
                            // P11 (D2): провайдер назвал поля — запоминаем их
                            // за парой (провайдер, модель) на TTL, следующий
                            // запрос срежет их ДО отправки.
                            let learned = state.param_cache().learn_from_detail(
                                &provider_id,
                                &upstream_model,
                                &detail,
                            );
                            if !learned.is_empty() {
                                state.events().info(format!(
                                    "провайдер «{}/{}»: неподдерживаемые поля [{}] внесены в кэш (TTL {} ч)",
                                    provider_id,
                                    upstream_model,
                                    learned.join(", "),
                                    crate::param_cache::TTL.as_secs() / 3600,
                                ));
                            }
                            state.events().warn(format!(
                                "ключ {} провайдера «{}» ({}): HTTP 400 «Unsupported parameter(s)» — убрали поля [{}], повтор {}/{} (карантина участнику нет)",
                                key_id,
                                provider_id,
                                route_note,
                                removed.join(", "),
                                unsupported_param_retries,
                                UNSUPPORTED_PARAM_RETRIES
                            ));
                            continue;
                        }
                    }
                    // OpenRouter (09.12.2026, P5): `400 Reasoning is mandatory
                    // for this endpoint and cannot be disabled` — это конфликт
                    // с НАШИМИ отключающими thinking-флагами, а не битый промпт
                    // клиента. Снимаем только их и повторяем ровно один раз;
                    // карантина участнику нет — он здоров.
                    if !reasoning_retried
                        && attempts_used < max_attempts
                        && detail
                            .to_ascii_lowercase()
                            .contains("reasoning is mandatory")
                    {
                        if let Some(stripped) = strip_disabling_thinking_fields(attempt_payload) {
                            reasoning_retried = true;
                            stripped_payload = Some(stripped);
                            state.events().warn(format!(
                                "ключ {} провайдера «{}» ({}): HTTP 400 «reasoning is mandatory» — убрали отключающие thinking-флаги, повтор 1 раз (карантина участнику нет)",
                                key_id, provider_id, route_note
                            ));
                            continue;
                        }
                    }
                    // Вина клиента: в `fail_rate` провайдера не входит — иначе
                    // правка промпта или битый JSON выглядели бы как «провайдер
                    // сломался».
                    observed_attempt.record_failure(
                        AttemptOutcomeKind::BadRequest,
                        attempt_started.elapsed().as_millis() as u64,
                    );
                    state.dump().response(
                        requested_model,
                        &provider_id,
                        &key_id,
                        status.as_u16(),
                        attempt_started.elapsed().as_millis() as u64,
                        false,
                        detail.as_bytes(),
                        detail.len() as u64,
                        true,
                    );
                    state.events().warn(format!(
                        "ключ {} провайдера «{}» ({}): HTTP {} — ошибка запроса{}",
                        key_id,
                        provider_id,
                        route_note,
                        status.as_u16(),
                        if budget.in_combo() {
                            ", участник сообщает класс отказа, решение «дальше» — за связкой"
                        } else {
                            ", без повторов"
                        }
                    ));
                    // В связке 400 одного участника не доказывает, что запрос
                    // плох для всех: другой провайдер может принять ту же форму
                    // (разные имена моделей/параметры). Вердикт эксперта Q3/Q2
                    // (ТЗ 09.12.2026): 400 внутри связки — MemberUnavailable на
                    // ЛЮБОЙ позиции, включая последнюю; одиночный — Final.
                    if budget.in_combo() {
                        let response = upstream_error_response(
                            status,
                            &provider_id,
                            &key_id,
                            &detail,
                            kind,
                            retry_after,
                        );
                        // 413 — свойство размера запроса, а не участника: не
                        // карантиним провайдера, иначе один большой контекст
                        // выключал бы его и для коротких вопросов.
                        if status == StatusCode::PAYLOAD_TOO_LARGE {
                            // Запоминаем размер: следующие запросы такого же и
                            // большего размера этот участник пропустит без
                            // сетевой попытки (проверка — в начале попытки).
                            let bytes = shape.body_bytes;
                            state.member_health().note_rejected_above(
                                &provider_id,
                                &upstream_model,
                                bytes,
                            );
                            state.events().warn(format!(
                                "ключ {} провайдера «{}» ({}): HTTP 413 — запрос {} КБ слишком большой для участника, карантина нет, порог запомнен",
                                key_id, provider_id, route_note, bytes / 1024
                            ));
                            return AttemptOutcome::member_unavailable(response);
                        }
                        // Картинки и грамматика tools — тоже свойство ФОРМЫ
                        // запроса, а не участника (ТЗ спеца 19.12.2026, этап 4):
                        // запоминаем признак, чтобы следующие запросы с ним
                        // пропускали участника без сетевой попытки. Вердикт
                        // остаётся `Neutral` — карантина участнику нет.
                        if is_image_input_unsupported(status, &detail) {
                            state
                                .member_health()
                                .note_images_unsupported(&provider_id, &upstream_model);
                            state.events().warn(format!(
                                "ключ {} провайдера «{}» ({}): HTTP {} — участник не принимает картинки, карантина нет, признак запомнен",
                                key_id,
                                provider_id,
                                route_note,
                                status.as_u16()
                            ));
                            return AttemptOutcome::member_unavailable(response);
                        }
                        if let Some(hash) = shape.tools_hash {
                            if is_tools_grammar_rejected(status, &detail) {
                                state.member_health().note_tools_rejected(
                                    &provider_id,
                                    &upstream_model,
                                    hash,
                                );
                                state.events().warn(format!(
                                    "ключ {} провайдера «{}» ({}): HTTP {} — участник отверг грамматику tools (схема {:016x}), карантина нет, схема запомнена",
                                    key_id,
                                    provider_id,
                                    route_note,
                                    status.as_u16(),
                                    hash
                                ));
                                return AttemptOutcome::member_unavailable(response);
                            }
                        }
                        // 400 — вина КЛИЕНТА, а не свойство участника: карантина
                        // нет — ровно как у 413 выше, и одинаково для ЛЮБОЙ
                        // позиции связки (ТЗ спеца 09.12.2026). Раньше карантин
                        // зависел от позиции: битый промпт одного чата выключал
                        // провайдера для всех остальных (разбор спеца §6.3).
                        // Переход к следующему участнику сохранён: другой
                        // провайдер может принять ту же форму запроса.
                        return AttemptOutcome::member_unavailable(response);
                    }
                    return AttemptOutcome::settled(upstream_error_response(
                        status,
                        &provider_id,
                        &key_id,
                        &detail,
                        kind,
                        retry_after,
                    ));
                }
                // ── Канал занят своими же запросами (B9, 09.12.2026) ───────────────
                // `model_concurrency` / очередь допуска — это не лимит ключа и не
                // поломка провайдера: занята пара «провайдер + модель». Смена
                // ключа бесполезна, поэтому в связке не ждём ни секунды — идём
                // к следующему участнику; на одиночном пути короткая пауза и
                // повтор тем же каналом. Карантин участника — короткий и без
                // эскалации (`MemberFailure::ChannelBusy`).
                if kind == FailureKind::ChannelBusy {
                    observed_attempt.record_failure(
                        AttemptOutcomeKind::Fail,
                        attempt_started.elapsed().as_millis() as u64,
                    );
                    state.dump().response(
                        requested_model,
                        &provider_id,
                        &key_id,
                        status.as_u16(),
                        attempt_started.elapsed().as_millis() as u64,
                        false,
                        detail.as_bytes(),
                        detail.len() as u64,
                        true,
                    );
                    let response = upstream_error_response(
                        status,
                        &provider_id,
                        &key_id,
                        &detail,
                        kind,
                        retry_after,
                    );
                    if budget.in_combo() {
                        state.events().warn(format!(
                            "ключ {} провайдера «{}» ({}): канал модели «{}» занят (HTTP {}) — ключ не виноват, переходим к следующему участнику без ожидания",
                            key_id,
                            provider_id,
                            route_note,
                            upstream_model,
                            status.as_u16()
                        ));
                        return AttemptOutcome::member_unavailable_by(
                            MemberFailure::ChannelBusy,
                            response,
                        );
                    }
                    if attempts_used < max_attempts {
                        state.events().warn(format!(
                            "ключ {} провайдера «{}» ({}): канал модели «{}» занят (HTTP {}) — пауза {} с и повтор тем же ключом",
                            key_id,
                            provider_id,
                            route_note,
                            upstream_model,
                            status.as_u16(),
                            CHANNEL_BUSY_RETRY_PAUSE.as_secs()
                        ));
                        match sleep_with_notify(
                            CHANNEL_BUSY_RETRY_PAUSE,
                            wait_notify.as_ref(),
                            attempts_used,
                            max_attempts,
                            || state.is_draining(),
                        )
                        .await
                        {
                            WaitOutcome::Elapsed => {}
                            WaitOutcome::ClientGone => {
                                return AttemptOutcome::exhausted(cancelled_response(
                                    requested_model,
                                ))
                            }
                            WaitOutcome::Draining => {
                                return AttemptOutcome::exhausted(draining_response())
                            }
                        }
                        last = Some(response);
                        continue;
                    }
                    // Попытки кончились: честный 429 с `Retry-After` и классом
                    // «канал занят» — дашборд и журнал видят настоящую причину.
                    return AttemptOutcome::exhausted_by(MemberFailure::ChannelBusy, response);
                }
                // Отказ ключа — тоже факт о провайдере: тело ответа (текст квоты,
                // причина 401) в дампе, чтобы разбирать ротацию по файлам.
                state.dump().response(
                    requested_model,
                    &provider_id,
                    &key_id,
                    status.as_u16(),
                    attempt_started.elapsed().as_millis() as u64,
                    false,
                    detail.as_bytes(),
                    detail.len() as u64,
                    true,
                );
                // OAuth-сессия и публичный API без ключа: «ключа» как объекта
                // ротации нет — ни кулдаун, ни деактивация к ним не применимы.
                let is_fixed = key_id == "oauth" || key_id == "keyless";
                if !is_fixed
                    && kind != FailureKind::ProviderTransient
                    && kind != FailureKind::RelayDown
                    && !relay_upstream_failed
                    && !(kind == FailureKind::CdnBlocked && in_relay_chain)
                {
                    // Transient и RelayDown — отказ не ключа: провайдера
                    // самого канала (см. ниже). Кулдаун ключу не навешиваем,
                    // иначе fill-first уйдёт на следующий ключ и мы начнём
                    // гонять весь пул по кругу (ТЗ 08.12, баг релея 10.12).
                    state.rotation().mark_failure_for(
                        &provider_id,
                        &key_id,
                        kind,
                        retry_after,
                        Some(&upstream_model),
                    );
                }
                let cooldown = kind.cooldown(retry_after);
                // CdnBlocked — свойство канала, а не провайдера: серию
                // transient-отказов он не растит (ниже сразу выходим).
                if kind == FailureKind::ProviderTransient {
                    provider_transient_streak = provider_transient_streak.saturating_add(1);
                    // Явный срок от апстрима на одиночном пути: не повторяем
                    // через 0 мс — выдерживаем `ra` даже при `streak == 1`
                    // (ТЗ спеца 19.12.2026). Без срока поведение прежнее: один
                    // немедленный повтор, пауза после `streak >= 2`.
                    if !budget.in_combo() {
                        if let Some(ra) = retry_after.filter(|d| !d.is_zero()) {
                            let wait = ra.min(Duration::from_millis(config.retry.max_delay_ms));
                            provider_backoff = Some(std::time::Instant::now() + wait);
                        }
                    }
                } else {
                    provider_transient_streak = 0;
                }
                // Серия неподсказанных квотных отказов: любой другой исход
                // (успех другого ключа, доказанная квота со сроком, transient)
                // серию рвёт — волна именно «подряд, в одну секунду».
                if kind == FailureKind::QuotaExceededUnhinted {
                    unhinted_quota_streak = unhinted_quota_streak.saturating_add(1);
                } else {
                    unhinted_quota_streak = 0;
                }

                if kind.deactivates_key() && !is_fixed {
                    deactivate_key(&state, &provider_id, &key_id);
                    state.events().error(format!(
                        "ключ {} провайдера «{}» ({}) отклонён апстримом (HTTP {}) — ключ выключен",
                        key_id,
                        provider_id,
                        route_note,
                        status.as_u16()
                    ));
                } else if kind.deactivates_key() && key_id == "oauth" {
                    // OAuth-сессию деактивацией ключа не лечат: 401/403 здесь —
                    // протухший access-токен, а не мёртвый секрет. Сессия
                    // помечается протухшей проактивным рефрешем (шаг 4), а не
                    // выключением несуществующего ключа.
                    state.events().error(format!(
                        "OAuth-сессия провайдера «{}» ({}) отклонена апстримом (HTTP {}) — нужен рефреш токена",
                        provider_id, route_note, status.as_u16()
                    ));
                } else if kind.deactivates_key() && key_id == "keyless" {
                    // Выключать нечего: провайдер настроен как публичный, а
                    // endpoint требует авторизацию — это ошибка настройки,
                    // а не мёртвый секрет.
                    state.events().error(format!(
                        "провайдер «{}» ({}) отклонил запрос без ключа (HTTP {}) — вероятно, endpoint требует авторизацию: смените режим на api_keys и добавьте ключ",
                        provider_id, route_note, status.as_u16()
                    ));
                } else if kind == FailureKind::KeyExhausted {
                    state.events().error(format!(
                        "ключ {} провайдера «{}» ({}): квота/баланс исчерпаны (HTTP {}) — карантин {} с, берём другой ключ",
                        key_id,
                        provider_id,
                        route_note,
                        status.as_u16(),
                        cooldown.as_secs()
                    ));
                } else if kind == FailureKind::ModelQuotaExhausted {
                    state.events().error(format!(
                        "ключ {} провайдера «{}» ({}): квота модели «{}» исчерпана (HTTP {}) — карантин {} с для этой модели, берём другой ключ",
                        key_id,
                        provider_id,
                        route_note,
                        upstream_model,
                        status.as_u16(),
                        cooldown.as_secs()
                    ));
                } else if kind == FailureKind::RelayDown {
                    // Сама платформа релея отказала до запуска воркера
                    // (Vercel: plain-text DEPLOYMENT_DISABLED или JSON-403
                    // края с id `fra1::…`): провайдер не вызывался, ключ не
                    // проверялся. Зовём релей по имени — владелец чинит/
                    // редеплоит релей, а не живые ключи (10.12.2026,
                    // JSON-403 — 20.12.2026).
                    if let Some(relay) = provider.relay_id.as_deref() {
                        state.events().error(format!(
                            "релей «{}» провайдера «{}» мёртв: платформа релея отказала до запуска воркера (HTTP {}) — ключ и провайдер не виноваты, передеплойте или смените релей",
                            relay,
                            provider_id,
                            status.as_u16()
                        ));
                    } else {
                        state.events().error(format!(
                            "провайдер «{}»: платформа релея отказала до запуска воркера (HTTP {}) — ключ не виноват, передеплойте или смените релей",
                            provider_id,
                            status.as_u16()
                        ));
                    }
                } else if kind == FailureKind::CdnBlocked {
                    // Канал заблокирован CDN-защитой: HTML-страница пришла до
                    // API, ключ не проверялся. Виноват транспорт — зовём его
                    // по имени, чтобы владелец чинил релей/прокси, а не
                    // пересоздавал живой ключ (foglare, 08.12.2026).
                    if let Some(relay) = provider.relay_id.as_deref() {
                        state.events().error(format!(
                            "релей «{}» провайдера «{}» не пропускает запрос: апстрим ответил HTML-страницей Cloudflare (HTTP {}) — ключ не виноват, проверьте релей/прокси",
                            relay,
                            provider_id,
                            status.as_u16()
                        ));
                    } else {
                        state.events().error(format!(
                            "провайдер «{}»: запрос заблокирован CDN-защитой апстрима (HTML, HTTP {}) — ключ не виноват, нужен другой канал (релей/прокси)",
                            provider_id,
                            status.as_u16()
                        ));
                    }
                } else if kind == FailureKind::ProviderTransient {
                    // «Занято» статусом (503/529 с busy-кодом в теле): ключ не
                    // виноват, апстрим просит подождать — жёлтый уровень, как у
                    // 429, а не красный «провайдер сломался». В связке повтора
                    // не будет (баг 1 ТЗ спеца 09.12.2026) — не обещаем его.
                    if budget.in_combo() {
                        state.events().warn(format!(
                            "ключ {} провайдера «{}» ({}): апстрим временно недоступен (HTTP {}) — в связке не повторяем, отдаём класс отказа участника",
                            key_id,
                            provider_id,
                            route_note,
                            status.as_u16()
                        ));
                    } else {
                        state.events().warn(format!(
                            "ключ {} провайдера «{}» ({}): апстрим временно недоступен (HTTP {}), пауза {} с, повторяем тем же ключом",
                            key_id,
                            provider_id,
                            route_note,
                            status.as_u16(),
                            cooldown.as_secs()
                        ));
                    }
                } else if kind == FailureKind::Unknown {
                    state.events().error(format!(
                        "ключ {} провайдера «{}» ({}): UNKNOWN HTTP {} — {}",
                        key_id,
                        provider_id,
                        route_note,
                        status.as_u16(),
                        detail.chars().take(200).collect::<String>()
                    ));
                } else if status.as_u16() == 429 {
                    // 429 — лимит провайдера, а не отказ релея: жёлтый уровень
                    // (владелец 24.11.2026: «429 — это понятно, лимит»).
                    state.events().warn(format!(
                        "ключ {} провайдера «{}» ({}): HTTP 429, пауза {} с, пробуем следующий",
                        key_id,
                        provider_id,
                        route_note,
                        cooldown.as_secs()
                    ));
                } else {
                    // 5xx (в т.ч. 502 из воркера релея) — реальный отказ
                    // апстрима/канала: красный уровень, не 429-ный жёлтый.
                    state.events().error(format!(
                        "ключ {} провайдера «{}» ({}): HTTP {}, пауза {} с, пробуем следующий",
                        key_id,
                        provider_id,
                        route_note,
                        status.as_u16(),
                        cooldown.as_secs()
                    ));
                }

                // Метрика: мёртвый ключ/квота — отказ АККАУНТА, не сервера.
                // Смешивать их с `Fail` нельзя: провайдер с тремя списанными
                // ключами выглядел бы нестабильным, хотя сервис в порядке.
                let outcome = match kind {
                    FailureKind::KeyDead
                    | FailureKind::KeyExhausted
                    | FailureKind::ModelQuotaExhausted => AttemptOutcomeKind::KeyFail,
                    _ => AttemptOutcomeKind::Fail,
                };
                // Первый реальный лимит ключа/модели за сутки: «ключ упёрся в
                // лимит». Мёртвый ключ (401/403) сюда не входит, а transient,
                // занятость канала, мёртвый релей и CDN-блок — не лимиты ключа
                // вовсе (ТЗ спеца 19.12.2026, этап 4): раньше любой 429/402
                // писал limit-hit, включая отказы, где ключ не проверялся.
                if matches!(
                    kind,
                    FailureKind::KeyExhausted
                        | FailureKind::ModelQuotaExhausted
                        | FailureKind::KeyRateLimit
                        | FailureKind::QuotaExceededUnhinted
                ) {
                    observed_attempt.note_limit_hit();
                }
                // Промежуточный слот relay-цепочки с отказом канала
                // (RelayDown/CdnBlocked/upstream fetch failed) переигрывается
                // на следующем слоте — ложный Fail модели не пишем.
                let relay_channel_fail = in_relay_chain
                    && (kind == FailureKind::RelayDown
                        || kind == FailureKind::CdnBlocked
                        || relay_upstream_failed);
                if relay_channel_fail {
                    *deferred_failure = Some(DeferredFailure {
                        ctx: observed_attempt.clone(),
                        kind: outcome,
                        elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                    });
                } else {
                    observed_attempt
                        .record_failure(outcome, attempt_started.elapsed().as_millis() as u64);
                }

                // Наружу: для «занято» — 429 независимо от того, пришёл отказ
                // статусом или кадром в потоке (клиент должен видеть один и тот
                // же ретраибельный ответ). Остальные отказы — как пришли.
                last_detail = Some(detail.clone());
                last_retry_after = retry_after;
                // Воркер релея жив, но не достучался до провайдера: честно
                // называем виноватой стороной провайдер с территории релея,
                // а не сам релей (иначе клиент видит «релей мёртв»). Это
                // 502 с типом `api_connection_error` воркера; живой HTTP-ответ
                // upstream fetch failed встречается только через Route::Relay.
                last = Some(if relay_upstream_failed {
                    with_retry_after(
                        openai_error(
                            StatusCode::BAD_GATEWAY,
                            relay_upstream_failed_message(&provider_id, &route_note, &detail),
                            "upstream_connection_error",
                        ),
                        status,
                        retry_after,
                    )
                } else if kind == FailureKind::ProviderTransient
                    && status != StatusCode::TOO_MANY_REQUESTS
                    && cloud_routers_core::keys::classify_with_retry_after(
                        429,
                        &detail,
                        &provider.busy_error_codes,
                        &config.retry.quota_error_markers,
                        retry_after,
                    ) == Some(FailureKind::ProviderTransient)
                {
                    // «Занято» определяем классом, а не повторным поиском строк
                    // в теле (ТЗ спеца 19.12.2026, этап 4): тот же классификатор
                    // на статусе 429 возвращает `ProviderTransient` только когда
                    // коды/маркеры тела говорят о busy. Нестандартный статус
                    // (503/529/5xx) переписываем в 429 — его ретраят все клиенты;
                    // настоящий 429 отдаём ниже как есть, чтобы не потерять
                    // `metadata` и `Retry-After` апстрима. Обычный 5xx без
                    // busy-признаков сохраняет свой статус.
                    match crate::protocol::error_from_value(
                        &serde_json::from_str(&detail).unwrap_or(serde_json::Value::Null),
                    ) {
                        Some(error) => {
                            upstream_busy_response(&provider_id, &key_id, &error, retry_after)
                        }
                        None => with_retry_after(
                            openai_error(
                                StatusCode::TOO_MANY_REQUESTS,
                                format!(
                                    "[провайдер {}, ключ {}] апстрим занят (HTTP {})",
                                    provider_id,
                                    key_id,
                                    status.as_u16()
                                ),
                                openai_error_type(kind),
                            ),
                            StatusCode::TOO_MANY_REQUESTS,
                            retry_after,
                        ),
                    }
                } else {
                    upstream_error_response(
                        status,
                        &provider_id,
                        &key_id,
                        &detail,
                        kind,
                        retry_after,
                    )
                });
                // Мёртвая платформа релея — свойство канала: остальные ключи
                // пойдут через тот же релей и получат тот же отказ. Не
                // перебираем пул (10.12.2026: перебор по мёртвому релею
                // вешал комбо и жег все ключи ложной квотой).
                if relay_upstream_failed && in_relay_chain {
                    let out = AttemptOutcome::exhausted_by(
                        MemberFailure::ProviderTransient,
                        last.take().unwrap_or_else(|| {
                            openai_error(
                                StatusCode::BAD_GATEWAY,
                                format!(
                                    "Провайдер «{}» недоступен с территории релея",
                                    provider_id
                                ),
                                "upstream_connection_error",
                            )
                        }),
                    )
                    .with_relay_switch(
                        RelaySwitch::SafeSameKey,
                        Some("worker upstream fetch failed"),
                    );
                    return out;
                }
                if kind == FailureKind::RelayDown {
                    let response = openai_error(
                        StatusCode::BAD_GATEWAY,
                        format!(
                            "Релей провайдера «{}» недоступен: платформа релея отказала до запуска воркера — ключ не при чём, передеплойте или смените релей",
                            provider_id
                        ),
                        "upstream_connection_error",
                    );
                    if budget.in_combo() {
                        state.events().warn(format!(
                            "провайдер «{}»: релей мёртв — остальные ключи не перебираем, отдаём класс отказа участника",
                            provider_id
                        ));
                        let out = AttemptOutcome::exhausted_by(
                            MemberFailure::ProviderTransient,
                            response,
                        );
                        return if in_relay_chain {
                            out.with_relay_switch(RelaySwitch::SafeSameKey, Some("RelayDown"))
                        } else {
                            out
                        };
                    }
                    state.events().warn(format!(
                        "провайдер «{}»: релей мёртв — остальные ключи не перебираем, отдаём ошибку клиенту",
                        provider_id
                    ));
                    let out = AttemptOutcome::exhausted(response);
                    return if in_relay_chain {
                        out.with_relay_switch(RelaySwitch::SafeSameKey, Some("RelayDown"))
                    } else {
                        out
                    };
                }
                // Блок CDN — свойство канала: остальные ключи пойдут через тот
                // же заблокированный релей/прокси и получат тот же HTML. Не
                // перебираем пул и не крутим 20 пауз по 120 с.
                if kind == FailureKind::CdnBlocked {
                    let response = last.take().unwrap_or_else(|| {
                        openai_error(
                            StatusCode::BAD_GATEWAY,
                            format!(
                                "Провайдер «{}» заблокирован CDN-защитой до API",
                                provider_id
                            ),
                            "upstream_connection_error",
                        )
                    });
                    // ТЗ спеца 09.12.2026 (Q1): и середина, и последняя позиция
                    // связки возвращают один и тот же класс отказа участника —
                    // иначе многоключевой провайдер без карантина сожжёт весь
                    // пул об тот же Cloudflare следующими запросами.
                    if budget.in_combo() {
                        state.events().warn(format!(
                            "провайдер «{}»: канал заблокирован CDN — остальные ключи не перебираем, отдаём класс отказа участника",
                            provider_id
                        ));
                        let out = AttemptOutcome::exhausted_by(
                            MemberFailure::ProviderTransient,
                            response,
                        );
                        return if in_relay_chain {
                            out.with_relay_switch(RelaySwitch::SafeSameKey, Some("CdnBlocked"))
                        } else {
                            out
                        };
                    }
                    state.events().warn(format!(
                        "провайдер «{}»: канал заблокирован CDN — остальные ключи не перебираем, отдаём ошибку клиенту",
                        provider_id
                    ));
                    let out = AttemptOutcome::exhausted(response);
                    return if in_relay_chain {
                        out.with_relay_switch(RelaySwitch::SafeSameKey, Some("CdnBlocked"))
                    } else {
                        out
                    };
                }
                // ── Каскад-стоп (ТЗ спеца 10.12.2026): два разных ключа подряд ──
                // с неподсказанным `429 quota_exceeded` в одном запросе.
                // Нетронутые ключи пула (k3, k4…) остаются чистыми: волна
                // спадает за секунды, а сожжённые за 0 мс все аккаунты лежали
                // бы по 6 часов. В связке — следующему участнику с классом
                // ProviderTransient; в одиночном — конец запроса с последней
                // ошибкой, чистый ключ возьмёт уже следующий запрос после
                // спада волны.
                if kind == FailureKind::QuotaExceededUnhinted && unhinted_quota_streak >= 2 {
                    state.events().warn(format!(
                        "провайдер «{}»: два ключа подряд с неподсказанным 429 quota_exceeded — остальные ключи пула не трогаем, перебор в этом запросе остановлен",
                        provider_id
                    ));
                    if budget.in_combo() {
                        return AttemptOutcome::exhausted_by(
                            MemberFailure::ProviderTransient,
                            last.take().unwrap_or_else(|| {
                                openai_error(
                                    StatusCode::TOO_MANY_REQUESTS,
                                    format!(
                                        "Провайдер «{}» временно недоступен (HTTP 429)",
                                        provider_id
                                    ),
                                    "insufficient_quota",
                                )
                            }),
                        );
                    }
                    return AttemptOutcome::exhausted(last.take().unwrap_or_else(|| {
                        openai_error(
                            StatusCode::TOO_MANY_REQUESTS,
                            format!("Провайдер «{}» временно недоступен (HTTP 429)", provider_id),
                            "insufficient_quota",
                        )
                    }));
                }
                // ── Баг 1 (ТЗ спеца 09.12.2026): в связке transient не повторяем ──
                // Иначе один зависший участник бьётся в ту же пару
                // `(provider, key, model)` дважды: при `streak < 2` ключ в
                // кулдаун не ставится и `continue` уходит в ту же позицию с
                // паузой 0 мс — 504 съедает 30 с, тихий `HardCap` 60+30 с, до
                // 75 % бюджета связки на участника, который уже не отвечает.
                // Класс отказа участника отдаём сразу — решение «дальше» за
                // `route_user_combo`.
                if kind == FailureKind::ProviderTransient && budget.in_combo() {
                    return AttemptOutcome::exhausted_by(
                        MemberFailure::ProviderTransient,
                        last.take().unwrap_or_else(|| {
                            openai_error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                format!(
                                    "Провайдер «{}» временно недоступен (HTTP {})",
                                    provider_id,
                                    status.as_u16()
                                ),
                                "insufficient_quota",
                            )
                        }),
                    );
                }
                continue;
            }
            None => {
                // HTTP 2xx: канал жив, снимаем Degraded/окно отказов.
                let recovered = match probe_guard.take() {
                    Some(guard) => guard.settle_success(),
                    None => state.route_health().note_success(&route_key),
                };
                state.note_route_success(&route_key, recovered);
                // ── Окно «передумать»: ответ получен, но клиенту не отдан ────
                // Апстрим умеет сообщать об отказе внутри успешного потока:
                // HTTP 200 + `data: {"error":{...,"code":"upstream_busy"}}`. По
                // статусу это неотличимо от здорового ответа, поэтому решает
                // проба начала потока. Пока клиенту не ушёл ни один байт,
                // повтор другим ключом не создаёт склейки двух ответов —
                // инвариант модуля соблюдён. Как только префикс отдан, возврата
                // нет: ниже ни одного `continue` по ключу.
                let final_status = status;
                let content_type = response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                // Проба — только для потоков, размеченных кадрами, которые
                // адаптер умеет разбирать. Kiro (бинарный EventStream) сюда не
                // попадает: поиск `\n\n` в нём бессмыслен и добавил бы задержку.
                let inspectable = adapter.is_stream_response(&content_type)
                    && adapter.stream_frames_are_inspectable();

                let dump_ctx = crate::bodydump::DumpCtx {
                    dumper: state.dump(),
                    model: requested_model.to_string(),
                    provider: provider_id.clone(),
                    key: key_id.clone(),
                    started: attempt_started,
                };

                let passthrough = if inspectable {
                    match crate::streamprobe::probe_stream(
                        Box::pin(response.bytes_stream()),
                        adapter.as_ref(),
                        crate::streamprobe::ProbeLimits {
                            max_bytes: 64 * 1024,
                            hard_cap: probe_cap_for_attempt(
                                &config.retry,
                                &provider_id,
                                &upstream_model,
                                budget,
                                attempt_deadline,
                            ),
                        },
                    )
                    .await
                    {
                        crate::streamprobe::ProbeOutcome::Pass {
                            prefix,
                            rest,
                            reason,
                        } => {
                            // Пустой `200`: поток закрылся, не прислав ни одного
                            // содержательного кадра. Клиенту отдавать нечего —
                            // раньше такой ответ доходил до него как «успех с
                            // пустотой». Пока байт не ушло, попытку можно
                            // повторить (эксперт: empty 200 ретраится).
                            if reason == crate::streamprobe::PassReason::EndOfStream {
                                // Реакция — в общем `handle_empty_200` ниже:
                                // путь потока и путь обычного JSON должны
                                // дампить/считать/переключать участника
                                // одинаково. Здесь только переносим префикс.
                                Passthrough::Empty200 { body: prefix }
                            } else {
                                // Потолок пробы, а в префиксе — только SSE-комментарии
                                // (`: waiting for the model`, `: ping`): это ОЧЕРЕДЬ
                                // апстрима, а не размышление модели. Thinking-модель
                                // присылает `data:` role-чанк или молчит (пустой
                                // префикс сюда не попадает). Поток клиенту не отдан
                                // ни байтом — очередь считается занятостью, попытка
                                // повторяется (эксперт 02.12.2026; живой случай
                                // 100milionseek: busy-кадр приходит до ~160 с).
                                // В связке пустой префикс при `HardCap` — тоже зависание
                                // канала: заголовки `200` ушли, а байтов нет. Считать это
                                // «думающей моделью» нельзя, у связки есть следующий
                                // участник. Одиночному пути проброс оставляем: переходить
                                // некуда, а поздно пришедший кадр ещё может спасти ответ.
                                let silent_hard_cap = prefix.is_empty() && budget.in_combo();
                                if matches!(reason, crate::streamprobe::PassReason::HardCap)
                                    && (prefix_is_comments_only(&prefix) || silent_hard_cap)
                                {
                                    let waited = attempt_started.elapsed();
                                    // Очередь апстрима — провайдерная занятость:
                                    // ключ не кулдауним, растим серию.
                                    provider_transient_streak =
                                        provider_transient_streak.saturating_add(1);
                                    state.dump().response(
                                        requested_model,
                                        &provider_id,
                                        &key_id,
                                        final_status.as_u16(),
                                        waited.as_millis() as u64,
                                        false,
                                        &prefix,
                                        prefix.len() as u64,
                                        true,
                                    );
                                    state.events().warn(format!(
                                    "ключ {} провайдера «{}» ({}): апстрим держал запрос в очереди {} с и не прислал ни одного кадра данных — считаем занятостью{}",
                                    key_id,
                                    provider_id,
                                    route_note,
                                    waited.as_secs(),
                                    if in_relay_chain {
                                        ", слот комбо релеев недоступен — решение о переходе принимает комбо релеев"
                                    } else if budget.in_combo() {
                                        ", в связке не повторяем — отдаём класс отказа участника"
                                    } else {
                                        ", повторяем тем же ключом"
                                    }
                                ));
                                    if in_relay_chain {
                                        *deferred_failure = Some(DeferredFailure {
                                            ctx: observed_attempt.clone(),
                                            kind: AttemptOutcomeKind::Fail,
                                            elapsed_ms: waited.as_millis() as u64,
                                        });
                                    } else {
                                        observed_attempt.record_failure(
                                            AttemptOutcomeKind::Fail,
                                            waited.as_millis() as u64,
                                        );
                                    }
                                    last = Some(upstream_busy_response(
                                    &provider_id,
                                    &key_id,
                                    &crate::protocol::StreamError {
                                        code: Some("upstream_busy".to_string()),
                                        status: None,
                                        message: format!(
                                            "апстрим держал запрос в очереди {} с и не прислал ни одного кадра данных",
                                            waited.as_secs()
                                        ),
                                    },
                                    None,
                                ));
                                    // Баг 1 ТЗ 09.12.2026: 60 с + 30 с повтора — до
                                    // 75 % бюджета связки на участника, который уже
                                    // молчит. В связке выходим сразу.
                                    if budget.in_combo() {
                                        let out = AttemptOutcome::exhausted_by(
                                        MemberFailure::ProviderTransient,
                                        last.take().unwrap_or_else(|| {
                                            openai_error(
                                                StatusCode::TOO_MANY_REQUESTS,
                                                format!(
                                                    "Провайдер «{}» держал запрос в очереди и не ответил",
                                                    provider_id
                                                ),
                                                "insufficient_quota",
                                            )
                                        }),
                                    );
                                        return if in_relay_chain {
                                            out.with_relay_switch(
                                                RelaySwitch::SafeSameKey,
                                                Some("очередь апстрима не дождалась кадра"),
                                            )
                                        } else {
                                            out
                                        };
                                    }
                                    continue;
                                }
                                // Сдача пробы по тишине/потолку — не ошибка, но и не
                                // норма: поздняя ошибка апстрима уйдёт клиенту как
                                // есть, и failover не сработает. Без этой строки
                                // такой случай неотличим от здорового потока —
                                // именно на этом разбор 27.11.2026 и застрял.
                                if matches!(reason, crate::streamprobe::PassReason::HardCap) {
                                    state.events().warn(format!(
                                    "ключ {} провайдера «{}» ({}): проба не дождалась контента за {} с (потолок ожидания), отдаём поток как есть — поздняя ошибка апстрима клиенту не будет заменена",
                                    key_id,
                                    provider_id,
                                    route_note,
                                    attempt_started.elapsed().as_secs(),
                                ));
                                }
                                // Наблюдателю нужен TTFT, измеренный пробой: она уже
                                // прочитала первый содержательный кадр, и без якоря
                                // генерация получилась бы нулевой.
                                let observed_stream = observed_attempt
                                    .clone()
                                    .with_inspectable(true)
                                    .with_initial_ttft(
                                        matches!(reason, crate::streamprobe::PassReason::Content)
                                            .then(|| attempt_started.elapsed().as_millis() as u64),
                                    )
                                    // Поток уходит клиенту — его провал обязан
                                    // засчитаться источнику как failed.
                                    .with_client_flag(client_flag.clone());
                                build_stream_passthrough(
                                    final_status,
                                    content_type,
                                    prefix,
                                    rest,
                                    Some(dump_ctx),
                                    Some((
                                        provider.protocol,
                                        std::sync::Arc::from(provider.busy_error_codes.clone()),
                                    )),
                                    Some(observed_stream),
                                )
                            }
                        }
                        crate::streamprobe::ProbeOutcome::Broken(e) => {
                            // Обрыв до первого содержательного кадра: клиенту не
                            // ушло ни байта — попытку можно повторить.
                            observed_attempt.record_failure(
                                AttemptOutcomeKind::Fail,
                                attempt_started.elapsed().as_millis() as u64,
                            );
                            state.dump().transport_error(
                                requested_model,
                                &provider_id,
                                &key_id,
                                &crate::neterr::describe(&e),
                                attempt_started.elapsed().as_millis() as u64,
                            );
                            // Обрыв до данных — нестабильность провайдера, не
                            // ключа: не кулдауним и растим серию (пункт ТЗ).
                            provider_transient_streak = provider_transient_streak.saturating_add(1);
                            state.events().warn(format!(
                                "ключ {} провайдера «{}» ({}): поток оборвался до первого кадра ({}){}",
                                key_id,
                                provider_id,
                                route_note,
                                crate::neterr::describe(&e),
                                if budget.in_combo() {
                                    " — в связке не повторяем, отдаём класс отказа участника"
                                } else {
                                    ", повторяем тем же ключом"
                                }
                            ));
                            last = Some(openai_error(
                                StatusCode::BAD_GATEWAY,
                                stream_broken_message(
                                    up.primary_route().is_relay(),
                                    &route_note,
                                    &provider_id,
                                    &e,
                                ),
                                "upstream_read_error",
                            ));
                            // Баг 1 ТЗ 09.12.2026: в связке второй удар в ту же
                            // пару не делаем — участник честно сообщает класс.
                            if budget.in_combo() {
                                return AttemptOutcome::exhausted_by(
                                    MemberFailure::ProviderTransient,
                                    last.take().unwrap_or_else(|| {
                                        openai_error(
                                            StatusCode::BAD_GATEWAY,
                                            format!(
                                                "Провайдер «{}» оборвал поток до первого кадра",
                                                provider_id
                                            ),
                                            "upstream_read_error",
                                        )
                                    }),
                                );
                            }
                            continue;
                        }
                        crate::streamprobe::ProbeOutcome::Error {
                            error,
                            prefix,
                            rest: _rest,
                        } => {
                            // Класс отказа — по паре обозначений: строковый код
                            // (`upstream_busy`) или числовой/gRPC (Google кладёт
                            // `code: 503` числом и `status: "UNAVAILABLE"`).
                            let busy = busy_kind_for_codes(
                                error.code.as_deref(),
                                error.status.as_deref(),
                                &provider.busy_error_codes,
                            );
                            match busy {
                                Some(kind) => {
                                    // «Занято»: ключ не виноват, апстрим просит
                                    // подождать. Ключ не кулдауним, растим серию
                                    // (иначе после первого busy уходим на другой
                                    // ключ и гоняем пул по кругу), наружу — 429.
                                    // В связке повтора нет (баг 1 ТЗ 09.12.2026):
                                    // второй удар в ту же пару съедал бюджет.
                                    // Класс отказа участника берём из самого
                                    // класса кадра, а не из константы.
                                    let member_failure = if kind == FailureKind::ChannelBusy {
                                        MemberFailure::ChannelBusy
                                    } else {
                                        MemberFailure::ProviderTransient
                                    };
                                    provider_transient_streak =
                                        provider_transient_streak.saturating_add(1);
                                    state.dump().response(
                                        requested_model,
                                        &provider_id,
                                        &key_id,
                                        final_status.as_u16(),
                                        attempt_started.elapsed().as_millis() as u64,
                                        false,
                                        &prefix,
                                        prefix.len() as u64,
                                        true,
                                    );
                                    state.events().warn(format!(
                                        "ключ {} провайдера «{}» ({}): апстрим занят ({}){}",
                                        key_id,
                                        provider_id,
                                        route_note,
                                        error.code.as_deref().unwrap_or("busy"),
                                        if budget.in_combo() {
                                            " — в связке не повторяем, отдаём класс отказа участника"
                                        } else {
                                            ", пауза и повтор тем же ключом"
                                        }
                                    ));
                                    observed_attempt.record_failure(
                                        AttemptOutcomeKind::Fail,
                                        attempt_started.elapsed().as_millis() as u64,
                                    );
                                    last = Some(upstream_busy_response(
                                        &provider_id,
                                        &key_id,
                                        &error,
                                        None,
                                    ));
                                    // Баг 1 ТЗ 09.12.2026: busy-кадр в связке —
                                    // это тоже transient, повторять его нельзя.
                                    if budget.in_combo() {
                                        return AttemptOutcome::exhausted_by(
                                            member_failure,
                                            last.take().unwrap_or_else(|| {
                                                openai_error(
                                                    StatusCode::TOO_MANY_REQUESTS,
                                                    format!(
                                                        "Апстрим провайдера «{}» занят",
                                                        provider_id
                                                    ),
                                                    "insufficient_quota",
                                                )
                                            }),
                                        );
                                    }
                                    continue;
                                }
                                // Не «занято»: кадр может быть квотой или
                                // мёртвым ключом внутри 200 SSE. Такое лечится
                                // сменой ключа, а не отдачей клиенту как
                                // «успешного» потока.
                                None => {
                                    // Класс первого кадра — всегда решение об исходе
                                    // участника: до клиента не ушло ни байта, поэтому
                                    // кадр с ошибкой не может стать «здоровым потоком».
                                    let kind = classify_probe_error(
                                        &error,
                                        &provider.busy_error_codes,
                                        &config.retry.quota_error_markers,
                                    )
                                    .unwrap_or(FailureKind::Unknown);
                                    // Проблема ключа (включая лимит скорости) лечится
                                    // сменой ключа, а не отдачей ошибки клиенту.
                                    let key_problem = matches!(
                                        kind,
                                        FailureKind::KeyDead
                                            | FailureKind::KeyExhausted
                                            | FailureKind::ModelQuotaExhausted
                                            | FailureKind::KeyRateLimit
                                    );
                                    if key_problem {
                                        let is_fixed = key_id == "oauth" || key_id == "keyless";
                                        observed_attempt.record_failure(
                                            AttemptOutcomeKind::KeyFail,
                                            attempt_started.elapsed().as_millis() as u64,
                                        );
                                        state.dump().response(
                                            requested_model,
                                            &provider_id,
                                            &key_id,
                                            final_status.as_u16(),
                                            attempt_started.elapsed().as_millis() as u64,
                                            false,
                                            &prefix,
                                            prefix.len() as u64,
                                            true,
                                        );
                                        if !is_fixed {
                                            state.rotation().mark_failure_for(
                                                &provider_id,
                                                &key_id,
                                                kind,
                                                None,
                                                Some(&upstream_model),
                                            );
                                            if kind.deactivates_key() {
                                                deactivate_key(&state, &provider_id, &key_id);
                                            }
                                        }
                                        provider_transient_streak = 0;
                                        state.events().error(format!(
                                            "ключ {} провайдера «{}» ({}): внутри 200 SSE пришёл отказ ключа ({}: {}), берём другой ключ",
                                            key_id,
                                            provider_id,
                                            route_note,
                                            error.code.as_deref().unwrap_or("error"),
                                            error.message.chars().take(200).collect::<String>()
                                        ));
                                        // Баг 2 (ТЗ спеца 09.12.2026): статус наружу
                                        // должен совпадать с классом. Раньше всё,
                                        // что не `deactivates_key()`, становилось
                                        // `402`, и лимит скорости ключа (`429`)
                                        // выглядел для клиента как «оплатите счёт».
                                        let status = if kind.deactivates_key() {
                                            StatusCode::UNAUTHORIZED
                                        } else if kind == FailureKind::KeyRateLimit {
                                            StatusCode::TOO_MANY_REQUESTS
                                        } else {
                                            StatusCode::PAYMENT_REQUIRED
                                        };
                                        last = Some(openai_error(
                                            status,
                                            format!(
                                                "[провайдер {}, ключ {}] {}",
                                                provider_id, key_id, error.message
                                            ),
                                            openai_error_type(kind),
                                        ));
                                        continue;
                                    }
                                    // ── Канал модели занят внутри `200 SSE` ─────────
                                    // `model_concurrency` / `admission_queue_timeout` /
                                    // «channel rate limit reached for model»: занята
                                    // пара «провайдер + модель», смена ключа бесполезна.
                                    // Баг 2 (ТЗ спеца 09.12.2026): раньше такой кадр
                                    // падал в ветку transient (502 + повтор) и класс
                                    // участника терялся. В связке — класс участника и
                                    // сразу дальше; на одиночном пути — короткая пауза
                                    // и повтор тем же каналом (как в ветке HTTP-статуса).
                                    if kind == FailureKind::ChannelBusy {
                                        observed_attempt.record_failure(
                                            AttemptOutcomeKind::Fail,
                                            attempt_started.elapsed().as_millis() as u64,
                                        );
                                        state.dump().response(
                                            requested_model,
                                            &provider_id,
                                            &key_id,
                                            final_status.as_u16(),
                                            attempt_started.elapsed().as_millis() as u64,
                                            false,
                                            &prefix,
                                            prefix.len() as u64,
                                            true,
                                        );
                                        let response = upstream_busy_response(
                                            &provider_id,
                                            &key_id,
                                            &error,
                                            None,
                                        );
                                        if budget.in_combo() {
                                            state.events().warn(format!(
                                                "ключ {} провайдера «{}» ({}): канал модели «{}» занят внутри 200 SSE ({}) — ключ не виноват, отдаём класс отказа участника",
                                                key_id,
                                                provider_id,
                                                route_note,
                                                upstream_model,
                                                error.code.as_deref().unwrap_or("busy")
                                            ));
                                            return AttemptOutcome::member_unavailable_by(
                                                MemberFailure::ChannelBusy,
                                                response,
                                            );
                                        }
                                        if attempts_used < max_attempts {
                                            state.events().warn(format!(
                                                "ключ {} провайдера «{}» ({}): канал модели «{}» занят внутри 200 SSE — пауза {} с и повтор тем же ключом",
                                                key_id,
                                                provider_id,
                                                route_note,
                                                upstream_model,
                                                CHANNEL_BUSY_RETRY_PAUSE.as_secs()
                                            ));
                                            match sleep_with_notify(
                                                CHANNEL_BUSY_RETRY_PAUSE,
                                                wait_notify.as_ref(),
                                                attempts_used,
                                                max_attempts,
                                                || state.is_draining(),
                                            )
                                            .await
                                            {
                                                WaitOutcome::Elapsed => {}
                                                WaitOutcome::ClientGone => {
                                                    return AttemptOutcome::exhausted(
                                                        cancelled_response(requested_model),
                                                    )
                                                }
                                                WaitOutcome::Draining => {
                                                    return AttemptOutcome::exhausted(
                                                        draining_response(),
                                                    )
                                                }
                                            }
                                            last = Some(response);
                                            continue;
                                        }
                                        return AttemptOutcome::exhausted_by(
                                            MemberFailure::ChannelBusy,
                                            response,
                                        );
                                    }
                                    // ── Модель недоступна внутри `200 SSE` ──────────
                                    // `404 model not found` числом/строкой в кадре:
                                    // это свойство провайдера/тарифа, а не ключа.
                                    // Баг 2 (ТЗ спеца 09.12.2026): в комбо — класс
                                    // участника и сразу дальше, на одиночном пути —
                                    // штатные `MODEL_UNAVAILABLE_RETRIES`.
                                    if kind == FailureKind::ModelUnavailable {
                                        observed_attempt.record_failure(
                                            AttemptOutcomeKind::Fail,
                                            attempt_started.elapsed().as_millis() as u64,
                                        );
                                        state.dump().response(
                                            requested_model,
                                            &provider_id,
                                            &key_id,
                                            final_status.as_u16(),
                                            attempt_started.elapsed().as_millis() as u64,
                                            false,
                                            &prefix,
                                            prefix.len() as u64,
                                            true,
                                        );
                                        let response = openai_error(
                                            StatusCode::BAD_GATEWAY,
                                            format!(
                                                "[провайдер {}, ключ {}] {}",
                                                provider_id, key_id, error.message
                                            ),
                                            openai_error_type(kind),
                                        );
                                        if !budget.in_combo()
                                            && !state.is_draining()
                                            && model_unavailable_retries < MODEL_UNAVAILABLE_RETRIES
                                            && attempts_used < max_attempts
                                        {
                                            model_unavailable_retries += 1;
                                            state.events().warn(format!(
                                                "ключ {} провайдера «{}» ({}): модель «{}» недоступна внутри 200 SSE — временный отказ роутера, повтор {}/{}",
                                                key_id,
                                                provider_id,
                                                route_note,
                                                upstream_model,
                                                model_unavailable_retries,
                                                MODEL_UNAVAILABLE_RETRIES
                                            ));
                                            match sleep_with_notify(
                                                MODEL_UNAVAILABLE_RETRY_PAUSE,
                                                wait_notify.as_ref(),
                                                attempts_used,
                                                max_attempts,
                                                || state.is_draining(),
                                            )
                                            .await
                                            {
                                                WaitOutcome::Elapsed => {}
                                                WaitOutcome::ClientGone => {
                                                    return AttemptOutcome::exhausted(
                                                        cancelled_response(requested_model),
                                                    )
                                                }
                                                WaitOutcome::Draining => {
                                                    return AttemptOutcome::exhausted(
                                                        draining_response(),
                                                    )
                                                }
                                            }
                                            last = Some(response);
                                            continue;
                                        }
                                        state.events().warn(format!(
                                            "ключ {} провайдера «{}» ({}): модель «{}» недоступна внутри 200 SSE — участник исчерпан, ключ не виноват",
                                            key_id, provider_id, route_note, upstream_model
                                        ));
                                        return AttemptOutcome::member_unavailable_by(
                                            MemberFailure::ModelUnavailable,
                                            response,
                                        );
                                    }
                                    // Не проблема ключа: ошибка первого кадра — отказ участника.
                                    // Клиенту ещё не ушло ни байта, поэтому исход
                                    // можно заменить честной ошибкой: связка перейдёт
                                    // к следующему, одиночный путь получит отказ
                                    // вместо «успешного» потока с ошибкой внутри.
                                    provider_transient_streak =
                                        provider_transient_streak.saturating_add(1);
                                    observed_attempt.record_failure(
                                        AttemptOutcomeKind::Fail,
                                        attempt_started.elapsed().as_millis() as u64,
                                    );
                                    state.dump().response(
                                        requested_model,
                                        &provider_id,
                                        &key_id,
                                        final_status.as_u16(),
                                        attempt_started.elapsed().as_millis() as u64,
                                        false,
                                        &prefix,
                                        prefix.len() as u64,
                                        true,
                                    );
                                    state.events().warn(format!(
                                        "ключ {} провайдера «{}» ({}): ошибка в первом кадре HTTP 200 ({:?}): {} — участник не принял запрос{}",
                                        key_id,
                                        provider_id,
                                        route_note,
                                        kind,
                                        error.message.chars().take(200).collect::<String>(),
                                        if budget.in_combo() {
                                            ", в связке не повторяем — отдаём класс отказа участника"
                                        } else {
                                            ", пробуем дальше"
                                        }
                                    ));
                                    last = Some(openai_error(
                                        StatusCode::BAD_GATEWAY,
                                        format!(
                                            "[провайдер {}, ключ {}] {}",
                                            provider_id, key_id, error.message
                                        ),
                                        openai_error_type(kind),
                                    ));
                                    // Баг 1 ТЗ 09.12.2026: в связке transient-кадр
                                    // не повторяем — второй удар в ту же пару
                                    // (provider, key, model) съедал бы бюджет связки.
                                    if budget.in_combo() {
                                        return AttemptOutcome::exhausted_by(
                                            MemberFailure::ProviderTransient,
                                            last.take().unwrap_or_else(|| {
                                                openai_error(
                                                    StatusCode::BAD_GATEWAY,
                                                    format!(
                                                        "[провайдер {}] {}",
                                                        provider_id, error.message
                                                    ),
                                                    "upstream_error",
                                                )
                                            }),
                                        );
                                    }
                                    continue;
                                }
                            }
                        }
                    }
                } else {
                    // P10–P11 (D1b): буферизованный ответ получает ЛОКАЛЬНЫЙ
                    // флаг попытки (исход переносится на флаг запроса только в
                    // точке возврата готового ответа ниже), поток — флаг
                    // запроса сразу: он уходит клиенту целиком.
                    let body_flag = if adapter.is_stream_response(&content_type) {
                        client_flag.clone()
                    } else {
                        attempt_flag.clone()
                    };
                    build_passthrough_response(
                        response,
                        adapter.as_ref(),
                        Some(dump_ctx),
                        // Обычный JSON разбирается тем же адаптером, что и
                        // поток: `response_is_empty` — его правило. Kiro
                        // остаётся ненаблюдаемым (`stream_frames_are_inspectable`
                        // = false), его тело не судим.
                        Some(
                            observed_attempt
                                .clone()
                                .with_inspectable(adapter.stream_frames_are_inspectable())
                                .with_client_flag(body_flag),
                        ),
                        attempt_deadline,
                        sole_deadline,
                    )
                    .await
                };
                let (passthrough_response, body_hint) = match passthrough {
                    Passthrough::Ready {
                        response,
                        body_hint,
                    } => {
                        // P10–P11 (D1b): перенос исхода ЛОКАЛЬНОЙ попытки на флаг
                        // запроса — только здесь, когда ответ точно уходит
                        // клиенту. `body_hint.is_some()` = ответ буферизованный
                        // (у потокового `Ready` подсказки нет, и его наблюдатель
                        // уже привязан к флагу запроса напрямую). Промежуточные
                        // попытки (ошибка/пустой 200/перебор ключей) флаг запроса
                        // не портили: ретрай с `200 error`, а затем успех — ok.
                        if body_hint.is_some() && attempt_flag.is_failed() {
                            client_flag.mark_failed();
                        }
                        (response, body_hint)
                    }
                    Passthrough::Empty200 { body } => {
                        // Пустой HTTP 200: ни dump, ни record_buffered здесь
                        // уже не было — единая реакция ниже. В связке helper
                        // вернёт исход участника, на одиночном пути положит
                        // `last` и мы повторим тем же ключом.
                        if let Some(outcome) = handle_empty_200(
                            state,
                            requested_model,
                            &provider_id,
                            &key_id,
                            &route_note,
                            final_status,
                            attempt_started,
                            &body,
                            &observed_attempt,
                            &mut provider_transient_streak,
                            &mut last,
                            budget.in_combo(),
                        ) {
                            return outcome;
                        }
                        continue;
                    }
                    Passthrough::ReadFailed { error } => {
                        // Заголовки 2xx пришли, но тело не дочиталось до
                        // клиенту ни байтом: это отказ слота/канала до коммита.
                        // Никаких mark_success/HTTP 200/served — единый
                        // обработчик решает, переключить слот или повторить.
                        if let Some(outcome) = handle_pre_response_error(
                            &state,
                            &config,
                            &provider_id,
                            &key_id,
                            &route_key,
                            &route_note,
                            up.primary_route().is_relay(),
                            error,
                            true,
                            requested_model,
                            payload_len,
                            &attempted,
                            budget,
                            in_relay_chain,
                            attempt_started,
                            &observed_attempt,
                            &mut probe_guard,
                            &mut provider_transient_streak,
                            deferred_failure,
                            &mut last,
                        ) {
                            if outcome.relay_switch == RelaySwitch::AmbiguousDelivery {
                                lock_ambiguous(&ambiguous).mark_key(&provider_id, &key_id);
                                if !in_relay_chain {
                                    if has_other_eligible_key(
                                        &state,
                                        &provider,
                                        allowed_keys,
                                        &upstream_model,
                                        &ambiguous,
                                    ) {
                                        state.events().warn(format!(
                                            "провайдер «{}»: обрыв чтения ответа ключа {} — доставка неоднозначна, переключаемся на другой ключ (без глобального кулдауна)",
                                            provider_id, key_id
                                        ));
                                        provider_transient_streak = 0;
                                        continue;
                                    }
                                    if lock_ambiguous(&ambiguous).allow_same_key_retry(&provider_id) {
                                        state.events().warn(format!(
                                            "провайдер «{}»: доставка предыдущей попытки неоднозначна; запасного ключа нет — делаем единственную повторную попытку на следующем слоте (возможен 429)",
                                            provider_id
                                        ));
                                        // streak НЕ сбрасываем: см. ветку выше.
                                        continue;
                                    }
                                }
                            }
                            return outcome;
                        }
                        continue;
                    }
                };
                let body_hint = summarize(body_hint.as_deref());
                state.events().info(format!(
                    "ответ {} от провайдера «{}» ключ {} (HTTP {}){}",
                    requested_model,
                    provider_id,
                    key_id,
                    final_status.as_u16(),
                    body_hint
                ));
                if attempted.len() > 1 {
                    state.events().warn(format!(
                        "запрос {} выполнен с ретраем по ключам: {}",
                        requested_model,
                        attempted.join(" → ")
                    ));
                }
                state
                    .rotation()
                    .mark_success_for(&provider_id, &key_id, Some(&upstream_model));
                return AttemptOutcome::served(attach_permits(
                    passthrough_response,
                    key_permit.into_iter().chain(model_permit).collect(),
                ));
            }
        }
    }

    // ── Все ключи провайдера отказали ───────────────────────────────────────
    state.events().error(format!(
        "запрос {} не выполнен: отказали все ключи провайдера «{}» ({})",
        requested_model,
        provider_id,
        attempted.join(", ")
    ));
    // Конец цикла без явного исхода: попытки были, но участник так и не отдал
    // ответ (лимит попыток, бюджет перехода, пауза провайдера). Это факт об
    // участнике — связка запомнит его отказ. Если обращений к апстриму не было
    // вовсе (например, сломана конфигурация ключей), вердикт нейтральный:
    // участник тут ни при чём.
    let response = last.unwrap_or_else(|| {
        if state.is_draining() {
            draining_response()
        } else {
            openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "У провайдера «{}» не осталось ключей для запроса",
                    provider_id
                ),
                "insufficient_quota",
            )
        }
    });
    // Остановка из-за мягкого обновления — не отказ провайдера: вердикт
    // нейтральный, иначе drain навешивал бы карантин на здорового участника.
    if attempted.is_empty() {
        AttemptOutcome::skipped(response)
    } else if state.is_draining() {
        AttemptOutcome::exhausted(response)
    } else {
        AttemptOutcome::exhausted_by(MemberFailure::ProviderTransient, response)
    }
}

/// Что-то, что удалось отдать клиенту, плюс короткая выжимка для журнала.
///
/// До коммита ответа клиенту ошибки чтения — отдельный вариант `ReadFailed`:
/// вызывающий не имеет права логировать HTTP 200/считать ключ успешным и
/// обязан провести ошибку через единый обработчик пред-ответных сбоев.
enum Passthrough {
    /// Готовый ответ клиенту; `body_hint` — первые символы тела (не поток).
    Ready {
        response: Response,
        body_hint: Option<String>,
    },
    /// Нестримовый/потоковый пустой HTTP 200: тело ещё не отдано.
    Empty200 { body: Bytes },
    /// Тело 2xx не прочитано (таймаут попытки или обрыв).
    ReadFailed { error: PreResponseError },
}

/// Единая реакция на пустой HTTP 200 (0 completion-токенов либо поток,
/// закрывшийся без контента).
///
/// Вызывается из одного места в `route_provider_inner` для обоих путей:
/// проба потока вернула `EndOfStream` и нестримовый `response_is_empty`.
/// Возвращает `Some(исход)` только в связке: участник исчерпан классом
/// `ProviderTransient`, и `route_user_combo` решает, идти ли дальше. На
/// одиночном пути `None` — вызывающий кладёт `last` и повторяет тем же ключом.
#[allow(clippy::too_many_arguments)]
fn handle_empty_200(
    state: &AppState,
    requested_model: &str,
    provider_id: &str,
    key_id: &str,
    route_note: &str,
    final_status: StatusCode,
    attempt_started: Instant,
    body: &[u8],
    observed_attempt: &crate::observe::ObserveCtx,
    provider_transient_streak: &mut u32,
    last: &mut Option<Response>,
    in_combo: bool,
) -> Option<AttemptOutcome> {
    // Дамп — ровно один раз и только здесь: build_passthrough_response для
    // пустого нестрима тело не пишет, проба потока — тоже (префикс приходит
    // сюда). Иначе пустой ответ занимал бы два файла и две метрики.
    state.dump().response(
        requested_model,
        provider_id,
        key_id,
        final_status.as_u16(),
        attempt_started.elapsed().as_millis() as u64,
        false,
        body,
        body.len() as u64,
        true,
    );
    *provider_transient_streak = provider_transient_streak.saturating_add(1);
    state.events().warn(format!(
        "ключ {} провайдера «{}» ({}): пустой HTTP 200 (0 completion-токенов / поток закрылся без контента){}",
        key_id,
        provider_id,
        route_note,
        if in_combo {
            " — в связке не повторяем, отдаём класс отказа участника"
        } else {
            ", повторяем тем же ключом"
        }
    ));
    // Метрика: пустой 200 — отказ провайдера, а не «ответ без usage».
    observed_attempt.record_failure(
        AttemptOutcomeKind::Fail,
        attempt_started.elapsed().as_millis() as u64,
    );
    let response = openai_error(
        StatusCode::BAD_GATEWAY,
        format!(
            "Провайдер «{}» вернул пустой ответ: HTTP 200 без сгенерированного контента",
            provider_id
        ),
        "upstream_empty_response",
    );
    if in_combo {
        // Баг 1 ТЗ 09.12.2026: в связке второй удар в ту же пару не делаем.
        return Some(AttemptOutcome::exhausted_by(
            MemberFailure::ProviderTransient,
            response,
        ));
    }
    *last = Some(response);
    None
}

/// Превратить ответ апстрима в ответ клиенту без буферизации потока.
///
/// Потоковость определяет адаптер по content-type (`text/event-stream` у
/// OpenAI, бинарный EventStream у Kiro): тело переносится чанками через
/// `Body::from_stream(reqwest_stream)` — ни байта не копится в памяти, задержка
/// между токенами определяется только сетью. Иначе тело читается целиком — там
/// буферизация обязательна, иначе клиент не узнает длину ответа.
///
/// `dump` — контекст файлового дампа тел ([`crate::bodydump`]): стрим
/// оборачивается в tee-обёртку (клиенту — тот же поток, копия капится в дамп
/// и записывается один раз на завершении/обрыве), нестримовое тело дампится
/// целиком из уже прочитанных байтов.
async fn build_passthrough_response(
    upstream: reqwest::Response,
    adapter: &dyn crate::protocol::VendorProtocol,
    dump: Option<crate::bodydump::DumpCtx>,
    observer: Option<crate::observe::ObserveCtx>,
    attempt_deadline: Option<Instant>,
    sole_deadline: Option<Instant>,
) -> Passthrough {
    let status = upstream.status();
    let content_type = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if adapter.is_stream_response(&content_type) {
        let stream = upstream.bytes_stream();
        // Обёртки вешаются изнутри наружу: наблюдатель ближе всех к апстриму
        // (он видит сырые байты и не зависит от правок кадров), TeeBody —
        // снаружи (пишет в дамп уже то, что ушло клиенту).
        let stream: std::pin::Pin<
            Box<dyn futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send>,
        > = match observer {
            Some(ctx) => Box::pin(ctx.observer(stream)),
            None => Box::pin(stream),
        };
        let body = match dump {
            Some(ctx) => {
                Body::from_stream(crate::bodydump::TeeBody::new(stream, status.as_u16(), ctx))
            }
            None => Body::from_stream(stream),
        };
        let response = Response::builder()
            .status(status)
            // Content-Type берём у апстрима: он знает, что именно прислал.
            .header("content-type", content_type)
            // Без content-length: длина потока неизвестна заранее. Любой
            // пересчитанный content-length «схлопнул» бы поток.
            .header("cache-control", "no-cache")
            .header("x-accel-buffering", "no")
            .body(body)
            // Ошибка сборки возможна только при невалидном статус-коде, которого
            // здесь быть не может (status пришёл из reqwest). Отдаём 502, чтобы
            // клиент не увидел панику.
            .unwrap_or_else(|_| {
                openai_error(
                    StatusCode::BAD_GATEWAY,
                    "Не удалось собрать ответ",
                    "gateway_error",
                )
            });
        return Passthrough::Ready {
            response,
            body_hint: None,
        };
    }

    match run_with_deadline(
        attempt_deadline,
        "чтение тела ответа 2xx",
        sole_deadline,
        upstream.bytes(),
    )
    .await
    {
        Ok(bytes) => {
            // Пустой нестримовый 200 решает адаптер (SSOT `response_is_empty`).
            // Тело ещё не ушло клиенту: не дампим и не пишем метрику здесь —
            // возвращаем байты, `route_provider_inner` вызовет единый
            // `handle_empty_200` ровно один раз.
            if adapter.response_is_empty(&content_type, &bytes) {
                return Passthrough::Empty200 { body: bytes };
            }
            let hint = String::from_utf8_lossy(&bytes[..bytes.len().min(400)]).to_string();
            if let Some(ctx) = observer {
                // Нестримовой ответ читается целиком — `usage` и его исход
                // берутся из тела один раз, здесь же. Content-type важен:
                // не-JSON (HTML CDN, бинарь) адаптер не судит.
                ctx.record_buffered_with_type(&content_type, &bytes);
            }
            if let Some(ctx) = dump {
                ctx.dumper.response(
                    &ctx.model,
                    &ctx.provider,
                    &ctx.key,
                    status.as_u16(),
                    ctx.started.elapsed().as_millis() as u64,
                    false,
                    &bytes,
                    bytes.len() as u64,
                    true,
                );
            }
            let response = Response::builder()
                .status(status)
                .header(
                    "content-type",
                    if content_type.is_empty() {
                        "application/json".to_string()
                    } else {
                        content_type
                    },
                )
                .header("content-length", bytes.len())
                .body(Body::from(bytes))
                .unwrap_or_else(|_| {
                    openai_error(
                        StatusCode::BAD_GATEWAY,
                        "Не удалось собрать ответ",
                        "gateway_error",
                    )
                });
            Passthrough::Ready {
                response,
                body_hint: Some(hint),
            }
        }
        Err(error) => {
            // Ни dump, ни метрику здесь не пишем: единый обработчик
            // пред-ответных ошибок сделает это ровно один раз и решит, можно
            // ли переключить слот/повторить попытку.
            Passthrough::ReadFailed { error }
        }
    }
}

/// Удержать анти-бан пропуск до конца тела ответа.
///
/// `Semaphore::acquire_owned` освобождает пропуск при `Drop`. Прикрепив его к
/// телу, получаем ровно нужную семантику: слот ключа занят, пока клиент
/// читает поток (или пока поток не оборвался). Для нестримового ответа то же
/// самое: пропуск умирает вместе с телом.
fn attach_permits(response: Response, permits: Vec<tokio::sync::OwnedSemaphorePermit>) -> Response {
    if permits.is_empty() {
        return response;
    }
    let (parts, body) = response.into_parts();
    let stream = PermitStream {
        inner: body.into_data_stream(),
        _permits: permits,
    };
    Response::from_parts(parts, Body::from_stream(stream))
}

/// Поток, владеющий пропусками семафоров: освобождает при завершении/обрыве.
/// Пропусков может быть два — ключа и канала модели; оба живут до конца тела.
struct PermitStream<S> {
    inner: S,
    _permits: Vec<tokio::sync::OwnedSemaphorePermit>,
}

impl<S: futures_util::Stream + Unpin> futures_util::Stream for PermitStream<S> {
    type Item = S::Item;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        std::pin::Pin::new(&mut this.inner).poll_next(cx)
    }
}

/// Повесить RAII-счётчик активного запроса на тело ответа.
///
/// Пока клиент не дочитал тело (включая SSE-поток), шлюз видит запрос
/// активным и graceful-обновление не начинает остановку. Дроп тела (конец
/// потока или обрыв клиента) снимает счётчик сам — отдельного «финала» нет,
/// поэтому забыть о нём невозможно.
/// Вешает RAII-счётчик активного запроса на тело ответа.
///
/// Живёт до последнего байта, включая SSE-поток: drain ждёт реальные
/// генерации, а не только отдачу заголовков. Вызывается middleware
/// ([`crate::server::drain_gate`]) — сам `chat_completions` в подсчёте не
/// участвует, чтобы не считать один запрос дважды.
pub(crate) fn attach_inflight(
    response: Response,
    inflight: crate::app::ProxyInflightGuard,
) -> Response {
    let (parts, body) = response.into_parts();
    let stream = InflightStream {
        inner: body.into_data_stream(),
        _inflight: inflight,
    };
    Response::from_parts(parts, Body::from_stream(stream))
}

/// Поток, владеющий счётчиком активного прокси-запроса.
struct InflightStream<S> {
    inner: S,
    _inflight: crate::app::ProxyInflightGuard,
}

impl<S: futures_util::Stream + Unpin> futures_util::Stream for InflightStream<S> {
    type Item = S::Item;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        std::pin::Pin::new(&mut this.inner).poll_next(cx)
    }
}

/// Собрать потоковый ответ из уже прочитанного префикса и продолжения потока.
///
/// Проба начала потока ([`crate::streamprobe`]) забирает первые байты себе —
/// их нельзя выбросить: клиент должен получить исходную последовательность
/// байт. Поэтому префикс уходит первым чанком, дальше идёт `rest`. Для дампа
/// поток оборачивается в tee целиком (префикс + остаток) — файл видит то же,
/// что клиент.
fn build_stream_passthrough<S>(
    status: StatusCode,
    content_type: String,
    prefix: Bytes,
    rest: S,
    dump: Option<crate::bodydump::DumpCtx>,
    rewriter: Option<(
        cloud_routers_core::protocol::VendorProtocol,
        std::sync::Arc<[String]>,
    )>,
    observer: Option<crate::observe::ObserveCtx>,
) -> Passthrough
where
    S: futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send + Unpin + 'static,
{
    let stream = futures_util::stream::iter(std::iter::once(Ok::<Bytes, reqwest::Error>(prefix)))
        .chain(rest);
    // Порядок обёрток (вердикт эксперта): upstream → AttemptObserver →
    // StreamFrameRewriter → TeeBody. Наблюдатель обязан видеть СЫРЫЕ байты:
    // рерайтер подменяет кадры ошибок, и токены считались бы по подменённому
    // тексту. Дамп — снаружи, он пишет то, что реально ушло клиенту.
    let stream: std::pin::Pin<
        Box<dyn futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send>,
    > = match observer {
        Some(ctx) => Box::pin(ctx.observer(stream)),
        None => Box::pin(stream),
    };
    let inspectable = matches!(rewriter, Some(_));
    let stream: std::pin::Pin<
        Box<dyn futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send>,
    > = match rewriter {
        Some((protocol, busy_extra)) => Box::pin(crate::streamrewrite::StreamFrameRewriter::new(
            stream, protocol, busy_extra,
        )),
        None => stream,
    };
    // Reasoning-only guard — ПОСЛЕ рерайтера: он должен видеть поток в том
    // виде, в каком он уйдёт клиенту (подменённые кадры ошибок уже содержат
    // `error`, и вторую ошибку guard не добавит). Только SSE-потоки: путь
    // неинспектируемых протоколов (Kiro) сюда не попадает.
    let stream: std::pin::Pin<
        Box<dyn futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send>,
    > = if inspectable {
        Box::pin(crate::streamguard::ReasoningOnlyGuard::new(stream))
    } else {
        stream
    };
    let body = match dump {
        Some(ctx) => Body::from_stream(crate::bodydump::TeeBody::new(stream, status.as_u16(), ctx)),
        None => Body::from_stream(stream),
    };
    let response = Response::builder()
        .status(status)
        .header("content-type", content_type)
        // Без content-length: длина потока неизвестна заранее.
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(body)
        .unwrap_or_else(|_| {
            openai_error(
                StatusCode::BAD_GATEWAY,
                "Не удалось собрать ответ",
                "gateway_error",
            )
        });
    Passthrough::Ready {
        response,
        body_hint: None,
    }
}

/// Ответ клиенту, когда апстрим «занят» (ошибка пришла внутри потока).
///
/// Наружу — **429**, а не исходный статус: 429 понимают и ретраят все клиенты
/// (Cursor, Cline, Roo, ZCode), тогда как 200 с error-кадром или нестандартный
/// 529 — нет. Исходный код апстрима (`upstream_busy`) сохраняется в теле:
/// диагностика не теряется, а `type` приведён к OpenAI-форме. `retry_after`
/// (если апстрим назвал срок) становится заголовком `Retry-After` — нижней
/// границей ожидания для клиента.
fn upstream_busy_response(
    provider_id: &str,
    key_id: &str,
    error: &crate::protocol::StreamError,
    retry_after: Option<Duration>,
) -> Response {
    let body = json!({
        "error": {
            "message": format!("[провайдер {}, ключ {}] {}", provider_id, key_id, error.message),
            "type": "rate_limit_error",
            "param": serde_json::Value::Null,
            "code": error.code,
        }
    });
    with_retry_after(
        (StatusCode::TOO_MANY_REQUESTS, axum::Json(body)).into_response(),
        StatusCode::TOO_MANY_REQUESTS,
        retry_after,
    )
}

/// Запрос вместе с клиентом, которому принадлежат его транспортные настройки.
///
/// Сам `reqwest::Request` не хранит клиента: если вернуть только его, вызывающий
/// может случайно выполнить запрос общим `state.http()` и обойти прокси маршрута.
/// Публичная операция только одна — выполнить связку собственным клиентом.
pub(crate) struct PreparedRequest {
    client: reqwest::Client,
    request: reqwest::Request,
}

impl PreparedRequest {
    pub(crate) async fn execute(self) -> reqwest::Result<reqwest::Response> {
        self.client.execute(self.request).await
    }
}

/// Собрать запрос из [`crate::protocol::UpstreamRequest`] вместе с его клиентом.
///
/// Политика метода, пути и заголовков живёт в адаптерах. `AppState::http_for`
/// выбирает выделенный клиент для прокси и общий для прямого/воркер-маршрута;
/// diagnostics используют ровно этот же связанный путь боевого запроса.
pub(crate) fn build_reqwest(
    state: &AppState,
    up: &crate::protocol::UpstreamRequest,
) -> Result<PreparedRequest, String> {
    build_reqwest_for_route(state, up, up.primary_route())
}

/// Собрать запрос для КОНКРЕТНОГО кандидата маршрута: клиент прокси и
/// служебные заголовки воркера берутся из `route`. Заголовки применяются
/// только к копии (`apply_route_headers`), поэтому смена кандидата не может
/// протащить `x-target-url`/`x-relay-token` от воркера к прокси.
pub(crate) fn build_reqwest_for_route(
    state: &AppState,
    up: &crate::protocol::UpstreamRequest,
    route: &crate::upstream::ResolvedRoute,
) -> Result<PreparedRequest, String> {
    let client = state.http_for(route.proxy())?;
    let mut req = client.request(up.method.clone(), route.request_url());
    let mut headers = up.headers.clone();
    crate::upstream::apply_route_headers(&route.route, &mut headers);
    for (name, value) in headers.iter() {
        req = req.header(name, value);
    }
    // Тело — `Vec<u8>`, ошибка сборки при этом не ожидается; на всякий случай
    // она конвертируется честно (panic в сервере — не вариант).
    let request = req.body(up.body.clone()).build().map_err(|e| {
        format!(
            "не собрался запрос к {}: {}",
            route.request_url(),
            crate::neterr::chain_text(&e)
        )
    })?;
    Ok(PreparedRequest { client, request })
}

/// Суффикс-подсказка по наблюдаемым признакам цепочки ошибки (neterr SSOT):
/// « — похоже на вмешательство провайдера/DPI…» и т.п., пусто если признака нет.
fn reachability_suffix(e: &reqwest::Error) -> String {
    crate::neterr::reachability_hint(&crate::neterr::chain_text(e))
        .map(|h| format!(" — {h}"))
        .unwrap_or_default()
}

/// Голова честного транспортного сообщения: виновная сторона названа по
/// маршруту попытки. При реле соединение падает именно с релеем — писать там
/// «провайдер недоступен» было ложью (запрос владельца 11.12.2026: провайдера
/// и релей не смешивать).
fn transport_head(is_relay: bool, route_note: &str, provider_id: &str) -> String {
    if is_relay {
        format!("Не удалось связаться с релеем провайдера «{provider_id}» ({route_note})")
    } else {
        format!("Не удалось связаться с провайдером «{provider_id}» ({route_note})")
    }
}

/// Полное сообщение транспортной недоступности: голова по маршруту +
/// честная цепочка причин (neterr) + подсказка по признакам, если видны.
fn transport_unreachable_message(
    is_relay: bool,
    route_note: &str,
    provider_id: &str,
    e: &reqwest::Error,
) -> String {
    format!(
        "{}: {}{}",
        transport_head(is_relay, route_note, provider_id),
        crate::neterr::describe(e),
        reachability_suffix(e)
    )
}

/// Честное сообщение обрыва потока до первого кадра — по тому же маршруту:
/// при реле поток может оборваться на соединении с релеем, а не у провайдера.
fn stream_broken_message(
    is_relay: bool,
    route_note: &str,
    provider_id: &str,
    e: &reqwest::Error,
) -> String {
    let who = if is_relay {
        format!("Релей провайдера «{provider_id}» ({route_note})")
    } else {
        format!("Провайдер «{provider_id}» ({route_note})")
    };
    format!(
        "{who} оборвал поток до первого кадра: {}{}",
        crate::neterr::describe(e),
        reachability_suffix(e)
    )
}

/// Воркер релея жив и ответил 502 «upstream fetch failed»: соединение шлюз→релей
/// состоялось, а вот релей не достучался до провайдера. Виновная сторона — не
/// релей, и сообщение клиенту обязано это называть (иначе «провайдер недоступен»
/// читается как поломка самого релея).
fn relay_upstream_failed_message(provider_id: &str, route_note: &str, detail: &str) -> String {
    let msg = serde_json::from_str::<serde_json::Value>(detail.trim())
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| detail.trim().to_string());
    let msg: String = msg.chars().take(300).collect();
    format!(
        "Релей провайдера «{provider_id}» ({route_note}) жив, но с него недоступен сам провайдер: {msg} — виноват провайдер (недоступен с территории релея), не релей"
    )
}

/// Ответ клиенту по последней неуспешной попытке.
///
/// Тело апстрима возвращается как есть (там уже формат OpenAI), но с
/// добавленным указанием провайдера и ключа: пользователь должен видеть, чей
/// ключ отказал, иначе диагностика превращается в угадывание.
fn upstream_error_response(
    status: StatusCode,
    provider_id: &str,
    key_id: &str,
    detail: &str,
    kind: FailureKind,
    retry_after: Option<Duration>,
) -> Response {
    let trimmed = detail.trim();
    if trimmed.is_empty() {
        // Пустое тело: апстрим HTTP-ответа не дал — «провайдер ответил» было
        // бы ложью. Для RelayDown платформа релея мертва ДО воркера, для
        // CdnBlocked канал закрыт до API — называем это честно (11.12.2026).
        let message = match kind {
            FailureKind::RelayDown => format!(
                "Провайдер «{provider_id}» (ключ {key_id}): платформа релея мертва до запуска воркера (HTTP {}) — провайдер не вызывался, передеплойте релей или смените слот",
                status.as_u16()
            ),
            FailureKind::CdnBlocked => format!(
                "Провайдер «{provider_id}» (ключ {key_id}): канал заблокирован CDN-защитой до API (HTTP {}) — провайдер не вызывался",
                status.as_u16()
            ),
            _ => format!(
                "Провайдер «{}» ответил HTTP {} (ключ {})",
                provider_id,
                status.as_u16(),
                key_id
            ),
        };
        return with_retry_after(
            openai_error(status, message, openai_error_type(kind)),
            status,
            retry_after,
        );
    }
    // Тело провайдера — JSON. Пытаемся разобрать и достроить наш ответ,
    // сохранив исходный текст в сообщении, если разбор не удался.
    let parsed: Option<serde_json::Value> = serde_json::from_str(trimmed).ok();
    let mut body: serde_json::Value = parsed
        .as_ref()
        .map(|v| cloud_routers_core::keys::error_root_ref(v).clone())
        .unwrap_or_else(|| json!({ "error": { "message": trimmed } }));
    let note = format!("[провайдер {}, ключ {}]", provider_id, key_id);
    if let Some(err) = body.get_mut("error").and_then(|e| e.as_object_mut()) {
        let msg = err
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or(trimmed);
        err.insert("message".to_string(), json!(format!("{} {}", note, msg)));
        err.entry("type")
            .or_insert_with(|| json!(openai_error_type(kind)));
    } else {
        body = json!({ "error": { "message": format!("{} {}", note, trimmed), "type": openai_error_type(kind) } });
    }
    with_retry_after(
        (status, axum::Json(body)).into_response(),
        status,
        retry_after,
    )
}

/// Перенести срок ожидания в ответ клиенту.
///
/// `Retry-After` — контракт HTTP (секунды), тексты для человека — отдельно,
/// в сообщении ошибки (`human_duration`). Заголовок ставится только там, где он
/// осмыслен: `429` и `5xx`.
fn with_retry_after(
    mut response: Response,
    status: StatusCode,
    retry_after: Option<Duration>,
) -> Response {
    if !(status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()) {
        return response;
    }
    let Some(wait) = retry_after else {
        return response;
    };
    if let Ok(value) = axum::http::HeaderValue::from_str(&wait.as_secs().max(1).to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// Срок лимита из заголовков `X-RateLimit-Reset*` (E5, 09.12.2026).
///
/// OpenAI шлёт два бакета (`-requests`, `-tokens`) в формате длительности
/// (`6m0s`, `20ms`), Groq — `2.5s`. Какой бакет исчерпан, из ответа не видно,
/// поэтому берём **минимум**: это срок, после которого запрос уже имеет шанс
/// пройти, а не гарантированно пустой повтор. `Retry-After` сюда не входит —
/// он читается отдельно и старше.
fn rate_limit_reset_header(headers: &HeaderMap) -> Option<Duration> {
    // Выбор бакета — SSOT в `core::prefer_second_level_bucket`: минимум среди
    // сроков ≥1 с; субсекундное значение (20ms у полного соседнего бакета)
    // бывает только фолбэком, если секундных нет вовсе (ТЗ спеца 10.12.2026).
    prefer_second_level_bucket(
        [
            "x-ratelimit-reset",
            "x-ratelimit-reset-requests",
            "x-ratelimit-reset-tokens",
        ]
        .iter()
        .filter_map(|name| headers.get(*name).and_then(|v| v.to_str().ok()))
        .filter_map(|raw| parse_rate_limit_reset(Some(raw))),
    )
}

/// Откуда взялся срок ожидания отказа — для 4xx-диагностики (ТЗ спеца
/// 10.12.2026, Q6): «21600» в журнале без источника нельзя отличить от
/// дефолта шлюза.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetrySource {
    HeaderRetryAfter,
    HeaderReset,
    Body,
    None,
}

impl RetrySource {
    pub fn label(self) -> &'static str {
        match self {
            RetrySource::HeaderRetryAfter => "header:retry-after",
            RetrySource::HeaderReset => "header:ratelimit-reset",
            RetrySource::Body => "body",
            RetrySource::None => "none",
        }
    }
}

/// Диагностика срока отказа для `log_4xx_diagnostic`: источник, сырой срок
/// до клампов и whitelist-строка заголовков ответа.
#[derive(Clone, Copy)]
struct RetryDiagnostic<'a> {
    source: RetrySource,
    raw: Option<Duration>,
    whitelisted_headers: &'a str,
}

/// Whitelist заголовков ответа для 4xx-диагностики (ТЗ спеца 10.12.2026, Q6):
/// только rate-limit-семантика и `cf-ray`; значение ≤80 символов, переводы
/// строки вырезаны. `authorization`/`cookie`/`set-cookie`/`x-api-key` сюда
/// физически не попадают — их имён здесь нет.
pub fn format_whitelisted_rate_headers(headers: &HeaderMap) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (name, value) in headers.iter() {
        let name_lower = name.as_str().to_ascii_lowercase();
        let allowed = name_lower == "retry-after"
            || name_lower == "cf-ray"
            || name_lower.starts_with("x-ratelimit-")
            || name_lower.starts_with("ratelimit-");
        if !allowed {
            continue;
        }
        let raw = value.to_str().unwrap_or("");
        let truncated: String = raw
            .chars()
            .filter(|c| *c != '\r' && *c != '\n')
            .take(80)
            .collect::<String>()
            .trim()
            .to_string();
        parts.push(format!("{}={}", name_lower, truncated));
    }
    parts.join(", ")
}

/// Человеческая длительность для текстов клиенту и журнала.
///
/// Секунды остаются только в заголовке `Retry-After` — там их требует HTTP.
fn human_duration(wait: Duration) -> String {
    let secs = wait.as_secs();
    if secs < 60 {
        return format!("{secs} с");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins} мин");
    }
    let hours = mins / 60;
    if hours < 24 {
        let rest = mins % 60;
        return if rest == 0 {
            format!("{hours} ч")
        } else {
            format!("{hours} ч {rest} мин")
        };
    }
    let days = hours / 24;
    let rest = hours % 24;
    if rest == 0 {
        format!("{days} сут")
    } else {
        format!("{days} сут {rest} ч")
    }
}

/// Абсолютное время возврата по местным часам шлюза: «08.12 15:56».
///
/// Это нижняя граница нашего кулдауна, а не обещание провайдера; срок самого
/// провайдера остаётся в его тексте (`resetAt`, «try again after …»).
fn reset_hint(wait: Duration) -> String {
    match chrono::Duration::from_std(wait) {
        Ok(delta) => (chrono::Local::now() + delta)
            .format("%d.%m %H:%M")
            .to_string(),
        Err(_) => String::new(),
    }
}

/// Все участники связки в карантине, ближайший вернётся не скоро.
///
/// Честный `429` + `Retry-After`: клиент видит, кто вернётся и когда, вместо
/// 120 секунд молчания и последней ошибки случайного участника (владелец,
/// 09.12.2026). `Retry-After` — срок ближайшего возврата, а не потолок бюджета.
fn combo_quarantine_error(
    combo_name: &str,
    provider_id: &str,
    model_id: &str,
    class: MemberFailure,
    wait: Duration,
) -> Response {
    let message = format!(
        "Связка «{}»: все участники в карантине. Ближайший — «{}»/«{}» ({}), вернётся через {} \
         ({} по местному времени шлюза). Повторите запрос позже.",
        combo_name,
        provider_id,
        model_id,
        class.label(),
        human_duration(wait),
        reset_hint(wait)
    );
    let response = openai_error(
        StatusCode::TOO_MANY_REQUESTS,
        message,
        "rate_limit_exceeded",
    );
    with_retry_after(
        response,
        StatusCode::TOO_MANY_REQUESTS,
        Some(wait.max(Duration::from_secs(1))),
    )
}

/// Отказ «ждать бессмысленно»: все ключи спят дольше, чем осталось попыток.
///
/// `retry_after` — срок провайдера как есть (в заголовок); `provider_detail` —
/// его текст, чтобы клиент видел первоисточник, а не только нашу формулировку.
fn cooldown_error(
    provider_id: &str,
    wait: Duration,
    retry_after: Option<Duration>,
    provider_detail: Option<&str>,
) -> Response {
    let mut message = format!(
        "Провайдер «{}»: все ключи на паузе ещё {} — раньше {} по местному времени шлюза \
         ответить не сможем. Повторите запрос позже или выберите другого участника связки.",
        provider_id,
        human_duration(wait),
        reset_hint(wait)
    );
    if let Some(detail) = provider_detail.map(str::trim).filter(|d| !d.is_empty()) {
        let head: String = detail.chars().take(300).collect();
        message.push_str(&format!(" Ответ провайдера: {head}"));
    }
    let response = openai_error(
        StatusCode::TOO_MANY_REQUESTS,
        message,
        "rate_limit_exceeded",
    );
    with_retry_after(
        response,
        StatusCode::TOO_MANY_REQUESTS,
        Some(retry_after.unwrap_or(wait)),
    )
}

/// Тип ошибки в терминах OpenAI, понятный IDE.
fn openai_error_type(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::BadRequest => "invalid_request_error",
        FailureKind::ModelUnavailable => "model_unavailable",
        FailureKind::KeyDead => "authentication_error",
        FailureKind::KeyExhausted => "insufficient_quota",
        FailureKind::ModelQuotaExhausted => "insufficient_quota",
        // Неподсказанная квота — тоже «in sufficient quota» для IDE, но
        // ретраибельная: клиент сделает backoff сам.
        FailureKind::QuotaExceededUnhinted => "insufficient_quota",
        FailureKind::KeyRateLimit => "rate_limit_error",
        // Занятость канала — ретраибельный лимит, а не поломка провайдера.
        FailureKind::ChannelBusy => "rate_limit_error",
        FailureKind::ProviderTransient => "rate_limit_error",
        // Канал заблокирован CDN: клиенту честнее «попробуй позже», чем
        // «неверный запрос» — IDE сделает бэкофф, а не сломает сессию.
        FailureKind::CdnBlocked => "rate_limit_error",
        // Платформа релея мертва до воркера: клиенту — недоступность
        // апстрима, а НЕ insufficient_quota (иначе IDE покажет «нет денег»
        // там, где мёртв наш релей, 10.12.2026).
        FailureKind::RelayDown => "upstream_connection_error",
        FailureKind::Unknown => "api_error",
    }
}

/// Навсегда выключить ключ (апстрим сказал 401/403).
///
/// Запись в конфиг обязательна: иначе после перезапуска шлюза тот же мёртвый
/// ключ снова станет кандидатом, и пользователь получит тот же отказ по кругу.
fn deactivate_key(state: &AppState, provider_id: &str, key_id: &str) {
    let result = state.update_config(|config| {
        if let Some(provider) = config.provider_mut(provider_id) {
            if let Some(key) = provider.keys.iter_mut().find(|k| k.id == key_id) {
                key.is_active = false;
            }
        }
        Ok(())
    });
    if let Err(e) = result {
        state.events().error(format!(
            "не удалось сохранить деактивацию ключа {} провайдера «{}»: {}",
            key_id, provider_id, e
        ));
    }
}

/// Короткая выжимка тела ответа для журнала (одной строкой).
fn summarize(body: Option<&str>) -> String {
    match body {
        None => String::new(),
        Some(s) => {
            let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
            let short: String = one_line.chars().take(160).collect();
            if short.is_empty() {
                String::new()
            } else {
                format!(" · {}", short)
            }
        }
    }
}

/// FNV-1a 64 — единая утилита детерминированного хэша.
///
/// Стабилен между запусками (в отличие от `DefaultHasher`), поэтому годится и
/// для идентификатора сессии, и для хэша схемы tools в памяти совместимости.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    hash
}

/// Есть ли в сообщениях изображения (`image_url`/`input_image`/`image`).
///
/// Проверяются только `messages[*].content`-части: именно так картинки
/// приходят в OpenAI-совместимом формате. Текст и прочие поля не трогаем.
fn request_has_images(payload: &serde_json::Value) -> bool {
    let Some(messages) = payload.get("messages").and_then(|v| v.as_array()) else {
        return false;
    };
    messages.iter().any(|msg| match msg.get("content") {
        Some(serde_json::Value::Array(parts)) => parts.iter().any(|part| {
            part.get("type")
                .and_then(|t| t.as_str())
                .map(|t| matches!(t, "image_url" | "input_image" | "image"))
                .unwrap_or(false)
                || part.get("image_url").is_some()
        }),
        _ => false,
    })
}

/// Участник не принимает картинки (`404 No endpoints found that support image
/// input`, `400 image input is not supported`).
fn is_image_input_unsupported(status: StatusCode, detail: &str) -> bool {
    if status != StatusCode::BAD_REQUEST && status != StatusCode::NOT_FOUND {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    [
        "support image input",
        "filter by image support",
        "image input is not supported",
        "does not support images",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Участник отверг грамматику tools (`guided_decoding`, `structural_tag`,
/// `grammar is over N bytes`).
fn is_tools_grammar_rejected(status: StatusCode, detail: &str) -> bool {
    if status != StatusCode::BAD_REQUEST {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    ["guided_decoding", "structural_tag", "grammar is over"]
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Детерминированный хэш схемы tools (`tools` + `tool_choice`).
///
/// `None` — tools нет (или `tool_choice: "none"`): запоминать нечего.
/// Хэш нужен, чтобы участник, отвергший грамматику конкретной схемы
/// (`guided_decoding`/`structural_tag`), пропускался только для этой схемы,
/// а не для всех запросов с tools.
fn tools_schema_hash(payload: &serde_json::Value) -> Option<u64> {
    let tools = payload.get("tools")?.as_array()?;
    if tools.is_empty() {
        return None;
    }
    if payload.get("tool_choice").and_then(|v| v.as_str()) == Some("none") {
        return None;
    }
    let material = json!({
        "tools": tools,
        "tool_choice": payload.get("tool_choice").cloned().unwrap_or(serde_json::Value::Null),
    });
    Some(fnv1a_64(material.to_string().as_bytes()))
}

/// Убрать из `payload` поля, которые ОТКЛЮЧАЮТ thinking, оставив всё остальное.
///
/// OpenRouter отвечает `400 Reasoning is mandatory for this endpoint and cannot
/// be disabled`, когда мы гасим thinking сразу пачкой флагов, а эндпоинт его
/// требует (`step-3.5-flash`, `muse-ember-1.1`, Claude 5.5). Вырезать эти поля
/// у ВСЕХ запросов нельзя: на моделях, где thinking выключать разрешено
/// (deepseek), пользователь потерял бы эту возможность. Поэтому снимаем ровно
/// отключающие значения и только как реакцию на конкретный 400 (P5, 09.12.2026).
///
/// `None` — снимать нечего (флагов нет, либо они ВКЛЮЧАЮТ thinking): повторять
/// нечем, ошибку отдаём клиенту как есть.
fn strip_disabling_thinking_fields(payload: &serde_json::Value) -> Option<serde_json::Value> {
    let mut cleaned = payload.as_object()?.clone();
    let mut changed = false;
    let is_none_word = |v: Option<&serde_json::Value>| {
        v.and_then(|v| v.as_str())
            .map(|s| s.trim().eq_ignore_ascii_case("none"))
            .unwrap_or(false)
    };

    // `reasoning: {enabled: false}` (OpenAI-стиль) или `{effort: "none"}`.
    // Голый `reasoning: false` — та же семантика, тоже снимаем.
    match cleaned.get("reasoning") {
        Some(serde_json::Value::Object(r)) => {
            let disabling = r.get("enabled").and_then(|v| v.as_bool()) == Some(false)
                || is_none_word(r.get("effort"));
            if disabling {
                cleaned.remove("reasoning");
                changed = true;
            }
        }
        Some(serde_json::Value::Bool(false)) => {
            cleaned.remove("reasoning");
            changed = true;
        }
        _ => {}
    }

    // `thinking: {type: "disabled"}` (Anthropic-стиль).
    if let Some(serde_json::Value::Object(t)) = cleaned.get("thinking") {
        let disabled = t
            .get("type")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().eq_ignore_ascii_case("disabled"))
            .unwrap_or(false);
        if disabled {
            cleaned.remove("thinking");
            changed = true;
        }
    }

    // `enable_thinking: false` (qwen/zhipu-стиль) и верхнеуровневый
    // `reasoning_effort: "none"` — тоже гасят thinking.
    if cleaned.get("enable_thinking").and_then(|v| v.as_bool()) == Some(false) {
        cleaned.remove("enable_thinking");
        changed = true;
    }
    if is_none_word(cleaned.get("reasoning_effort")) {
        cleaned.remove("reasoning_effort");
        changed = true;
    }

    changed.then(|| serde_json::Value::Object(cleaned))
}

/// Снять с копии payload поля, которые провайдер назвал неподдерживаемыми
/// в `400 Unsupported parameter(s): …` (P11, спец B37).
///
/// Разбор и whitelist — SSOT в [`crate::param_cache`]: тот же разбор учит кэш
/// пары `(провайдер, модель)`, чтобы следующий запрос очистился ДО отправки.
/// `None` — в теле нет `Unsupported parameter(s)` либо ни одно из названных
/// полей не найдено в запросе/не входит в whitelist: повторять нечего.
fn strip_unsupported_parameters(
    payload: &serde_json::Value,
    detail: &str,
) -> Option<(serde_json::Value, Vec<String>)> {
    crate::param_cache::strip_unsupported_parameters(payload, detail)
}

/// Идентификатор сессии клиента для журнала.
///
/// `X-Session-Id` — если клиент его прислал: так параллельные чаты одного
/// приложения не сливаются в одну строку. Иначе — детерминированный хэш
/// `(model + первый system + первый user)`: у каждой сессии своя первая пара
/// сообщений, поэтому три параллельных чата различимы и без заголовка.
///
/// Идентификатор нужен и для диагностики, и для выбора ключа: в режиме
/// `equal_distribution` за парой `(провайдер, сессия)` закрепляется ключ, чтобы
/// параллельные чаты одного приложения не сбивались в один ключ. На кэш
/// провайдера он не влияет (кэш префиксный, а не сессионный).
fn session_key(headers: &HeaderMap, payload: &serde_json::Value, model: &str) -> String {
    if let Some(raw) = headers.get("x-session-id").and_then(|v| v.to_str().ok()) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(64).collect();
        }
    }
    let mut material = String::with_capacity(256);
    material.push_str(model);
    if let Some(messages) = payload.get("messages").and_then(|v| v.as_array()) {
        for role in ["system", "user"] {
            if let Some(msg) = messages
                .iter()
                .find(|m| m.get("role").and_then(|r| r.as_str()) == Some(role))
            {
                material.push('\u{1f}');
                match msg.get("content") {
                    Some(serde_json::Value::String(s)) => material.push_str(s),
                    Some(other) => material.push_str(&other.to_string()),
                    None => {}
                }
                if material.len() > 8192 {
                    break;
                }
            }
        }
    }
    // FNV-1a 64: стабилен между запусками (DefaultHasher этого не обещает).
    format!("{:016x}", fnv1a_64(material.as_bytes()))
}

/// Пауза перед попыткой `attempt` (1-based).
///
/// Формула эксперта:
/// `delay = min(max(backoff_with_jitter, retry_after_with_positive_jitter), max_delay)`.
///
/// `min_cooldown` — остаток кулдауна ключей; это НИЖНЯЯ граница: раньше
/// проснуться нельзя, ключ всё равно спит. Retry-After уже входит в кулдаун
/// (`FailureKind::cooldown`), поэтому отдельно не дублируется.
fn retry_wait(
    attempt: usize,
    retry: &RetryConfig,
    min_cooldown: Option<Duration>,
    seed: u64,
) -> Duration {
    let attempt = attempt.max(1) as u32;
    let max_delay = Duration::from_millis(retry.max_delay_ms.max(1));
    let backoff = backoff_delay_seeded(attempt, retry, seed).min(max_delay);
    match min_cooldown {
        Some(cd) => backoff
            .max(positive_jitter(cd, retry.jitter_percent, seed))
            .min(max_delay),
        None => backoff,
    }
}

/// Диагностическая строка для 4xx: кто, что и в какой форме прислал.
///
/// В журнал попадают только метаданные запроса и голова ответа (≤400 симв.).
/// Тексты промптов и вложений не логируются сознательно: их достаточно в
/// файловом дампе, а журнал читает владелец в UI (вердикт эксперта Q3).
fn log_4xx_diagnostic(
    state: &AppState,
    status: StatusCode,
    provider_id: &str,
    upstream_model: &str,
    key_id: &str,
    body: &str,
    payload: &serde_json::Value,
    retry: RetryDiagnostic<'_>,
) {
    let stream = payload
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let messages = payload.get("messages").and_then(|v| v.as_array());
    let msg_count = messages.map(|m| m.len()).unwrap_or(0);
    let total_chars: usize = messages
        .map(|m| m.iter().map(|msg| msg.to_string().chars().count()).sum())
        .unwrap_or(0);
    let max_tokens = payload.get("max_tokens").and_then(|v| v.as_u64());
    let has_tools = payload
        .get("tools")
        .map(|v| !v.is_null() && v.as_array().map(|a| !a.is_empty()).unwrap_or(true))
        .unwrap_or(false);
    let mut top_keys: Vec<&str> = payload
        .as_object()
        .map(|o| o.keys().map(|k| k.as_str()).collect())
        .unwrap_or_default();
    top_keys.sort_unstable();
    let head: String = body.chars().take(400).collect();
    // Чей лимит и какой код назвал провайдер — SSOT `keys::extract_error_meta`
    // (ТЗ спеца 19.12.2026, этап 4): раньше журнал 4xx не видел
    // `limit_source`, и «квота общего пула» выглядела как лимит ключа.
    let meta = extract_error_meta(body);
    state.events().warn(format!(
        "4xx {} от провайдера «{}» модель «{}» ключ {}: stream={} msg_count={} total_chars={} max_tokens={} has_tools={} top_level_keys=[{}] retry_src={} retry_raw_s={} quota_id={} limit_src={} provider_code={} headers=[{}] тело(≤400): {}",
        status.as_u16(),
        provider_id,
        upstream_model,
        key_id,
        stream,
        msg_count,
        total_chars,
        max_tokens.map(|v| v.to_string()).unwrap_or_else(|| "нет".to_string()),
        has_tools,
        top_keys.join(","),
        retry.source.label(),
        retry
            .raw
            .map(|d| d.as_secs().to_string())
            .unwrap_or_else(|| "нет".to_string()),
        meta.quota_id.as_deref().unwrap_or("нет"),
        meta.limit_source.as_deref().unwrap_or("нет"),
        meta.provider_error_code.as_deref().unwrap_or("нет"),
        retry.whitelisted_headers,
        head.replace('\n', " ")
    ));
}

/// Потолок ожидания первого содержательного кадра SSE.
///
/// Приоритет переопределений (вердикт эксперта (г)):
/// `provider/model` → `provider` → глобальный `probe_hard_cap_secs`.
/// Думающим моделям нужен больший потолок, обычным — меньший; это свойство
/// модели, поэтому переопределение задаётся конфигом, а не константой.
/// Класс отказа по кадру ошибки внутри `200 SSE`.
///
/// Кадр не несёт HTTP-статуса ответа, поэтому числовой `status`/`code`
/// используется как статус классификатора, а при его отсутствии — `429`:
/// это ближайший «отказ», на котором [`classify_failure_with_body`] читает
/// коды и текстовые маркеры квоты/мёртвого ключа. `None` — кадр не про
/// квоту/ключ, его отдаём клиенту как есть.
fn classify_probe_error(
    error: &crate::protocol::StreamError,
    busy_extra: &[String],
    quota_extra: &[String],
) -> Option<FailureKind> {
    let status = error
        .status
        .as_deref()
        .or(error.code.as_deref())
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|s| (100..=599).contains(s))
        .unwrap_or(429);
    let body = json!({
        "error": {
            "code": error.code,
            "status": error.status,
            "message": error.message,
        }
    })
    .to_string();
    classify_failure_with_body(status, &body, busy_extra, quota_extra)
}

fn probe_hard_cap(retry: &RetryConfig, provider_id: &str, upstream_model: &str) -> Duration {
    let overrides = &retry.probe_hard_cap_by_provider;
    let key = format!("{provider_id}/{upstream_model}");
    let secs = overrides
        .get(&key)
        .or_else(|| overrides.get(provider_id))
        .copied()
        .unwrap_or(retry.probe_hard_cap_secs)
        .max(1);
    Duration::from_secs(secs)
}

/// Потолок пробы, ограниченный остатком бюджета **фазы failover**.
///
/// `probe_hard_cap_secs=180` при `max_total_secs=120` — противоречие, поэтому
/// у любого бюджета с дедлайном проба не имеет права занять больше остатка.
///
/// - **единственный путь (не связка, дедлайн `None`) — полный `probe_hard_cap`.**
///   Там нет фазы failover, и поздний кадр `upstream_busy` (100milionseek
///   держит модель в очереди до ~160 с) обязан быть пойман: после `HardCap`
/// Потолок ожидания первого содержательного кадра.
///
/// Правила (09.12.2026 — позиции связки равны):
/// - **единственный путь** (не связка) — полный `probe_hard_cap`: переходить
///   некуда, а обрыв пробы после первого байта уже невозможен (живой лог
///   02.12.2026: проба сдалась за 37 с — «Model request failed»);
/// - **любой участник связки** — не больше половины остатка бюджета и не
///   больше 60 с. Привилегии «мне переходить некуда, поэтому жду дольше» нет:
///   иначе исчерпанный бюджет одних участников компенсировался бы бесконечной
///   пробой другого;
/// - **связка без дедлайна** (`max_total_secs=0`) остаётся связкой: потолок
///   всё равно 60 с, а не полный `probe_hard_cap`.
pub(crate) fn probe_cap_for_budget(
    retry: &RetryConfig,
    provider_id: &str,
    upstream_model: &str,
    budget: RouteBudget,
) -> Duration {
    let base = probe_hard_cap(retry, provider_id, upstream_model);
    let cap = match budget {
        // Единственный путь: полный `probe_hard_cap`, но не дольше остатка
        // потолка ожидания (`sole_max_total_secs`): иначе проба сама съест
        // бюджет и таймаут придёт позже заявленного (F1).
        RouteBudget::Sole { deadline } => match deadline {
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                base.min(left)
            }
            None => base,
        },
        RouteBudget::ComboMember { deadline, retry } => {
            let attempt_cap = Duration::from_secs(retry.attempt_hard_cap_secs);
            let probe_base = match retry.probe_hard_cap_secs {
                Some(secs) => Duration::from_secs(secs),
                None => base,
            };
            match deadline {
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if retry.probe_hard_cap_secs.is_some() {
                        // Явный потолок пробы связки (consult 300 с): не режем
                        // скрытно половиной остатка — только остатком и
                        // потолком попытки.
                        probe_base.min(attempt_cap).min(left)
                    } else {
                        probe_base.min(left / 2).min(attempt_cap)
                    }
                }
                // Связка без дедлайна: делить нечего, но и полного потолка нет.
                None => probe_base.min(attempt_cap),
            }
        }
    };
    // Нулевая проба не имеет смысла; единица — минимальное реальное окно.
    cap.max(Duration::from_secs(1))
}

/// Потолок пробы с учётом уже вычисленного абсолютного срока попытки:
/// `req.execute` и `probe_stream` делят один срок, а не складываются.
pub(crate) fn probe_cap_for_attempt(
    retry: &RetryConfig,
    provider_id: &str,
    upstream_model: &str,
    budget: RouteBudget,
    attempt_deadline: Option<Instant>,
) -> Duration {
    let base = probe_cap_for_budget(retry, provider_id, upstream_model, budget);
    match attempt_deadline {
        Some(d) => {
            let left = d.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // Дедлайн попытки уже истёк: нулевое окно, вызывающий сразу
                // получает Timeout — лишняя секунда ожидания не нужна.
                return Duration::ZERO;
            }
            base.min(left).max(Duration::from_secs(1))
        }
        None => base,
    }
}

/// Префикс потока состоит только из SSE-комментариев (`: waiting…`, `: ping`)
/// и не содержит ни одного `data:`-кадра.
///
/// Так выглядит **очередь апстрима**: 100milionseek держит модель в очереди
/// десятки секунд, присылая только комментарии, и лишь затем — кадр ошибки
/// или контент. Thinking-модель отличается: она присылает `data:` role-чанк
/// либо молчит вовсе (пустой префикс сюда не попадает). Поэтому «только
/// комментарии» — надёжный признак занятости, а не генерации.
fn prefix_is_comments_only(prefix: &[u8]) -> bool {
    let text = String::from_utf8_lossy(prefix);
    let mut saw_line = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        saw_line = true;
        if line.starts_with("data:") {
            return false;
        }
    }
    saw_line
}

/// Итог паузы перед повтором.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitOutcome {
    /// Пауза выдержана — можно пробовать снова.
    Elapsed,
    /// Клиент закрыл поток: ретраи и keep-alive ему уже не нужны.
    ClientGone,
    /// Началось мягкое обновление: пауза отменена, запрос отдаётся сразу.
    Draining,
}

/// Выспаться, не забывая о клиенте: в SSE-режиме шлёт keep-alive-комментарии
/// каждые ~10 с, чтобы клиент видел живой шлюз, а не молчание.
///
/// Сон прерывается сразу, как только клиент закрыл канал (не «на следующем
/// keep-alive», до 10 с позже) или началось мягкое обновление.
async fn sleep_with_notify(
    wait: Duration,
    notify: Option<&tokio::sync::mpsc::Sender<Bytes>>,
    attempt: usize,
    max_attempts: usize,
    mut draining: impl FnMut() -> bool,
) -> WaitOutcome {
    if wait.is_zero() {
        return WaitOutcome::Elapsed;
    }
    if draining() {
        return WaitOutcome::Draining;
    }
    let deadline = Instant::now() + wait;
    let mut next_keepalive = Instant::now() + Duration::from_secs(10);
    loop {
        let now = Instant::now();
        if now >= deadline {
            return WaitOutcome::Elapsed;
        }
        if draining() {
            return WaitOutcome::Draining;
        }
        // Спим шагами не длиннее секунды: обрыв клиента и начало обновления
        // должны замечаться сразу, а не в конце десятисекундного чанка.
        let step = (deadline - now).min(Duration::from_secs(1));
        if let Some(tx) = notify {
            tokio::select! {
                _ = tokio::time::sleep(step) => {}
                _ = tx.closed() => return WaitOutcome::ClientGone,
            }
        } else {
            tokio::time::sleep(step).await;
        }
        if Instant::now() >= next_keepalive {
            next_keepalive = Instant::now() + Duration::from_secs(10);
            if let Some(tx) = notify {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let line = format!(
                    ": gateway retry {}/{} waiting {}s\n\n",
                    attempt,
                    max_attempts,
                    remaining.as_secs().max(1)
                );
                if tx.send(Bytes::from(line)).await.is_err() {
                    return WaitOutcome::ClientGone;
                }
            }
        }
    }
}

/// Ответ на отменённый клиентом запрос (клиент ушёл во время ожидания).
fn cancelled_response(model: &str) -> Response {
    openai_error(
        StatusCode::REQUEST_TIMEOUT,
        format!("Запрос «{model}» отменён: клиент закрыл соединение во время ожидания повтора"),
        "request_cancelled",
    )
}

/// Немедленный `200 text/event-stream` вместо молчаливого ожидания.
///
/// Зачем: `stream: true` клиент ждёт кадры, а backoff может длиться минуты.
/// Молчание клиент трактует как зависший запрос и обрывает его. Поэтому при
/// первом длинном ожидании шлюз отдаёт 200 с каналом, а реальные попытки
/// продолжает внутренний [`route_provider`] с тем же бюджетом `attempts_used`.
///
/// Контракт байтов: пока клиенту не отправлено НИ ОДНОГО байта апстрима,
/// внутренний цикл может ретраить (инвариант модуля). Первый же ответ
/// внутреннего провайдера переливается в канал как есть; ошибка, полученная
/// после паузы, уходит одним `data: {"error":...}` кадром — клиентский
/// `SseReducer` уже превращает его в `InStreamError`, нового канала ошибок не
/// создаётся (§0.7).
#[allow(clippy::too_many_arguments)]
async fn keepalive_retry_response(
    state: &AppState,
    headers: &HeaderMap,
    payload: &serde_json::Value,
    shape: &RequestShape,
    config: &GatewayConfig,
    provider: ProviderConfig,
    upstream_model: String,
    allowed_keys: Option<&[String]>,
    requested_model: &str,
    attempts_used: usize,
    initial_wait: Duration,
    max_attempts: usize,
    budget: RouteBudget,
    probe_guard: ProbeGuardArg,
    ambiguous: Arc<Mutex<AmbiguousDeliveryState>>,
    client_flag: ClientStreamFlag,
) -> AttemptOutcome {
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(32);
    // Первый комментарий — до спawn'а: заголовки 200 должны уйти клиенту
    // сразу, а не через 10 секунд после первой паузы.
    let first = format!(
        ": gateway retry {}/{} — ждём {}\n\n",
        attempts_used + 1,
        max_attempts,
        human_duration(initial_wait)
    );
    if tx.send(Bytes::from(first)).await.is_err() {
        return AttemptOutcome::exhausted(cancelled_response(requested_model));
    }

    let state_cloned = state.clone();
    let headers_cloned = headers.clone();
    let payload_cloned = payload.clone();
    let shape_owned = *shape;
    let config_cloned = config.clone();
    let allowed_owned: Option<Vec<String>> = allowed_keys.map(|v| v.to_vec());
    let model_owned = requested_model.to_string();
    let upstream_owned = upstream_model.clone();

    tokio::spawn(async move {
        // «Пробы» keep-alive Sole-путь не берёт (guard=None), но аргумент
        // проксируем честно: если keep-alive когда-нибудь позовут из связки,
        // Drop-семантика обязана пережить spawn.
        let outcome = route_provider(
            &state_cloned,
            &headers_cloned,
            &payload_cloned,
            &shape_owned,
            &config_cloned,
            provider,
            upstream_owned,
            allowed_owned.as_deref(),
            &model_owned,
            attempts_used,
            Some(tx.clone()),
            Some(initial_wait),
            budget,
            probe_guard,
            Some(ambiguous),
            client_flag,
        )
        .await;
        let response = outcome.into_response();
        let is_sse = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.contains("text/event-stream"))
            .unwrap_or(false);
        if is_sse {
            // Поток переливается чанками — без буферизации, как обычный
            // passthrough. Тело ответа уже собрано внутренним циклом.
            let mut stream = response.into_body().into_data_stream();
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(bytes) => {
                        if tx.send(bytes).await.is_err() {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        } else {
            let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap_or_default();
            let value: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let message = value
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| String::from_utf8_lossy(&body).to_string());
            let kind = value
                .get("error")
                .and_then(|e| e.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or("api_error");
            let frame = json!({"error": {"message": message, "type": kind}});
            let _ = tx.send(Bytes::from(format!("data: {frame}\n\n"))).await;
        }
    });

    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|bytes| (Ok::<Bytes, std::io::Error>(bytes), rx))
    }));
    let response = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(body)
        .unwrap_or_else(|_| {
            openai_error(
                StatusCode::BAD_GATEWAY,
                "Не удалось собрать ответ",
                "gateway_error",
            )
        });
    AttemptOutcome::settled(response)
}

/// Результат успешного (до статуса) HTTP-запроса списка моделей по одному из
/// кандидатов маршрута.
struct ModelsFetch {
    status: reqwest::StatusCode,
    text: String,
    via_relay: bool,
    latency_ms: u64,
}

/// Общий перебор кандидатов для вспомогательных запросов списка моделей
/// (обновление каталога, `ping`, diagnostics): тот же per-slot RouteHealth и
/// переключение по отказу канала, что и в боевом `route_provider`.
async fn fetch_models_with_fallback(
    state: &AppState,
    provider: &ProviderConfig,
    config: &GatewayConfig,
    up: &crate::protocol::UpstreamRequest,
) -> Result<ModelsFetch, String> {
    let mut last_err: Option<String> = None;
    let total = up.routes.len();
    for (idx, candidate) in up.routes.iter().enumerate() {
        if idx > 0 && state.is_draining() {
            last_err = Some("шлюз останавливается".to_string());
            break;
        }
        let route_key = candidate.route_key();
        let route_desc = candidate.describe(None);
        let guard = match state.route_health().try_acquire_route(&route_key) {
            crate::route_health::RoutePick::Ready(g) => g,
            crate::route_health::RoutePick::Degraded { remaining, reason } => {
                last_err = Some(format!(
                    "маршрут «{route_key}» ({route_desc}) временно недоступен: {reason} (пауза {})",
                    human_duration(remaining)
                ));
                continue;
            }
        };
        let req = build_reqwest_for_route(state, up, candidate)?;
        let started = std::time::Instant::now();
        let response = match req.execute().await {
            Ok(r) => r,
            Err(e) => {
                if crate::neterr::is_route_transport_error(&e) {
                    match guard {
                        Some(g) => g.settle_transport_error(&provider.id, &crate::neterr::describe(&e)),
                        None => {
                            state.note_route_transport_error(
                                &route_key,
                                &provider.id,
                                &crate::neterr::describe(&e),
                            );
                        }
                    }
                }
                last_err = Some(format!(
                    "{}: {}{}",
                    transport_head(candidate.is_relay(), &route_desc, &provider.name),
                    crate::neterr::describe(&e),
                    reachability_suffix(&e)
                ));
                if idx + 1 < total {
                    continue;
                }
                break;
            }
        };
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let kind = cloud_routers_core::keys::classify_with_retry_after_via_relay(
            status.as_u16(),
            &text,
            &provider.busy_error_codes,
            &config.retry.quota_error_markers,
            None,
            candidate.is_relay(),
        );
        let relay_upstream_failed =
            candidate.is_relay() && text.contains("upstream fetch failed");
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
                &route_key,
                &provider.id,
                "платформа релея отказала (RelayDown)",
            );
        } else {
            let recovered = match guard {
                Some(g) => g.settle_success(),
                None => state.route_health().note_success(&route_key),
            };
            state.note_route_success(&route_key, recovered);
        }
        if channel_down {
            last_err = Some(format!(
                "{} (HTTP {}): {}",
                route_desc,
                status.as_u16(),
                text.chars().take(200).collect::<String>()
            ));
            if idx + 1 < total {
                continue;
            }
            break;
        }
        return Ok(ModelsFetch {
            status,
            text,
            via_relay: candidate.is_relay() || candidate.proxy().is_some(),
            latency_ms: started.elapsed().as_millis() as u64,
        });
    }
    Err(last_err.unwrap_or_else(|| {
        format!(
            "Провайдер «{}»: ни один кандидат маршрута не ответил",
            provider.name
        )
    }))
}

/// Реальный опрос списка моделей провайдера через его адаптер, без хардкода.///
/// Ошибка возвращается пользователю как есть: молчаливый пустой список означал
/// бы «у провайдера нет моделей», хотя на деле сломался ключ или сеть.
pub async fn fetch_provider_models(
    state: &AppState,
    provider: &ProviderConfig,
    config: &GatewayConfig,
) -> Result<Vec<cloud_routers_core::config::DiscoveredModel>, String> {
    let adapter = crate::protocol::adapter_for(provider.protocol)?;
    let credential = credential_for(state, provider).await?;
    let up = adapter.models_request(provider, config, &credential)?;
    let got = fetch_models_with_fallback(state, provider, config, &up).await?;
    if !got.status.is_success() {
        return Err(format!(
            "Провайдер «{}» ответил HTTP {} на запрос моделей: {}",
            provider.name,
            got.status.as_u16(),
            got.text.chars().take(300).collect::<String>()
        ));
    }
    adapter.parse_models(&got.text)
}

/// Секрет для апстрима: ключ из ротации либо access-токен OAuth-сессии.
///
/// OAuth-сессия обязана существовать (привязка в конфиге без файла сессии —
/// состояние, о котором пользователь должен узнать честно, а не 500).
/// Рефреш здесь не делаем: проактивный рефреш — задача OAuth-модуля (шаг 4);
/// здесь только читаем то, что есть.
/// `pub(crate)`: диагностическая проверка моделей (`crate::model_check`)
/// использует тот же резолв секрета — OAuth-рефреш и выбор ключа не должны
/// существовать во второй копии.
pub(crate) async fn credential_for(
    state: &AppState,
    provider: &ProviderConfig,
) -> Result<String, String> {
    Ok(credential_with_label(state, provider).await?.0)
}

/// Секрет и его человекочитаемая метка (id/имя ключа или id OAuth-сессии).
///
/// Метка нужна диагностике стабильности (`crate::provider_stability`): в отчёт
/// можно показать, каким ключом шёл замер, не печатая сам секрет.
pub(crate) async fn credential_with_label(
    state: &AppState,
    provider: &ProviderConfig,
) -> Result<(String, String), String> {
    use cloud_routers_core::protocol::ProviderAuth;
    match &provider.auth {
        ProviderAuth::None => Ok((String::new(), "без ключа".to_string())),
        ProviderAuth::ApiKeys => {
            let key = provider
                .active_keys()
                .next()
                .ok_or_else(|| format!("У провайдера «{}» нет включённых ключей", provider.id))?;
            let label = match &key.name {
                Some(name) => format!("ключ «{}» ({name})", key.id),
                None => format!("ключ «{}»", key.id),
            };
            Ok((key.key.clone(), label))
        }
        ProviderAuth::OAuth { session_id } => {
            // Проактивный рефреш до истечения: токен, умирающий во время
            // запроса, — та же ложь, что и протухший заранее.
            crate::kiro_oauth::ensure_fresh(state, session_id)
                .await
                .map_err(|e| format!("У провайдера «{}»: {e}", provider.id))?;
            let sessions = cloud_routers_core::store::load_oauth_sessions(state.data_dir());
            let s = sessions.get(session_id).ok_or_else(|| {
                format!(
                    "У провайдера «{}» OAuth-сессия «{session_id}» не найдена: пройдите вход заново",
                    provider.id
                )
            })?;
            if s.access_token.trim().is_empty() {
                return Err(format!(
                    "У провайдера «{}» пустой access-токен в сессии «{session_id}»",
                    provider.id
                ));
            }
            Ok((
                s.access_token.clone(),
                format!("OAuth-сессия «{session_id}»"),
            ))
        }
    }
}

/// Проверка связи с провайдером: замер латентности запроса моделей.
pub struct PingResult {
    pub latency_ms: u64,
    pub models_count: usize,
    pub via_relay: bool,
    pub target: String,
}

pub async fn ping_provider(
    state: &AppState,
    provider: &ProviderConfig,
    config: &GatewayConfig,
) -> Result<PingResult, String> {
    let adapter = crate::protocol::adapter_for(provider.protocol)?;
    let credential = credential_for(state, provider).await?;
    let up = adapter.models_request(provider, config, &credential)?;
    let got = fetch_models_with_fallback(state, provider, config, &up).await?;
    if !got.status.is_success() {
        return Err(format!(
            "Провайдер «{}» ответил HTTP {} за {} мс",
            provider.name,
            got.status.as_u16(),
            got.latency_ms
        ));
    }
    let models_count = adapter.parse_models(&got.text).map(|m| m.len()).unwrap_or(0);
    Ok(PingResult {
        latency_ms: got.latency_ms,
        models_count,
        // Прокси тоже релей для пользователя: подпись «(через релей)» честна.
        via_relay: got.via_relay,
        target: trim_base_url(&provider.base_url),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use cloud_routers_core::config::AccountKey;

    #[test]
    fn unsupported_parameters_from_sandbase_are_stripped_and_retried() {
        // 22.12.2026: sandbase отвечает 400 `Validation: Unsupported
        // parameter(s): `enable_thinking`, `reasoning`` на пачку thinking-полей.
        // Повтор должен уйти без названных полей, остальное — нетронутым.
        let payload = serde_json::json!({
            "model": "deepseek/deepseek-v4.1-flash:free",
            "messages": [{"role": "user", "content": "привет"}],
            "stream": true,
            "enable_thinking": false,
            "reasoning": {"enabled": false},
            "reasoning_effort": "none",
            "thinking": {"type": "disabled"},
            "tools": [{"type": "function", "function": {"name": "f"}}]
        });
        let detail = r#"{"error":{"code":null,"message":"Validation: Unsupported parameter(s): `enable_thinking`, `reasoning`","param":null,"type":"invalid_request_error"}}"#;
        let (cleaned, removed) =
            strip_unsupported_parameters(&payload, detail).expect("есть что снимать");
        assert_eq!(removed, vec!["enable_thinking", "reasoning"]);
        assert!(cleaned.get("enable_thinking").is_none());
        assert!(cleaned.get("reasoning").is_none());
        // Не названные провайдером поля не трогаем.
        assert!(cleaned.get("thinking").is_some());
        assert!(cleaned.get("reasoning_effort").is_some());
        assert!(cleaned.get("tools").is_some());
        assert_eq!(cleaned["model"], "deepseek/deepseek-v4.1-flash:free");
        assert_eq!(cleaned["messages"][0]["content"], "привет");
        // Исходный payload не портим: он нужен дампу и другим участникам.
        assert!(payload.get("reasoning").is_some());
        assert!(payload.get("enable_thinking").is_some());

        // Включающие значения тоже снимаем, если провайдер отверг сам
        // параметр: валидатору всё равно, true там или false.
        let on = serde_json::json!({
            "model": "m",
            "messages": [],
            "enable_thinking": true,
            "reasoning": {"enabled": true}
        });
        let detail_on = "Validation: UNSUPPORTED PARAMETER(S): `reasoning`, `enable_thinking`";
        let (cleaned, removed) =
            strip_unsupported_parameters(&on, detail_on).expect("снимать есть что");
        assert_eq!(removed, vec!["reasoning", "enable_thinking"]);
        assert!(cleaned.get("reasoning").is_none());
        assert!(cleaned.get("enable_thinking").is_none());

        // Список без обратных кавычек и без пробелов — тот же разбор.
        let bare = serde_json::json!({"model": "m", "enable_thinking": false, "reasoning": false});
        let detail_bare = "Unsupported parameter(s): enable_thinking, reasoning";
        let (cleaned, _) =
            strip_unsupported_parameters(&bare, detail_bare).expect("снимать есть что");
        assert!(cleaned.get("enable_thinking").is_none());
        assert!(cleaned.get("reasoning").is_none());
    }

    #[test]
    fn unsupported_parameters_never_strip_protected_fields() {
        // Текст ошибки — данные провайдера: по нему нельзя снять messages/tools/
        // model, иначе «успешный» повтор отправит другой запрос.
        let payload = serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "привет"}],
            "tools": [{"type": "function", "function": {"name": "f"}}],
            "reasoning": {"enabled": false}
        });
        let detail = "Unsupported parameter(s): `tools`, `messages`, `model`";
        assert!(strip_unsupported_parameters(&payload, detail).is_none());
        // Нет маркера или названное поле отсутствует в запросе — повторять нечем.
        assert!(strip_unsupported_parameters(&payload, "Validation: bad request").is_none());
        assert!(
            strip_unsupported_parameters(&payload, "Unsupported parameter(s): `thinking`")
                .is_none()
        );
    }

    #[test]
    fn disabling_thinking_fields_are_stripped_only_when_disabling() {
        // P5 (09.12.2026): OpenRouter 400 «reasoning is mandatory» приходит на
        // пачку наших отключающих флагов. Повтор должен уходить БЕЗ них, но со
        // всем остальным запросом нетронутым.
        let payload = serde_json::json!({
            "model": "step-3.5-flash:free",
            "messages": [{"role": "user", "content": "привет"}],
            "stream": true,
            "reasoning": {"enabled": false},
            "thinking": {"type": "disabled"},
            "enable_thinking": false,
            "reasoning_effort": "none"
        });
        let cleaned = strip_disabling_thinking_fields(&payload).expect("есть что снимать");
        assert!(cleaned.get("reasoning").is_none(), "reasoning снят");
        assert!(cleaned.get("thinking").is_none(), "thinking снят");
        assert!(
            cleaned.get("enable_thinking").is_none(),
            "enable_thinking снят"
        );
        assert!(
            cleaned.get("reasoning_effort").is_none(),
            "reasoning_effort снят"
        );
        // Остальное на месте: повтор — тот же запрос, только без гашения.
        assert_eq!(cleaned["model"], "step-3.5-flash:free");
        assert_eq!(cleaned["stream"], true);
        assert_eq!(cleaned["messages"][0]["content"], "привет");
        // Исходный payload не портим: он нужен дампу и другим участникам.
        assert!(payload.get("reasoning").is_some());

        // ВКЛЮЧАЮЩИЕ thinking-флаги не снимаем: иначе у моделей, где thinking
        // выключать разрешено (deepseek), пользователь потерял бы эту опцию.
        let on = serde_json::json!({
            "model": "deepseek-chat",
            "reasoning": {"enabled": true},
            "reasoning_effort": "high",
            "enable_thinking": true
        });
        assert!(strip_disabling_thinking_fields(&on).is_none());
        // Голый `reasoning: false` — тоже гашение, его снимаем.
        let bare = serde_json::json!({"model": "m", "reasoning": false});
        let cleaned = strip_disabling_thinking_fields(&bare).expect("снимать есть что");
        assert!(cleaned.get("reasoning").is_none());
        // Ничего отключающего — повторять нечем.
        let plain = serde_json::json!({"model": "m", "messages": []});
        assert!(strip_disabling_thinking_fields(&plain).is_none());
    }

    #[tokio::test]
    async fn openai_error_shape_is_parseable_by_ides() {
        let r = openai_error(
            StatusCode::BAD_REQUEST,
            "плохой запрос",
            "invalid_request_error",
        );
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["error"]["message"], "плохой запрос");
        assert_eq!(v["error"]["type"], "invalid_request_error");
        assert!(v["error"].get("param").is_some());
        assert!(v["error"].get("code").is_some());
    }

    #[tokio::test]
    async fn unknown_model_lists_available_combos() {
        let r = unknown_model(
            "groq/nope",
            &["groq/m1".to_string(), "deepseek/m2".to_string()],
        );
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("groq/nope"));
        assert!(text.contains("groq/m1"), "{text}");
        assert!(text.contains("deepseek/m2"), "{text}");
    }

    #[tokio::test]
    async fn unknown_model_explains_empty_configuration() {
        let r = unknown_model("groq/m1", &[]);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("нет ни одного настроенного провайдера"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn upstream_error_annotates_provider_and_key() {
        let detail = r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#;
        let r = upstream_error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "groq",
            "k1",
            detail,
            FailureKind::KeyRateLimit,
            None,
        );
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(v["error"]["message"]
            .as_str()
            .expect("msg")
            .contains("провайдер groq"));
        assert!(v["error"]["message"]
            .as_str()
            .expect("msg")
            .contains("ключ k1"));
        // Тип провайдера не затираем нашим.
        assert_eq!(v["error"]["type"], "rate_limit_error");
    }

    #[tokio::test]
    async fn upstream_error_unwraps_google_top_level_array() {
        let detail = r#"[{"error":{"code":429,"message":"Resource has been exhausted","status":"RESOURCE_EXHAUSTED"}}]"#;
        let r = upstream_error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "google",
            "k1",
            detail,
            FailureKind::KeyRateLimit,
            Some(Duration::from_secs(11)),
        );
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let msg = v["error"]["message"].as_str().expect("msg");
        assert!(msg.contains("[провайдер google, ключ k1]"), "{msg}");
        assert!(msg.contains("Resource has been exhausted"), "{msg}");
        assert!(v["error"].is_object());
    }

    #[tokio::test]
    async fn upstream_error_survives_non_json_body() {
        let r = upstream_error_response(
            StatusCode::BAD_GATEWAY,
            "groq",
            "k1",
            "<html>502 Bad Gateway</html>",
            FailureKind::ProviderTransient,
            None,
        );
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(v["error"]["message"]
            .as_str()
            .expect("msg")
            .contains("Bad Gateway"));
        assert_eq!(v["error"]["type"], "rate_limit_error");
    }

    #[test]
    fn transport_head_names_relay_not_provider() {
        // Главный фикс 11.12.2026: при реле соединение падает с релеем —
        // «провайдер недоступен» было ложью.
        assert_eq!(
            transport_head(true, "через релей «vercel-a» (x.vercel.app)", "groq"),
            "Не удалось связаться с релеем провайдера «groq» (через релей «vercel-a» (x.vercel.app))"
        );
        assert_eq!(
            transport_head(false, "напрямую", "groq"),
            "Не удалось связаться с провайдером «groq» (напрямую)"
        );
        assert_eq!(
            transport_head(false, "через прокси 127.0.0.1:1080", "groq"),
            "Не удалось связаться с провайдером «groq» (через прокси 127.0.0.1:1080)"
        );
    }

    #[test]
    fn relay_upstream_failed_message_blames_provider_not_relay() {
        let detail = r#"{"error":{"message":"upstream fetch failed: connect ECONNREFUSED 1.2.3.4:443","type":"api_connection_error"}}"#;
        let msg = relay_upstream_failed_message("groq", "через релей «vercel-a»", detail);
        assert!(
            msg.contains("жив, но с него недоступен сам провайдер"),
            "{msg}"
        );
        assert!(msg.contains("ECONNREFUSED"), "{msg}");
        assert!(msg.contains("не релей"), "{msg}");
    }

    #[tokio::test]
    async fn upstream_error_empty_relaydown_body_is_honest() {
        // Пустое тело RelayDown: платформа релея мертва ДО вызова провайдера —
        // «провайдер ответил HTTP» было бы ложью.
        let r = upstream_error_response(
            StatusCode::BAD_GATEWAY,
            "groq",
            "k1",
            "   ",
            FailureKind::RelayDown,
            None,
        );
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let msg = v["error"]["message"].as_str().expect("msg");
        assert!(msg.contains("платформа релея мертва"), "{msg}");
        assert!(msg.contains("провайдер не вызывался"), "{msg}");
    }

    #[tokio::test]
    async fn upstream_error_empty_cdn_body_is_honest() {
        let r = upstream_error_response(
            StatusCode::BAD_GATEWAY,
            "groq",
            "k1",
            "",
            FailureKind::CdnBlocked,
            None,
        );
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let msg = v["error"]["message"].as_str().expect("msg");
        assert!(msg.contains("CDN-защитой"), "{msg}");
        assert!(msg.contains("провайдер не вызывался"), "{msg}");
    }

    #[tokio::test]
    async fn upstream_error_handles_empty_body() {
        let r = upstream_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "groq",
            "k2",
            "   ",
            FailureKind::ProviderTransient,
            None,
        );
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(v["error"]["message"]
            .as_str()
            .expect("msg")
            .contains("HTTP 503"));
    }

    #[test]
    fn retry_wait_never_shorter_than_cooldown() {
        // Retry-After/кулдаун — нижняя граница: проснуться раньше нельзя.
        let retry = RetryConfig {
            base_delay_ms: 16_000,
            max_delay_ms: 120_000,
            jitter_percent: 0,
            ..Default::default()
        };
        let wait = retry_wait(1, &retry, Some(Duration::from_secs(60)), 42);
        assert_eq!(wait, Duration::from_secs(60));
    }

    #[test]
    fn retry_wait_caps_at_max_delay() {
        let retry = RetryConfig {
            base_delay_ms: 16_000,
            max_delay_ms: 120_000,
            jitter_percent: 0,
            ..Default::default()
        };
        assert_eq!(retry_wait(10, &retry, None, 7), Duration::from_secs(120));
    }

    #[test]
    fn human_duration_speaks_minutes_and_hours() {
        assert_eq!(human_duration(Duration::from_secs(5)), "5 с");
        assert_eq!(human_duration(Duration::from_secs(90)), "1 мин");
        assert_eq!(human_duration(Duration::from_secs(3600)), "1 ч");
        assert_eq!(human_duration(Duration::from_secs(76353)), "21 ч 12 мин");
        assert_eq!(human_duration(Duration::from_secs(90_000)), "1 сут 1 ч");
    }

    #[tokio::test]
    async fn cooldown_error_carries_retry_after_and_human_time() {
        let r = cooldown_error("llmtr", Duration::from_secs(3600), None, None);
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            r.headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("3600"),
            "HTTP-контракт: секунды в заголовке"
        );
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let msg = v["error"]["message"].as_str().expect("msg");
        assert!(msg.contains("1 ч"), "человеку — часы: {msg}");
        assert!(
            !msg.contains("3600 с"),
            "секунды в тексте не для человека: {msg}"
        );
    }

    #[test]
    fn route_budget_clamps_wait_to_remaining_deadline() {
        // Сон не может быть длиннее остатка бюджета: дедлайн проверяется ДО
        // сна, поэтому без clamp кулдаун 60 с при остатке 150 мс спал бы все 60.
        let budget = RouteBudget::combo_member(Some(Instant::now() + Duration::from_millis(150)));
        let clamped = budget
            .clamp_wait(Duration::from_secs(60))
            .expect("остаток есть — сон ограничен, а не отменён");
        assert!(
            clamped <= Duration::from_millis(150) && clamped > Duration::from_millis(50),
            "сон обязан ужаться до остатка бюджета: {clamped:?}"
        );
    }

    #[test]
    fn route_budget_refuses_to_sleep_when_expired_or_unlimited() {
        let expired = RouteBudget::combo_member(Some(Instant::now() - Duration::from_millis(1)));
        assert!(
            expired.clamp_wait(Duration::from_secs(5)).is_none(),
            "исчерпанный бюджет — не спать, а отдавать ошибку"
        );
        // Связка без дедлайна (`max_total_secs=0`) — тоже связка: спать
        // сколько угодно можно, но признак «не связка» не появляется.
        let unlimited = RouteBudget::combo_member(None);
        assert_eq!(
            unlimited.clamp_wait(Duration::from_secs(5)),
            Some(Duration::from_secs(5))
        );
        assert!(
            retry_deadline(&RetryConfig::default()).is_some(),
            "дефолт теперь ограничен"
        );
    }

    #[test]
    fn combo_without_deadline_is_still_a_combo() {
        // Бюджет — перечисление, а не набор флагов: состояние «связка, но
        // не связка» невозможно, а позиция участника в бюджете не хранится
        // вовсе (ТЗ спеца 09.12.2026) — все позиции связки равны.
        let combo: RouteBudget = RouteBudget::combo_member(None);
        assert!(combo.in_combo(), "max_total_secs=0 не отменяет связку");
        assert_eq!(combo.remaining(), None, "без дедлайна — без лимита");
        let sole: RouteBudget = RouteBudget::sole();
        assert!(!sole.in_combo());
        assert_eq!(sole.deadline(), None);
    }

    #[test]
    fn keepalive_is_allowed_only_for_a_sole_path() {
        // 09.12.2026: участник связки отдавал клиенту `200 keep-alive` с
        // комментариями `: gateway retry N/20` и ретраил себя до `max_attempts`
        // («комбо виснет бесконечно»). Разрешение на keep-alive даёт ровно один
        // признак бюджета — «запрос идёт НЕ по связке» — и задаёт его только
        // конструктор `sole()`: у бюджетов связки `in_combo` всегда `true`.
        assert!(
            !RouteBudget::sole().in_combo(),
            "единственный путь: исход заменить нечем, keep-alive честен"
        );
        // Позиция участника в бюджете не хранится (ТЗ спеца 09.12.2026):
        // и середина, и последняя позиция связки дают один и тот же признак —
        // keep-alive запрещён на всей связке без исключений.
        let combo = RouteBudget::combo_member(Some(Instant::now() + Duration::from_secs(30)));
        assert!(combo.in_combo(), "участник связки: keep-alive запрещён");
        // Связка без дедлайна (`max_total_secs=0`) — по-прежнему связка:
        // признак не выводится из наличия дедлайна.
        assert!(
            RouteBudget::combo_member(None).in_combo(),
            "связка без дедлайна остаётся связкой: keep-alive ей запрещён"
        );
    }

    #[test]
    fn probe_hard_cap_prefers_model_then_provider_override() {
        // Вердикт эксперта (г): потолок пробы настраивается по
        // провайдеру/модели, а не только глобально.
        let mut retry = RetryConfig::default();
        retry.probe_hard_cap_secs = 180;
        retry.probe_hard_cap_by_provider.insert("mock".into(), 30);
        retry
            .probe_hard_cap_by_provider
            .insert("mock/think".into(), 240);
        assert_eq!(
            probe_hard_cap(&retry, "mock", "fast"),
            Duration::from_secs(30)
        );
        assert_eq!(
            probe_hard_cap(&retry, "mock", "think"),
            Duration::from_secs(240)
        );
        assert_eq!(
            probe_hard_cap(&retry, "other", "m"),
            Duration::from_secs(180)
        );
    }

    #[test]
    fn probe_cap_is_full_only_for_a_sole_path_without_deadline() {
        // Фикс 02.12.2026 (живой случай): у ЕДИНСТВЕННОГО пути переходить
        // некуда — урезать пробу остатком «бюджета failover» нельзя: проба
        // сдалась за 37 с при потолке 180 с, поздний busy-кадр 100milionseek
        // (~160 с) ушёл клиенту в 200-SSE, повтор стал невозможен.
        //
        // Фикс 07.12.2026: у СВЯЗКИ дедлайн есть, и проба её участника
        // ограничена остатком — привилегии «жду сколько угодно» нет.
        let retry = RetryConfig {
            probe_hard_cap_secs: 180,
            ..Default::default()
        };
        let sole = RouteBudget::sole();
        assert_eq!(
            probe_cap_for_budget(&retry, "100milionseek", "m", sole),
            Duration::from_secs(180),
            "у единственного пути дедлайна нет — проба использует полный потолок"
        );
        let combo_member =
            RouteBudget::combo_member(Some(Instant::now() + Duration::from_secs(37)));
        let combo_cap = probe_cap_for_budget(&retry, "p", "m", combo_member);
        assert!(
            combo_cap <= Duration::from_secs(19) && combo_cap > Duration::from_secs(17),
            "проба участника связки — половина остатка (37/2 ≈ 18 с): {combo_cap:?}"
        );
        let expired_member =
            RouteBudget::combo_member(Some(Instant::now() - Duration::from_millis(1)));
        assert_eq!(
            probe_cap_for_budget(&retry, "p", "m", expired_member),
            Duration::from_secs(1),
            "исчерпанный бюджет — минимальное окно, а не бесконечность"
        );
    }

    #[test]
    fn probe_cap_in_combo_is_bounded_by_half_the_budget() {
        // В связке потолок пробы не должен съедать окно следующего участника:
        // min(cap, remaining/2, 60).
        let retry = RetryConfig {
            probe_hard_cap_secs: 180,
            ..Default::default()
        };
        let combo = RouteBudget::combo_member(Some(Instant::now() + Duration::from_secs(60)));
        let cap = probe_cap_for_budget(&retry, "p", "m", combo);
        assert!(
            cap >= Duration::from_secs(28) && cap <= Duration::from_secs(31),
            "min(180, 60/2, 60) ≈ 30 с: {cap:?}"
        );
        let generous = RouteBudget::combo_member(Some(Instant::now() + Duration::from_secs(3600)));
        assert_eq!(
            probe_cap_for_budget(&retry, "p", "m", generous),
            Duration::from_secs(60),
            "потолок пробы в связке — 60 с"
        );
    }

    #[test]
    fn probe_cap_is_equal_for_every_combo_position() {
        // Позиция участника не получает больше времени на пробу. После ТЗ
        // спеца 09.12.2026 позиции в бюджете нет вовсе: два участника с одним
        // остатком дают один и тот же потолок по построению, а не по совпадению
        // веток.
        let retry = RetryConfig {
            probe_hard_cap_secs: 180,
            ..Default::default()
        };
        let deadline = Instant::now() + Duration::from_secs(40);
        let first = RouteBudget::combo_member(Some(deadline));
        let second = RouteBudget::combo_member(Some(deadline));
        let first_cap = probe_cap_for_budget(&retry, "p", "m", first);
        let second_cap = probe_cap_for_budget(&retry, "p", "m", second);
        let diff = first_cap.abs_diff(second_cap);
        assert!(
            diff <= Duration::from_millis(1),
            "проба любых позиций связки при одном остатке совпадает: {first_cap:?} ≠ {second_cap:?}"
        );
        assert!(
            second_cap <= Duration::from_secs(20),
            "min(180, 40/2, 60) = 20 с, а не весь остаток: {second_cap:?}"
        );

        // Связка без дедлайна (`max_total_secs=0`) — всё равно связка: полный
        // потолок пробу получает только единственный путь.
        let combo_without_deadline = RouteBudget::combo_member(None);
        assert_eq!(
            probe_cap_for_budget(&retry, "p", "m", combo_without_deadline),
            Duration::from_secs(60),
            "связка без дедлайна: потолок 60 с, а не базовые 180"
        );
    }

    #[test]
    fn attempt_deadline_combo_caps_at_sixty_for_both_stream_modes() {
        let now = Instant::now();
        let budget = |secs| RouteBudget::combo_member(Some(now + Duration::from_secs(secs)));

        // Поправка ТЗ №3: ComboMember всегда min(left, 60с), без деления
        // 120с на 30/24/10/6 даже для stream:true.
        assert_eq!(
            attempt_deadline_for(budget(120), now, true, 4, false),
            Some(now + Duration::from_secs(60))
        );
        assert_eq!(
            attempt_deadline_for(budget(120), now, true, 4, true),
            Some(now + Duration::from_secs(60))
        );
        assert_eq!(
            attempt_deadline_for(budget(16), now, true, 4, true),
            Some(now + Duration::from_secs(16))
        );
        assert_eq!(
            attempt_deadline_for(budget(240), now, true, 4, true),
            Some(now + Duration::from_secs(60))
        );
        assert_eq!(
            attempt_deadline_for(budget(4), now, true, 2, false),
            Some(now + Duration::from_secs(4))
        );
        // Истёкший бюджет: срок уже в прошлом, сеть не запускается.
        let expired = now - Duration::from_secs(1);
        assert_eq!(
            attempt_deadline_for(
                RouteBudget::combo_member(Some(expired)),
                now,
                true,
                4,
                false
            ),
            Some(expired)
        );
        // Без бюджета дедлайна попытки нет.
        assert_eq!(
            attempt_deadline_for(RouteBudget::combo_member(None), now, true, 4, false),
            None
        );
        assert_eq!(attempt_deadline_for(RouteBudget::sole(), now, true, 4, true), None);
    }

    #[test]
    fn attempt_deadline_sole_divides_only_for_stream_inside_relay_combo() {
        let now = Instant::now();
        let sole = RouteBudget::sole_with_deadline(Some(now + Duration::from_secs(600)));
        assert_eq!(
            attempt_deadline_for(sole, now, true, 4, true),
            Some(now + Duration::from_secs(150))
        );
        assert_eq!(
            attempt_deadline_for(sole, now, true, 1, true),
            Some(now + Duration::from_secs(600)),
            "одиночный слот не делит остаток"
        );
        assert_eq!(
            attempt_deadline_for(sole, now, false, 4, true),
            Some(now + Duration::from_secs(600)),
            "Sole без комбо релеев сохраняет прежний лимит"
        );
        assert_eq!(
            attempt_deadline_for(sole, now, true, 4, false),
            Some(now + Duration::from_secs(600)),
            "Sole stream:false не делит остаток"
        );
        let zero = RetryConfig {
            max_total_secs: 0,
            sole_max_total_secs: 0,
            ..Default::default()
        };
        assert_eq!(retry_deadline(&zero), None);
        assert_eq!(sole_deadline(&zero), None);
    }

    #[test]
    fn probe_cap_for_attempt_shares_attempt_deadline_and_floors_at_one_second() {
        let retry = RetryConfig {
            probe_hard_cap_secs: 180,
            ..Default::default()
        };
        let budget = RouteBudget::combo_member(Some(Instant::now() + Duration::from_secs(120)));
        let attempt = Some(Instant::now() + Duration::from_secs(5));
        let cap = probe_cap_for_attempt(&retry, "p", "m", budget, attempt);
        assert!(
            cap <= Duration::from_secs(5) && cap > Duration::from_secs(4),
            "проба делит срок попытки: {cap:?}"
        );
        let almost_expired = Some(Instant::now() + Duration::from_millis(500));
        assert_eq!(
            probe_cap_for_attempt(&retry, "p", "m", budget, almost_expired),
            Duration::from_secs(1),
            "минимальное реальное окно пробы — 1 с"
        );
        let generous = Some(Instant::now() + Duration::from_secs(30));
        let cap = probe_cap_for_attempt(&retry, "p", "m", budget, generous);
        assert!(
            cap >= Duration::from_secs(29) && cap <= Duration::from_secs(30),
            "min(базовый 60, срок попытки 30) ≈ 30 с: {cap:?}"
        );
        let no_attempt = probe_cap_for_attempt(&retry, "p", "m", budget, None);
        assert!(
            no_attempt <= Duration::from_secs(60)
                && no_attempt > Duration::from_secs(59),
            "без отдельного срока попытки — прежний потолок бюджета связки: {no_attempt:?}"
        );
    }

    #[test]
    fn comments_only_prefix_is_queue_not_generation() {
        // Очередь 100milionseek: десятки секунд только комментарии.
        assert!(prefix_is_comments_only(
            b": waiting for the model\n\n: ping\n\n"
        ));
        // Первый содержательный кадр — уже генерация, даже если после него
        // поток «задумался».
        assert!(!prefix_is_comments_only(
            b": waiting for the model\n\ndata: {\"choices\":[]}\n\n"
        ));
        // Пустой префикс — молчащая thinking-модель; очередь тут не доказана.
        assert!(!prefix_is_comments_only(b""));
        assert!(!prefix_is_comments_only(b"\n\n   \n"));
    }

    #[tokio::test]
    async fn sleep_with_notify_stops_when_client_closed() {
        // Клиент закрыл SSE-поток: очередной keep-alive не уходит → ожидание
        // прекращается, следующая попытка не делается (отмена во время сна).
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
        drop(rx);
        let started = Instant::now();
        let finished = sleep_with_notify(Duration::from_secs(1), Some(&tx), 1, 20, || false).await;
        assert_eq!(
            finished,
            WaitOutcome::ClientGone,
            "отмена клиента должна остановить ожидание"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn sleep_with_notify_returns_on_client_disconnect() {
        // Клиент закрыл поток посреди длинной паузы. Раньше шлюз узнавал об
        // этом только на следующем keep-alive — до 10 с сна впустую (а при
        // `notify = None` не узнавал вовсе). Ожидание обязано обрываться сразу.
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
        let closer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(rx);
        });
        let started = Instant::now();
        let outcome = sleep_with_notify(Duration::from_secs(30), Some(&tx), 1, 3, || false).await;
        closer.await.unwrap();
        assert_eq!(outcome, WaitOutcome::ClientGone);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "обрыв клиента замечен с опозданием: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn sleep_with_notify_stops_on_draining() {
        // Мягкое обновление началось посреди паузы: шлюз не держит запрос до
        // конца кулдауна и не врёт клиенту про «закрытое соединение».
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let draining = Arc::new(AtomicBool::new(false));
        let setter = draining.clone();
        let flag = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            setter.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        // Без keep-alive-канала (обычный JSON-ответ) — обрыв клиента тут не
        // виден, но начало мягкого обновления обязано прервать сон.
        let outcome = sleep_with_notify(Duration::from_secs(30), None, 1, 3, || {
            draining.load(Ordering::SeqCst)
        })
        .await;
        flag.await.unwrap();
        assert_eq!(outcome, WaitOutcome::Draining);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "начало обновления замечено с опозданием: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn session_key_is_stable_and_distinguishes_chats() {
        let payload_a = json!({"model":"m1","messages":[
            {"role":"system","content":"s"},
            {"role":"user","content":"первый чат"}
        ]});
        let payload_b = json!({"model":"m1","messages":[
            {"role":"system","content":"s"},
            {"role":"user","content":"второй чат"}
        ]});
        let headers = HeaderMap::new();
        let a1 = session_key(&headers, &payload_a, "m1");
        let a2 = session_key(&headers, &payload_a, "m1");
        let b = session_key(&headers, &payload_b, "m1");
        assert_eq!(a1, a2, "хэш детерминирован");
        assert_ne!(a1, b, "разные первые сообщения — разные сессии");
    }

    #[test]
    fn session_key_prefers_explicit_header() {
        let payload = json!({"model":"m1","messages":[]});
        let mut headers = HeaderMap::new();
        headers.insert("x-session-id", "chat-42".parse().expect("header"));
        assert_eq!(session_key(&headers, &payload, "m1"), "chat-42");
    }

    #[test]
    fn error_types_map_to_openai_vocabulary() {
        assert_eq!(
            openai_error_type(FailureKind::BadRequest),
            "invalid_request_error"
        );
        assert_eq!(
            openai_error_type(FailureKind::KeyDead),
            "authentication_error"
        );
        assert_eq!(
            openai_error_type(FailureKind::KeyExhausted),
            "insufficient_quota"
        );
        assert_eq!(
            openai_error_type(FailureKind::KeyRateLimit),
            "rate_limit_error"
        );
        assert_eq!(
            openai_error_type(FailureKind::ProviderTransient),
            "rate_limit_error"
        );
        assert_eq!(
            openai_error_type(FailureKind::CdnBlocked),
            "rate_limit_error"
        );
        assert_eq!(openai_error_type(FailureKind::Unknown), "api_error");
    }

    #[test]
    fn summarize_keeps_log_single_line() {
        assert_eq!(summarize(None), "");
        assert_eq!(summarize(Some("   ")), "");
        let s = summarize(Some("{\"a\":1}\n   {\"b\": 2}"));
        assert!(s.starts_with(" · "), "{s}");
        assert!(
            !s.contains('\n'),
            "в журнале не должно быть переносов: {s:?}"
        );
    }

    #[test]
    fn summarize_truncates_long_body() {
        let long = "x".repeat(5000);
        let s = summarize(Some(&long));
        assert!(
            s.chars().count() <= 165,
            "слишком длинно: {}",
            s.chars().count()
        );
    }

    #[tokio::test]
    async fn missing_model_field_is_rejected_before_routing() {
        let state =
            AppState::new(&std::env::temp_dir().join("cr_gw_proxy_nomodel")).expect("state");
        let r = chat_completions(
            axum::extract::State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"messages":[]}"#),
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(v["error"]["message"]
            .as_str()
            .expect("msg")
            .contains("model"));
    }

    #[tokio::test]
    async fn malformed_json_is_rejected_with_400() {
        let state =
            AppState::new(&std::env::temp_dir().join("cr_gw_proxy_badjson")).expect("state");
        let r = chat_completions(
            axum::extract::State(state),
            HeaderMap::new(),
            Bytes::from_static(b"{not json"),
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unknown_combo_is_404_before_any_network_call() {
        let state = AppState::new(&std::env::temp_dir().join("cr_gw_proxy_404")).expect("state");
        let r = chat_completions(
            axum::extract::State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"model":"groq/nope","messages":[]}"#),
        )
        .await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn provider_without_usable_keys_returns_503() {
        let dir = std::env::temp_dir().join("cr_gw_proxy_nokeys");
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = cloud_routers_core::GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk-1".into(),
                is_active: false,
                name: None,
            }],
            models: vec![cloud_routers_core::DiscoveredModel {
                id: "m1".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        std::fs::create_dir_all(&dir).expect("mkdir");
        cloud_routers_core::save_config(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = chat_completions(
            axum::extract::State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"model":"groq/m1","messages":[]}"#),
        )
        .await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(v["error"]["message"]
            .as_str()
            .expect("msg")
            .contains("включено 0"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn relay_configured_without_url_surfaces_configuration_error() {
        let dir = std::env::temp_dir().join("cr_gw_proxy_relaycfg");
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = cloud_routers_core::GatewayConfig::default();
        // Провайдер привязан к слоту релея, у которого URL не задан (разворачивали
        // настройки, но воркер ещё не деплоился) — конфигурационная ошибка.
        cfg.relays.push(cloud_routers_core::config::RelaySlot {
            id: "vercel".into(),
            kind: cloud_routers_core::config::RELAY_KIND_VERCEL.into(),
            ..Default::default()
        });
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            relay_id: Some("vercel".into()),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk-1".into(),
                is_active: true,
                name: None,
            }],
            models: vec![cloud_routers_core::DiscoveredModel {
                id: "m1".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        std::fs::create_dir_all(&dir).expect("mkdir");
        cloud_routers_core::save_config(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = chat_completions(
            axum::extract::State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"model":"groq/m1","messages":[]}"#),
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["error"]["type"], "configuration_error");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
