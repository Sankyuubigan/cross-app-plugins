//! REST-API управления шлюзом (используется только встроенным дашбордом).
//!
//! ## Секреты
//!
//! Конфигурация **никогда** не отдаётся наружу целиком: ключи заменяются на
//! маску (`gsk_12********16`, см. [`crate::logbuf::mask_secret`]). Причина
//! простая и не зависит от политики CORS: дашборд открыт по HTTP без
//! авторизации, поэтому любой локальный процесс и любая страница в браузере
//! видят то, что отдаёт `/api/config`. Маска позволяет узнать свой ключ в
//! списке и не позволяет им воспользоваться.
//!
//! ## Секреты на входе
//!
//! `PUT`/`POST` принимают ключи в открытом виде и **никогда** не возвращают их.
//! При обновлении провайдера без поля `keys` уже сохранённые ключи не трогаются —
//! иначе дашборд, не знающий маски, стёр бы их при каждом сохранении.
//!
//! ## Ошибки
//!
//! Любая ошибка возвращается как `{ "error": "текст" }` с `4xx/5xx`.
//! Сообщения на русском и конкретные: «Провайдер не найден» бесполезно,
//! «У провайдера «groq» нет включённых ключей — добавьте ключ» помогает.

use crate::tokenharbor_check::CheckEventSink as _;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use cloud_routers_core::config::{
    new_client_key, new_client_uid, relay_base_url, trim_base_url, validate_relay_id,
    AccountKey, ClientConfig, ProviderConfig, PROXY_TYPE_HTTP, PROXY_TYPE_SOCKS5,
    RELAY_KIND_CLOUDFLARE, RELAY_KIND_PROXY, RELAY_KIND_VERCEL,
};
use cloud_routers_core::dangling::{appeared, DanglingKind, DanglingMember};
use cloud_routers_core::presets;
use cloud_routers_core::store as core_store;

use crate::app::AppState;
use crate::key_check;
use crate::logbuf::{mask_secret, Audience};
use crate::openrouter_check::today_ymd;
use crate::proxy;
use crate::relay;
use crate::relay_cf;

/// Тело ошибки управления.
#[derive(Debug, Serialize)]
struct ApiError {
    error: String,
}

fn err(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(ApiError {
            error: message.into(),
        }),
    )
        .into_response()
}

pub(crate) fn bad_request(message: impl Into<String>) -> Response {
    err(StatusCode::BAD_REQUEST, message)
}

pub(crate) fn not_found(message: impl Into<String>) -> Response {
    err(StatusCode::NOT_FOUND, message)
}

pub(crate) fn internal(message: impl Into<String>) -> Response {
    err(StatusCode::INTERNAL_SERVER_ERROR, message)
}

/// Отказ по состоянию шлюза: действие не существует в текущем режиме.
///
/// `409 Conflict`, а не `500`: это не поломка, а честный ответ «в этом режиме
/// операция недоступна» (например `restart`/`shutdown` внутри процесса хоста).
pub(crate) fn conflict(message: impl Into<String>) -> Response {
    err(StatusCode::CONFLICT, message)
}

/// Ошибка в формате `Result<T, Response>` — чтобы обработчики не плодили `match`.
type ApiResult<T> = Result<T, Response>;

// ────────────────────────────── Чтение состояния ──────────────────────────────

/// Статус шлюза для дашборда.
#[derive(Debug, Serialize)]
struct StatusDto {
    version: String,
    port: u16,
    host: String,
    base_url: String,
    uptime_sec: u64,
    providers_total: usize,
    providers_enabled: usize,
    combos_total: usize,
    presets_count: usize,
    presets_source: &'static str,
    presets_updated_at: String,
    relay_url: Option<String>,
    relay_token_set: bool,
    auto_start: bool,
    presets_sources: Vec<String>,
    /// Путь к полному логу шлюза (`<data_dir>/gateway.log`) — вкладка
    /// «Журнал» показывает его как подсказку «Файл: …» (по образцу
    /// плагина log-collector): события в RAM-буфере сессионные, а полный
    /// лог ещё и на диске, и пользователь должен знать где.
    log_path: String,
}

async fn status(State(state): State<AppState>) -> Response {
    let config = state.config();
    let (catalog, source) = presets::load(state.data_dir());
    let dto = StatusDto {
        version: cloud_routers_core::VERSION.to_string(),
        port: config.port,
        host: config.host.clone(),
        base_url: config.base_url(),
        uptime_sec: state.uptime().as_secs(),
        providers_total: config.providers.len(),
        providers_enabled: config.providers.iter().filter(|p| p.is_enabled).count(),
        combos_total: cloud_routers_core::models::list_all_combos(&config).len(),
        presets_count: catalog.providers.len(),
        presets_source: source.as_str(),
        presets_updated_at: catalog.updated_at.clone(),
        relay_url: config.relay_url(),
        relay_token_set: config
            .relay_token()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false),
        auto_start: config.auto_start,
        presets_sources: config.effective_presets_sources(),
        log_path: core_store::log_path(state.data_dir())
            .to_string_lossy()
            .to_string(),
    };
    Json(dto).into_response()
}

// ────────────────────────────── Конфигурация ──────────────────────────────

/// Провайдер в виде для UI: ключи замаскированы.
#[derive(Debug, Serialize)]
struct ProviderDto {
    id: String,
    name: String,
    base_url: String,
    /// Протокол апстрима (`openai` | `kiro`).
    protocol: cloud_routers_core::protocol::VendorProtocol,
    /// Способ авторизации: `api_keys` либо маскированный OAuth-статус.
    /// Секретов здесь нет — только факт привязки и метаданные.
    auth: ProviderAuthDto,
    is_enabled: bool,
    /// Режим распределения ключей: `fill_first` (по очереди до лимита) или
    /// `equal_distribution` (сессия закрепляется за ключом, нагрузка по RPM).
    key_mode: cloud_routers_core::KeyMode,
    /// Слот релея провайдера: `None` — напрямую, `Some(id)` — id слота
    /// из `relays` (без секретов). Заменил булев `use_relay` (27.10.2026):
    /// релей назначается каждому провайдеру отдельно.
    relay_id: Option<String>,
    /// Ключи с маской вместо секрета.
    keys: Vec<KeyDto>,
    models: Vec<String>,
    models_count: usize,
    /// `supports_images` каждой модели, у которой каталог `GET /models`
    /// сообщил модальность (id → понимает ли картинки). Ключа нет —
    /// модальность неизвестна, дашборд не рисует бейдж и шлюз не скипает.
    model_supports_images: std::collections::BTreeMap<String, bool>,
    /// Модели, отмеченные для чата (`ProviderConfig::visible_models`):
    /// дашборд рисует по ним состояние галочек на вкладке «Модели».
    visible_models: Vec<String>,
    /// Готов к маршрутизации (есть ключ и модели).
    routable: bool,
    /// Проверка ключей, применимая к провайдеру: `"gemini"` | `"openrouter"`,
    /// `None` — не поддерживается (кнопки в дашборде не будет). Заменил булев
    /// `is_gemini` (27.10.2026): дашборд не дублирует эвристику по host'у
    /// (тот же принцип, что и раньше).
    key_check: Option<String>,
    /// Остаток кулдауна по каждому ключу, секунды.
    cooldowns: Vec<KeyCooldownDto>,
    /// Статус серии проверки квот (SSOT — координатор шлюза); только у
    /// TokenHarbor. `None` у прочих провайдеров (поле не сериализуется).
    #[serde(skip_serializing_if = "Option::is_none")]
    quota_check: Option<crate::tokenharbor_check::QuotaCheckStatus>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ProviderAuthDto {
    ApiKeys,
    /// Публичный API без Authorization (OVH AI Endpoints): ключей нет и не нужно.
    None,
    OAuth {
        session_id: String,
        /// Сессия найдена на диске.
        session_present: bool,
        method: Option<cloud_routers_core::protocol::OAuthMethod>,
        email: Option<String>,
        expires_at_unix: u64,
        refreshable: bool,
    },
}

#[derive(Debug, Serialize)]
struct KeyDto {
    /// Неизменяемая идентичность ключа — по ней дашборд адресует действия.
    uid: String,
    id: String,
    /// Имя, заданное пользователем при добавлении (`mihael2`), если было.
    name: Option<String>,
    masked: String,
    is_active: bool,
    /// Последний снимок квоты ключа (SSOT — `KeyRotation.quota` ядра);
    /// `null` — квота ещё не получена.
    quota: Option<KeyQuotaDto>,
}

/// Снимок квоты ключа в API (аддитивно для дашборда; времена — RFC 3339 UTC).
#[derive(Debug, Serialize)]
struct KeyQuotaDto {
    /// Когда сбросится окно квоты; `null` — окно ещё не начато/неизвестно.
    reset_at: Option<String>,
    exhausted: bool,
    models_enabled: bool,
    used_pct: Option<u8>,
    /// Когда снимок фактически наблюдался (время проверки).
    observed_at: String,
}

#[derive(Debug, Serialize)]
struct KeyCooldownDto {
    /// Неизменяемая идентичность ключа — по ней дашборд сопоставляет паузу
    /// со строкой ключа (id может совпасть у двух ключей старого конфига).
    uid: String,
    key_id: String,
    remaining_sec: u64,
}

#[derive(Debug, Serialize)]
struct ConfigDto {
    port: u16,
    host: String,
    auto_start: bool,
    vercel_relay_url: Option<String>,
    vercel_relay_token_set: bool,
    presets_sources: Vec<String>,
    providers: Vec<ProviderDto>,
    problems: Vec<String>,
    data_dir: String,
    config_path: String,
}

fn provider_dto(state: &AppState, p: &ProviderConfig) -> ProviderDto {
    let auth = match &p.auth {
        cloud_routers_core::protocol::ProviderAuth::ApiKeys => ProviderAuthDto::ApiKeys,
        cloud_routers_core::protocol::ProviderAuth::None => ProviderAuthDto::None,
        cloud_routers_core::protocol::ProviderAuth::OAuth { session_id } => {
            let sessions = cloud_routers_core::store::load_oauth_sessions(state.data_dir());
            match sessions.get(session_id.as_str()) {
                Some(s) => {
                    let dto = cloud_routers_core::protocol::OAuthSessionDto::mask(session_id, s);
                    ProviderAuthDto::OAuth {
                        session_id: session_id.to_string(),
                        session_present: true,
                        method: Some(dto.method),
                        email: dto.email,
                        expires_at_unix: dto.expires_at_unix,
                        refreshable: dto.refreshable,
                    }
                }
                None => ProviderAuthDto::OAuth {
                    session_id: session_id.to_string(),
                    session_present: false,
                    method: None,
                    email: None,
                    expires_at_unix: 0,
                    refreshable: false,
                },
            }
        }
    };
    let quota_snapshots = state.rotation().provider_quota_snapshots(&p.id);
    let quota_check = if key_check::key_check_kind(p)
        == Some(key_check::KeyCheckKind::TokenHarborAllowance)
    {
        Some(state.quota_checks().status(&p.id))
    } else {
        None
    };
    ProviderDto {
        id: p.id.clone(),
        name: p.name.clone(),
        base_url: p.base_url.clone(),
        protocol: p.protocol,
        auth,
        is_enabled: p.is_enabled,
        key_mode: p.key_mode,
        relay_id: p.relay_id.clone(),
        keys: p
            .keys
            .iter()
            .map(|k| KeyDto {
                uid: k.uid.clone(),
                id: k.id.clone(),
                name: k.name.clone(),
                masked: mask_secret(&k.key),
                is_active: k.is_active,
                quota: quota_snapshots.get(&k.uid).map(|snapshot| KeyQuotaDto {
                    reset_at: snapshot
                        .reset_at
                        .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339()),
                    exhausted: snapshot.exhausted,
                    models_enabled: snapshot.models_enabled,
                    used_pct: snapshot.used_pct,
                    observed_at: chrono::DateTime::<chrono::Utc>::from(snapshot.observed_at)
                        .to_rfc3339(),
                }),
            })
            .collect(),
        models: p.models.iter().map(|m| m.id.clone()).collect(),
        models_count: p.models.len(),
        model_supports_images: p
            .models
            .iter()
            .filter_map(|m| m.supports_images.map(|v| (m.id.clone(), v)))
            .collect(),
        visible_models: p.visible_models.clone(),
        routable: p.is_routable(),
        key_check: key_check::key_check_kind(p).map(|k| k.as_str().to_string()),
        cooldowns: p
            .keys
            .iter()
            .filter_map(|k| {
                state
                    .rotation()
                    .cooldown_remaining(&p.id, &k.id)
                    .map(|d| KeyCooldownDto {
                        uid: k.uid.clone(),
                        key_id: k.id.clone(),
                        remaining_sec: d.as_secs(),
                    })
            })
            .filter(|c| c.remaining_sec > 0)
            .collect(),
        quota_check,
    }
}

async fn get_config(State(state): State<AppState>) -> Response {
    let config = state.config();
    let dto = ConfigDto {
        port: config.port,
        host: config.host.clone(),
        auto_start: config.auto_start,
        vercel_relay_url: config.relay_url(),
        vercel_relay_token_set: config
            .relay_token()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false),
        presets_sources: config.effective_presets_sources(),
        providers: config
            .providers
            .iter()
            .map(|p| provider_dto(&state, p))
            .collect(),
        problems: config.validate(),
        data_dir: state.data_dir().to_string_lossy().to_string(),
        config_path: core_store::config_path(state.data_dir())
            .to_string_lossy()
            .to_string(),
    };
    Json(dto).into_response()
}

/// Изменяемые поля конфигурации. `None` = «не трогать».
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ConfigPatch {
    port: Option<u16>,
    host: Option<String>,
    auto_start: Option<bool>,
    vercel_relay_url: Option<String>,
    /// Секрет релея — ручной путь для тех, кто разворачивает воркер сам.
    ///
    /// В ответе НЕ возвращается: значение секрета отдаёт отдельный обработчик
    /// `GET /api/relay/token` и только по прямому запросу (см. модульный док).
    vercel_relay_token: Option<String>,
    /// Новый список источников каталога. Пустой список = сброс к дефолтам.
    ///
    /// `None` = «не трогать». Отдельного «удалить один» нет: список обычно из
    /// 2–4 элементов, целиком его прислать проще, чем изобретать операции.
    presets_sources: Option<Vec<String>>,
}

async fn put_config(
    State(state): State<AppState>,
    Json(patch): Json<ConfigPatch>,
) -> ApiResult<Json<ConfigDto>> {
    let port_changed = patch.port.is_some();
    state
        .update_config(|c| {
            if let Some(p) = patch.port {
                if p == 0 {
                    return Err("Порт должен быть больше нуля".to_string());
                }
                c.port = p;
            }
            if let Some(h) = patch.host.as_deref() {
                let h = h.trim();
                if h.is_empty() {
                    return Err("Адрес не может быть пустым".to_string());
                }
                // Привязка не к loopback сделает шлюз доступным из сети, где он
                // отдаёт ключи провайдеров без авторизации.
                if !matches!(h, "127.0.0.1" | "localhost" | "::1") {
                    return Err(format!(
                        "Адрес «{}» запрещён: шлюз хранит ключи провайдеров и не имеет авторизации, слушать можно только 127.0.0.1 / localhost / ::1",
                        h
                    ));
                }
                c.host = h.to_string();
            }
            if let Some(v) = patch.auto_start {
                c.auto_start = v;
            }
            if let Some(v) = patch.vercel_relay_url.as_deref() {
                let v = v.trim();
                // Схемная проверка здесь же, а не в момент запроса: релей
                // без схемы (реальный кейс 22.10.2026 — «my-relay.vercel.app»)
                // ломает КАЖДЫЙ запрос через него бессмысленным
                // «builder error». Пусть это будет ошибка сохранения с
                // понятным текстом, а не поломка каталога через час.
                let base = if v.is_empty() {
                    None
                } else {
                    let base = cloud_routers_core::config::relay_base_url(v);
                    if base.is_none() {
                        return Err(format!(
                            "URL релея «{v}» должен начинаться с http:// или https://"
                        ));
                    }
                    base
                };
                // Запись идёт в Vercel-слот, если он есть (миграция 23.10.2026);
                // в конфигах без слотов — в legacy-поле (совместимая запись).
                if let Some(slot) = c.vercel_slot_mut() {
                    slot.url = base;
                } else {
                    c.vercel_relay_url = base;
                }
            }
            if let Some(v) = patch.vercel_relay_token.as_deref() {
                // Пустая строка — осознанный сброс. Но оставлять поле пустым
                // «на всякий случай» нельзя: воркер сравнивает заголовок с env
                // посимвольно, и пустая строка выглядела бы как заданный секрет,
                // который отвергает каждый запрос. Поэтому пустое = сброс в None.
                let v = v.trim();
                let secret = if v.is_empty() { None } else { Some(v.to_string()) };
                if let Some(slot) = c.vercel_slot_mut() {
                    slot.relay_secret = secret;
                } else {
                    c.vercel_relay_token = secret;
                }
            }
            if let Some(list) = patch.presets_sources.as_deref() {
                let mut cleaned: Vec<String> = Vec::with_capacity(list.len());
                for raw in list {
                    let v = raw.trim();
                    if v.is_empty() {
                        continue;
                    }
                    if !(v.starts_with("http://") || v.starts_with("https://")) {
                        return Err(format!(
                            "URL источника каталога «{v}» должен начинаться с http:// или https://"
                        ));
                    }
                    if !cleaned.iter().any(|x| x == v) {
                        cleaned.push(v.to_string());
                    }
                }
                c.presets_sources = cleaned;
            }
            Ok(())
        })
        .map_err(|e| bad_request(e))?;

    if port_changed {
        state
            .events()
            .warn("изменён порт шлюза — нужен перезапуск процесса (кнопка «Перезапустить шлюз»)");
    }
    let config = state.config();
    Ok(Json(ConfigDto {
        port: config.port,
        host: config.host.clone(),
        auto_start: config.auto_start,
        vercel_relay_url: config.relay_url(),
        vercel_relay_token_set: config
            .relay_token()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false),
        presets_sources: config.effective_presets_sources(),
        providers: config
            .providers
            .iter()
            .map(|p| provider_dto(&state, p))
            .collect(),
        problems: config.validate(),
        data_dir: state.data_dir().to_string_lossy().to_string(),
        config_path: core_store::config_path(state.data_dir())
            .to_string_lossy()
            .to_string(),
    }))
}

async fn reload_config(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    state.reload().map_err(|e| internal(e))?;
    state.events().host_info("конфигурация перечитана с диска");
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ────────────────────────────── Провайдеры ──────────────────────────────

/// Один элемент списка ключей во входе дашборда.
///
/// `#[serde(untagged)]` принимает ОБА формата:
/// - объект `{"name": "mihael2", "secret": "AQ.Ab8…"}` — новый (имя задаётся
///   при добавлении);
/// - плоскую строку `"AQ.Ab8…"` — старый (совместимость: сохранить ввод без
///   имени в старом формате не должен ломаться).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum KeySpec {
    Named { name: String, secret: String },
    Plain(String),
}

/// SSOT-конверсия `KeySpec → AccountKey`: трим, пропуск пустых, дедуп по
/// секрету, сквозная нумерация `k{n}` от `next_index`.
///
/// Единственная точка сборки ключей. Раньше модалка провайдера и «Добавить
/// ключи» делали это дублирующим кодом — при любом новом правиле (нормализация,
/// дедуп) пришлось бы править два места; правило живёт здесь одно.
fn keyspecs_into_account_keys(specs: &[KeySpec], existing: &mut Vec<AccountKey>) -> usize {
    let mut added = 0;
    for spec in specs {
        let (secret, name) = match spec {
            KeySpec::Named { name, secret } => (secret.as_str(), Some(name.clone())),
            KeySpec::Plain(secret) => (secret.as_str(), None),
        };
        let secret = secret.trim();
        if secret.is_empty() {
            continue;
        }
        // Повтор того же секрета не плодит мёртвую запись: два одинаковых
        // ключа в ротации бессмысленны и только раздувают список.
        if existing.iter().any(|k| k.key == secret) {
            continue;
        }
        // id — максимум числового суффикса существующих + 1, а НЕ `len()`:
        // после удаления `k3` из `k1..k4` длина 3 давала новый `k4` и дубль
        // (живой баг: два `k4` у sandbase). Уникальность проверяет сам
        // генератор циклом.
        let id = cloud_routers_core::config::next_key_id(existing);
        existing.push(cloud_routers_core::config::account_key(
            id,
            secret.to_string(),
            name,
        ));
        added += 1;
    }
    added
}

/// Список ключей для события: `<id> «<имя>» uid=<uid> (<маска>)`. Секреты
/// никогда не попадают в журнал целиком — только через `mask_secret`.
fn key_brief_list(keys: &[AccountKey]) -> String {
    keys.iter()
        .map(key_log_brief)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Тело добавления провайдера.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct NewProvider {
    /// Готовый id из каталога пресетов — тогда имя и base_url возьмутся оттуда.
    preset_id: Option<String>,
    /// Явные значения. Перекрывают пресет.
    id: Option<String>,
    name: Option<String>,
    base_url: Option<String>,
    /// API-ключи (можно несколько сразу), каждым — с опциональным именем.
    keys: Vec<KeySpec>,
    /// Режим авторизации: `api_keys` (по умолчанию) либо `none` — публичный
    /// API без заголовка Authorization (OVH AI Endpoints). См. [`parse_auth_kind`].
    auth_kind: Option<String>,
}

/// Разбор `auth_kind` из запроса дашборда/API.
///
/// Неизвестное значение — ошибка, а не молчаливый `api_keys`: опечатка
/// `"noen"` иначе дала бы «провайдер с ключами», который шлёт лишний
/// Authorization и получает 403 от публичного endpoint.
fn parse_auth_kind(
    raw: Option<&str>,
) -> Result<cloud_routers_core::protocol::ProviderAuth, String> {
    use cloud_routers_core::protocol::ProviderAuth;
    let kind = raw
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match kind.as_str() {
        "" | "api_keys" => Ok(ProviderAuth::ApiKeys),
        // `keyless` — читаемый синоним для ручных curl-запросов.
        "none" | "keyless" => Ok(ProviderAuth::None),
        other => Err(format!(
            "неизвестный auth_kind «{other}»: допустимы api_keys, none"
        )),
    }
}

async fn add_provider(
    State(state): State<AppState>,
    Json(body): Json<NewProvider>,
) -> ApiResult<Json<ProviderDto>> {
    let config = state.config();
    let (catalog, _) = presets::load(state.data_dir());

    let preset = match body
        .preset_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(pid) => Some(presets::find(&catalog, pid).cloned().ok_or_else(|| {
            not_found(format!(
                "Пресет «{}» не найден в каталоге (в нём {} провайдеров). Обновите каталог.",
                pid,
                catalog.providers.len()
            ))
        })?),
        None => None,
    };

    // Желаемый id: явный > пресет > имя. Затем slugify + проверка уникальности.
    let desired = body
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| preset.as_ref().map(|p| p.id.clone()))
        .or_else(|| body.name.as_deref().map(|n| n.to_string()))
        .unwrap_or_else(|| "provider".to_string());
    let existing: Vec<String> = config.providers.iter().map(|p| p.id.clone()).collect();
    let id = presets::unique_provider_id(&existing, &desired);

    let base_url = body
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(trim_base_url)
        .or_else(|| preset.as_ref().map(|p| trim_base_url(&p.default_base_url)))
        .ok_or_else(|| {
            bad_request("Не указан base_url: выберите пресет в списке или впишите адрес вручную")
        })?;

    let name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| preset.as_ref().map(|p| p.name.clone()))
        .unwrap_or_else(|| id.clone());

    // Ключи собирает SSOT-хелпер: нумерация k1…, трим, пустые отброшены,
    // дубликаты схлопнуты. Имя ключа (если задано) живёт в AccountKey.name.
    //
    // Режим авторизации: явный `auth_kind` > явные ключи > подсказка пресета.
    // Пресет-подсказка нужна публичным API (OVH AI Endpoints помечен в каталоге
    // `keyless`): без неё добавление из UI создавало `api_keys` с нулём ключей,
    // и провайдер молча не маршрутизировался (баг 08.12.2026). Но подсказка не
    // спорит с пользователем: присланные ключи — тоже явный выбор, и они
    // оставляют режим ключей (иначе запрос с ключом падал бы 400 «уберите keys»).
    let preset_keyless = preset.as_ref().map(|p| p.keyless).unwrap_or(false);
    let auth = match body.auth_kind.as_deref() {
        Some(raw) => parse_auth_kind(Some(raw)).map_err(bad_request)?,
        None if preset_keyless && body.keys.is_empty() => {
            cloud_routers_core::protocol::ProviderAuth::None
        }
        None => parse_auth_kind(None).map_err(bad_request)?,
    };
    if auth == cloud_routers_core::protocol::ProviderAuth::None && !body.keys.is_empty() {
        return Err(bad_request(
            "auth_kind=none — провайдер публичный и работает без ключей: уберите keys из запроса",
        ));
    }
    let mut keys: Vec<AccountKey> = Vec::new();
    keyspecs_into_account_keys(&body.keys, &mut keys);

    // Подсказки из пресета НЕ попадают в список моделей: он означает «модели,
    // которые провайдер отдал на реальный /models». Пока этого не случилось,
    // провайдер не маршрутизируем. Пользователь жмёт «Обновить список моделей».
    // Протокол — из пресета каталога: ручной выбор протокола при добавлении
    // появится в дашборде шагом 5. Пока пресет определяет язык провайдера.
    let protocol = preset
        .map(|p| p.protocol)
        .unwrap_or(cloud_routers_core::protocol::VendorProtocol::Openai);
    let provider = ProviderConfig {
        id: id.clone(),
        name,
        base_url,
        protocol,
        auth,
        is_enabled: true,
        // Активный слот — релей по умолчанию для новых провайдеров (None —
        // тоже честная привязка: «напрямую», пока пользователь не выбрал).
        use_relay: false,
        relay_id: config.active_relay.clone(),
        keys,
        key_mode: cloud_routers_core::KeyMode::FillFirst,
        models: Vec::new(),
        visible_models: Vec::new(),
        hidden_models: Vec::new(),
        busy_error_codes: Vec::new(),
        health_url: None,
        max_concurrency: None,
        unsupported_params: Vec::new(),
    };

    let key_count = provider.keys.len();
    let key_brief = key_brief_list(&provider.keys);
    state
        .update_config(|c| {
            c.providers.push(provider);
            Ok(())
        })
        .map_err(internal)?;

    state.events().host_info(format!(
        "добавлен провайдер «{}» ({} ключей: {})",
        id, key_count, key_brief
    ));
    notify_host(&state, "provider-added");
    Ok(Json(provider_dto(
        &state,
        &state.config().provider(&id).cloned().unwrap_or_default(),
    )))
}

/// `null` → `Some(None)`, отсутствие поля → `None` — serde сам по себе оба
/// случая даёт `None` (известная семантика double-option), а селект дашборда
/// шлёт `null` осмысленно: «снять привязку релея». Копия паттерна
/// `serde_with::double_option`, без новой зависимости в Cargo.toml.
mod double_option {
    use serde::{Deserialize, Deserializer};

    pub fn deserialize<'de, D, T>(de: D) -> Result<Option<Option<T>>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        Ok(Some(Option::<T>::deserialize(de)?))
    }
}

/// Патч провайдера. `None` = не менять.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ProviderPatch {
    name: Option<String>,
    base_url: Option<String>,
    is_enabled: Option<bool>,
    /// Режим распределения ключей. `None` — не трогать. В UI показывается при
    /// ≥2 ключах: при одном ключе различие режимов не наблюдаемо.
    key_mode: Option<cloud_routers_core::KeyMode>,
    /// Привязка релея (serde-тройка через [`double_option`]): поле отсутствует —
    /// не трогать, `null` — снять привязку (напрямую), значение — id слота из `relays`.
    #[serde(default, deserialize_with = "double_option::deserialize")]
    relay_id: Option<Option<String>>,
    /// Allowlist моделей чата (`ProviderConfig::visible_models`). `None` — не
    /// трогать; `Some` — ЗАМЕНИТЬ список целиком: дашборд всегда шлёт
    /// актуальное состояние галочек провайдера. Существование в `models` не
    /// проверяется — выбор должен переживать временный провал refresh_models
    /// (модель вернётся при следующем обновлении списка).
    visible_models: Option<Vec<String>>,
    /// Смена режима авторизации: `api_keys` ↔ `none` (публичный API). `None` —
    /// не трогать. Ключи при переключении не удаляются: возврат к `api_keys`
    /// должен вернуть провайдера в прежнее состояние без повторного ввода.
    auth_kind: Option<String>,
}

/// Достать провайдера или отдать `404`.
///
/// Существование проверяется **до** `update_config`: внутри `update_config` тип
/// ошибки — `String` (её возвращает запись на диск), а различать «нет такого
/// провайдера» (404) и «неверное значение» (400) нужно по статусу ответа.
fn require_provider(state: &AppState, id: &str) -> Result<ProviderConfig, Response> {
    state
        .config()
        .provider(id)
        .cloned()
        .ok_or_else(|| not_found(format!("Провайдер «{}» не найден", id)))
}

async fn patch_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(patch): Json<ProviderPatch>,
) -> ApiResult<Json<ProviderDto>> {
    require_provider(&state, &id)?;
    // Несуществующий слот — 400 ДО записи (слоты редактируются в той же
    // вкладке, рука дёргается легко). Внутри update_config проверка
    // повторяется: слот мог быть удалён между чтением и записью — тогда
    // dangling-привязка не запишется никогда (ошибка → конфиг не тронут).
    if let Some(rid) = patch.relay_id.as_ref().and_then(|inner| inner.as_deref()) {
        // «По умолчанию» — не слот, а ссылка на активный: проверку существования
        // пропускает (отсутствие активного слота — проблема маршрутизации с
        // понятной ошибкой, а не этого PATCH). Ссылка может указывать на слот
        // ИЛИ на комбо релеев — единое пространство имён.
        if rid != cloud_routers_core::config::RELAY_ID_DEFAULT
            && state.config().resolve_relay_ref(rid).is_none()
        {
            return Err(bad_request(format!(
                "релей или комбо релеев «{rid}» не найден (вкладка «Релей»)"
            )));
        }
    }
    // Режим авторизации парсим ДО записи: неизвестное значение — 400, а не 500
    // из недр update_config (его ошибки типизированы как «ошибка записи на диск»).
    let new_auth = match patch.auth_kind.as_deref() {
        None => None,
        Some(raw) => Some(parse_auth_kind(Some(raw)).map_err(bad_request)?),
    };
    // Смена релея — смена канала: кулдауны, навешанные старым (в т.ч. CdnBlocked),
    // к новому каналу отношения не имеют. Флаг выставляется внутри записи, а
    // чистка делается после — rotation-лок не берём под config-замком.
    let mut relay_changed = false;
    let updated = state
        .update_config(|c| {
            // Валидация слота ДО мутабельного заёма провайдера: borrow checker
            // не позволяет читать `c.relays`, пока жив заём `p`.
            if let Some(rid) = patch.relay_id.as_ref().and_then(|inner| inner.as_deref()) {
                // `None` = напрямую, `Some(id)` = слот или комбо релеев,
                // `Some(RELAY_ID_DEFAULT)` = активный релей/комбо. Решающая
                // проверка внутри записи (TOCTOU): несуществующая цель — 400,
                // иначе dangling-привязка не запишется никогда.
                if rid != cloud_routers_core::config::RELAY_ID_DEFAULT
                    && c.resolve_relay_ref(rid).is_none()
                {
                    return Err(format!(
                        "relay_bad_ref:релей или комбо релеев «{rid}» не найден (вкладка «Релей»)"
                    ));
                }
            }
            let p = c
                .provider_mut(&id)
                .ok_or_else(|| format!("Провайдер «{}» исчез между проверкой и записью", id))?;
            if let Some(v) = patch.name.as_deref() {
                let v = v.trim();
                if !v.is_empty() {
                    p.name = v.to_string();
                }
            }
            if let Some(v) = patch.base_url.as_deref() {
                let v = v.trim();
                if v.is_empty() {
                    return Err("base_url не может быть пустым".to_string());
                }
                p.base_url = trim_base_url(v);
                // Смена адреса обесценивает список моделей: они опрашивались
                // по старому. Молча оставить их значило бы слать несуществующие
                // модели новому апстриму.
                p.models.clear();
                // Выбор «что показывать в чате» — про модели того же прежнего
                // апстрима: тот же корень обесценивания, чистим вместе.
                p.visible_models.clear();
            }
            if let Some(v) = patch.is_enabled {
                p.is_enabled = v;
            }
            if let Some(auth) = new_auth.clone() {
                p.auth = auth;
                state.events().host_info(format!(
                    "провайдер «{}»: режим авторизации изменён на {}",
                    id,
                    match p.auth {
                        cloud_routers_core::protocol::ProviderAuth::None => "без ключа",
                        _ => "ключи",
                    }
                ));
            }
            if let Some(mode) = patch.key_mode {
                p.key_mode = mode;
            }
            if let Some(v) = patch.relay_id {
                relay_changed = p.relay_id != v;
                p.relay_id = v;
            }
            if let Some(list) = &patch.visible_models {
                // Нормализация как у keys/presets_sources: trim, пустые
                // отброшены, дубликаты схлопнуты. Порядок сохранения не важен,
                // но детерминизм дёшев и полезен для diff'а конфига.
                let mut cleaned: Vec<String> = Vec::with_capacity(list.len());
                for raw in list {
                    let v = raw.trim();
                    if !v.is_empty() && !cleaned.iter().any(|x| x == v) {
                        cleaned.push(v.to_string());
                    }
                }
                p.visible_models = cleaned;
            }
            Ok(p.clone())
        })
        .map_err(|e| match e.strip_prefix("relay_bad_ref:") {
            Some(msg) => bad_request(msg.to_string()),
            None => internal(e),
        })?;

    if relay_changed {
        // Смена канала обесценивает всё, что было навешано на старый выход:
        // CDN-блок (свойство IP/релея) и карантин участников. Лимиты и квоты
        // ключей остаются — это факты о провайдере, а не о канале (E4).
        let cdn = state.rotation().clear_cdn_blocked(&id);
        let quarantines = state.member_health().clear_provider(&id);
        state.events().host_info(format!(
            "провайдер «{}»: релей изменён — CDN-кулдаунов снято {}, карантинов участников снято {}",
            id, cdn, quarantines
        ));
    }

    if patch.visible_models.is_some() {
        state.events().host_info(format!(
            "провайдер «{}»: обновлён список моделей, отображаемых в чате",
            id
        ));
    } else {
        state
            .events()
            .host_info(format!("обновлён провайдер «{}»", id));
    }
    notify_host(&state, "provider-updated");
    // Переключение в `nearest_reset` у TokenHarbor: сразу запускаем разовый
    // фоновый тик, чтобы снимки квот появились без ручной кнопки «Проверить».
    if patch.key_mode == Some(cloud_routers_core::config::KeyMode::NearestReset)
        && crate::tokenharbor_check::is_tokenharbor_provider(&updated)
    {
        let refresh_state = state.clone();
        tokio::spawn(async move {
            crate::tokenharbor_check::refresh_nearest_reset_once(refresh_state).await;
        });
    }
    Ok(Json(provider_dto(&state, &updated)))
}

/// Направление перестановки провайдера в списке дашборда.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MoveDirection {
    Up,
    Down,
}

#[derive(Debug, Deserialize)]
struct MoveProvider {
    direction: MoveDirection,
}

/// Переставить провайдера выше/ниже в порядке карточек.
///
/// Порядок `Vec<ProviderConfig>` — **единственный** источник правды: отдельного
/// поля `order` нет, иначе два порядка разъезжались бы (дашборд рисует по Vec,
/// а маршрутизация/`/v1/models` — по нему же). Крайние позиции — осознанный
/// no-op: кнопка в UI заблокирована, но API остаётся идемпотентным (двойной
/// клик/ретрай не ломает порядок и не пишет ложную ошибку).
async fn move_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<MoveProvider>,
) -> ApiResult<Json<serde_json::Value>> {
    require_provider(&state, &id)?;
    let mut moved = false;
    let ids = state
        .update_config(|c| {
            if let Some(idx) = c.providers.iter().position(|p| p.id == id) {
                let target = match req.direction {
                    MoveDirection::Up => idx.checked_sub(1),
                    MoveDirection::Down => (idx + 1 < c.providers.len()).then_some(idx + 1),
                };
                if let Some(target) = target {
                    c.providers.swap(idx, target);
                    moved = true;
                }
            }
            Ok(c.providers.iter().map(|p| p.id.clone()).collect::<Vec<_>>())
        })
        .map_err(internal)?;
    // Провайдер исчез между проверкой и записью (параллельное удаление):
    // честный 404, а не «переставили» с неизменённым конфигом.
    if !ids.iter().any(|x| x == &id) {
        return Err(not_found(format!("Провайдер «{}» не найден", id)));
    }
    if moved {
        let dir = match req.direction {
            MoveDirection::Up => "выше",
            MoveDirection::Down => "ниже",
        };
        state
            .events()
            .info(format!("провайдер «{}» перемещён {}", id, dir));
        notify_host(&state, "providers-reordered");
    }
    Ok(Json(serde_json::json!({ "ids": ids })))
}

async fn delete_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    require_provider(&state, &id)?;
    // Связки, ссылающиеся на удаляемого провайдера, остаются в конфиге: их
    // участники помечаются как повисшие и пропускаются. Предупреждение о них
    // даёт `update_config` — молчать нельзя, дублировать незачем.
    state
        .update_config(|c| {
            c.providers.retain(|p| p.id != id);
            Ok(())
        })
        .map_err(internal)?;
    state
        .events()
        .warn(format!("удалён провайдер «{}» вместе с его ключами", id));
    notify_host(&state, "provider-deleted");
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ────────────────────────────── Ключи ──────────────────────────────

/// Тело добавления ключей: один или несколько сразу. Каждый элемент — либо
/// плоская строка-секрет (старый формат), либо `{"name": "…", "secret": "…"}`
/// (новый, с именем). Разбор выступает `KeySpec` — см. его док.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct NewKeys {
    keys: Vec<KeySpec>,
}

async fn add_keys(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<NewKeys>,
) -> ApiResult<Json<serde_json::Value>> {
    // Хотя бы один непустой секрет должен прийти: обработать «пустые строки»
    // как «передано ничего» — та же причина, что и раньше.
    let has_input = body.keys.iter().any(|s| match s {
        KeySpec::Named { secret, .. } => !secret.trim().is_empty(),
        KeySpec::Plain(s) => !s.trim().is_empty(),
    });
    if !has_input {
        return Err(bad_request("Не передано ни одного ключа"));
    }
    require_provider(&state, &id)?;
    let (added, added_keys) = state
        .update_config(|c| {
            let p = c
                .provider_mut(&id)
                .ok_or_else(|| format!("Провайдер «{}» исчез между проверкой и записью", id))?;
            let start = p.keys.len();
            let added = keyspecs_into_account_keys(&body.keys, &mut p.keys);
            Ok((added, p.keys[start..].to_vec()))
        })
        .map_err(internal)?;

    if added == 0 {
        // Пользователь должен понять, ЧТО именно не добавилось: при повторе
        // после сбоя UI он видит «уже добавлены» и не знает, дошли ли ключи.
        let masks = body
            .keys
            .iter()
            .map(|spec| match spec {
                KeySpec::Named { name, secret } => {
                    format!("{name} ({})", mask_secret(secret.trim()))
                }
                KeySpec::Plain(secret) => mask_secret(secret.trim()),
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Err(bad_request(format!(
            "Все переданные ключи уже добавлены к провайдеру «{}»: {}. Список ключей — в карточке провайдера.",
            id, masks
        )));
    }
    state.events().host_info(format!(
        "к провайдеру «{}» добавлено {} ключ(ей): {}",
        id,
        added,
        key_brief_list(&added_keys)
    ));
    // Новый ключ — новая ёмкость и, возможно, другой выход: карантин участника
    // (например, «ключи исчерпаны») и CDN-блоки обесценились, лимиты — нет (E4).
    let cdn = state.rotation().clear_cdn_blocked(&id);
    let quarantines = state.member_health().clear_provider(&id);
    if cdn > 0 || quarantines > 0 {
        state.events().host_info(format!(
            "провайдер «{}»: после добавления ключей снято CDN-кулдаунов {}, карантинов участников {}",
            id, cdn, quarantines
        ));
    }
    notify_host(&state, "keys-changed");
    // `added_keys` — контракт дашборда: он показывает пользователю, ЧТО именно
    // добавлено. Поле было объявлено на фронте раньше, чем появилось в ответе,
    // и добавление падало `TypeError: ... reading 'length'` уже ПОСЛЕ записи на
    // диск: ключ добавлен, а UI сказал «не удалось» (живой кейс 01.12.2026,
    // повторная попытка упиралась в дедуп «уже добавлены»).
    Ok(Json(serde_json::json!({
        "added": added,
        "added_keys": added_keys.iter().map(key_brief).collect::<Vec<_>>(),
    })))
}

/// Один ключ для списка добавленных: `<id> «<имя>» (<маска>)` или `<id> (<маска>)`.
fn key_brief(key: &AccountKey) -> String {
    match key.name.as_deref() {
        Some(n) => format!("{} «{n}» ({})", key.id, mask_secret(&key.key)),
        None => format!("{} ({})", key.id, mask_secret(&key.key)),
    }
}

/// Один ключ для журнала и метрик: `uid` + `id`/имя + маска секрета.
///
/// `uid` обязателен именно в журнале: при дубле `id` (до миграции) строка
/// «удалён ключ k4» не позволяла понять, какой из двух ключей ушёл.
fn key_log_brief(key: &AccountKey) -> String {
    format!("{} uid={}", key_brief(key), key.uid)
}

/// Найти ключ по ссылке из URL: сначала по неизменяемому `uid`, затем — по
/// человекочитаемому `id`.
///
/// Совместимость: старый маршрут `/keys/{id}` работает, только если `id`
/// однозначен. При дубле — `409` с перечнем кандидатов, а не «первый
/// попавшийся» ключ: молчаливое попадание не в тот ключ и было багом.
fn resolve_key_index(provider_id: &str, keys: &[AccountKey], key_ref: &str) -> ApiResult<usize> {
    if let Some(i) = keys.iter().position(|k| k.uid == key_ref) {
        return Ok(i);
    }
    let matches: Vec<usize> = keys
        .iter()
        .enumerate()
        .filter(|(_, k)| k.id == key_ref)
        .map(|(i, _)| i)
        .collect();
    match matches.len() {
        0 => Err(not_found(format!(
            "Ключ «{}» у провайдера «{}» не найден",
            key_ref, provider_id
        ))),
        1 => Ok(matches[0]),
        n => Err(conflict(format!(
            "Ключ «{}» у провайдера «{}» неоднозначен: {} ключей с таким id ({}). Действие адресуется по uid — обновите страницу дашборда.",
            key_ref,
            provider_id,
            n,
            matches
                .iter()
                .map(|i| key_log_brief(&keys[*i]))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

async fn delete_key(
    State(state): State<AppState>,
    Path((id, key_ref)): Path<(String, String)>,
) -> ApiResult<Json<serde_json::Value>> {
    let provider = require_provider(&state, &id)?;
    let index = resolve_key_index(&id, &provider.keys, &key_ref)?;
    let target = provider.keys[index].clone();
    state
        .update_config(|c| {
            let p = c
                .provider_mut(&id)
                .ok_or_else(|| format!("Провайдер «{}» исчез между проверкой и записью", id))?;
            // Удаляем ровно один ключ — по неизменяемому uid. `retain` по `id`
            // сносил ВСЕ ключи с одинаковым id (живой баг: два `k4` у sandbase).
            let pos = p
                .keys
                .iter()
                .position(|k| k.uid == target.uid)
                .ok_or_else(|| {
                    format!(
                        "Ключ {} у провайдера «{}» исчез между проверкой и записью",
                        key_log_brief(&target),
                        id
                    )
                })?;
            p.keys.remove(pos);
            Ok(())
        })
        .map_err(internal)?;
    state.rotation().clear_cooldown(&id, &target.id);
    state.events().warn(format!(
        "удалён ключ {} провайдера «{}»",
        key_log_brief(&target),
        id
    ));
    notify_host(&state, "keys-changed");
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Снять кулдаун и (при необходимости) снова включить ключ.
///
/// Отдельная кнопка нужна, потому что `401` выключает ключ **навсегда**: без
/// ручного действия пользователь не отличит «ключ списан» от «ключ отозван
/// и перевыпущен».
async fn reset_key(
    State(state): State<AppState>,
    Path((id, key_ref)): Path<(String, String)>,
) -> ApiResult<Json<serde_json::Value>> {
    let provider = require_provider(&state, &id)?;
    let index = resolve_key_index(&id, &provider.keys, &key_ref)?;
    let target = provider.keys[index].clone();
    state
        .update_config(|c| {
            let p = c
                .provider_mut(&id)
                .ok_or_else(|| format!("Провайдер «{}» исчез между проверкой и записью", id))?;
            // Включаем ровно один ключ — по uid: `.find(|k| k.id == …)` попадал
            // только в первый из двух ключей с одинаковым id.
            let k = p
                .keys
                .iter_mut()
                .find(|k| k.uid == target.uid)
                .ok_or_else(|| {
                    format!(
                        "Ключ {} у провайдера «{}» исчез между проверкой и записью",
                        key_log_brief(&target),
                        id
                    )
                })?;
            k.is_active = true;
            Ok(())
        })
        .map_err(internal)?;
    state.rotation().clear_cooldown(&id, &target.id);
    // CDN-блоки остальных ключей тоже снимаем: включение ключа — заявление
    // владельца «канал снова рабочий», а блок описывает канал/выход (E4).
    state.rotation().clear_cdn_blocked(&id);
    state.events().info(format!(
        "ключ {} провайдера «{}» снова включён{}",
        key_log_brief(&target),
        id,
        // Ручной сброс ключа — заявление владельца «провайдер снова рабочий»,
        // поэтому вместе с кулдауном ключа снимаем и карантин участников этого
        // провайдера: иначе включённый ключ не получил бы запроса до истечения TTL.
        match state.member_health().clear_provider(&id) {
            0 => String::new(),
            n => format!(", карантинов участников снято: {n}"),
        }
    ));
    notify_host(&state, "keys-changed");
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ────────────────────────────── Модели ──────────────────────────────

#[derive(Debug, Serialize)]
struct ModelsRefreshDto {
    provider: String,
    count: usize,
    models: Vec<String>,
    latency_ms: u64,
    via_relay: bool,
    /// Участники связок этого провайдера, чья модель исчезла из списка этим
    /// обновлением: «связка «X» → модель». Пусто — ничего не исчезло.
    vanished: Vec<String>,
}

/// Участники связок провайдера `provider_id`, чья модель пропала из списка
/// этим обновлением (`before` — отчёт до замены `models`). Уже повисшие раньше
/// не повторяются: в карточке связки они помечены постоянно, а ответ «Обновить
/// модели» говорит только о том, что исчезло сейчас.
fn vanished_by_refresh(
    before: &[DanglingMember],
    after: &[DanglingMember],
    provider_id: &str,
) -> Vec<String> {
    appeared(before, after)
        .iter()
        .filter(|d| d.provider_id == provider_id && d.kind == DanglingKind::ModelMissing)
        .map(|d| format!("связка «{}» → {}", d.combo, d.model_id))
        .collect()
}

/// Реальный `GET /models` провайдера и запись результата в конфиг.
async fn refresh_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<ModelsRefreshDto>> {
    let config = state.config();
    let provider = require_provider(&state, &id)?;

    let started = std::time::Instant::now();
    let models = proxy::fetch_provider_models(&state, &provider, &config)
        .await
        .map_err(bad_request)?;
    let latency_ms = started.elapsed().as_millis() as u64;
    let via_relay = provider.relay_id.is_some();

    if models.is_empty() {
        // Не пишем пустой список: он «съел» бы ранее обнаруженные модели, и
        // провайдер перестал бы быть маршрутизируемым из-за одной плохой
        // ответ��.
        return Err(bad_request(format!(
            "Провайдер «{}» вернул пустой список моделей. Прежние модели сохранены.",
            provider.name
        )));
    }

    let count = models.len();
    let names: Vec<String> = models.iter().map(|m| m.id.clone()).collect();
    let vanished = state
        .update_config(|c| {
            // Отчёт до замены списка: разница с отчётом после — то, что исчезло
            // этим обновлением. Связка с исчезнувшим участником сохраняется как
            // есть — участник помечается, а не вырезается.
            let gone_before = c.dangling_members();
            if let Some(p) = c.provider_mut(&id) {
                // Всё решается ВНУТРИ замыкания, под локом конфига: снаружи оно
                // гонялось бы с PATCH видимости, прилетевшим во время fetch.
                // Состояние ДО перезаписи `models` — дискриминатор: пустой
                // каталог при живом провайдере означает «discovery ещё не был»
                // или «OAuth-wipe его стёр», но НЕ «юзер снял все галочки» —
                // у того каталог жив.
                let is_first_discovery = p.models.is_empty();
                // Миграция legacy-скрытий (hidden_models → visible_models) со
                // СТАРОГО каталога: переносит выбор юзера 1:1 (models − hidden).
                p.migrate_hidden_to_visible();
                if is_first_discovery {
                    // Бутстрап allowlist, у которого ещё не было выбора юзера:
                    // (а) отложенная миграция (OAuth-wipe стёр каталог при
                    //     живом hidden) — fresh − hidden восстанавливает
                    //     прежний выбор и исчерпывает legacy-источник;
                    // (б) первичный discovery нового провайдера — онбординг
                    //     показывает пришедшее (старое правило «пустой
                    //     blocklist = всё видимо»).
                    // Непустой allowlist не трогается НИКОГДА: refresh не
                    // раздаёт видимость (баг 13→24) — новые id структурно
                    // неотмечены, инвариант держится моделью данных.
                    p.visible_models = models
                        .iter()
                        .map(|m| m.id.trim().to_string())
                        .filter(|id| {
                            !id.is_empty() && !p.hidden_models.iter().any(|h| h.trim() == *id)
                        })
                        .collect();
                    p.hidden_models.clear();
                }
                p.models = models.clone();
            }
            Ok(vanished_by_refresh(
                &gone_before,
                &c.dangling_members(),
                &id,
            ))
        })
        .map_err(internal)?;

    state.events().host_info(format!(
        "провайдер «{}»: обнаружено {} моделей за {} мс{}",
        provider.name,
        count,
        latency_ms,
        if via_relay {
            " (через релей)"
        } else {
            ""
        }
    ));
    notify_host(&state, "models-changed");
    Ok(Json(ModelsRefreshDto {
        provider: provider.name,
        count,
        models: names,
        latency_ms,
        via_relay,
        vanished,
    }))
}

#[derive(Debug, Serialize)]
struct TestDto {
    ok: bool,
    latency_ms: u64,
    models_count: usize,
    via_relay: bool,
    target: String,
}

async fn test_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<TestDto>> {
    let config = state.config();
    let provider = require_provider(&state, &id)?;
    match proxy::ping_provider(&state, &provider, &config).await {
        Ok(r) => Ok(Json(TestDto {
            ok: true,
            latency_ms: r.latency_ms,
            models_count: r.models_count,
            via_relay: r.via_relay,
            target: r.target,
        })),
        Err(e) => {
            state.events().host_error(format!(
                "проверка провайдера «{}» не удалась: {}",
                provider.name, e
            ));
            Err(bad_request(e))
        }
    }
}

// ────────────────────────────── OAuth (Kiro) ──────────────────────────────

/// Начало Device Flow: дашборд показывает user_code + ссылку.
///
/// Провайдер обязан быть Kiro: для OpenAI OAuth не существует, и молчаливый
/// старт потока ввёл бы пользователя в заблуждение.
async fn oauth_start(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> ApiResult<Json<crate::kiro_oauth::DeviceFlowPrompt>> {
    let provider = require_provider(&state, &id)?;
    if provider.protocol != cloud_routers_core::protocol::VendorProtocol::Kiro {
        return Err(bad_request(format!(
            "OAuth есть только у Kiro: провайдер «{}» — {:?}",
            provider.id, provider.protocol
        )));
    }
    let region = body
        .get("region")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("us-east-1")
        .to_string();
    if !crate::protocol_kiro::valid_region(&region) {
        return Err(bad_request(format!("некорректный AWS-регион «{region}»")));
    }
    crate::kiro_oauth::start_device_flow(&state, &id, &region)
        .await
        .map(Json)
        .map_err(bad_request)
}

/// Одна итерация поллинга: дашборд зовёт раз в несколько секунд.
///
/// `done` без profileArn — валидно для API-ключа? Нет: этот путь только для
/// Device Flow, профиль здесь обязателен в строгом смысле? Тоже нет: профиль
/// может отсутствовать у свежих аккаунтов — тогда чат идёт без profileArn
/// (токен default). Честно отдаём то, что есть.
async fn oauth_poll(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> ApiResult<Json<serde_json::Value>> {
    let _provider = require_provider(&state, &id)?;
    let session_id = body
        .get("session_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_request("нет session_id device flow"))?;
    match crate::kiro_oauth::poll_once(&state, session_id)
        .await
        .map_err(bad_request)?
    {
        crate::kiro_oauth::PollOutcome::Pending => {
            Ok(Json(serde_json::json!({ "status": "pending" })))
        }
        crate::kiro_oauth::PollOutcome::Done { profile_arn } => {
            // Привязываем провайдера к сессии: без этого чат не найдёт токен.
            let session_id = session_id.to_string();
            state
                .update_config(|c| {
                    let Some(p) = c.provider_mut(&id) else {
                        return Err(format!("провайдер «{id}» исчез во время входа"));
                    };
                    p.auth = cloud_routers_core::protocol::ProviderAuth::OAuth { session_id };
                    p.models.clear();
                    Ok(())
                })
                .map_err(internal)?;
            state
                .events()
                .info(format!("«{id}»: привязана OAuth-сессия, обновите модели"));
            Ok(Json(serde_json::json!({
                "status": "done",
                "profile_arn": profile_arn,
            })))
        }
    }
}

/// Статус OAuth-привязки провайдера (маскированный — без секретов).
async fn oauth_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let provider = require_provider(&state, &id)?;
    let Some(session_id) = provider.auth.oauth_session_id() else {
        return Ok(Json(serde_json::json!({ "bound": false })));
    };
    let sessions = cloud_routers_core::store::load_oauth_sessions(state.data_dir());
    match sessions.get(session_id) {
        Some(s) => Ok(Json(serde_json::json!({
            "bound": true,
            "session": cloud_routers_core::protocol::OAuthSessionDto::mask(session_id, s),
        }))),
        None => Ok(Json(serde_json::json!({
            "bound": true,
            "missing": true,
            "hint": "сессия удалена: пройдите вход заново",
        }))),
    }
}

/// Отвязка: удалить сессию и перевести провайдера на ключи.
async fn oauth_disconnect(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    require_provider(&state, &id)?;
    let removed = crate::kiro_oauth::disconnect(&state, &id).map_err(internal)?;
    Ok(Json(
        serde_json::json!({ "ok": true, "session_removed": removed }),
    ))
}

// ────────────────────────────── Каталог пресетов ──────────────────────────────

#[derive(Debug, Serialize)]
struct PresetsDto {
    source: &'static str,
    updated_at: String,
    sync_url: String,
    sync_urls: Vec<String>,
    providers: Vec<presets::ProviderPreset>,
}

async fn get_presets(State(state): State<AppState>) -> Response {
    let (catalog, source) = presets::load(state.data_dir());
    let config = state.config();
    let urls = config.effective_presets_sources();
    Json(PresetsDto {
        source: source.as_str(),
        updated_at: catalog.updated_at.clone(),
        sync_url: urls.first().cloned().unwrap_or_default(),
        sync_urls: urls,
        providers: catalog.providers.clone(),
    })
    .into_response()
}

/// Одна попытка источника при sync: что пробовали и чем кончилось.
///
/// Поле существует ради диагностики: раньше неуспех любого источника давал
/// одинаковое «Не удалось загрузить каталог пресетов», и понять, кто виноват —
/// сеть, 404, чужой формат — было не по чему (см. историю с «builder error»).
#[derive(Debug, Serialize)]
struct SourceAttempt {
    url: String,
    ok: bool,
    /// Что дал источник: число провайдеров, число подсказок или текст ошибки.
    detail: String,
}

#[derive(Debug, Serialize)]
struct PresetsSyncDto {
    source: &'static str,
    updated_at: String,
    count: usize,
    added: usize,
    removed: usize,
    from_url: String,
    attempts: Vec<SourceAttempt>,
}

/// Сетевой sync каталога провайдеров.
///
/// Обход ВСЕГО списка: провайдеров берёт первый пригодный источник (раньше был
/// один URL, и его 404 означал мёртвый каталог навсегда), а модели остальных
/// источников идут в подсказки (`default_models_hint`). Подсказки litellm —
/// best-effort: его недоступность sync не роняет.
///
/// Через релей — если он настроен: часть источников в некоторых сетях
/// недоступна напрямую, и обычная проверка обновления превратилась бы в
/// вечное «ошибка сети», хотя рядом стоит работающий релей.
async fn sync_presets(State(state): State<AppState>) -> ApiResult<Json<PresetsSyncDto>> {
    use presets::adapters::litellm::parse_litellm_hints;
    use presets::adapters::models_dev::ExternalProvider;
    use presets::adapters::models_json::parse_models_json_hints;
    use presets::adapters::{classify_source_body, parse_models_dev_body, SourceBodyKind};

    let config = state.config();
    let urls = config.effective_presets_sources();
    if urls.is_empty() {
        return Err(bad_request(
            "Список источников каталога пуст. Добавьте хотя бы один URL или сбросьте список к значениям по умолчанию.",
        ));
    }

    let mut attempts: Vec<SourceAttempt> = Vec::with_capacity(urls.len());
    let mut external: Option<(String, Vec<ExternalProvider>)> = None;
    let mut extra_hints: Vec<(String, Vec<String>)> = Vec::new();

    // Каждая неудачная попытка обязана попасть в журнал ОДНОЙ точкой: до
    // камеры 23.10.2026 «неизвестный формат тела» не логировался никуда,
    // и пользователь не видел в журнале причин провала sync.
    let push_fail = |attempts: &mut Vec<SourceAttempt>, url: &str, detail: String| {
        log::error!("cloud-routers: sync каталога: {url}: {detail}");
        // Отказ загрузки каталога — реальная ошибка (не 429-лимит): красный
        // уровень (правило подсветки 24.11.2026: всё, кроме 429, — красное).
        state
            .events()
            .error(format!("sync каталога: {url}: {detail}"));
        attempts.push(SourceAttempt {
            url: url.to_string(),
            ok: false,
            detail,
        });
    };

    for url in &urls {
        let (fetched, note) = fetch_source_text_with_fallback(&state, &config, url).await;
        match fetched {
            Err(e) => push_fail(&mut attempts, url, e),
            Ok(text) => {
                // Формат тела определяет классификатор, а не перебор парсеров:
                // перебор «успешно» разбирал чужие тела как мусор (поймано E2E:
                // litellm и models.json давали тысячи «провайдеров» с пустыми
                // моделями, и подсказки терялись).
                let mut push_ok = |url: &str, detail: String| {
                    attempts.push(SourceAttempt {
                        url: url.to_string(),
                        ok: true,
                        detail,
                    });
                };
                match classify_source_body(&text) {
                    SourceBodyKind::ModelsDev => match parse_models_dev_body(&text) {
                        Ok(list) => {
                            if external.is_none() {
                                push_ok(url, format!("провайдеров: {}", list.len()));
                                external = Some((url.clone(), list));
                            } else {
                                let hint_count: usize = list.iter().map(|p| p.models.len()).sum();
                                push_ok(url, format!("модели в подсказки: {hint_count}"));
                                accumulate_models_as_hints(&mut extra_hints, &list);
                            }
                        }
                        Err(e) => push_fail(
                            &mut attempts,
                            url,
                            format!("models.dev-тело не разобралось: {e}"),
                        ),
                    },
                    SourceBodyKind::Litellm => match parse_litellm_hints(&text) {
                        Ok(hints) => {
                            let count: usize = hints.iter().map(|(_, m)| m.len()).sum();
                            push_ok(url, format!("подсказок моделей: {count}"));
                            merge_hints(&mut extra_hints, hints);
                        }
                        Err(e) => push_fail(
                            &mut attempts,
                            url,
                            format!("litellm-тело не разобралось: {e}"),
                        ),
                    },
                    SourceBodyKind::ModelsJson => match parse_models_json_hints(&text) {
                        Ok(hints) => {
                            let count: usize = hints.iter().map(|(_, m)| m.len()).sum();
                            push_ok(url, format!("подсказок моделей: {count}"));
                            merge_hints(&mut extra_hints, hints);
                        }
                        Err(e) => push_fail(
                            &mut attempts,
                            url,
                            format!("models.json-тело не разобралось: {e}"),
                        ),
                    },
                    SourceBodyKind::Unknown => {
                        push_fail(&mut attempts, url, unknown_body_reason(&text))
                    }
                }
                // Успешная после фоллбэка попытка несёт в detail своё
                // пояснение: откуда тело, если релей провалился.
                if let Some(note) = note {
                    if let Some(last) = attempts.last_mut() {
                        if last.ok {
                            last.detail = format!("{} ({})", last.detail, note);
                        }
                    }
                }
            }
        }
    }

    let Some((from_url, list)) = external else {
        let summary = attempts
            .iter()
            .map(|a| format!("{}: {}", a.url, a.detail))
            .collect::<Vec<_>>()
            .join("; ");
        log::error!("cloud-routers: sync каталога не удался: {summary}");
        return Err(bad_request(format!(
            "Ни один источник каталога не подошёл ({summary}). Каталог не изменён — шлюз продолжает работать с текущим."
        )));
    };

    let catalog =
        presets::sources::merge_catalogs(list, &extra_hints, &today_ymd()).map_err(|e| {
            bad_request(format!(
                "Источники дали несобираемый каталог ({e}). Каталог не изменён."
            ))
        })?;

    let (previous, _) = presets::load(state.data_dir());
    let before: Vec<&str> = previous.providers.iter().map(|p| p.id.as_str()).collect();
    let after: Vec<&str> = catalog.providers.iter().map(|p| p.id.as_str()).collect();
    let added = after.iter().filter(|id| !before.contains(id)).count();
    let removed = before.iter().filter(|id| !after.contains(id)).count();

    presets::save_cache(state.data_dir(), &catalog).map_err(|e| internal(e))?;
    state.events().host_info(format!(
        "каталог провайдеров обновлён: {} пресетов (+{} / -{}), источник {}",
        catalog.providers.len(),
        added,
        removed,
        from_url
    ));
    Ok(Json(PresetsSyncDto {
        source: presets::CatalogSource::Network.as_str(),
        updated_at: catalog.updated_at,
        count: catalog.providers.len(),
        added,
        removed,
        from_url,
        attempts,
    }))
}

/// Модели проигравшего models.dev-источника — в подсказки.
///
/// Второй models.dev-файл даёт тех же провайдеров, и как каталог он не нужен.
/// Но его список моделей идёт в `extra_hints`: лишним не бывает.
fn accumulate_models_as_hints(
    into: &mut Vec<(String, Vec<String>)>,
    list: &[presets::adapters::models_dev::ExternalProvider],
) {
    let hints: Vec<(String, Vec<String>)> = list
        .iter()
        .map(|p| (p.id.clone(), p.models.clone()))
        .filter(|(_, m)| !m.is_empty())
        .collect();
    merge_hints(into, hints);
}

/// Слить подсказки litellm в общий список: дедупликация по id модели.
fn merge_hints(into: &mut Vec<(String, Vec<String>)>, hints: Vec<(String, Vec<String>)>) {
    for (id, models) in hints {
        match into.iter_mut().find(|(eid, _)| eid == &id) {
            Some((_, existing)) => {
                for m in models {
                    if existing.len() >= presets::sources::MODELS_HINT_LIMIT {
                        break;
                    }
                    if !existing.iter().any(|x| x == &m) {
                        existing.push(m);
                    }
                }
            }
            None => into.push((id, models)),
        }
    }
}

/// Сегодняшняя дата `ГГГГ-ММ-ДД` для `updated_at` каталога.
///
/// Календарь шлюза — `crate::openrouter_check::today_ymd` (без chrono —
/// см. комментарий там).

/// Честная причина «неизвестный формат тела».
///
/// Голый «неизвестный формат» вводил в заблуждение — так был закрыт целый раунд
/// работы (кейс 23.10.2026). Релей, чей URL ведёт не на воркер, отдаёт
/// HTML-страницу SSR приложения — это распознаётся и прямо называется.
///
/// Сетевые ошибки формулирует [`crate::neterr`] (SSOT; копия шкалы
/// `reqwest_kind` здесь была до 02.11.2026 и удалена).
fn unknown_body_reason(text: &str) -> String {
    let head = text.trim_start();
    let lower = head.to_ascii_lowercase();
    if lower.starts_with("<!doctype html") || lower.starts_with("<html") {
        "тело — HTML-страница, а не JSON: похоже, URL релея ведёт не на воркер релея (отдаётся фронт приложения). Проверьте/разверните релей".to_string()
    } else {
        let sample: String = text.chars().take(80).collect();
        format!("неизвестный формат тела (начало: «{sample}»)")
    }
}

/// Путь источника каталога для суффикса релей-запроса.
///
/// Источники — полные URL («https://models.dev/api.json»); для обращения к
/// воркеру релея в URL запроса годится только path (возможно с query) —
/// хост и схема уходят в заголовок `x-target-url`. Источник без схемы
/// понимается как уже путь и возвращается как есть.
fn source_path_tail(url: &str) -> String {
    let s = url.trim();
    for scheme in ["https://", "http://"] {
        if let Some(rest) = s.strip_prefix(scheme) {
            return match rest.find('/') {
                Some(idx) => rest[idx..].to_string(),
                None => "/catalog".to_string(),
            };
        }
    }
    s.to_string()
}

/// Скачать тело одного источника каталога.
///
/// Ошибки возвращаются текстом с видом отказа и URL: вызывающий пишет их в
/// `attempts`, а не теряет. Успешный не-2xx — тоже ошибка с кодом статуса.
///
/// `allow_relay = false` — прямая попытка: используется фоллбэком
/// ([`fetch_source_text_with_fallback`]) после неудачи через релей.
async fn fetch_source_text(
    state: &AppState,
    config: &cloud_routers_core::config::GatewayConfig,
    url: &str,
    allow_relay: bool,
) -> Result<String, String> {
    // Каталог тянем через релей, если он настроен: часть источников в
    // некоторых сетях недоступна напрямую.
    //
    // Базу берёт ЕДИНАЯ `relay_base_url`, а не «настроен = иди»: релей без
    // схемы (реальный кейс 22.10.2026, «my-relay.vercel.app» в конфиге) давал
    // scheme-less склейку и reqwest 0.12 `Kind::Builder` («builder error») на
    // КАЖДОМ источнике. Теперь негодная база даёт явную причину с текстом
    // «исправьте поле», а не четыре нулевразумительных «builder error».
    let relay_ready = allow_relay
        && config.relay_url().is_some()
        && config
            .relay_token()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false);
    if relay_ready {
        let relay_url_owned = config.relay_url();
        let relay_raw = relay_url_owned
            .as_deref()
            .filter(|s| !trim_base_url(s).is_empty());
        let relay_url = relay_raw.and_then(cloud_routers_core::config::relay_base_url);
        let relay_url = match relay_url {
            Some(base) => base,
            None => {
                let raw = relay_raw.unwrap_or_default();
                let msg = format!(
                    "{url}: настроенный URL релея «{raw}» не начинается с http:// или https:// — исправьте поле «URL релея» в разделе «Релей»"
                );
                log::error!("cloud-routers: sync каталога: {msg}");
                return Err(msg);
            }
        };
        let relay_token = config
            .relay_token()
            .filter(|t| !t.trim().is_empty())
            .expect("проверено выше");

        // Воркер релея делает ровно один fetch по `x-target-url` и путь запроса
        // НЕ читает (assets/relay-worker.js: линия target → fetch). Прибавлять
        // к префиксу источник ЦЕЛИКОМ нельзя: источники каталога — полные URL
        // («https://models.dev/api.json»), и склейка «gateway» + «https://...»
        // даёт URL-мусор «.../api/gatewayhttps://models.dev/api.json» — боевой
        // кейс 23.10.2026 («нет соединения» на каждом источнике, пользователь
        // поставил схему, а sync всё ещё падал). Как суффикс идёт только
        // ПУТЬ источника — он уникален, читаем и формирует корректный URL
        // endpoint'а воркера.
        let request = state
            .http()
            .get(format!(
                "{}{}{}",
                relay_url,
                crate::upstream::RELAY_PATH_PREFIX,
                source_path_tail(url)
            ))
            .header(crate::upstream::HDR_TARGET_URL, url)
            .header(crate::upstream::HDR_RELAY_TOKEN, relay_token)
            .timeout(std::time::Duration::from_secs(
                presets::sources::SOURCE_TIMEOUT_SECS,
            ));

        let response = request.send().await.map_err(|e| {
            let msg = format!("{}: запрос к релею: {}", url, crate::neterr::describe(&e));
            log::error!("cloud-routers: sync каталога: {msg}");
            msg
        })?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            let msg = format!("{url}: релей ответил HTTP {}", status.as_u16());
            log::error!("cloud-routers: sync каталога: {msg}");
            return Err(msg);
        }
        // HTTP 200 не обязан значить «источник скачан»: релей, чей URL ведёт не
        // на воркер, сам отвечает фронтовой HTML-страницей SSR (боевой кейс
        // 23.10.2026: 200, text/html, при том что источник напрямую жив). HTML
        // классификатор отбросил бы как Unknown И ПОСЛЕ него фоллбэк напрямую
        // уже не начался бы — поэтому провал релея объявляется именно здесь,
        // до возврата Ok.
        let reason = unknown_body_reason(&text);
        if reason.contains("HTML-страница") {
            let msg = format!("{url}: {reason}");
            log::error!("cloud-routers: sync каталога: {msg}");
            return Err(msg);
        }
        return Ok(text);
    }

    // Прямая попытка (родной путь sync, когда релей не настроен или фоллбэк).
    let response = state
        .http()
        .get(url)
        .timeout(std::time::Duration::from_secs(
            presets::sources::SOURCE_TIMEOUT_SECS,
        ))
        .send()
        .await
        .map_err(|e| {
            let msg = format!("{}: {}", url, crate::neterr::describe(&e));
            log::error!("cloud-routers: sync каталога: {msg}");
            msg
        })?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let msg = format!("{url}: источник ответил HTTP {}", status.as_u16());
        log::error!("cloud-routers: sync каталога: {msg}");
        return Err(msg);
    }
    Ok(text)
}

/// Тело источника: попытка через релей (если настроен), затем напрямую.
///
/// Результат — `Ok(тело)` + `Option<пояснение>` успех-сценария (заполняется,
/// когда через релей не вышло, а напрямую сработало) или `Err(полная причина)`
/// с обеими попытками. Пояснение попадает в `attempts` панели, причина —
/// дополнительно в журнал — silent-fail каталога был поводом целого раунда
/// работы (кейс 23.10.2026), у любого отказа记账 обязано быть лицо.
async fn fetch_source_text_with_fallback(
    state: &AppState,
    config: &cloud_routers_core::config::GatewayConfig,
    url: &str,
) -> (Result<String, String>, Option<String>) {
    let relay_ready = config.relay_url().is_some()
        && config
            .relay_token()
            .map(|t| !t.trim().is_empty())
            .unwrap_or(false);

    if !relay_ready {
        return (fetch_source_text(state, config, url, false).await, None);
    }

    match fetch_source_text(state, config, url, true).await {
        Ok(text) => (Ok(text), None),
        Err(relay_err) => match fetch_source_text(state, config, url, false).await {
            Ok(text) => {
                let note = format!("через релей не вышло ({relay_err}); взято напрямую");
                log::warn!("cloud-routers: sync каталога: {url}: {note}");
                (Ok(text), Some(note))
            }
            Err(direct_err) => {
                let cause = format!("{relay_err}; попытка напрямую тоже не вышла: {direct_err}");
                log::error!("cloud-routers: sync каталога: {url}: {cause}");
                (Err(cause), None)
            }
        },
    }
}

// ────────────────────────────── Релей ──────────────────────────────

async fn relay_worker() -> Response {
    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/javascript; charset=utf-8",
        )],
        relay::RELAY_WORKER,
    )
        .into_response()
}

/// Отдать секрет релея для ручного развёртывания.
///
/// Отдельный обработчик, а не поле в `ConfigDto`, — по уважению к правилу
/// «секреты маскируются» из заголовка модуля. В `PUT /api/config` секрет
/// возвращается только флагом «задан», поэтому даже случайный вызов конфига не
/// раздаёт его всему, кто открыл дашборд. Здесь же пользователь спросил
/// конкретно: он разворачивает воркер руками и обязан вписать `RELAY_TOKEN`
/// в переменные окружения Vercel.
async fn relay_token(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    let token = relay::ensure_relay_token(&state).map_err(|e| internal(e))?;
    Ok(Json(serde_json::json!({ "token": token })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DeployBody {
    /// Токен платформы: Vercel или Cloudflare — что именно, задаёт `kind`.
    /// (Имя поля сохранено `vercel_token` ради совместимости панели.)
    vercel_token: String,
    /// Vercel: имя проекта; в Cloudflare-пути не используется.
    project: Option<String>,
    /// Cloudflare: Account ID, если токен видит несколько аккаунтов.
    account_id: Option<String>,
    /// Cloudflare: имя воркера (`https://{script}.{sub}.workers.dev`).
    script: Option<String>,
    /// "vercel" (по умолчанию, совместимая панель) | "cloudflare".
    kind: Option<String>,
}

async fn relay_deploy(
    State(state): State<AppState>,
    Json(body): Json<DeployBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let result: relay::DeployResult = match body.kind.as_deref().unwrap_or(RELAY_KIND_VERCEL) {
        RELAY_KIND_CLOUDFLARE => {
            // CF-путь сам пишет свой слот и делает его активным (relay_cf.rs).
            relay_cf::deploy_relay_cf(
                &state,
                &body.vercel_token,
                body.account_id.as_deref(),
                body.script.as_deref(),
            )
            .await
            .map_err(|e| bad_request(e))?
        }
        // Оба пути сами записывают свой слот и делают его активным, admin-слой
        // только пробрасывает результат: CF — deploy_relay_cf, Vercel —
        // relay::deploy_relay через save_deployed_url. Прежняя запись здесь
        // при отсутствии Vercel-слота уезжала в legacy-поля — URL был невидим
        // во вкладке «Релей» и не привязывался к провайдерам (регресс
        // 27.10.2026), поэтому запись перенесена к месту деплоя.
        _ => relay::deploy_relay(&state, &body.vercel_token, body.project.as_deref())
            .await
            .map_err(|e| bad_request(e))?,
    };
    notify_host(&state, "relay-deployed");
    Ok(Json(
        serde_json::to_value(result).map_err(|e| internal(e.to_string()))?,
    ))
}

async fn relay_test(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    let probe = relay::probe_relay(&state)
        .await
        .map_err(|e| bad_request(e))?;
    Ok(Json(
        serde_json::to_value(probe).map_err(|e| internal(e.to_string()))?,
    ))
}

// ────────────────────────────── Слоты релея ──────────────────────────────

/// Слот релея для панели.
///
/// `url` — не секрет: это публичный адрес воркера. Секрет отдаётся только
/// флагом «задан» — по тому же правилу «секреты маскируются», что и в
/// `ConfigDto`.
#[derive(Debug, Serialize)]
struct RelaySlotDto {
    id: String,
    kind: String,
    url: Option<String>,
    relay_secret_set: bool,
    cf_account_id: Option<String>,
    cf_script_name: Option<String>,
    /// Для proxy-слота: тип/хост/порт — публичные поля, не секреты.
    proxy_type: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    /// Логин прокси — не секрет (нужен для формы редактирования).
    proxy_user: Option<String>,
    /// Пароль прокси маскируется флагом, как и секрет воркера.
    proxy_password_set: bool,
    active: bool,
    /// Живой статус маршрута слота (RouteHealth) — SSOT для карточки:
    /// дашборд не пересобирает ключ маршрута и не читает `/api/metrics`.
    degraded: bool,
    remaining_sec: u64,
    reason: Option<String>,
}

/// Список слотов релея + активный путь доставки.
async fn relay_slots_list(State(state): State<AppState>) -> Json<serde_json::Value> {
    let config = state.config();
    let health = state.route_health();
    let slots: Vec<RelaySlotDto> = config
        .relays
        .iter()
        .map(|s| {
            let degraded = health.degraded_info(&crate::route_health::route_key_for_slot(s));
            RelaySlotDto {
                id: s.id.clone(),
                kind: s.kind.clone(),
                url: s.url.clone(),
                // «Задан» = непустая непробельная строка: воркер сравнивает
                // заголовок посимвольно, пробельный секрет отклонял бы всё 401.
                relay_secret_set: s
                    .relay_secret
                    .as_deref()
                    .map(|t| !t.trim().is_empty())
                    .unwrap_or(false),
                cf_account_id: s.cf_account_id.clone(),
                cf_script_name: s.cf_script_name.clone(),
                proxy_type: s.proxy_type.clone(),
                host: s.host.clone(),
                port: s.port,
                proxy_user: s.proxy_user.clone(),
                proxy_password_set: s
                    .proxy_password
                    .as_deref()
                    .map(|p| !p.trim().is_empty())
                    .unwrap_or(false),
                active: config.active_relay.as_deref() == Some(s.id.as_str()),
                degraded: degraded.is_some(),
                remaining_sec: degraded
                    .as_ref()
                    .map(|(d, _)| d.as_secs().max(1))
                    .unwrap_or(0),
                reason: degraded.map(|(_, reason)| reason),
            }
        })
        .collect();
    let activity = state.relay_activity();
    let combos = crate::relay_combos_admin::relay_combos_dto(&config, &health, &activity);
    let active_kind = match config.active_relay_ref() {
        Some(cloud_routers_core::config::ResolvedRelayRef::Slot(_)) => Some("slot"),
        Some(cloud_routers_core::config::ResolvedRelayRef::Combo(_)) => Some("combo"),
        None => None,
    };
    Json(serde_json::json!({
        "slots": slots,
        "active": config.active_relay,
        "combos": combos,
        "active_kind": active_kind,
    }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RelaySlotIdBody {
    id: String,
}

/// Переключить активный путь доставки на слот или комбо релеев.
///
/// Имя — общее пространство `relays ∪ relay_combos`: `active_relay` хранит
/// полиморфную строку. Решающая проверка существования идёт ВНУТРИ
/// `update_config` (между чтением и записью цель могла исчезнуть) — тогда
/// честный 404, а не тихий 200 на несуществующий релей.
async fn relay_slot_activate(
    State(state): State<AppState>,
    Json(body): Json<RelaySlotIdBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let id = body.id.clone();
    if state.config().resolve_relay_ref(&id).is_none() {
        return Err(not_found(format!(
            "Релей или комбо релеев «{}» не найден",
            id
        )));
    }
    let activated = id.clone();
    state
        .update_config(move |c| {
            if c.resolve_relay_ref(&id).is_none() {
                return Err(format!(
                    "relay_not_found:Релей или комбо релеев «{id}» не найден"
                ));
            }
            c.active_relay = Some(id.clone());
            Ok(())
        })
        .map_err(|e| match e.strip_prefix("relay_not_found:") {
            Some(msg) => not_found(msg.to_string()),
            None => internal(e),
        })?;
    notify_host(&state, "relay-slot-activated");
    Ok(Json(serde_json::json!({ "ok": true, "active": activated })))
}

/// Удалить слот с каскадной чисткой комбо и привязок провайдеров.
///
/// Удаление АКТИВНОГО слота (или опустевшего комбо, где оно было активным)
/// снимает активный путь (`active_relay: None`): доставка честно перестаёт
/// работать, а не продолжает указывать на несуществующий релей. Из всех комбо
/// слот выкидывается; комбо без участников удаляется целиком. Провайдеры,
/// привязанные к удалённому слоту/комбо, отвязываются в той же записи (иначе
/// dangling `relay_id` ломал бы каждый запрос). После сохранения чистятся
/// RouteHealth удалённого слота и карантины отвязанных провайдеров, событие в
/// журнале перечисляет затронутые комбо и провайдеров — не молчаливо.
async fn relay_slot_delete(
    State(state): State<AppState>,
    Json(body): Json<RelaySlotIdBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let id = body.id.clone();
    let slot_snapshot = state
        .config()
        .relays
        .iter()
        .find(|s| s.id == id)
        .cloned()
        .ok_or_else(|| not_found(format!("Слот релея «{}» не найден", id)))?;
    let id_for_err = id.clone();
    let outcome = state
        .update_config(move |c| {
            if !c.relays.iter().any(|s| s.id == id) {
                return Err(format!(
                    "relay_not_found:Слот релея «{id}» не найден"
                ));
            }
            c.relays.retain(|s| s.id != id);
            let mut trimmed_combos: Vec<String> = Vec::new();
            let mut deleted_combos: Vec<String> = Vec::new();
            for combo in &mut c.relay_combos {
                let before = combo.members.len();
                combo.members.retain(|m| m != &id);
                if combo.members.len() != before {
                    if combo.members.is_empty() {
                        deleted_combos.push(combo.name.clone());
                    } else {
                        trimmed_combos.push(combo.name.clone());
                    }
                }
            }
            if !deleted_combos.is_empty() {
                c.relay_combos.retain(|x| !deleted_combos.contains(&x.name));
            }
            let active_was = c.active_relay.clone();
            let cleared_active = active_was.as_deref() == Some(id.as_str())
                || active_was
                    .as_deref()
                    .map(|a| deleted_combos.iter().any(|d| d == a))
                    .unwrap_or(false);
            if cleared_active {
                c.active_relay = None;
            }
            let mut unbound: Vec<String> = Vec::new();
            for p in &mut c.providers {
                let is_gone = p.relay_id.as_deref() == Some(id.as_str())
                    || p
                        .relay_id
                        .as_deref()
                        .map(|r| deleted_combos.iter().any(|d| d == r))
                        .unwrap_or(false);
                if is_gone {
                    p.relay_id = None;
                    unbound.push(p.id.clone());
                }
            }
            let problems = c.validate();
            if !problems.is_empty() {
                return Err(problems.join("; "));
            }
            Ok((unbound, trimmed_combos, deleted_combos, cleared_active))
        })
        .map_err(|e| match e.strip_prefix("relay_not_found:") {
            Some(msg) => not_found(msg.to_string()),
            None => internal(e),
        })?;
    let (unbound, trimmed_combos, deleted_combos, cleared_active) = outcome;

    // Удалённый слот больше не существует — его запись в RouteHealth мертва.
    state
        .route_health()
        .clear_route(&crate::route_health::route_key_for_slot(&slot_snapshot));
    state.relay_activity().forget_slot(&id_for_err);
    for pid in &unbound {
        state.rotation().clear_cdn_blocked(pid);
        state.member_health().clear_provider(pid);
    }
    let mut msg = format!("слот «{id_for_err}» удалён");
    if !trimmed_combos.is_empty() {
        msg.push_str(&format!(
            "; урезаны комбо релеев: {}",
            trimmed_combos.join(", ")
        ));
    }
    if !deleted_combos.is_empty() {
        msg.push_str(&format!(
            "; удалены опустевшие комбо релеев: {}",
            deleted_combos.join(", ")
        ));
    }
    if cleared_active {
        msg.push_str("; активный релей сброшен");
    }
    if !unbound.is_empty() {
        msg.push_str(&format!(
            "; отвязаны провайдеры {} — теперь идут напрямую",
            unbound.join(", ")
        ));
    }
    state.events().host_info(msg);
    notify_host(&state, "relay-slot-deleted");
    Ok(Json(serde_json::json!({
        "ok": true,
        "unbound_providers": unbound,
        "trimmed_combos": trimmed_combos,
        "deleted_combos": deleted_combos,
        "cleared_active": cleared_active,
    })))
}

/// Тело создания прокси-слота.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RelaySlotCreateBody {
    id: String,
    proxy_type: String,
    host: String,
    port: Option<u16>,
    username: Option<String>,
    password: Option<String>,
}

/// Создать прокси-слот (вид `proxy`) — панель, вкладка «Релей».
///
/// Это единственный путь создания слотов из панели: воркер-релеи появляются
/// деплоем, прокси — здесь. Правила совпадают с [`GatewayConfig::validate`]
/// (id непуст и без «/», host непуст, порт 1..=65535, тип socks5|http), а
/// сохранение через `update_config` повторно валидирует весь конфиг — битый
/// слот на диск не попадает даже при пропуске локальной проверки.
async fn relay_slot_create(
    State(state): State<AppState>,
    Json(body): Json<RelaySlotCreateBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let id = body.id.trim().to_string();
    if id.is_empty() || id.contains('/') {
        return Err(bad_request(
            "Имя прокси обязано быть непустым и без «/»".to_string(),
        ));
    }
    // Зарезервированное значение привязки «по умолчанию» — не имя слота.
    if id == cloud_routers_core::config::RELAY_ID_DEFAULT {
        return Err(bad_request(format!(
            "Имя «{id}» зарезервировано: это привязка провайдера «по умолчанию», а не слот"
        )));
    }
    if state.config().is_relay_name_taken(&id) {
        return Err(bad_request(format!(
            "Имя «{id}» уже занято слотом или комбо релеев"
        )));
    }
    let kind = body.proxy_type.trim().to_string();
    if kind != PROXY_TYPE_SOCKS5 && kind != PROXY_TYPE_HTTP {
        return Err(bad_request(format!(
            "Тип прокси обязан быть socks5 или http (сейчас «{kind}»)"
        )));
    }
    let host = body.host.trim().to_string();
    if host.is_empty() {
        return Err(bad_request("Хост прокси обязателен".to_string()));
    }
    let port = body.port.unwrap_or(0);
    if port == 0 {
        return Err(bad_request("Порт прокси обязателен (1–65535)".to_string()));
    }
    // Слот собирается ДО замыкания: update_config забирает closure move'ом,
    // а id/kind/host нужны ещё в журнале и ответе ниже.
    let slot = cloud_routers_core::config::RelaySlot {
        id: id.clone(),
        kind: RELAY_KIND_PROXY.into(),
        proxy_type: Some(kind.clone()),
        host: Some(host.clone()),
        port: Some(port),
        proxy_user: body.username.clone().filter(|u| !u.trim().is_empty()),
        proxy_password: body.password.clone().filter(|p| !p.trim().is_empty()),
        ..Default::default()
    };
    state
        .update_config(move |c| {
            // Решающая проверка внутри записи (TOCTOU): имя мог занять слот
            // или комбо между снимком и записью.
            if c.is_relay_name_taken(&slot.id) {
                return Err(format!(
                    "relay_name_taken:Имя «{}» уже занято слотом или комбо релеев",
                    slot.id
                ));
            }
            c.relays.push(slot);
            Ok(())
        })
        .map_err(|e| match e.strip_prefix("relay_name_taken:") {
            Some(msg) => bad_request(msg.to_string()),
            None => internal(e),
        })?;
    state.events().host_info(format!(
        "добавлен прокси-релей «{id}»: {kind}://{host}:{port}"
    ));
    notify_host(&state, "relay-slot-created");
    Ok(Json(serde_json::json!({ "ok": true, "id": id })))
}

/// Тело `POST /api/relay/slots/update`.
///
/// Частичное обновление: `None` — «не менять». Пустая строка в текстовом
/// поле — «очистить» (для секретов есть ещё явный `clear_*`, чтобы UI мог
/// не присылать сам секрет). `kind` не меняется: смена вида — это другой слот.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RelaySlotUpdateBody {
    id: String,
    new_id: Option<String>,
    url: Option<String>,
    relay_secret: Option<String>,
    clear_relay_secret: bool,
    cf_account_id: Option<String>,
    cf_script_name: Option<String>,
    proxy_type: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    username: Option<String>,
    password: Option<String>,
    clear_proxy_auth: bool,
}

/// Изменить слот релея: имя (с каскадом привязок), URL/секрет воркера или
/// параметры прокси.
///
/// Переименование — не косметика: `active_relay`, `provider.relay_id` и
/// `relay_combos[].members` хранят id строкой. Все три места правятся в ОДНОЙ
/// записи конфига, иначе между ними существовало бы состояние с висячей
/// ссылкой. Старые RouteHealth-записи и карантины затронутых провайдеров
/// снимаются: маршрут сменил имя/адрес, старая пауза к нему не относится.
async fn relay_slot_update(
    State(state): State<AppState>,
    Json(body): Json<RelaySlotUpdateBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let id = body.id.trim().to_string();
    if id.is_empty() {
        return Err(bad_request("Не указан id слота релея".to_string()));
    }
    let snapshot = state
        .config()
        .relays
        .iter()
        .find(|s| s.id == id)
        .cloned()
        .ok_or_else(|| not_found(format!("Слот релея «{id}» не найден")))?;
    let is_proxy = snapshot.kind == RELAY_KIND_PROXY;

    // Поля другого вида — не «молча проигнорировать», а честная ошибка:
    // иначе UI мог бы думать, что сохранил URL, которого у прокси нет.
    if is_proxy
        && (body.url.is_some()
            || body.relay_secret.is_some()
            || body.clear_relay_secret
            || body.cf_account_id.is_some()
            || body.cf_script_name.is_some())
    {
        return Err(bad_request(
            "У прокси-слота нет URL/секрета воркера и полей Cloudflare".to_string(),
        ));
    }
    if !is_proxy
        && (body.proxy_type.is_some()
            || body.host.is_some()
            || body.port.is_some()
            || body.username.is_some()
            || body.password.is_some()
            || body.clear_proxy_auth)
    {
        return Err(bad_request(
            "У воркер-слота нет параметров прокси".to_string(),
        ));
    }

    let new_id = match body.new_id.as_deref().map(str::trim) {
        Some(v) if v != id => {
            if let Some(problem) = validate_relay_id(v, "имя слота релея") {
                return Err(bad_request(problem));
            }
            if state.config().is_relay_name_taken(v) {
                return Err(bad_request(format!(
                    "Имя «{v}» уже занято слотом или комбо релеев"
                )));
            }
            Some(v.to_string())
        }
        _ => None,
    };

    let mut updated = snapshot.clone();
    if let Some(v) = new_id.clone() {
        updated.id = v;
    }
    if is_proxy {
        if let Some(raw) = body.proxy_type.as_deref() {
            let kind = raw.trim();
            if kind != PROXY_TYPE_SOCKS5 && kind != PROXY_TYPE_HTTP {
                return Err(bad_request(format!(
                    "Тип прокси обязан быть socks5 или http (сейчас «{kind}»)"
                )));
            }
            updated.proxy_type = Some(kind.to_string());
        }
        if let Some(raw) = body.host.as_deref() {
            let host = raw.trim();
            if host.is_empty() {
                return Err(bad_request("Хост прокси обязателен".to_string()));
            }
            updated.host = Some(host.to_string());
        }
        if let Some(port) = body.port {
            if port == 0 {
                return Err(bad_request("Порт прокси обязан быть 1–65535".to_string()));
            }
            updated.port = Some(port);
        }
        if body.clear_proxy_auth {
            updated.proxy_user = None;
            updated.proxy_password = None;
        } else {
            if let Some(raw) = body.username.as_deref() {
                let user = raw.trim();
                updated.proxy_user = if user.is_empty() {
                    None
                } else {
                    Some(user.to_string())
                };
            }
            if let Some(raw) = body.password.as_deref() {
                let pass = raw.trim();
                updated.proxy_password = if pass.is_empty() {
                    None
                } else {
                    Some(pass.to_string())
                };
            }
        }
    } else {
        if let Some(raw) = body.url.as_deref() {
            let url = raw.trim();
            if url.is_empty() {
                updated.url = None;
            } else {
                let Some(base) = relay_base_url(url) else {
                    return Err(bad_request(
                        "URL релея обязан быть абсолютным http:// или https://".to_string(),
                    ));
                };
                updated.url = Some(base);
            }
        }
        if body.clear_relay_secret {
            updated.relay_secret = None;
        } else if let Some(raw) = body.relay_secret.as_deref() {
            let secret = raw.trim();
            updated.relay_secret = if secret.is_empty() {
                None
            } else {
                Some(secret.to_string())
            };
        }
        if let Some(raw) = body.cf_account_id.as_deref() {
            let v = raw.trim();
            updated.cf_account_id = if v.is_empty() { None } else { Some(v.to_string()) };
        }
        if let Some(raw) = body.cf_script_name.as_deref() {
            let v = raw.trim();
            updated.cf_script_name = if v.is_empty() { None } else { Some(v.to_string()) };
        }
    }

    // Кого затронула правка — по СТАРОМУ имени (провайдеры на слоте и на
    // «по умолчанию», если этот слот активен). Считаем до записи: после
    // переименования старых привязок уже нет.
    let affected: Vec<String> = state
        .config()
        .providers_affected_by_relay(&id)
        .into_iter()
        .map(str::to_string)
        .collect();
    let old_key = crate::route_health::route_key_for_slot(&snapshot);
    let new_key = crate::route_health::route_key_for_slot(&updated);
    let old_id = id.clone();
    let old_id_for_closure = old_id.clone();
    let updated_for_closure = updated.clone();
    let renamed = updated.id != old_id;
    let outcome = state
        .update_config(move |c| {
            let Some(pos) = c.relays.iter().position(|s| s.id == old_id_for_closure) else {
                return Err(format!(
                    "relay_not_found:Слот релея «{old_id_for_closure}» не найден"
                ));
            };
            // Решающая проверка имени внутри записи (TOCTOU): между снимком
            // и записью имя мог занять другой слот или комбо.
            if updated_for_closure.id != old_id_for_closure
                && c.is_relay_name_taken(&updated_for_closure.id)
            {
                return Err(format!(
                    "relay_name_taken:Имя «{}» уже занято слотом или комбо релеев",
                    updated_for_closure.id
                ));
            }
            c.relays[pos] = updated_for_closure.clone();
            let mut renamed_providers: Vec<String> = Vec::new();
            if updated_for_closure.id != old_id_for_closure {
                if c.active_relay.as_deref() == Some(old_id_for_closure.as_str()) {
                    c.active_relay = Some(updated_for_closure.id.clone());
                }
                for p in &mut c.providers {
                    if p.relay_id.as_deref() == Some(old_id_for_closure.as_str()) {
                        p.relay_id = Some(updated_for_closure.id.clone());
                        renamed_providers.push(p.id.clone());
                    }
                }
                for combo in &mut c.relay_combos {
                    let mut seen = std::collections::HashSet::new();
                    combo.members.retain_mut(|m| {
                        if *m == old_id_for_closure {
                            *m = updated_for_closure.id.clone();
                        }
                        seen.insert(m.clone())
                    });
                }
            }
            let problems = c.validate();
            if !problems.is_empty() {
                return Err(format!("relay_update:{}", problems.join("; ")));
            }
            Ok(renamed_providers)
        })
        .map_err(|e| {
            if let Some(msg) = e.strip_prefix("relay_not_found:") {
                return not_found(msg.to_string());
            }
            if let Some(msg) = e.strip_prefix("relay_name_taken:") {
                return bad_request(msg.to_string());
            }
            if let Some(msg) = e.strip_prefix("relay_update:") {
                return bad_request(msg.to_string());
            }
            internal(e)
        })?;

    // Маршрут сменил имя/адрес — старые паузы и карантины к нему не относятся.
    state.route_health().clear_route(&old_key);
    if new_key != old_key {
        state.route_health().clear_route(&new_key);
    }
    for pid in &affected {
        state.rotation().clear_cdn_blocked(pid);
        state.member_health().clear_provider(pid);
    }
    if renamed {
        state.relay_activity().forget_slot(&old_id);
    }
    let mut msg = format!("слот «{old_id}» обновлён");
    if renamed {
        msg.push_str(&format!("; переименован в «{}»", updated.id));
    }
    if !outcome.is_empty() {
        msg.push_str(&format!(
            "; перепривязаны провайдеры {}",
            outcome.join(", ")
        ));
    }
    state.events().host_info(msg);
    notify_host(&state, "relay-slot-updated");
    Ok(Json(serde_json::json!({
        "ok": true,
        "id": updated.id,
        "renamed": renamed,
        "affected_providers": affected,
    })))
}

/// Проверка прокси-слота: GET `https://api.ipify.org` через его прокси.
///
/// Цель без ключей: ответ — публичный IP выхода, пользователь видит, через
/// кого пойдут запросы. Латентность — честный сетевой замер. Ошибка
/// возвращается целиком (текст ответа прокси — причина, а не молчание).
async fn relay_slot_test(
    State(state): State<AppState>,
    Json(body): Json<RelaySlotIdBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let config = state.config();
    let slot = config
        .relays
        .iter()
        .find(|s| s.id == body.id)
        .ok_or_else(|| not_found(format!("Слот «{}» не найден", body.id)))?
        .clone();
    let result = match slot.kind.as_str() {
        RELAY_KIND_PROXY => relay_slot_test_proxy(&state, &slot).await?,
        RELAY_KIND_VERCEL | RELAY_KIND_CLOUDFLARE => relay_slot_test_worker(&state, &slot).await?,
        other => {
            return Err(bad_request(format!(
                "Слот «{}»: неизвестный вид «{}»",
                body.id, other
            )))
        }
    };
    // Успешная ручная проверка — живой HTTP-ответ на маршруте слота: сразу
    // снимает Degraded/RelayDown-паузу, не дожидаясь запроса чата.
    let route_key = crate::route_health::route_key_for_slot(&slot);
    let recovered = state.route_health().note_success(&route_key);
    state.note_route_success(&route_key, recovered);
    Ok(result)
}

/// Проверка прокси-слота: проба через прокси на ipify — пользователь видит
/// IP выхода и латентность (кнопка «Проверить», 19.11.2026).
async fn relay_slot_test_proxy(
    state: &AppState,
    slot: &cloud_routers_core::config::RelaySlot,
) -> ApiResult<Json<serde_json::Value>> {
    let spec = crate::upstream::proxy_spec_from_slot(slot).map_err(|e| bad_request(e))?;
    let client = crate::app::build_proxy_client(&spec).map_err(|e| bad_request(e))?;
    let started = std::time::Instant::now();
    let resp = client
        .get(crate::relay::PROBE_TARGET_URL)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| {
            let msg = format!(
                "прокси {}: {}",
                spec.describe(),
                crate::neterr::describe(&e)
            );
            log::warn!("cloud-routers: проверка прокси: {msg}");
            bad_request(msg)
        })?;
    let status = resp.status();
    let ip = resp.text().await.unwrap_or_default();
    if !status.is_success() || ip.trim().is_empty() {
        return Err(bad_request(format!(
            "прокси {} ответил HTTP {}, тело: {}",
            spec.describe(),
            status.as_u16(),
            ip.chars().take(120).collect::<String>()
        )));
    }
    let latency_ms = started.elapsed().as_millis() as u64;
    state.events().host_info(format!(
        "прокси «{}»: проверка прошла, IP выхода {}",
        slot.id,
        ip.trim()
    ));
    Ok(Json(serde_json::json!({
        "ok": true,
        "ip": ip.trim(),
        "latency_ms": latency_ms,
        "via": spec.describe(),
    })))
}

/// Проверка слота vercel/cloudflare — «проходит или заблокирован» (20.11.2026).
///
/// Сквозная проба с секретом слота повторяет РЕАЛЬНЫЙ путь транзита: GET
/// `{base}{RELAY_PATH_PREFIX}/__ping` с `x-relay-token` и
/// `x-target-url: PROBE_TARGET_URL` — живой воркер с верным секретом
/// отвечает телом ipify (IP выхода). Без секрета слота остаётся только
/// availability-проба без заголовков: наш воркер опознаётся по телам
/// 401 («missing or invalid x-relay-token») и 503 («relay is not
/// configured», fail-closed без env).
async fn relay_slot_test_worker(
    state: &AppState,
    slot: &cloud_routers_core::config::RelaySlot,
) -> ApiResult<Json<serde_json::Value>> {
    let base_raw = slot
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad_request("URL релея не задан — проверять нечего"))?;
    let base = cloud_routers_core::config::relay_base_url(base_raw).ok_or_else(|| {
        bad_request(format!(
            "URL релея «{base_raw}» не начинается с http:// или https://"
        ))
    })?;
    let secret = slot
        .relay_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let url = format!("{base}{}/__ping", crate::upstream::RELAY_PATH_PREFIX);
    let started = std::time::Instant::now();

    if let Some(token) = secret {
        // Сквозная проба — с секретом и целью, как реальный транзит.
        let resp = state
            .http()
            .get(&url)
            .header(crate::upstream::HDR_RELAY_TOKEN, token)
            .header(
                crate::upstream::HDR_TARGET_URL,
                crate::relay::PROBE_TARGET_URL,
            )
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| relay_slot_unreachable(slot, &e))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let latency_ms = started.elapsed().as_millis() as u64;
        let body_head: String = text.chars().take(160).collect();
        return match status {
            401 => Err(bad_request(format!(
                "Воркер отвечает (HTTP 401), но секрет слота не совпадает с RELAY_TOKEN деплоя — сквозной проход не проверить. Ответ: {body_head}"
            ))),
            503 => Err(bad_request(
                "Воркер отвечает (HTTP 503): RELAY_TOKEN на деплое не задан — воркер fail-closed и ничего не проксирует",
            )),
            s if (200..300).contains(&s) && !text.trim().is_empty() => {
                let ip = text.trim();
                if !looks_like_ip(ip) {
                    return Err(bad_request(format!(
                        "Сквозной запрос через воркер вернул HTTP {s}, но тело не похоже на IP выхода: {body_head}"
                    )));
                }
                state
                    .events()
                    .info(format!("релей «{}»: проверка прошла, IP выхода {}", slot.id, ip));
                Ok(Json(serde_json::json!({
                    "ok": true,
                    "ip": ip,
                    "latency_ms": latency_ms,
                    "via": base,
                })))
            }
            s => Err(bad_request(format!(
                "Сквозной запрос через воркер: HTTP {s}, тело: {body_head}"
            ))),
        };
    }

    // Секрета нет — сквозной проход не проверить; только availability-проба.
    let resp = state
        .http()
        .get(&url)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| relay_slot_unreachable(slot, &e))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let latency_ms = started.elapsed().as_millis() as u64;
    let body_head: String = text.chars().take(160).collect();
    let ours = text.contains("x-relay-token")
        || text.contains("relay is not configured")
        || text.contains("x-target-url");
    if !ours {
        return Err(bad_request(format!(
            "На URL отвечает не наш воркер (HTTP {status}, тело: {body_head}) — вероятен перехват DNS/блокировка домена или чужой сервис"
        )));
    }
    let note = if status == 503 {
        "Воркер жив и доступен, но RELAY_TOKEN на деплое не задан (fail-closed); сквозная проверка невозможна — задайте секрет слота и переменную на деплое"
    } else {
        "Воркер жив и доступен (ожидаемый 401 без секрета); сквозная проверка невозможна — секрет слота не задан"
    };
    state.events().host_info(format!(
        "релей «{}»: доступен (HTTP {}), сквозная проба без секрета",
        slot.id, status
    ));
    Ok(Json(serde_json::json!({
        "ok": true,
        "ip": serde_json::Value::Null,
        "latency_ms": latency_ms,
        "via": base,
        "note": note,
    })))
}

/// Единый текст ошибки «соединение не установилось» для обеих проб слота.
fn relay_slot_unreachable(
    slot: &cloud_routers_core::config::RelaySlot,
    e: &reqwest::Error,
) -> Response {
    // Признак из цепочки (neterr SSOT) называем отдельно: DNS — проблема
    // резолва/блока домена, TLS-reset — похоже на вмешательство провайдера;
    // без признака — прежний общий список причин, без домыслов.
    let hint = crate::neterr::reachability_hint(&crate::neterr::chain_text(e)).unwrap_or(
        "вероятные причины: деплой удалён, URL неверен или соединение \
             перехватывается на пути",
    );
    let msg = format!(
        "Релей недоступен: {} (соединение не установилось — {hint})",
        crate::neterr::describe(e)
    );
    log::warn!("cloud-routers: проверка релея «{}»: {msg}", slot.id);
    bad_request(msg)
}

/// ipify отвечает голым IPv4; другое тело — повод не называть пробу пройденной.
fn looks_like_ip(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 3 && p.chars().all(|c| c.is_ascii_digit()))
}

// ────────────────────────────── Журнал ──────────────────────────────

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct EventsQuery {
    /// Только события с номером больше `since`.
    since: Option<u64>,
    /// Сколько последних событий вернуть (без `since`).
    limit: Option<usize>,
    /// Фильтр адресата: `host` — только базовая работа шлюза (для зеркала
    /// в лог приложения). Без параметра отдаётся весь журнал — дашборд.
    audience: Option<Audience>,
}

async fn get_events(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<EventsQuery>,
) -> Response {
    let (events, last_seq) = match q.since {
        Some(since) => (
            state.events().since_for(since, q.audience),
            state.events().last_seq(),
        ),
        None => {
            let ev = state.events().tail_for(q.limit.unwrap_or(200), q.audience);
            let last = state.events().last_seq();
            (ev, last)
        }
    };
    Json(serde_json::json!({ "events": events, "last_seq": last_seq })).into_response()
}

/// Скорость/стабильность провайдеров для дашборда (`GET /api/metrics`).
///
/// Только чтение: ни одна цифра отсюда не влияет на выбор ключа или ретраи.
/// Окно — последние [`crate::metrics::RETENTION_DAYS`] суток; история лежит на
/// диске (`provider_series.json`) и переживает перезапуск шлюза. Граница окна
/// отдаётся явно (`window_days`, `window_since_ms`), чтобы дашборд подписывал
/// агрегат честно.
///
/// Провайдеры, по которым ещё не было попыток, в ответе отсутствуют — это
/// честнее нулей: «нет данных» и «ноль токенов» разные вещи (последнее —
/// [`crate::metrics::SeriesSnapshot::is_dead`]).
async fn get_metrics(State(state): State<AppState>) -> Response {
    let metrics = state.metrics();
    let mut providers = serde_json::Map::new();
    for provider_id in metrics.providers() {
        let (snap, models) = metrics.provider(&provider_id);
        let models_json: Vec<serde_json::Value> = models
            .into_iter()
            .map(|(model, s)| {
                serde_json::json!({
                    "model": model,
                    "attempts": s.attempts,
                    "fails": s.fails,
                    "key_fails": s.key_fails,
                    "no_usage": s.no_usage,
                    "fail_rate": s.fail_rate(),
                    "speed_eff_tok_min": s.speed_eff_tok_min,
                    "speed_gen_tok_min": s.speed_gen_tok_min,
                    "ttft_ms_med": s.ttft_ms_med,
                    "cache_hit_ratio": s.cache_hit_ratio,
                    "is_dead": s.is_dead(),
                    "is_usage_unknown": s.is_usage_unknown(),
                    "last_age_ms": s.last_age_ms,
                    // «Когда модель последний раз отвечала» и исход последней
                    // попытки — подпись участника на вкладке «Комбо»: без них
                    // «100% из 500» не отличает живую модель от той, что
                    // молчит неделю.
                    "last_success_age_ms": s.last_success_age_ms,
                    "last_outcome": s.last_outcome.map(|o| o.key()),
                    // Без этих двух счётчиков подсказка участника связки врёт:
                    // 404 и отмены в дробь успешности не входят, поэтому
                    // мёртвая модель выглядела бы как «100% успешных».
                    "model_unavailable": s.model_unavailable,
                    "cancelled": s.cancelled,
                })
            })
            .collect();
        providers.insert(
            provider_id,
            serde_json::json!({
                "attempts": snap.attempts,
                "fails": snap.fails,
                "key_fails": snap.key_fails,
                "cancelled": snap.cancelled,
                "no_usage": snap.no_usage,
                "model_unavailable": snap.model_unavailable,
                "fail_rate": snap.fail_rate(),
                "speed_eff_tok_min": snap.speed_eff_tok_min,
                "speed_gen_tok_min": snap.speed_gen_tok_min,
                "ttft_ms_med": snap.ttft_ms_med,
                "cache_hit_ratio": snap.cache_hit_ratio,
                "is_dead": snap.is_dead(),
                "is_usage_unknown": snap.is_usage_unknown(),
                "span_ms": snap.span_ms,
                "last_age_ms": snap.last_age_ms,
                "last_success_age_ms": snap.last_success_age_ms,
                "last_outcome": snap.last_outcome.map(|o| o.key()),
                "models": models_json,
            }),
        );
    }
    // Активные карантины участников: дашборд показывает их меткой РЯДОМ с
    // процентом успешности (процент выводится всегда — требование владельца).
    // Это состояние памяти процесса: ровно как кулдауны ключей, перезапуск его
    // не сохраняет (в отличие от истории попыток ниже).
    let config = state.config();
    let mut members: Vec<serde_json::Value> = state
        .member_health()
        .snapshot()
        .into_iter()
        .map(|c| {
            serde_json::json!({
                "provider_id": c.provider_id,
                "model_id": c.model_id,
                "class": c.class.key(),
                "reason": c.class.label(),
                "remaining_sec": c.remaining.as_secs().max(1),
                "streak": c.streak,
                "skips": c.skips,
            })
        })
        .collect();
    // Синтез `keys_exhausted` из KeyRotation (ТЗ спеца 19.12.2026, этап 3).
    // MemberHealth больше не держит таймер KeysExhausted (он рассинхронен с
    // кулдауном ротации), а KeyRotation знает точный остаток (60 с – 24 ч).
    // Показываем участникам пользовательских связок, если свежего карантина
    // MemberHealth по этой паре нет: иначе UI терял бы бейдж «⛔» после 30 мин.
    let mut quarantined: std::collections::HashSet<(String, String)> = members
        .iter()
        .filter_map(|m| {
            Some((
                m.get("provider_id")?.as_str()?.to_string(),
                m.get("model_id")?.as_str()?.to_string(),
            ))
        })
        .collect();
    for combo in &config.combos {
        for member in &combo.members {
            let Some(provider) = config.provider(&member.provider_id) else {
                continue;
            };
            if !matches!(
                provider.auth,
                cloud_routers_core::protocol::ProviderAuth::ApiKeys
            ) {
                continue;
            }
            if !quarantined.insert((member.provider_id.clone(), member.model_id.clone())) {
                continue;
            }
            let cloud_routers_core::keys::MemberKeysStatus::AllCooling {
                remaining,
                terminal,
                kind,
            } = state.rotation().probe_member_keys(
                &member.provider_id,
                &provider.keys,
                member.key_ids.as_deref(),
                Some(&member.model_id),
            )
            else {
                continue;
            };
            let reason = match kind {
                Some(cloud_routers_core::keys::FailureKind::KeyDead) => {
                    "все разрешённые ключи выключены/мертвы"
                }
                Some(cloud_routers_core::keys::FailureKind::ModelQuotaExhausted) => {
                    "модель в квотном кулдауне на ключах"
                }
                Some(cloud_routers_core::keys::FailureKind::KeyExhausted) => {
                    "квота ключей исчерпана"
                }
                Some(cloud_routers_core::keys::FailureKind::QuotaExceededUnhinted) => {
                    "мягкий лимит quota_exceeded на ключах"
                }
                Some(cloud_routers_core::keys::FailureKind::KeyRateLimit) => {
                    "лимит RPM/TPM на ключах"
                }
                _ => "все ключи в кулдауне",
            };
            members.push(serde_json::json!({
                "provider_id": member.provider_id,
                "model_id": member.model_id,
                "class": "keys_exhausted",
                "reason": reason,
                "remaining_sec": remaining.as_secs().max(1),
                "streak": 0,
                "skips": 0,
                "terminal": terminal,
                "source": "key_rotation",
            }));
        }
    }
    // Живая работа связок: кто сейчас обрабатывает запрос и кто последним
    // отдал ответ. Состояние памяти процесса (как карантины выше):
    // перезапуск = пустая секция, что честно подписано в дашборде.
    let member_json = |m: &crate::comboactivity::ComboMemberRef| {
        serde_json::json!({
            "provider_id": m.provider_id,
            "model_id": m.model_id,
            "position": m.position,
        })
    };
    let combos: Vec<serde_json::Value> = state
        .combo_activity()
        .snapshot()
        .into_iter()
        .map(|s| {
            serde_json::json!({
                "combo": s.combo,
                "now": s.now.iter().map(&member_json).collect::<Vec<_>>(),
                "last_served": s.last_served.as_ref().map(|(m, at_ms)| {
                    let mut v = member_json(m);
                    v["at_ms"] = serde_json::json!(at_ms);
                    v
                }),
            })
        })
        .collect();
    // Здоровье маршрутов (RouteHealth): дашборд показывает бейдж релея в шапке
    // связки. Ключ маршрута — тот же, что у шлюза (`route_key_for_provider`):
    // `proxy:<spec>` / `relay:<id>` / `direct`. Дедуп по ключу: несколько
    // провайдеров на одном SOCKS — один маршрут и один бейдж. Здоровые
    // маршруты не отдаём: дашборду нужен только факт деградации.
    let mut degraded_routes: std::collections::BTreeMap<String, (u64, String, Vec<String>)> =
        std::collections::BTreeMap::new();
    for provider in &config.providers {
        let keys = crate::route_health::route_keys_for_provider(provider, &config);
        let mut all_degraded = !keys.is_empty();
        let mut degraded_keys: Vec<(String, u64, String)> = Vec::new();
        for key in &keys {
            match state.route_health().degraded_info(key) {
                Some((remaining, reason)) => {
                    degraded_keys.push((key.clone(), remaining.as_secs().max(1), reason));
                }
                None => all_degraded = false,
            }
        }
        // Полный список деградированных ключей попадает в routes[] всегда:
        // карточке комбо релеев нужен статус каждого шага. А `providers[]`
        // включает только тех, у кого деградировали ВСЕ маршруты — иначе бейдж
        // «релей недоступен» в комбо моделей врал бы, когда жив второй слот.
        for (key, remaining_sec, reason) in degraded_keys {
            let entry = degraded_routes
                .entry(key)
                .or_insert_with(|| (remaining_sec, reason, Vec::new()));
            if all_degraded {
                entry.2.push(provider.id.clone());
            }
        }
    }
    let routes: Vec<serde_json::Value> = degraded_routes
        .into_iter()
        .map(|(key, (remaining_sec, reason, providers))| {
            serde_json::json!({
                "key": key,
                "degraded": true,
                "remaining_sec": remaining_sec,
                "reason": reason,
                "providers": providers,
            })
        })
        .collect();
    Json(serde_json::json!({
        "started_unix": state.started_unix(),
        "uptime_sec": state.uptime().as_secs(),
        "window_days": crate::metrics::RETENTION_DAYS,
        "window_since_ms": crate::metrics::now_ms()
            .saturating_sub(crate::metrics::RETENTION_MS),
        "providers": providers,
        "members": members,
        "combos": combos,
        "routes": routes,
    }))
    .into_response()
}

/// Параметры `GET /api/usage`.
#[derive(Debug, Deserialize)]
struct UsageQuery {
    /// Окно в днях (по умолчанию 7, зажимается в 1..=[`KEEP_DAYS`]).
    days: Option<u64>,
    /// Только один провайдер (id из конфига).
    provider: Option<String>,
}

/// Число токенов по-человечески: `704`, `1,7К`, `15К`, `2,3 млн`.
///
/// Владелец просил сокращения (`15К`, `15 млн`), при этом точные значения
/// остаются в `totals`: подпись — для глаза, сырые числа — для расчётов и
/// сверки с апстримом. Округление одно и то же на всех уровнях, чтобы
/// «сумма по ключам» и «итог провайдера» не расходились на глаз.
fn human_tokens(v: u64) -> String {
    const UNITS: [(u64, &str); 3] = [(1_000, "К"), (1_000_000, "млн"), (1_000_000_000, "млрд")];
    if v < 1_000 {
        return v.to_string();
    }
    for (i, (unit, suffix)) in UNITS.iter().enumerate() {
        // Десятые доли с округлением: 1 704 → 17 (1,7К), 15 000 → 150 (15К).
        let tenths = (v.saturating_mul(10) + unit / 2) / unit;
        let is_last = i + 1 == UNITS.len();
        // 9 999К и больше не показываем в «К» — переходим к следующей единице.
        if !is_last && tenths >= 10_000 {
            continue;
        }
        if tenths % 10 == 0 {
            let n = tenths / 10;
            return if *suffix == "К" {
                format!("{n}К")
            } else {
                format!("{n} {suffix}")
            };
        }
        if tenths >= 10_000 {
            // Последняя единица: дробь уже не различима, округляем до целого.
            let n = tenths / 10;
            return if *suffix == "К" {
                format!("{n}К")
            } else {
                format!("{n} {suffix}")
            };
        }
        let int = tenths / 10;
        let frac = tenths % 10;
        return if *suffix == "К" {
            format!("{int},{frac}К")
        } else {
            format!("{int},{frac} {suffix}")
        };
    }
    v.to_string()
}

/// Сложить счётчики (`TokenTotals::add` принимает попытку, не агрегат).
fn merge_totals(
    dst: &mut cloud_routers_core::usage::TokenTotals,
    src: &cloud_routers_core::usage::TokenTotals,
) {
    dst.requests = dst.requests.saturating_add(src.requests);
    dst.prompt_tokens = dst.prompt_tokens.saturating_add(src.prompt_tokens);
    dst.completion_tokens = dst.completion_tokens.saturating_add(src.completion_tokens);
    dst.cached_tokens = dst.cached_tokens.saturating_add(src.cached_tokens);
    dst.reasoning_tokens = dst.reasoning_tokens.saturating_add(src.reasoning_tokens);
    dst.unknown_usage_requests = dst
        .unknown_usage_requests
        .saturating_add(src.unknown_usage_requests);
    dst.failed_requests = dst.failed_requests.saturating_add(src.failed_requests);
    dst.first_limit_hit_unix = match (dst.first_limit_hit_unix, src.first_limit_hit_unix) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
}

/// Сырые счётчики + производные `total`/`uncached` для одного среза.
fn usage_totals_json(t: &cloud_routers_core::usage::TokenTotals) -> serde_json::Value {
    serde_json::json!({
        "requests": t.requests,
        "prompt_tokens": t.prompt_tokens,
        "completion_tokens": t.completion_tokens,
        "total_tokens": t.total_tokens(),
        "cached_tokens": t.cached_tokens,
        "uncached_tokens": t.uncached_tokens(),
        "reasoning_tokens": t.reasoning_tokens,
        "unknown_usage_requests": t.unknown_usage_requests,
        "failed_requests": t.failed_requests,
        "first_limit_hit_unix": t.first_limit_hit_unix,
    })
}

/// Подпись «сколько осталось после кэша из общего»: `1,7К из 22,1К`.
fn usage_display_json(t: &cloud_routers_core::usage::TokenTotals) -> serde_json::Value {
    let uncached = human_tokens(t.uncached_tokens());
    let total = human_tokens(t.total_tokens());
    serde_json::json!({
        "uncached": uncached,
        "total": total,
        "line": format!("{uncached} из {total}"),
    })
}

fn usage_key_json(
    uid: &str,
    key: Option<&AccountKey>,
    totals: &cloud_routers_core::usage::TokenTotals,
    daily: &std::collections::BTreeMap<String, cloud_routers_core::usage::TokenTotals>,
) -> serde_json::Value {
    let daily_json: serde_json::Map<String, serde_json::Value> = daily
        .iter()
        .map(|(day, t)| {
            (
                day.clone(),
                serde_json::json!({
                    "totals": usage_totals_json(t),
                    "display": usage_display_json(t),
                }),
            )
        })
        .collect();
    serde_json::json!({
        "uid": uid,
        "id": key.map(|k| k.id.clone()),
        "name": key.and_then(|k| k.name.clone()),
        "masked": key.map(|k| mask_secret(&k.key)),
        "is_active": key.map(|k| k.is_active).unwrap_or(false),
        // Ключ удалён из конфига, но в книге остались его дни: показываем
        // историю, не выдавая её за действующий ключ.
        "in_config": key.is_some(),
        "totals": usage_totals_json(totals),
        "display": usage_display_json(totals),
        "daily": daily_json,
    })
}

/// Счётчик входящих запросов одного источника: успешные отдельно от прочих.
fn client_totals_json(t: &cloud_routers_core::usage::ClientTotals) -> serde_json::Value {
    serde_json::json!({
        "ok": t.ok,
        "failed": t.failed,
        "total": t.total(),
    })
}

/// Учёт токенов по ключам (`GET /api/usage?days=N[&provider=id]`).
///
/// Только чтение. Окно — последние `N` UTC-дней из персистентной книги
/// (`token_usage.json`), не из RAM-кольца метрик. Счётчики адресуются `uid`
/// ключа; `id`/`name`/маска подтягиваются из конфига на чтении, поэтому
/// переименование ключа не рвёт историю.
///
/// Ответ содержит и сырые числа (`totals`), и готовую подпись (`display`),
/// чтобы дашборд не изобретал своё округление: «1,7К из 22,1К» — это
/// некэшированные против общих, как просил владелец.
async fn get_usage(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<UsageQuery>,
) -> Response {
    let days = q
        .days
        .unwrap_or(7)
        .clamp(1, cloud_routers_core::usage::KEEP_DAYS as u64) as usize;
    let config = state.config();
    let ledger = state.usage().snapshot();

    type KeyMap = std::collections::BTreeMap<String, cloud_routers_core::usage::TokenTotals>;
    type DailyMap = std::collections::BTreeMap<String, KeyMap>;
    // Провайдер → ключ → агрегат за окно и разбивка по дням.
    let mut aggregated: std::collections::BTreeMap<String, KeyMap> = Default::default();
    let mut daily: std::collections::BTreeMap<String, DailyMap> = Default::default();
    // Сводка «весь гейтвей за день»: сумма по всем (отфильтрованным) провайдерам
    // и ключам, плюс разбивка по провайдерам для панели «за день». Дни без
    // записей в книге сюда не попадают — это «нет данных», а не ноль запросов.
    let mut day_providers: std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, cloud_routers_core::usage::TokenTotals>,
    > = Default::default();
    // Входящие запросы по источникам (`UsageDay.clients`): за окно и по дням.
    // Счёт источников не зависит от фильтра `provider` — это входящий трафик
    // на шлюз, а не разрез по провайдеру.
    type ClientMap = std::collections::BTreeMap<String, cloud_routers_core::usage::ClientTotals>;
    let mut client_aggregated: ClientMap = Default::default();
    let mut day_clients: std::collections::BTreeMap<String, ClientMap> = Default::default();
    let mut days_seen: std::collections::BTreeSet<String> = Default::default();

    for (day, day_usage) in ledger.recent(days) {
        // День остаётся в ряду графика, если в книге есть данные (без фильтра)
        // или у него есть данные по запрошенному провайдеру (с фильтром).
        let day_matches = match q.provider.as_deref() {
            Some(want) => day_usage.providers.contains_key(want),
            None => true,
        };
        if day_matches {
            days_seen.insert(day.clone());
        }
        for (uid, totals) in &day_usage.clients {
            let agg = client_aggregated.entry(uid.clone()).or_default();
            agg.ok = agg.ok.saturating_add(totals.ok);
            agg.failed = agg.failed.saturating_add(totals.failed);
            let per_day = day_clients
                .entry(day.clone())
                .or_default()
                .entry(uid.clone())
                .or_default();
            per_day.ok = per_day.ok.saturating_add(totals.ok);
            per_day.failed = per_day.failed.saturating_add(totals.failed);
        }
        for (provider_id, provider_usage) in &day_usage.providers {
            if let Some(want) = q.provider.as_deref() {
                if want != provider_id {
                    continue;
                }
            }
            for (uid, totals) in &provider_usage.keys {
                merge_totals(
                    aggregated
                        .entry(provider_id.clone())
                        .or_default()
                        .entry(uid.clone())
                        .or_default(),
                    totals,
                );
                merge_totals(
                    day_providers
                        .entry(day.clone())
                        .or_default()
                        .entry(provider_id.clone())
                        .or_default(),
                    totals,
                );
                daily
                    .entry(provider_id.clone())
                    .or_default()
                    .entry(uid.clone())
                    .or_default()
                    .insert(day.clone(), totals.clone());
            }
        }
    }

    // Порядок провайдеров — как в конфиге; провайдеры, которых уже нет в
    // конфиге, но чьи дни остались в книге, идут следом (история не врёт).
    let mut provider_ids: Vec<String> = Vec::new();
    for p in &config.providers {
        if let Some(want) = q.provider.as_deref() {
            if want != p.id {
                continue;
            }
        }
        provider_ids.push(p.id.clone());
    }
    for provider_id in aggregated.keys() {
        if !provider_ids.contains(provider_id) {
            provider_ids.push(provider_id.clone());
        }
    }

    let mut providers_json = serde_json::Map::new();
    for provider_id in provider_ids {
        let provider_cfg = config.providers.iter().find(|p| p.id == provider_id);
        let empty = KeyMap::new();
        let key_map = aggregated.get(&provider_id).unwrap_or(&empty);
        let daily_map = daily.get(&provider_id);
        let mut provider_totals = cloud_routers_core::usage::TokenTotals::default();
        let mut keys_json = Vec::new();

        // Сначала ключи конфига (даже без данных — строка должна быть видна),
        // затем осиротевшие uid из книги.
        let mut emitted: Vec<&str> = Vec::new();
        if let Some(p) = provider_cfg {
            for k in &p.keys {
                let totals = key_map.get(&k.uid).cloned().unwrap_or_default();
                merge_totals(&mut provider_totals, &totals);
                let per_day = daily_map
                    .and_then(|m| m.get(&k.uid))
                    .cloned()
                    .unwrap_or_default();
                keys_json.push(usage_key_json(&k.uid, Some(k), &totals, &per_day));
                emitted.push(k.uid.as_str());
            }
        }
        for (uid, totals) in key_map {
            if emitted.contains(&uid.as_str()) {
                continue;
            }
            merge_totals(&mut provider_totals, totals);
            let per_day = daily_map
                .and_then(|m| m.get(uid))
                .cloned()
                .unwrap_or_default();
            keys_json.push(usage_key_json(uid, None, totals, &per_day));
        }

        providers_json.insert(
            provider_id,
            serde_json::json!({
                "totals": usage_totals_json(&provider_totals),
                "display": usage_display_json(&provider_totals),
                "keys": keys_json,
            }),
        );
    }

    // Ряд для графика: только дни, где в книге есть данные, по возрастанию даты.
    let daily_json: Vec<serde_json::Value> = days_seen
        .iter()
        .map(|day| {
            let mut totals = cloud_routers_core::usage::TokenTotals::default();
            let mut providers_json = serde_json::Map::new();
            if let Some(providers) = day_providers.get(day) {
                for (provider_id, provider_totals) in providers {
                    merge_totals(&mut totals, provider_totals);
                    providers_json.insert(
                        provider_id.clone(),
                        serde_json::json!({
                            "totals": usage_totals_json(provider_totals),
                            "display": usage_display_json(provider_totals),
                        }),
                    );
                }
            }
            let empty_clients = ClientMap::new();
            let clients_map = day_clients.get(day).unwrap_or(&empty_clients);
            let mut clients_json = serde_json::Map::new();
            let mut client_totals = cloud_routers_core::usage::ClientTotals::default();
            for (uid, ct) in clients_map {
                client_totals.ok = client_totals.ok.saturating_add(ct.ok);
                client_totals.failed = client_totals.failed.saturating_add(ct.failed);
                clients_json.insert(uid.clone(), client_totals_json(ct));
            }
            serde_json::json!({
                "date": day,
                "totals": usage_totals_json(&totals),
                "display": usage_display_json(&totals),
                "providers": providers_json,
                "clients": clients_json,
                "client_totals": client_totals_json(&client_totals),
            })
        })
        .collect();

    // Источники за окно: сначала действующие ключи конфига (даже без данных —
    // строка должна быть видна), затем осиротевшие uid из книги: удалённый
    // ключ и запросы без подписи. Порядок: действующие → успешных больше →
    // имя.
    struct ClientRow {
        in_config: bool,
        uid: String,
        name: String,
        masked: String,
        ok: u64,
        failed: u64,
    }
    let mut rows: Vec<ClientRow> = Vec::new();
    let mut emitted: Vec<&str> = Vec::new();
    for c in &config.clients {
        let totals = client_aggregated.get(&c.uid).cloned().unwrap_or_default();
        rows.push(ClientRow {
            in_config: true,
            uid: c.uid.clone(),
            name: c.name.clone(),
            masked: mask_secret(&c.key),
            ok: totals.ok,
            failed: totals.failed,
        });
        emitted.push(c.uid.as_str());
    }
    for (uid, totals) in &client_aggregated {
        if emitted.contains(&uid.as_str()) {
            continue;
        }
        let name = if uid == cloud_routers_core::usage::UNKNOWN_CLIENT_UID {
            "Без подписи"
        } else {
            "Удалённый ключ"
        };
        rows.push(ClientRow {
            in_config: false,
            uid: uid.clone(),
            name: name.to_string(),
            masked: String::new(),
            ok: totals.ok,
            failed: totals.failed,
        });
    }
    rows.sort_by(|a, b| {
        (!a.in_config)
            .cmp(&(!b.in_config))
            .then_with(|| b.ok.cmp(&a.ok))
            .then_with(|| b.failed.cmp(&a.failed))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.uid.cmp(&b.uid))
    });
    let clients_json: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "uid": r.uid,
                "name": r.name,
                "masked": r.masked,
                "in_config": r.in_config,
                "ok": r.ok,
                "failed": r.failed,
                "total": r.ok.saturating_add(r.failed),
            })
        })
        .collect();

    Json(serde_json::json!({
        "today": crate::usage_store::today_utc(),
        "days": days,
        "daily": daily_json,
        "providers": providers_json,
        "clients": clients_json,
    }))
    .into_response()
}
/// Источник запросов (клиент шлюза) для дашборда. Полный ключ в ответах
/// никогда не возвращается: только маска и одноразовая выдача при создании.
#[derive(Debug, Serialize)]
struct ClientDto {
    uid: String,
    name: String,
    masked: String,
    created_at_unix: u64,
}

fn client_dto(c: &ClientConfig) -> ClientDto {
    ClientDto {
        uid: c.uid.clone(),
        name: c.name.clone(),
        masked: mask_secret(&c.key),
        created_at_unix: c.created_at_unix,
    }
}

fn validate_client_name(raw: &str) -> Result<String, Response> {
    let name = raw.trim().to_string();
    if name.is_empty() {
        return Err(bad_request("Имя источника не может быть пустым"));
    }
    if name.chars().count() > 80 {
        return Err(bad_request("Имя источника длиннее 80 символов"));
    }
    Ok(name)
}

fn validate_client_key(raw: &str) -> Result<String, Response> {
    let key = raw.trim().to_string();
    if key.len() < 4 {
        return Err(bad_request(
            "Ключ источника слишком короткий (минимум 4 символа)",
        ));
    }
    Ok(key)
}

async fn list_clients(State(state): State<AppState>) -> Json<serde_json::Value> {
    let config = state.config();
    let clients: Vec<ClientDto> = config.clients.iter().map(client_dto).collect();
    Json(serde_json::json!({ "clients": clients }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct NewClient {
    name: String,
    /// Если не передан — ключ генерируется шлюзом.
    key: Option<String>,
}

async fn add_client(
    State(state): State<AppState>,
    Json(body): Json<NewClient>,
) -> ApiResult<Response> {
    let name = validate_client_name(&body.name)?;
    let custom_key = match body.key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
        Some(raw) => Some(validate_client_key(raw)?),
        None => None,
    };
    if let Some(key) = &custom_key {
        let config = state.config();
        if config.clients.iter().any(|c| c.key == *key) {
            return Err(conflict(format!(
                "Ключ {} уже используется другим источником",
                mask_secret(key)
            )));
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (client, full_key) = state
        .update_config(|c| {
            let key = match &custom_key {
                Some(k) => {
                    if c.clients.iter().any(|cl| cl.key == *k) {
                        return Err(format!(
                            "Ключ {} уже используется другим источником",
                            mask_secret(k)
                        ));
                    }
                    k.clone()
                }
                None => {
                    let mut generated = new_client_key();
                    while c.clients.iter().any(|cl| cl.key == generated) {
                        generated = new_client_key();
                    }
                    generated
                }
            };
            let mut uid = new_client_uid();
            while c.clients.iter().any(|cl| cl.uid == uid) {
                uid = new_client_uid();
            }
            let client = ClientConfig {
                uid,
                name: name.clone(),
                key: key.clone(),
                created_at_unix: now,
            };
            c.clients.push(client.clone());
            Ok((client, key))
        })
        .map_err(|e| {
            if e.contains("уже используется") {
                conflict(e)
            } else {
                internal(e)
            }
        })?;
    // Полный ключ отдаётся ровно один раз — в ответе на создание; в журнал
    // и последующие чтения уходит только маска.
    state.events().host_info(format!(
        "добавлен источник запросов «{}» ({})",
        client.name,
        mask_secret(&full_key)
    ));
    Ok(Json(serde_json::json!({
        "client": client_dto(&client),
        "key": full_key,
    }))
    .into_response())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ClientPatch {
    name: Option<String>,
    key: Option<String>,
}

async fn patch_client(
    State(state): State<AppState>,
    Path(uid): Path<String>,
    Json(patch): Json<ClientPatch>,
) -> ApiResult<Json<serde_json::Value>> {
    if patch.name.is_none() && patch.key.is_none() {
        return Err(bad_request("Нечего менять: передайте name или key"));
    }
    let new_name = match patch.name.as_deref() {
        Some(raw) => Some(validate_client_name(raw)?),
        None => None,
    };
    let new_key = match patch.key.as_deref() {
        Some(raw) => Some(validate_client_key(raw)?),
        None => None,
    };
    {
        let config = state.config();
        let Some(client) = config.clients.iter().find(|c| c.uid == uid) else {
            return Err(not_found(format!("Источник «{uid}» не найден")));
        };
        if let Some(key) = &new_key {
            if config.clients.iter().any(|c| c.uid != client.uid && c.key == *key) {
                return Err(conflict(format!(
                    "Ключ {} уже используется другим источником",
                    mask_secret(key)
                )));
            }
        }
    }
    let updated = state
        .update_config(|c| {
            if let Some(key) = &new_key {
                if c.clients.iter().any(|cl| cl.uid != uid && cl.key == *key) {
                    return Err(format!(
                        "Ключ {} уже используется другим источником",
                        mask_secret(key)
                    ));
                }
            }
            let Some(client) = c.clients.iter_mut().find(|cl| cl.uid == uid) else {
                return Err(format!("Источник «{uid}» исчез между проверкой и записью"));
            };
            if let Some(name) = &new_name {
                client.name = name.clone();
            }
            if let Some(key) = &new_key {
                client.key = key.clone();
            }
            Ok(client.clone())
        })
        .map_err(|e| {
            if e.contains("уже используется") {
                conflict(e)
            } else {
                internal(e)
            }
        })?;
    Ok(Json(serde_json::json!({
        "client": client_dto(&updated),
    })))
}

async fn delete_client(
    State(state): State<AppState>,
    Path(uid): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let existing = state
        .config()
        .clients
        .iter()
        .find(|c| c.uid == uid)
        .cloned();
    let Some(existing) = existing else {
        return Err(not_found(format!("Источник «{uid}» не найден")));
    };
    state
        .update_config(|c| {
            let before = c.clients.len();
            c.clients.retain(|cl| cl.uid != uid);
            if c.clients.len() == before {
                return Err(format!("Источник «{uid}» исчез между проверкой и записью"));
            }
            Ok(())
        })
        .map_err(internal)?;
    state.events().host_info(format!(
        "удалён источник запросов «{}»; история за окно учёта остаётся в статистике",
        existing.name
    ));
    Ok(Json(serde_json::json!({
        "deleted": uid,
        "name": existing.name,
    })))
}

#[derive(Debug, Deserialize)]
struct UiErrorBody {
    /// Где случилось (имя функции или `window.onerror`). Ключевое слово Rust,
    /// поэтому поле переименовано через serde.
    #[serde(default, rename = "where")]
    where_text: String,
    #[serde(default)]
    message: String,
}

/// Отчёт об ошибке JS дашборда → RAM-журнал шлюза.
///
/// Сетевой отказ fetch не порождает HTTP-ответа, серверная middleware его не
/// видит — до 25.10.2026 такой отказ дашборда («отказано в подключении») не
/// попадал ни в журнал, ни в логи хоста. Дашборд репортит сюда сам
/// (`utils.js reportUiError`), записи уходят зеркалом (`gateway_events.rs`)
/// в лог приложения с префиксом `gateway:`.
///
/// Кривое/пустое тело — 400 по контракту `report_ui_error`: молчаливый
/// откат к дефолту маскировал бы сломанного репортёра.
async fn report_ui_error(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    if body.is_empty() {
        return bad_request("тело запроса — ожидается JSON {\"where\": \"…\", \"message\": \"…\"}");
    }
    let parsed: UiErrorBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return bad_request(format!(
                "тело запроса — ожидается JSON {{\"where\": \"…\", \"message\": \"…\"}}: {e}"
            ));
        }
    };
    let where_text = parsed.where_text.trim();
    let message = parsed.message.trim();
    if message.is_empty() {
        return bad_request("поле message обязательно");
    }
    // Голова строки длиной ≤300 (было: хвост — начало сообщения было срезано,
    // и журнал показывал «ить список моделей…» вместо «Не удалось получить
    // список…», кейс 02.11.2026). Сообщение важнее стека: стек дашборда
    // начинается с самого текста ошибки, поэтому честная обрезка — с головы;
    // хвост-фреймы стека в журнал не доживают — это усечение, а не ложь:
    // смысл события сохранён.
    state.events().host_push(
        "warn",
        format!("ui: {}: {}", where_text, head_chars(message, 300)),
    );
    StatusCode::OK.into_response()
}

/// Голова строки длиной ≤ `max` символов (граница символов, не байт —
/// сообщения дашборда содержат кириллицу).
fn head_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Сообщить хосту (панели настроек), что конфигурация изменилась.
///
/// Хост держит свой список комбо для выпадающих списков. Без уведомления он
/// обновил бы его только по своему 15-секундному тику — пользователь увидел бы
/// «модели не появились» при уже применённом изменении.
pub(crate) fn notify_host(state: &AppState, kind: &str) {
    let combos = cloud_routers_core::models::list_all_combos(&state.config()).len();
    state.events().host_push(
        "info",
        format!(
            "конфигурация изменена ({}) — комбо доступно: {}",
            kind, combos
        ),
    );
}

// ────────────────────────────── Перезапуск ──────────────────────────────

/// Начать graceful-обновление (drain).
///
/// Смысл: обновление бинаря требует остановки процесса, но начатые ответы
/// обрывать нельзя. После этого запроса шлюз перестаёт принимать новые
/// прокси-запросы (`503 gateway_updating` + `Retry-After`), а уже начатые
/// дорабатывают; хост ждёт `inflight == 0` и только потом останавливает
/// процесс. Это не «мягкая остановка» самого процесса — выход выполняет
/// хост/`/api/shutdown` после дренажа.
async fn drain_start(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    let inflight = state.start_drain();
    state.events().host_warn(format!(
        "запрошен graceful-drain: новые запросы на паузе, активных сейчас {}",
        inflight
    ));
    Ok(Json(
        serde_json::json!({ "status": "draining", "inflight": inflight }),
    ))
}

/// Состояние drain: сколько запросов ещё активно.
async fn drain_status(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "draining": state.is_draining(),
        "inflight": state.proxy_inflight(),
    }))
}

/// Отменить drain (обновление отложено/не удалось): приём запросов возвращается
/// без перезапуска. Идемпотентно.
async fn drain_cancel(State(state): State<AppState>) -> Json<serde_json::Value> {
    state.cancel_drain();
    state
        .events()
        .warn("graceful-drain отменён: шлюз снова принимает запросы");
    Json(serde_json::json!({ "status": "ok", "draining": false }))
}

/// Перезапуск процесса шлюза.
///
/// Нужен для смены порта и для применения изменений, которые читаются только
/// при старте. Ответ — `202 Accepted`: сервер может не успеть дописать тело,
/// процесс перезапустится и всё равно закроет соединение.
///
/// ## Embedded-режим (G2, PRP Android-gateway)
///
/// В процессе хоста перезапуска «себя» не существует: `spawn_replacement`
/// запускает `cmd /C start` (Windows-only), а `wait_and_exit` завершает
/// процесс — на Android это убило бы всё приложение. Режим проверяется ДО
/// любой платформенной работы: отказ конструктивный, а не «не вызовут».
async fn restart(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    state.events().host_warn("запрошен перезапуск шлюза");
    if !state.mode().may_exit_process() {
        return Err(conflict(
            "Шлюз работает внутри приложения: перезапуск процесса недоступен. \
             Настройки, читаемые при старте, применит приложение при следующем запуске шлюза.",
        ));
    }
    let exe = std::env::current_exe()
        .map_err(|e| internal(format!("Не удалось определить путь к себе: {}", e)))?;
    let data_dir = state.data_dir().to_path_buf();
    // Счётчики последних секунд: `exit` деструкторы не крутит, поэтому
    // `UsageStore::Drop` здесь не сработает — флашим явно.
    if let Err(e) = state.usage().flush() {
        log::warn!("учёт токенов перед перезапуском не сохранён: {e}");
    }
    let config = state.config();
    match crate::respawn::spawn_replacement(&exe, &data_dir, &config) {
        Ok(()) => {
            // Ответ отправляем до выхода процесса, иначе IDE/дашборд увидят
            // обрыв соединения вместо подтверждения.
            crate::respawn::wait_and_exit(&data_dir, config.port, config.port);
        }
        Err(e) => Err(internal(format!(
            "Не удалось запустить новый экземпляр: {}",
            e
        ))),
    }
}

/// Остановить шлюз — процесс завершает **сам себя**.
///
/// Задача «убить чужой процесс» на Windows упирается в политику
/// TerminateProcess: процесс, созданный повышенным (админским) хостом, нельзя
/// остановить из не-повышенного (реальный кейс 22.10.26: taskkill по пиду
/// старой копии — «Отказано в доступе» ×3). Задача «процесс сам себя закрывает»
/// этих прав не требует вовсе, поэтому остановка хостом идёт через этот
/// эндпойнт как первый шаг, а taskkill остаётся запасом на зависший процесс.
///
/// Ответ отдаётся сразу; выход — через 300 мс, чтобы TCP-ответ и строка
/// event-лога успели уйти. `clear_server_record` перед `exit(0)` обязателен:
/// exit не крутит деструкторы, и `server.json` иначе остался бы сиротой.
///
/// В embedded-режиме `exit` запрещён: жизнью задачи владеет хост, поэтому
/// обработчик отвечает отказом, а не гасит приложение.
async fn shutdown(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    state
        .events()
        .host_warn("запрошена остановка шлюза по HTTP");
    if !state.mode().may_exit_process() {
        return Err(conflict(
            "Шлюз работает внутри приложения: остановкой владеет приложение, а не сам шлюз.",
        ));
    }
    let data_dir = state.data_dir().to_path_buf();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        // `exit` не крутит деструкторы: сохраняем учёт токенов явно.
        if let Err(e) = state.usage().flush() {
            log::warn!("учёт токенов перед остановкой не сохранён: {e}");
        }
        core_store::clear_server_record(&data_dir);
        log::info!("шлюз завершает себя по запросу /api/shutdown");
        std::process::exit(0);
    });
    Ok(Json(serde_json::json!({ "status": "shutting_down" })))
}

/// Проверить, что конфигурация в порядке (используется дашбордом как «светофор»).
async fn health_check(State(state): State<AppState>) -> Response {
    let config = state.config();
    let problems = config.validate();
    Json(serde_json::json!({
        "status": if problems.is_empty() { "ok" } else { "degraded" },
        "version": cloud_routers_core::VERSION,
        "uptime_sec": state.uptime().as_secs(),
        "problems": problems,
    }))
    .into_response()
}

/// Тело запроса проверки ключей. Оба поля опциональны: дашборд шлёт тело
/// только когда пользователь выбрал модели.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CheckKeysBody {
    /// Модели, по которым проверить ключи (санитайзит `key_check`).
    models: Vec<String>,
}

/// Проверить активные ключи провайдера. Род проверки выбирает
/// [`crate::key_check::key_check_kind`]: Gemini — через `:countTokens`
/// (лимит генерации не расходуется), OpenRouter — `GET /key` (Bearer).
/// Обработчик — только разбор зависимостей и код ответа: диагностическая
/// причина («не поддерживается», «релей без секрета») приходит в тост
/// дашборда как 400. Тело опционально и релевантно только Gemini:
/// `{"models": [...]}` — проверка по выбранным моделям, пустое тело — по
/// дефолтному кандидату провайдера.
///
/// ## Стрим результатов (?stream=1 / Accept: application/x-ndjson)
///
/// С `?stream=1` (или `Accept: application/x-ndjson`) в ответ идёт NDJSON:
/// по одному подписанному событию серии на строку (см.
/// [`crate::tokenharbor_check::CheckStreamEvent`]). Дашборд рисует результат
/// по каждому ключу СРАЗУ в `key_done`, не дожидаясь конца серии.
///
/// TokenHarbor: серия живёт в [`crate::tokenharbor_check::QuotaCheckCoordinator`]
/// (одна на провайдера, отдельная серверная задача). Повторный клик/вкладка —
/// attach к идущей серии (`series_started.attached=true` + replay `key_done`);
/// обрыв чтения лишь отписывает подписчика и НЕ отменяет серию. Без стрима —
/// тот же координатор + `await_series`, ответ — `KeyCheckSummary` JSON.
/// Прочие провайдеры (не TokenHarbor): прежний `stream_key_check` (future в
/// unfold) и `check_provider_keys` без изменений.
///
/// Ошибки ПОДГОТОВКИ выше стрима (нет провайдера, тело не для этого рода
/// проверки) остаются обычными HTTP-кодами — стрим стартует только когда
/// запрос валиден; ошибки самой серии уходят последним событием
/// `series_error`, если paced-цикл ещё не завершил серию событием.
async fn check_provider_keys(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<CheckStreamQuery>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    // Bytes не отклоняет запрос без тела (в отличие от Json) — пусто значит
    // «без явного списка»; кривой JSON — 400 с читаемой причиной, а не
    // молчаливый откат к дефолту.
    let requested = if body.is_empty() {
        None
    } else {
        let parsed: CheckKeysBody = serde_json::from_slice(&body).map_err(|e| {
            bad_request(format!(
                "тело запроса — ожидается JSON {{\"models\": [\"…\"]}}: {e}"
            ))
        })?;
        Some(parsed.models)
    };
    let Some(provider) = state.config().provider(&id).cloned() else {
        return Err(not_found(format!("Провайдер «{}» не найден", id)));
    };
    // Список моделей осмыслен только для Gemini: OpenRouter, TokenHarbor и
    // SandBase проверяют ключ ключевыми эндпоинтами. Молча игнорировать тело —
    // прятать от пользователя его же ошибку, поэтому явный отказ.
    if requested.is_some() {
        let kind_name = match key_check::key_check_kind(&provider) {
            Some(key_check::KeyCheckKind::OpenRouterKeyInfo) => Some("OpenRouter"),
            Some(key_check::KeyCheckKind::TokenHarborAllowance) => Some("TokenHarbor"),
            Some(key_check::KeyCheckKind::SandBaseFreeQuota) => Some("SandBase"),
            _ => None,
        };
        if let Some(name) = kind_name {
            return Err(bad_request(format!(
                "проверка ключей {name} не принимает список моделей — шлите запрос без тела"
            )));
        }
    }
    let tokenharbor = key_check::key_check_kind(&provider)
        == Some(key_check::KeyCheckKind::TokenHarborAllowance);
    if !tokenharbor {
        if want_stream(&query, &headers) {
            return Ok(stream_key_check(state, provider, requested));
        }
        let summary = key_check::check_provider_keys(&state, &provider, requested.as_deref())
            .await
            .map_err(bad_request)?;
        return Ok(
            Json(serde_json::to_value(&summary).expect("сводка проверки сериализуется"))
                .into_response(),
        );
    }
    // TokenHarbor: SSOT владения серией — QuotaCheckCoordinator. Ручной клик
    // запускает серию либо подключается к идущей (attach, без ошибки «уже идёт»).
    if want_stream(&query, &headers) {
        return Ok(stream_tokenharbor_check(state, provider));
    }
    let subscription = state.quota_checks().start_or_attach(
        &state,
        &provider,
        crate::tokenharbor_check::CheckTrigger::Manual,
    );
    let summary = crate::tokenharbor_check::await_series(subscription)
        .await
        .map_err(bad_request)?;
    Ok(
        Json(serde_json::to_value(&summary).expect("сводка проверки сериализуется"))
            .into_response(),
    )
}

/// Query стрима проверки ключей: `?stream=1` включает NDJSON-ответ.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CheckStreamQuery {
    stream: Option<String>,
}

/// Стрим нужен, если явно попросили `?stream=1` или прислали
/// `Accept: application/x-ndjson` (токен заголовка сравниваем без регистра —
/// значения заголовков регистронезависимы в этой части).
fn want_stream(query: &CheckStreamQuery, headers: &HeaderMap) -> bool {
    if query.stream.as_deref() == Some("1") {
        return true;
    }
    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| {
            accept
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("application/x-ndjson"))
        })
}

/// Sink NDJSON-серии: каждое событие — одна строка канала. Флаг
/// `terminated` ставит paced-цикл (series_done/series_error эмитит сам
/// `run_paced_plan_events`); админ добавляет terminal-событие ТОЛЬКО если
/// серия завершилась ошибкой подготовки/прочих веток до terminal-события —
/// иначе клиент получил бы два финала.
struct NdjsonCheckSink {
    tx: tokio::sync::mpsc::UnboundedSender<String>,
    terminated: bool,
}

impl crate::tokenharbor_check::CheckEventSink for NdjsonCheckSink {
    fn emit(&mut self, event: crate::tokenharbor_check::CheckStreamEvent) {
        use crate::tokenharbor_check::CheckStreamEvent;
        if matches!(
            event,
            CheckStreamEvent::SeriesDone { .. } | CheckStreamEvent::SeriesError { .. }
        ) {
            self.terminated = true;
        }
        // Событие по контракту сериализуемо; при сбое просто теряем строку,
        // а серию не роняем — UI покажет то, что успело прийти.
        if let Ok(line) = serde_json::to_string(&event) {
            let _ = self.tx.send(format!("{line}\n"));
        }
    }
}

/// NDJSON-ответ проверки ключей TokenHarbor: ТОЛЬКО подписка на серию
/// координатора (`QuotaCheckCoordinator`). Сначала идут replay-события
/// (для подключения к идущей серии — `series_started` с `attached:true` +
/// уже готовые `key_done`), затем живые события до `series_done`/`series_error`.
/// Обрыв чтения клиентом роняет лишь приёмник подписки — серия доживает в
/// серверной задаче и пишет снимки в `KeyRotation.quota` (SSOT ядра).
fn stream_tokenharbor_check(state: AppState, provider: ProviderConfig) -> Response {
    use crate::tokenharbor_check::{CheckStreamEvent, CheckTrigger};
    let subscription = state.quota_checks().start_or_attach(
        &state,
        &provider,
        CheckTrigger::Manual,
    );
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let provider_id = provider.id.clone();
    tokio::spawn(async move {
        let send = |tx: &tokio::sync::mpsc::UnboundedSender<String>,
                    event: &CheckStreamEvent|
         -> bool {
            match serde_json::to_string(event) {
                Ok(line) => tx.send(format!("{line}\n")).is_ok(),
                Err(_) => true,
            }
        };
        let is_terminal = |event: &CheckStreamEvent| {
            matches!(
                event,
                CheckStreamEvent::SeriesDone { .. } | CheckStreamEvent::SeriesError { .. }
            )
        };
        let mut ended = false;
        for event in &subscription.replay {
            if is_terminal(event) {
                ended = true;
            }
            if !send(&tx, event) {
                return;
            }
        }
        if ended {
            return;
        }
        let mut events = subscription.rx;
        loop {
            match events.recv().await {
                Ok(event) => {
                    let terminal = is_terminal(&event);
                    if !send(&tx, &event) || terminal {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    state.events().host_warn(format!(
                        "подписчик проверки квот TokenHarbor «{}» отстал на {} событий",
                        provider_id, skipped
                    ));
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    let _ = send(
                        &tx,
                        &CheckStreamEvent::SeriesError {
                            error: "серия проверки завершилась без результата".to_string(),
                        },
                    );
                    return;
                }
            }
        }
    });
    let body = Body::from_stream(futures_util::stream::unfold(
        rx,
        |mut rx: tokio::sync::mpsc::UnboundedReceiver<String>| async move {
            rx.recv().await.map(|line| {
                (
                    Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from(line)),
                    rx,
                )
            })
        },
    ));
    match Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/x-ndjson")
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(body)
    {
        Ok(response) => response,
        Err(_) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Не удалось собрать поток проверки ключей",
        ),
    }
}

/// NDJSON-ответ проверки ключей. Задача серии живёт ВНУТРИ состояния
/// unfold-стрима: пока клиент читает — серия идёт; клиент оборвал чтение —
/// Hyper сносит стрим, future серии падает, TokenHarborSeries снимает замок,
/// серверный not_before сохраняется. Отдельный spawn здесь НЕЛЬЗЯ: оборванный
/// клиент оставлял бы «сиротскую» серию, удерживающую замок маршрута.
/// (Только для не-TokenHarbor провайдеров; TokenHarbor — выше, через координатор.)
fn stream_key_check(
    state: AppState,
    provider: ProviderConfig,
    requested: Option<Vec<String>>,
) -> Response {
    type SeriesFuture = std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<crate::key_check::KeyCheckSummary, String>>
                + Send,
        >,
    >;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut sink = NdjsonCheckSink {
        tx,
        terminated: false,
    };
    // Залог terminal-события без ОШИБКИ подготовки плана: build_check_plan
    // внутри check_provider_keys_streamed вернёт Err ДО первого события —
    // серия обязана завершиться series_error, иначе UI зависнет с крутилкой.
    let future: SeriesFuture = Box::pin(async move {
        let result = key_check::check_provider_keys_streamed(
            &state,
            &provider,
            requested.as_deref(),
            &mut sink,
        )
        .await;
        if !sink.terminated {
            use crate::tokenharbor_check::CheckStreamEvent;
            let terminal = match &result {
                Ok(summary) => CheckStreamEvent::SeriesDone {
                    summary: summary.clone(),
                },
                Err(error) => CheckStreamEvent::SeriesError {
                    error: error.clone(),
                },
            };
            sink.emit(terminal);
        }
        result
    });
    struct SeriesState {
        future: Option<SeriesFuture>,
        rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    }
    let body = Body::from_stream(futures_util::stream::unfold(
        SeriesState {
            future: Some(future),
            rx,
        },
        |mut st: SeriesState| async move {
            use tokio::sync::mpsc::error::TryRecvError;
            fn frame(line: String) -> Result<axum::body::Bytes, std::io::Error> {
                Ok(axum::body::Bytes::from(line))
            }
            loop {
                // Сначала уже готовые строки (и финальное дренирование после
                // завершения серии): sink не блокируется на канале.
                match st.rx.try_recv() {
                    Ok(line) => return Some((frame(line), st)),
                    Err(TryRecvError::Disconnected) => return None,
                    Err(TryRecvError::Empty) => {}
                }
                let Some(fut) = st.future.as_mut() else {
                    // Серия завершена, канал опустошён выше — стрим закрыт.
                    return None;
                };
                tokio::select! {
                    // Серия завершилась: роняем future (sink с tx), строки
                    // из канала дренятся следующими итерациями цикла.
                    _ = fut => {
                        st.future = None;
                    }
                    line = st.rx.recv() => {
                        match line {
                            Some(line) => return Some((frame(line), st)),
                            None => {
                                st.future = None;
                            }
                        }
                    }
                }
            }
        },
    ));
    match Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/x-ndjson")
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(body)
    {
        Ok(response) => response,
        Err(_) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Не удалось собрать поток проверки ключей",
        ),
    }
}

/// Тело проверки доступности моделей: id, отмеченные пользователем.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CheckModelsBody {
    models: Vec<String>,
}

/// «Проверить выбранные модели» (P3.2): вердикт по каждой модели — из
/// health-каталога провайдера, если он есть, иначе живой стриминговой пробой.
///
/// Это диагностика, а не боевой путь: ротация ключей, кулдауны и метрики не
/// затрагиваются, используется первый активный ключ. Тело обязательно: пустой
/// список превращал бы кнопку в «проверить всё», чего пользователь не просил.
async fn check_provider_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Json<serde_json::Value>> {
    if body.is_empty() {
        return Err(bad_request(
            "тело запроса — ожидается JSON {\"models\": [\"…\"]}",
        ));
    }
    let parsed: CheckModelsBody = serde_json::from_slice(&body).map_err(|e| {
        bad_request(format!(
            "тело запроса — ожидается JSON {{\"models\": [\"…\"]}}: {e}"
        ))
    })?;
    // trim + дедуп: `<select>` в UI может прислать id с краевыми пробелами, а
    // проверять одну модель дважды — двойной расход лимита.
    let mut models: Vec<String> = Vec::new();
    for raw in parsed.models {
        let model = raw.trim().to_string();
        if !model.is_empty() && !models.contains(&model) {
            models.push(model);
        }
    }
    if models.is_empty() {
        return Err(bad_request("выберите хотя бы одну модель"));
    }
    let config = state.config();
    let provider = config
        .provider(&id)
        .cloned()
        .ok_or_else(|| not_found(format!("Провайдер «{}» не найден", id)))?;
    // Наличие каталога — для UI (кнопка «Проверить все»): один бесплатный
    // запрос, кэш на 10 минут, поэтому проверять можно на каждом рендере.
    let catalog_available = crate::provider_health::catalog(&state, &provider)
        .await
        .is_some();
    let results = crate::model_check::check_models(&state, &provider, &config, &models)
        .await
        .map_err(bad_request)?;
    Ok(Json(serde_json::json!({
        "provider": provider.id,
        "count": results.len(),
        "catalog_available": catalog_available,
        "results": results,
    })))
}

/// «Проверить все модели (каталог)»: статусы всех известных моделей провайдера
/// по его health-каталогу, без единой синтетической пробы.
///
/// `400` — у провайдера нет каталога: тогда честный путь — «Проверить
/// выбранные» (проба). Ответ не кэшируется на клиенте: каталог обновляется.
async fn check_all_provider_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let provider = state
        .config()
        .provider(&id)
        .cloned()
        .ok_or_else(|| not_found(format!("Провайдер «{}» не найден", id)))?;
    let results = crate::model_check::check_all_catalog(&state, &provider)
        .await
        .map_err(bad_request)?;
    Ok(Json(serde_json::json!({
        "provider": provider.id,
        "count": results.len(),
        "catalog_available": true,
        "results": results,
    })))
}
/// Тело «Стабильность»: модель и необязательные параметры серии.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StabilityBody {
    model: String,
    requests: Option<u32>,
    pause_ms: Option<u64>,
    timeout_secs: Option<u64>,
    max_tokens: Option<u32>,
}

/// «Стабильность»: серия одинаковых запросов к одной модели.
///
/// Отличие от `models/check`: там ОДИН запрос и вердикт «жива сейчас», здесь —
/// N запросов **в обход внутренних ретраев шлюза** и ответ на вопрос «лечится
/// ли ошибка следующей попыткой». Синхронно: UI показывает «проверяем…», ответ
/// приходит по завершении серии (обычные модели — секунды; общий бюджет 120 с
/// защищает от зависшего апстрима).
///
/// Секреты не покидают шлюз: в отчёте только id/имя ключа или id OAuth-сессии.
async fn stability_provider_model(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Json<crate::provider_stability::StabilityReport>> {
    if body.is_empty() {
        return Err(bad_request(
            "тело запроса — ожидается JSON {\"model\": \"…\"}",
        ));
    }
    let parsed: StabilityBody = serde_json::from_slice(&body).map_err(|e| {
        bad_request(format!(
            "тело запроса — ожидается JSON {{\"model\": \"…\"}}: {e}"
        ))
    })?;
    let model = parsed.model.trim().to_string();
    if model.is_empty() {
        return Err(bad_request("не задана модель"));
    }
    if state.config().provider(&id).is_none() {
        return Err(not_found(format!("Провайдер «{id}» не найден")));
    }

    let mut params = crate::provider_stability::StabilityParams::default();
    if let Some(v) = parsed.requests {
        params.requests = v;
    }
    if let Some(v) = parsed.pause_ms {
        params.pause_ms = v;
    }
    if let Some(v) = parsed.timeout_secs {
        params.timeout_secs = v;
    }
    if let Some(v) = parsed.max_tokens {
        params.max_tokens = v;
    }
    // Границы API жёстче консольных: синхронный HTTP-запрос не должен висеть
    // минутами из-за опечатки в теле.
    if !(2..=20).contains(&params.requests) {
        return Err(bad_request("requests: от 2 до 20"));
    }
    if !(5..=120).contains(&params.timeout_secs) {
        return Err(bad_request("timeout_secs: от 5 до 120"));
    }
    if params.pause_ms > 10_000 {
        return Err(bad_request("pause_ms: не больше 10000"));
    }
    if !(1..=4096).contains(&params.max_tokens) {
        return Err(bad_request("max_tokens: от 1 до 4096"));
    }
    params.total_budget_secs = Some(120);

    let report = crate::provider_stability::run_series(&state, &id, &model, &params, None)
        .await
        .map_err(bad_request)?;
    Ok(Json(report))
}

/// Собрать все маршруты управления (используется в [`crate::server`]).
///
/// Единый механизм «админ-отказ в журнале» (23.10.2026): middleware ниже ловит
/// ответ 4xx/5xx любого маршрута и пишет причину в журнал событий (и дальше —
/// в `gateway.log` через `EventLog::push`). Причина формируется в хендлерах
/// (`err/bad_request/not_found/internal`), дублировать `log::!` в каждом из них
/// не нужно.
#[allow(clippy::needless_pass_by_value)]
pub fn router(state: AppState) -> axum::Router<AppState> {
    // Синтаксис параметров — axum 0.7 (`:id`): с Cargo.lock 0.7.9 формы
    // `{id}` не захватываются (matchit 0.7 трактует их как обычные литеральные
    // сегменты), маршруты не совпадают и дашборд получает пустую 404 на всякое
    // действие над конкретным провайдером. Регресс: tests::provider_param_routes_use_axum07_syntax.
    axum::Router::new()
        .route("/api/status", axum::routing::get(status))
        .route("/api/health", axum::routing::get(health_check))
        .route(
            "/api/config",
            axum::routing::get(get_config).put(put_config),
        )
        .route("/api/config/reload", axum::routing::post(reload_config))
        .route("/api/providers", axum::routing::post(add_provider))
        .route(
            "/api/providers/:id",
            axum::routing::patch(patch_provider).delete(delete_provider),
        )
        .route(
            "/api/providers/:id/move",
            axum::routing::post(move_provider),
        )
        .route("/api/providers/:id/keys", axum::routing::post(add_keys))
        .route(
            "/api/providers/:id/keys/:key_id",
            axum::routing::delete(delete_key),
        )
        .route(
            "/api/providers/:id/keys/:key_id/reset",
            axum::routing::post(reset_key),
        )
        .route(
            "/api/providers/:id/keys/check",
            axum::routing::post(check_provider_keys),
        )
        .route(
            "/api/providers/:id/models/refresh",
            axum::routing::post(refresh_models),
        )
        .route(
            "/api/providers/:id/models/check",
            axum::routing::post(check_provider_models),
        )
        .route(
            "/api/providers/:id/models/check-all",
            axum::routing::post(check_all_provider_models),
        )
        .route(
            "/api/providers/:id/models/stability",
            axum::routing::post(stability_provider_model),
        )
        .route(
            "/api/providers/:id/test",
            axum::routing::post(test_provider),
        )
        .route(
            "/api/providers/:id/oauth/start",
            axum::routing::post(oauth_start),
        )
        .route(
            "/api/providers/:id/oauth/poll",
            axum::routing::post(oauth_poll),
        )
        .route("/api/providers/:id/oauth", axum::routing::get(oauth_status))
        .route(
            "/api/providers/:id/oauth/disconnect",
            axum::routing::post(oauth_disconnect),
        )
        .route("/api/presets", axum::routing::get(get_presets))
        .route("/api/presets/sync", axum::routing::post(sync_presets))
        .route("/api/relay/worker", axum::routing::get(relay_worker))
        .route("/api/relay/token", axum::routing::get(relay_token))
        .route("/api/relay/deploy", axum::routing::post(relay_deploy))
        .route("/api/relay/test", axum::routing::post(relay_test))
        .route("/api/relay/slots", axum::routing::get(relay_slots_list))
        .route(
            "/api/relay/slots/create",
            axum::routing::post(relay_slot_create),
        )
        .route(
            "/api/relay/slots/update",
            axum::routing::post(relay_slot_update),
        )
        .route(
            "/api/relay/slots/test",
            axum::routing::post(relay_slot_test),
        )
        .route(
            "/api/relay/slots/activate",
            axum::routing::post(relay_slot_activate),
        )
        .route(
            "/api/relay/slots/delete",
            axum::routing::post(relay_slot_delete),
        )
        .route("/api/events", axum::routing::get(get_events))
        .route("/api/metrics", axum::routing::get(get_metrics))
        .route("/api/usage", axum::routing::get(get_usage))
        .route(
            "/api/clients",
            axum::routing::get(list_clients).post(add_client),
        )
        .route(
            "/api/clients/:uid",
            axum::routing::patch(patch_client).delete(delete_client),
        )
        .route("/api/ui-error", axum::routing::post(report_ui_error))
        .route("/api/restart", axum::routing::post(restart))
        .route("/api/shutdown", axum::routing::post(shutdown))
        .route(
            "/api/drain",
            axum::routing::post(drain_start).get(drain_status),
        )
        .route("/api/drain/cancel", axum::routing::post(drain_cancel))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            log_admin_errors,
        ))
}

/// Миддлварь журнала отказов admin-API.
///
/// Без неё причины ошибок (`{ «error»: «…» }`) умирали бы только в HTTP-ответе:
/// дашборд показал тост и всё, журналы (`gateway.log`, вкладка событий) молчали.
/// `/api/events` исключён — это сам журнал: писать в журнал о чтении журнала —
/// бесконечный feedback-цикл.
pub(crate) async fn log_admin_errors(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = req.uri().path().to_owned();
    let method = req.method().to_string();
    let response = next.run(req).await;
    let status = response.status().as_u16();
    if status < 400 || path == "/api/events" {
        return response;
    }
    let (parts, body) = response.into_parts();
    // Тело ошибки маскируется в точке формирования (см. доку модуля); здесь
    // только ограничение размера: наш JSON ошибок короткий.
    let bytes = match axum::body::to_bytes(body, 4096).await {
        Ok(b) => b,
        Err(_) => axum::body::Bytes::new(),
    };
    let reason: String = String::from_utf8_lossy(&bytes)
        .trim()
        .chars()
        .take(300)
        .collect();
    state
        .events()
        .error(format!("{} {} → {}: {}", method, path, status, reason));
    // Отдаём клиенту ОРИГИНАЛЬНОЕ тело (не обрезанное): обрезка — только для журнала.
    Response::from_parts(parts, axum::body::Body::from(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use axum::response::IntoResponse;
    use cloud_routers_core::config::GatewayConfig;
    use tower::ServiceExt;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cr_gw_admin_{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// Регрессия 23.10.2026: параметризованные маршруты регистрировались в
    /// синтаксисе axum 0.8 (`/api/providers/{id}`) при закреплённой axum 0.7
    /// (Cargo.lock 0.7.9), где захват пишется как `:id`. В 0.7 `{id}` — обычный
    /// литеральный сегмент, маршруты не совпадали, и весь блок «провайдер +
    /// вложенные действия» дашборда (PATCH провайдера, добавление/удаление
    /// ключей, refresh моделей, проверка связи, OAuth) отдавал дефолтный 404
    /// с ПУСТЫМ телом — юзер видел «Не удалось сохранить: HTTP 404» на чекбоксе
    /// «через релей». Тест прогоняет PATCH и POST-ключи через полный роутер:
    /// если кто-то вернёт `{id}`, оба запроса упрутся в 404 и тест упадёт сразу.
    #[tokio::test]
    async fn provider_param_routes_use_axum07_syntax() {
        let dir = tmp("axum07params");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "mock".into(),
            name: "Mock".into(),
            base_url: "https://upstream.example/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "sk-1".into(),
                is_active: true,
                name: None,
            }],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");
        let app = crate::server::build(state);

        // PATCH провайдера — параметризованный маршрут блока (исторически
        // обнаружен на чекбоксе «через релей»; семантику привязки релея
        // проверяет PATCH-тест relay_id).
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::PATCH)
                    .uri("/api/providers/mock")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"Mock v2"}"#))
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(
            r.status(),
            StatusCode::OK,
            "PATCH /api/providers/:id обязан проходить (см. комментарий к тесту)"
        );
        let saved = cloud_routers_core::load_config(&dir);
        assert_eq!(
            saved.providers[0].name, "Mock v2",
            "PATCH обязан примениться в конфиге"
        );

        // POST ключей — второй параметризованный маршрут того же блока.
        let r2 = app
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/providers/mock/keys")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"keys":["sk-new-1"]}"#))
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(
            r2.status(),
            StatusCode::OK,
            "POST /api/providers/:id/keys обязан проходить"
        );
        let saved2 = cloud_routers_core::load_config(&dir);
        assert!(
            saved2.providers[0].keys.iter().any(|k| k.key == "sk-new-1"),
            "ключ обязан добавиться к провайдеру"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 23.10.26 — ключи с именами: новый формат `{name, secret}`, старый
    /// плоский список продолжает работать, нумерация продолжается от
    /// существующих ключей, дубликат секрета (с именем или без) не плодит
    /// запись и не перезаписывает имя существующего ключа.
    #[tokio::test]
    async fn add_keys_accepts_named_entries_and_legacy_plain_list() {
        let dir = tmp("keynames");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "mock".into(),
            name: "Mock".into(),
            base_url: "https://upstream.example/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "sk-existing".into(),
                is_active: true,
                name: None,
            }],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");
        let app = crate::server::build(state);

        // Новый и старый элементы вперемешку: объекты с именами, плоская
        // строка, объект с именем из одних пробелов.
        let body = "{\"keys\":[{\"name\":\"mihael2\",\"secret\":\"AQ.Ab8-1\"},\
                    {\"name\":\"  maredon3  \",\"secret\":\"AQ.Ab8-2\"},\
                    \"AQ.Ab8-3\",{\"name\":\"   \",\"secret\":\"AQ.Ab8-4\"}]}";
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/providers/mock/keys")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(
            r.status(),
            StatusCode::OK,
            "именованные и плоские ключи обязаны приниматься"
        );
        let saved = cloud_routers_core::load_config(&dir);
        let keys = &saved.providers[0].keys;
        assert_eq!(keys.len(), 5, "существующий + 4 добавленных");
        let by_secret = |s: &str| keys.iter().find(|k| k.key == s).expect("key");
        assert_eq!(by_secret("AQ.Ab8-1").name.as_deref(), Some("mihael2"));
        assert_eq!(
            by_secret("AQ.Ab8-2").name.as_deref(),
            Some("maredon3"),
            "имя обрезается"
        );
        assert_eq!(
            by_secret("AQ.Ab8-3").name,
            None,
            "плоская строка — без имени"
        );
        assert_eq!(
            by_secret("AQ.Ab8-4").name,
            None,
            "пустое имя схлопывается в None"
        );
        // Нумерация продолжается от существующих ключей.
        assert_eq!(by_secret("AQ.Ab8-1").id, "k2");
        assert_eq!(by_secret("AQ.Ab8-4").id, "k5");

        // Дубликат секрета с новым именем не плодит запись и не меняет имя.
        let dup = app
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/providers/mock/keys")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"keys":[{"name":"again","secret":"AQ.Ab8-1"}]}"#,
                    ))
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(
            dup.status(),
            StatusCode::BAD_REQUEST,
            "все переданные уже добавлены"
        );
        let saved2 = cloud_routers_core::load_config(&dir);
        assert_eq!(saved2.providers[0].keys.len(), 5, "дубликат не добавлен");
        assert_eq!(
            saved2.providers[0]
                .keys
                .iter()
                .find(|k| k.key == "AQ.Ab8-1")
                .and_then(|k| k.name.as_deref()),
            Some("mihael2"),
            "имя существующего ключа не перезаписывается дубликатом"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 23.10.26 — имена ключей доходят до дашборда через /api/config, а секреты
    /// по-прежнему только в масках.
    #[tokio::test]
    async fn provider_config_dto_exposes_key_names_without_secrets() {
        let dir = tmp("keydto");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        // Слот обязателен: save валидирует dangling-привязку и без него
        // отклонил бы конфиг.
        cfg.relays.push(cloud_routers_core::config::RelaySlot {
            id: "vercel".into(),
            kind: "vercel".into(),
            url: Some("https://v.vercel.app".into()),
            ..Default::default()
        });
        cfg.providers.push(ProviderConfig {
            id: "google".into(),
            name: "Google".into(),
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            relay_id: Some("vercel".into()),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "AQ.Ab8RN6-secret-value".into(),
                is_active: true,
                name: Some("mihael2".into()),
            }],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");
        let resp = {
            let app = crate::server::build(state);
            app.oneshot(
                Request::builder()
                    .uri("/api/config")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("response")
        };
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(
            v["providers"][0]["keys"][0]["name"], "mihael2",
            "имя ключа обязано дойти до дашборда: {v}"
        );
        assert!(
            v["providers"][0]["keys"][0]["masked"].is_string(),
            "маска обязана быть"
        );
        assert_eq!(
            v["providers"][0]["relay_id"], "vercel",
            "привязка релея доходит до дашборда (селект в карточке рисует её)"
        );
        assert_eq!(
            v["providers"][0]["key_check"], "gemini",
            "род проверки доходит до дашборда (кнопка не дублирует эвристику по host'у)"
        );
        let text = serde_json::to_string(&v).expect("text");
        assert!(
            !text.contains("AQ.Ab8RN6-secret-value"),
            "живой секрет не имеет права утекать в /api/config:\n{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_auth_dto_serializes_oauth_kind_for_dashboard() {
        let dto = ProviderAuthDto::OAuth {
            session_id: "s1".into(),
            session_present: true,
            method: None,
            email: None,
            expires_at_unix: 0,
            refreshable: false,
        };
        let v = serde_json::to_value(&dto).expect("json");
        // Дашборд проверяет `p.auth.kind === 'o_auth'`: строка обязана совпадать.
        assert_eq!(v["kind"], "o_auth", "{v}");
        let dto = ProviderAuthDto::ApiKeys;
        assert_eq!(
            serde_json::to_value(&dto).expect("json")["kind"],
            "api_keys"
        );
    }

    #[tokio::test]
    async fn get_config_masks_keys_and_exposes_paths() {
        let dir = tmp("mask");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk_supersecretvalue123".into(),
                is_active: true,
                name: None,
            }],
            models: vec![cloud_routers_core::DiscoveredModel {
                id: "m1".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = get_config(State(state)).await;
        assert_eq!(r.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let text = String::from_utf8_lossy(&bytes);
        let secret = "gsk_supersecretvalue123";
        assert!(!text.contains(secret), "секрет утек в /api/config:\n{text}");
        // Маска обязана оставаться узнаваемой: без префикса пользователь не
        // отличит свои ключи друг от друга.
        assert!(
            text.contains(&format!("{}********{}", &secret[..6], secret.len())),
            "ожидалась маска с префиксом и длиной:\n{text}"
        );
        assert!(
            text.contains("config_path"),
            "путь к конфигу должен быть виден"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// SSOT квот: снимок в `KeyRotation.quota` ядра сразу виден в
    /// `GET /api/config` (per-key `quota`), а у TokenHarbor есть статус серии
    /// `quota_check`; ключ без снимка отдаёт `quota: null`.
    #[tokio::test]
    async fn get_config_exposes_tokenharbor_quota_snapshots_and_status() {
        let dir = tmp("th_quota_ssot");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "th".into(),
            name: "TokenHarbor".into(),
            base_url: "https://tokenharbor.ai/v1".into(),
            keys: vec![
                AccountKey {
                    uid: "uid-1".into(),
                    id: "k1".into(),
                    key: "sk-th-secret1".into(),
                    is_active: true,
                    name: None,
                },
                AccountKey {
                    uid: "uid-2".into(),
                    id: "k2".into(),
                    key: "sk-th-secret2".into(),
                    is_active: true,
                    name: None,
                },
            ],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");
        let observed =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_790_000_000);
        let reset = observed + std::time::Duration::from_secs(86_400);
        state.rotation().record_key_quota(
            "th",
            "uid-1",
            cloud_routers_core::keys::KeyQuotaSnapshot {
                reset_at: Some(reset),
                exhausted: false,
                models_enabled: true,
                used_pct: Some(12),
                observed_at: observed,
            },
        );
        let r = get_config(State(state)).await;
        assert_eq!(r.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let p = &v["providers"][0];
        assert_eq!(p["key_check"], "tokenharbor");
        let k1 = &p["keys"][0];
        assert_eq!(k1["uid"], "uid-1");
        assert_eq!(k1["quota"]["used_pct"], 12);
        assert_eq!(k1["quota"]["exhausted"], false);
        assert_eq!(k1["quota"]["models_enabled"], true);
        assert!(
            chrono::DateTime::parse_from_rfc3339(
                k1["quota"]["observed_at"].as_str().expect("observed_at")
            )
            .is_ok(),
            "observed_at — RFC3339: {}",
            k1["quota"]["observed_at"]
        );
        assert!(
            chrono::DateTime::parse_from_rfc3339(
                k1["quota"]["reset_at"].as_str().expect("reset_at")
            )
            .is_ok(),
            "reset_at — RFC3339: {}",
            k1["quota"]["reset_at"]
        );
        let k2 = &p["keys"][1];
        assert!(k2["quota"].is_null(), "без снимка quota = null: {}", k2["quota"]);
        let qc = &p["quota_check"];
        assert_eq!(qc["running"], false);
        assert_eq!(qc["done"], 0);
        assert_eq!(qc["total"], 0);
        let text = v.to_string();
        assert!(!text.contains("sk-th-secret1"), "секрет не утёк: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn put_config_rejects_non_loopback_host() {
        // Шлюз отдаёт ключи провайдеров без авторизации — слушать извне нельзя.
        let dir = tmp("host");
        let state = AppState::new(&dir).expect("state");
        let r = put_config(
            State(state),
            Json(ConfigPatch {
                host: Some("0.0.0.0".into()),
                ..Default::default()
            }),
        )
        .await;
        assert!(r.is_err(), "0.0.0.0 должен быть отвергнут");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn put_config_rejects_zero_port() {
        let dir = tmp("port0");
        let state = AppState::new(&dir).expect("state");
        let r = put_config(
            State(state),
            Json(ConfigPatch {
                port: Some(0),
                ..Default::default()
            }),
        )
        .await;
        assert!(r.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn put_config_rejects_bad_presets_url() {
        let dir = tmp("presetsurl");
        let state = AppState::new(&dir).expect("state");
        let r = put_config(
            State(state),
            Json(ConfigPatch {
                presets_sources: Some(vec!["ftp://x".into()]),
                ..Default::default()
            }),
        )
        .await;
        assert!(r.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn put_config_rejects_relay_url_without_scheme() {
        // Кейс 22.10.2026: релей «my-relay.vercel.app» сохранялся как настроенный
        // и ломал каждый запрос каталога «builder error». Сохранение обязано
        // отказать с понятной причиной — негодный релей не должен попасть
        // в конфиг и, значит, не может повредить sync/маршрутизацию.
        let dir = tmp("relayurl");
        let state = AppState::new(&dir).expect("state");
        let r = put_config(
            State(state.clone()),
            Json(ConfigPatch {
                vercel_relay_url: Some("my-relay.vercel.app".into()),
                ..Default::default()
            }),
        )
        .await;
        assert!(r.is_err(), "без http(s):// сохранение обязано упасть");
        // Значение не должно просочиться в конфиг после отказа.
        assert_eq!(state.config().vercel_relay_url, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn put_config_accepts_sources_list_and_resets_on_empty() {
        let dir = tmp("presetssrc");
        let state = AppState::new(&dir).expect("state");

        let patch = Json(ConfigPatch {
            presets_sources: Some(vec![
                "https://example.com/a.json ".into(),
                "https://example.com/a.json".into(),
            ]),
            ..Default::default()
        });
        let _ = put_config(State(state.clone()), patch)
            .await
            .expect("принять список");
        assert_eq!(
            cloud_routers_core::load_config(&dir).presets_sources,
            vec!["https://example.com/a.json".to_string()],
            "пробелы обрезаются, дубликаты схлопываются"
        );

        let patch = Json(ConfigPatch {
            presets_sources: Some(vec![]),
            ..Default::default()
        });
        let _ = put_config(State(state.clone()), patch)
            .await
            .expect("сброс к дефолтам");
        let cfg = cloud_routers_core::load_config(&dir);
        assert!(cfg.presets_sources.is_empty());
        assert_eq!(
            cfg.effective_presets_sources()[0],
            cloud_routers_core::presets::sources::MODELS_DEV_API
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ручной путь: пользователь разворачивает воркер сам и обязан вписать
    /// секрет в переменные окружения Vercel. Значит `ConfigPatch` обязан его
    /// принимать, а пустая строка — честно сбрасывать в `None` (воркер
    /// сравнивает заголовок с env посимвольно: «заданный» пустой секрет
    /// отвергал бы каждый запрос с 401, и UI показывал бы «задан»).
    #[tokio::test]
    async fn put_config_accepts_and_clears_relay_token() {
        let dir = tmp("relaytoken");
        let state = AppState::new(&dir).expect("state");

        let _ = put_config(
            State(state.clone()),
            Json(ConfigPatch {
                vercel_relay_token: Some("  my-secret  ".into()),
                ..Default::default()
            }),
        )
        .await
        .expect("принять секрет");
        assert_eq!(
            cloud_routers_core::load_config(&dir)
                .relay_token()
                .as_deref(),
            Some("my-secret"),
            "секрет должен сохраниться без краёв пробелов"
        );

        let _ = put_config(
            State(state.clone()),
            Json(ConfigPatch {
                vercel_relay_token: Some("   ".into()),
                ..Default::default()
            }),
        )
        .await
        .expect("сброс секрета");
        assert_eq!(
            cloud_routers_core::load_config(&dir).relay_token(),
            None,
            "пустая строка — это сброс, а не «секрет из пробелов»"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Секрет релея НЕ должен утекать через `GET /api/config`: дашборд
    /// открыт по HTTP без авторизации, а правило модуля — маскировать секреты.
    /// Отдельный обработчик `GET /api/relay/token` существует именно поэтому.
    #[tokio::test]
    async fn get_config_never_exposes_relay_token_value() {
        let dir = tmp("relaymask");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.vercel_relay_token = Some("super_secret_relay_token_value".into());
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = get_config(State(state)).await;
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("super_secret_relay_token_value"),
            "секрет релея утек в /api/config:\n{text}"
        );
        assert!(
            text.contains("\"vercel_relay_token_set\":true"),
            "пользователь должен видеть, что секрет задан"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Обратная сторона: разворачивая руками, пользователь обязан увидеть
    /// секрет — иначе воркер останется без `RELAY_TOKEN` и будет отдавать 503.
    /// Эндпоинт создаёт секрет при первом обращении и отдаёт его.
    #[tokio::test]
    async fn relay_token_endpoint_creates_and_returns_secret() {
        let dir = tmp("relaytokenep");
        let state = AppState::new(&dir).expect("state");
        assert!(state.config().relay_token().is_none());

        let r = relay_token(State(state)).await.expect("секрет выдаётся");
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let token = v["token"].as_str().expect("token");
        assert_eq!(token.len(), 64, "ожидался 64 hex-символа: {}", token);
        assert_eq!(
            cloud_routers_core::load_config(&dir)
                .relay_token()
                .as_deref(),
            Some(token),
            "выданный секрет обязан сохраниться, а не жить только в ответе"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Активация слота обязана переключить путь доставки: геттер
    /// `relay_url()` читает АКТИВНЫЙ слот, а не legacy/первый попавшийся.
    /// Это контракта панели: кнопка «Сделать активным» реально переключает,
    /// а не только красит карточку.
    #[tokio::test]
    async fn relay_slot_activate_switches_active_relay() {
        let dir = tmp("slots_activate");
        let state = AppState::new(&dir).expect("state");
        state
            .update_config(|c| {
                c.relays.push(cloud_routers_core::config::RelaySlot {
                    id: "vercel".into(),
                    kind: "vercel".into(),
                    url: Some("https://vercel-relay.vercel.app".into()),
                    ..Default::default()
                });
                c.relays.push(cloud_routers_core::config::RelaySlot {
                    id: "cloudflare".into(),
                    kind: "cloudflare".into(),
                    url: Some("https://cf-relay.workers.dev".into()),
                    ..Default::default()
                });
                c.active_relay = Some("vercel".into());
                Ok(())
            })
            .expect("seed");

        let r = relay_slot_activate(
            State(state.clone()),
            Json(RelaySlotIdBody {
                id: "cloudflare".into(),
            }),
        )
        .await
        .expect("activate ok");
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["active"], "cloudflare");

        assert_eq!(
            state.config().relay_url().as_deref(),
            Some("https://cf-relay.workers.dev"),
            "после активации доставка идёт через активированный слот"
        );
        assert_eq!(
            cloud_routers_core::load_config(&dir)
                .active_relay
                .as_deref(),
            Some("cloudflare"),
            "активация обязана пережить перезапуск шлюза"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Активация неизвестного слота — 404 (и middleware это событие
    /// свалится в журнал отказов), конфиг не трогается.
    #[tokio::test]
    async fn relay_slot_activate_unknown_id_is_404() {
        let dir = tmp("slots_unknown");
        let state = AppState::new(&dir).expect("state");
        let r = relay_slot_activate(
            State(state.clone()),
            Json(RelaySlotIdBody { id: "nope".into() }),
        )
        .await
        .expect_err("must be 404");
        assert_eq!(r.into_response().status(), StatusCode::NOT_FOUND);
        assert!(
            state.config().active_relay.is_none(),
            "неудачная активация не должна менять конфиг"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Удаление активного слота снимает его с активного пути: доставка
    /// честно пуста, а не указывает на несуществующий релей.
    #[tokio::test]
    async fn relay_slot_delete_removes_and_deactivates() {
        let dir = tmp("slots_delete");
        let state = AppState::new(&dir).expect("state");
        state
            .update_config(|c| {
                c.relays.push(cloud_routers_core::config::RelaySlot {
                    id: "cloudflare".into(),
                    kind: "cloudflare".into(),
                    url: Some("https://cf-relay.workers.dev".into()),
                    ..Default::default()
                });
                c.active_relay = Some("cloudflare".into());
                Ok(())
            })
            .expect("seed");

        let _ = relay_slot_delete(
            State(state.clone()),
            Json(RelaySlotIdBody {
                id: "cloudflare".into(),
            }),
        )
        .await
        .expect("delete ok");

        let cfg = state.config();
        assert!(cfg.relays.is_empty(), "слот должен быть удалён");
        assert!(
            cfg.active_relay.is_none(),
            "активный указатель обязан был сняться"
        );
        assert_eq!(
            cfg.relay_url(),
            None,
            "удалённый слот больше не обслуживает доставку (а legacy без URL — тем более)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Удаление слота отвязывает привязанных провайдеров (27.10.2026, релей на
    /// провайдера): dangling `relay_id` падал бы конфигурационной ошибкой на
    /// каждом их запросе, а валидатор ругался бы на состояние, созданное самим
    /// шлюзом. Отвязка попадает в журнал с именами провайдеров — не молчаливо.
    #[tokio::test]
    async fn relay_slot_delete_unbinds_bound_providers() {
        let dir = tmp("slots_unbind");
        let state = AppState::new(&dir).expect("state");
        state
            .update_config(|c| {
                c.relays.push(cloud_routers_core::config::RelaySlot {
                    id: "vercel".into(),
                    kind: "vercel".into(),
                    url: Some("https://v.vercel.app".into()),
                    ..Default::default()
                });
                c.providers.push(ProviderConfig {
                    id: "groq".into(),
                    name: "Groq".into(),
                    base_url: "https://api.groq.com/openai/v1".into(),
                    relay_id: Some("vercel".into()),
                    ..Default::default()
                });
                c.providers.push(ProviderConfig {
                    id: "plain".into(),
                    name: "Plain".into(),
                    base_url: "https://a.dev".into(),
                    relay_id: None,
                    ..Default::default()
                });
                Ok(())
            })
            .expect("seed");

        let _ = relay_slot_delete(
            State(state.clone()),
            Json(RelaySlotIdBody {
                id: "vercel".into(),
            }),
        )
        .await
        .expect("delete ok");

        let cfg = state.config();
        assert_eq!(
            cfg.providers[0].relay_id, None,
            "привязанный провайдер обязан отвязаться"
        );
        assert_eq!(cfg.providers[1].relay_id, None, "непривязанный не меняется");

        let events = state.events().since(0);
        assert!(
            events
                .iter()
                .any(|e| e.message.contains("groq") && e.message.contains("напрямую")),
            "журнал обязан назвать отвязанных провайдеров: {:?}",
            events.iter().map(|e| e.message.clone()).collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Привязка релея PATCH'ем — три формы, которые шлёт селект дашборда:
    /// id слота сохраняется, несуществующий слот — 400 с его именем,
    /// `null` снимает привязку («напрямую»).
    #[tokio::test]
    async fn patch_provider_relay_id_validates_slot() {
        let dir = tmp("patchrelay");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.relays.push(cloud_routers_core::config::RelaySlot {
            id: "vercel".into(),
            kind: "vercel".into(),
            url: Some("https://v.vercel.app".into()),
            ..Default::default()
        });
        cfg.providers.push(ProviderConfig {
            id: "mock".into(),
            name: "Mock".into(),
            base_url: "https://upstream.example/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "sk-1".into(),
                is_active: true,
                name: None,
            }],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        // 1. Валидный слот сохраняется в конфиге.
        let app = crate::server::build(state.clone());
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::PATCH)
                    .uri("/api/providers/mock")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"relay_id":"vercel"}"#))
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(
            r.status(),
            StatusCode::OK,
            "валидный слот обязан примениться"
        );
        assert_eq!(
            cloud_routers_core::load_config(&dir).providers[0]
                .relay_id
                .as_deref(),
            Some("vercel")
        );

        // 2. Несуществующий слот — 400 с его именем (слоты редактируются в той
        //    же вкладке, рука дёргается легко).
        let app = crate::server::build(state.clone());
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::PATCH)
                    .uri("/api/providers/mock")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"relay_id":"ghost"}"#))
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "dangling-привязка обязана отклоняться"
        );
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(
            text.contains("ghost"),
            "ошибка обязана назвать слот: {text}"
        );
        assert_eq!(
            cloud_routers_core::load_config(&dir).providers[0]
                .relay_id
                .as_deref(),
            Some("vercel"),
            "отклонённый PATCH не должен менять прежнюю привязку"
        );

        // 3. `null` — снять привязку, провайдер идёт напрямую.
        let app = crate::server::build(state);
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::PATCH)
                    .uri("/api/providers/mock")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"relay_id":null}"#))
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(r.status(), StatusCode::OK, "null обязан снять привязку");
        assert_eq!(
            cloud_routers_core::load_config(&dir).providers[0].relay_id,
            None,
            "привязка снята — маршрут напрямую"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// E4: смена релея — смена канала. CDN-блок (свойство выхода) и карантин
    /// участников снимаются, потому что к новому каналу отношения не имеют;
    /// лимит ключа — свойство провайдера и остаётся.
    #[tokio::test]
    async fn relay_change_clears_cdn_block_and_member_quarantine() {
        use cloud_routers_core::keys::FailureKind;
        use cloud_routers_core::member_health::MemberFailure;

        let dir = tmp("relayclears");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.relays.push(cloud_routers_core::config::RelaySlot {
            id: "vercel".into(),
            kind: "vercel".into(),
            url: Some("https://v.vercel.app".into()),
            ..Default::default()
        });
        cfg.providers.push(ProviderConfig {
            id: "mock".into(),
            name: "Mock".into(),
            base_url: "https://upstream.example/v1".into(),
            keys: vec![
                AccountKey {
                    uid: "uid-k1".into(),
                    id: "k1".into(),
                    key: "sk-1".into(),
                    is_active: true,
                    name: None,
                },
                AccountKey {
                    uid: "uid-k2".into(),
                    id: "k2".into(),
                    key: "sk-2".into(),
                    is_active: true,
                    name: None,
                },
            ],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        // Старый канал: один ключ за CDN, второй — за лимит; участник в карантине.
        state
            .rotation()
            .mark_failure("mock", "k1", FailureKind::CdnBlocked, None);
        state
            .rotation()
            .mark_failure("mock", "k2", FailureKind::KeyRateLimit, None);
        state
            .member_health()
            .mark_failure("mock", "m1", MemberFailure::ModelUnavailable);

        let app = crate::server::build(state.clone());
        let r = app
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::PATCH)
                    .uri("/api/providers/mock")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"relay_id":"vercel"}"#))
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(r.status(), StatusCode::OK);

        assert!(
            state.rotation().is_available("mock", "k1"),
            "CDN-блок снят: он про старый выход"
        );
        assert!(
            !state.rotation().is_available("mock", "k2"),
            "лимит ключа не про канал — остаётся"
        );
        assert!(
            state.member_health().cooling("mock", "m1").is_none(),
            "карантин участника снят на новом канале"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// E4: добавление ключа — новая ёмкость. Карантин участника («ключи
    /// исчерпаны»/модель недоступна на старом ключе) и CDN-блоки старых ключей
    /// обесценились; лимит живого ключа остаётся.
    #[tokio::test]
    async fn adding_a_key_clears_cdn_block_and_member_quarantine() {
        use cloud_routers_core::keys::FailureKind;
        use cloud_routers_core::member_health::MemberFailure;

        let dir = tmp("addclears");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "mock".into(),
            name: "Mock".into(),
            base_url: "https://upstream.example/v1".into(),
            keys: vec![
                AccountKey {
                    uid: "uid-k1".into(),
                    id: "k1".into(),
                    key: "sk-1".into(),
                    is_active: true,
                    name: None,
                },
                AccountKey {
                    uid: "uid-k2".into(),
                    id: "k2".into(),
                    key: "sk-2".into(),
                    is_active: true,
                    name: None,
                },
            ],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        state
            .rotation()
            .mark_failure("mock", "k1", FailureKind::CdnBlocked, None);
        state
            .rotation()
            .mark_failure("mock", "k2", FailureKind::KeyRateLimit, None);
        state
            .member_health()
            .mark_failure("mock", "m1", MemberFailure::KeysExhausted);

        let r = add_keys(
            State(state.clone()),
            Path("mock".into()),
            Json(NewKeys {
                keys: vec![KeySpec::Plain("sk-new".into())],
            }),
        )
        .await
        .expect("add");
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["added"], 1, "{v}");

        assert!(
            state.rotation().is_available("mock", "k1"),
            "CDN-блок старого ключа снят"
        );
        assert!(
            !state.rotation().is_available("mock", "k2"),
            "лимит другого ключа остался"
        );
        assert!(
            state.member_health().cooling("mock", "m1").is_none(),
            "карантин участника снят: ёмкости стало больше"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Активный слот — релей по умолчанию: новый провайдер получает его
    /// привязкой, иначе после создания пользователь менял бы «напрямую» на
    /// релей вручную у каждого нового провайдера. Без активного слота —
    /// честная привязка «напрямую».
    #[tokio::test]
    async fn add_provider_inherits_default_relay() {
        let dir = tmp("addrelay");
        let state = AppState::new(&dir).expect("state");
        state
            .update_config(|c| {
                c.relays.push(cloud_routers_core::config::RelaySlot {
                    id: "vercel".into(),
                    kind: "vercel".into(),
                    url: Some("https://v.vercel.app".into()),
                    ..Default::default()
                });
                c.active_relay = Some("vercel".into());
                Ok(())
            })
            .expect("seed");
        let r = add_provider(
            State(state.clone()),
            Json(NewProvider {
                preset_id: Some("groq".into()),
                keys: vec![KeySpec::Plain("gsk-1".into())],
                ..Default::default()
            }),
        )
        .await
        .expect("add");
        let _ = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(
            state
                .config()
                .provider("groq")
                .and_then(|p| p.relay_id.clone())
                .as_deref(),
            Some("vercel"),
            "новый провайдер наследует релей по умолчанию"
        );

        let dir2 = tmp("addnorelay");
        let state2 = AppState::new(&dir2).expect("state");
        let r2 = add_provider(
            State(state2.clone()),
            Json(NewProvider {
                preset_id: Some("groq".into()),
                keys: vec![KeySpec::Plain("gsk-1".into())],
                ..Default::default()
            }),
        )
        .await
        .expect("add");
        let _ = axum::body::to_bytes(r2.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(
            state2
                .config()
                .provider("groq")
                .and_then(|p| p.relay_id.clone()),
            None,
            "без релея по умолчанию новый провайдер идёт напрямую"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[tokio::test]
    async fn add_provider_takes_name_and_base_url_from_preset() {
        let dir = tmp("addpreset");
        let state = AppState::new(&dir).expect("state");
        let r = add_provider(
            State(state),
            Json(NewProvider {
                preset_id: Some("groq".into()),
                keys: vec![KeySpec::Plain("gsk-1".into())],
                ..Default::default()
            }),
        )
        .await
        .expect("add");
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["id"], "groq");
        assert_eq!(v["base_url"], "https://api.groq.com/openai/v1");
        assert_eq!(
            v["models_count"], 0,
            "модели появляются только после реального опроса"
        );
        assert_eq!(v["keys"].as_array().expect("keys").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn add_provider_does_not_seed_models_from_hint() {
        // Подсказки каталога не должны становиться «моделями провайдера»:
        // список моделей означает «апстрим это отдал».
        let dir = tmp("hint");
        let state = AppState::new(&dir).expect("state");
        let r = add_provider(
            State(state),
            Json(NewProvider {
                preset_id: Some("groq".into()),
                ..Default::default()
            }),
        )
        .await
        .expect("add");
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["models_count"], 0);
        assert_eq!(v["routable"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn add_provider_allocates_unique_id_on_collision() {
        // Второй провайдер того же сервиса получает суффикс, а не перезатирает
        // первый: два разных аккаунта у одного сервиса — штатная ситуация.
        let dir = tmp("collide");
        let first = add_provider(
            State(AppState::new(&dir).expect("state")),
            Json(NewProvider {
                preset_id: Some("groq".into()),
                keys: vec![KeySpec::Plain("gsk-1".into())],
                ..Default::default()
            }),
        )
        .await
        .expect("first add");
        let b1 = axum::body::to_bytes(first.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v1: serde_json::Value = serde_json::from_slice(&b1).expect("json");
        assert_eq!(v1["id"], "groq");

        let second = add_provider(
            State(AppState::new(&dir).expect("state")),
            Json(NewProvider {
                preset_id: Some("groq".into()),
                keys: vec![KeySpec::Plain("gsk-2".into())],
                ..Default::default()
            }),
        )
        .await
        .expect("second add");
        let b2 = axum::body::to_bytes(second.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v2: serde_json::Value = serde_json::from_slice(&b2).expect("json");
        assert_eq!(v2["id"], "groq-2", "уникальность id обязана соблюдаться");

        // Первый провайдер не пострадал.
        let config = core_store::load(&dir);
        assert_eq!(config.providers.len(), 2);
        assert_eq!(config.providers[0].keys[0].key, "gsk-1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn add_provider_rejects_unknown_preset() {
        let dir = tmp("badpreset");
        let state = AppState::new(&dir).expect("state");
        let r = add_provider(
            State(state),
            Json(NewProvider {
                preset_id: Some("no-such-provider".into()),
                ..Default::default()
            }),
        )
        .await;
        assert!(r.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn patch_provider_clears_models_when_base_url_changes() {
        let dir = tmp("clear");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk-1".into(),
                is_active: true,
                name: None,
            }],
            models: vec![cloud_routers_core::DiscoveredModel {
                id: "old-model".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = patch_provider(
            State(state),
            Path("groq".to_string()),
            Json(ProviderPatch {
                base_url: Some("https://other.dev/v1".into()),
                ..Default::default()
            }),
        )
        .await
        .expect("patch");
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(
            v["models_count"], 0,
            "смена апстрима обесценивает список моделей"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn patch_provider_keeps_keys_untouched() {
        // Дашборд не знает секретов (видит маски) — сохранение без поля keys
        // обязано сохранить ключи, иначе любой save стирал бы авторизацию.
        let dir = tmp("keepkeys");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk-secret".into(),
                is_active: true,
                name: None,
            }],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = patch_provider(
            State(state),
            Path("groq".to_string()),
            Json(ProviderPatch {
                name: Some("Groq (мой)".into()),
                ..Default::default()
            }),
        )
        .await
        .expect("patch");
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["name"], "Groq (мой)");
        assert_eq!(v["keys"].as_array().expect("keys").len(), 1);
        assert_eq!(
            core_store::load(&dir).providers[0].keys[0].key,
            "gsk-secret"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn patch_provider_visible_models_roundtrip() {
        // Отбор моделей чата: PATCH сохраняет нормализованный allowlist, DTO
        // отдаёт его дашборду, PATCH без поля выбор не затирает.
        let dir = tmp("visible");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk-1".into(),
                is_active: true,
                name: None,
            }],
            models: vec![
                cloud_routers_core::DiscoveredModel {
                    id: "m1".into(),
                    ..Default::default()
                },
                cloud_routers_core::DiscoveredModel {
                    id: "m2".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = patch_provider(
            State(state),
            Path("groq".to_string()),
            Json(ProviderPatch {
                visible_models: Some(vec![" m1 ".into(), String::new(), "m1".into()]),
                ..Default::default()
            }),
        )
        .await
        .expect("patch");
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(
            v["visible_models"],
            serde_json::json!(["m1"]),
            "trim, пустые отброшены, дубликаты схлопнуты"
        );
        assert_eq!(
            core_store::load(&dir).providers[0].visible_models,
            vec!["m1".to_string()]
        );

        // PATCH без поля visible_models — «не трогать»: выбор сохраняется.
        let state2 = AppState::new(&dir).expect("state2");
        let r2 = patch_provider(
            State(state2),
            Path("groq".to_string()),
            Json(ProviderPatch {
                name: Some("Groq (мой)".into()),
                ..Default::default()
            }),
        )
        .await
        .expect("patch2");
        let bytes2 = axum::body::to_bytes(r2.into_response().into_body(), usize::MAX)
            .await
            .expect("body2");
        let v2: serde_json::Value = serde_json::from_slice(&bytes2).expect("json2");
        assert_eq!(
            v2["visible_models"],
            serde_json::json!(["m1"]),
            "без поля список не меняется"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn patch_provider_clears_visible_models_on_base_url_change() {
        // Тот же корень, что у очистки models при смене апстрима: выбор «что
        // показывать в чате» относился к прежнему базовому URL.
        let dir = tmp("visibleurl");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk-1".into(),
                is_active: true,
                name: None,
            }],
            models: vec![cloud_routers_core::DiscoveredModel {
                id: "old-model".into(),
                ..Default::default()
            }],
            visible_models: vec!["old-model".into()],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = patch_provider(
            State(state),
            Path("groq".to_string()),
            Json(ProviderPatch {
                base_url: Some("https://other.dev/v1".into()),
                ..Default::default()
            }),
        )
        .await
        .expect("patch");
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(
            v["visible_models"].as_array().expect("visible").len(),
            0,
            "смена апстрима стирает выбор"
        );
        assert!(core_store::load(&dir).providers[0]
            .visible_models
            .is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_auth_kind_accepts_none_and_rejects_typos() {
        use cloud_routers_core::protocol::ProviderAuth;
        assert_eq!(
            parse_auth_kind(None).expect("default"),
            ProviderAuth::ApiKeys
        );
        assert_eq!(
            parse_auth_kind(Some(" api_keys ")).expect("api"),
            ProviderAuth::ApiKeys
        );
        assert_eq!(
            parse_auth_kind(Some("NONE")).expect("none"),
            ProviderAuth::None
        );
        assert_eq!(
            parse_auth_kind(Some("keyless")).expect("keyless"),
            ProviderAuth::None
        );
        assert!(
            parse_auth_kind(Some("noen")).is_err(),
            "опечатка не должна молча превращаться в api_keys"
        );
    }

    #[tokio::test]
    async fn add_provider_keyless_accepts_zero_keys() {
        let dir = tmp("keyless");
        let state = AppState::new(&dir).expect("state");
        let r = add_provider(
            State(state.clone()),
            Json(NewProvider {
                id: Some("ovh".into()),
                name: Some("OVH AI Endpoints".into()),
                base_url: Some("https://oai.endpoints.kepler.ai.cloud.ovh.net/v1".into()),
                auth_kind: Some("none".into()),
                ..Default::default()
            }),
        )
        .await
        .expect("add keyless provider");
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["auth"]["kind"], "none", "{v}");
        assert_eq!(v["keys"].as_array().expect("keys").len(), 0);
        assert_eq!(v["routable"], false, "без моделей маршрутизировать нечего");

        // Модель «обнаружена» — публичный провайдер обязан стать routable
        // без единого ключа.
        state
            .update_config(|c| {
                let p = c
                    .provider_mut("ovh")
                    .ok_or_else(|| "ovh пропал".to_string())?;
                p.models.push(cloud_routers_core::DiscoveredModel {
                    id: "DeepSeek-V4.1-Flash-1017".into(),
                    ..Default::default()
                });
                Ok(())
            })
            .expect("update");
        assert!(
            state.config().provider("ovh").expect("ovh").is_routable(),
            "публичный провайдер с моделью маршрутизируется без ключей"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Каталог с единственным публичным пресетом — так он и приходит в бою
    /// (`presets_cache.json` после sync), и только он несёт флаг `keyless`.
    ///
    /// Встроенный каталог намеренно не трогаем: `ovhcloud` в нём нет, а подмена
    /// встроенного файла ради теста проверила бы не то, что работает у юзера.
    fn seed_keyless_preset_catalog(dir: &std::path::Path) {
        std::fs::create_dir_all(dir).expect("mkdir");
        let catalog = serde_json::json!({
            "version": 1,
            "updated_at": "2026-12-08",
            "providers": [{
                "id": "ovhcloud",
                "name": "OVHcloud AI Endpoints",
                "default_base_url": "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1",
                "keyless": true
            }]
        });
        std::fs::write(
            cloud_routers_core::store::presets_cache_path(dir),
            serde_json::to_string(&catalog).expect("json"),
        )
        .expect("cache");
    }

    #[tokio::test]
    async fn add_provider_from_keyless_preset_needs_no_key() {
        // Баг 08.12.2026: dai, добавленный из UI, создавался `api_keys` с нулём
        // ключей и молча не маршрутизировался. Флаг каталога обязан дать `none`.
        let dir = tmp("presetkeyless");
        seed_keyless_preset_catalog(&dir);
        let state = AppState::new(&dir).expect("state");
        let r = add_provider(
            State(state),
            Json(NewProvider {
                preset_id: Some("ovhcloud".into()),
                ..Default::default()
            }),
        )
        .await
        .expect("add");
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["auth"]["kind"], "none", "{v}");
        assert_eq!(v["keys"].as_array().expect("keys").len(), 0);
        assert_eq!(v["id"], "ovhcloud");
        assert_eq!(
            v["base_url"], "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1",
            "пресет по-прежнему даёт адрес"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn explicit_auth_kind_or_keys_win_over_keyless_preset() {
        // Подсказка пресета — дефолт, а не диктат: и явный режим, и присланные
        // ключи оставляют провайдера с ключами (иначе запрос с ключом падал бы
        // 400 «уберите keys», хотя пользователь выбрал ключи осознанно).
        let dir = tmp("presetkeylessvs");
        seed_keyless_preset_catalog(&dir);
        let state = AppState::new(&dir).expect("state");

        let with_key = add_provider(
            State(state.clone()),
            Json(NewProvider {
                preset_id: Some("ovhcloud".into()),
                keys: vec![KeySpec::Plain("ovh-key-1".into())],
                ..Default::default()
            }),
        )
        .await
        .expect("add with key");
        let bytes = axum::body::to_bytes(with_key.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["auth"]["kind"], "api_keys", "{v}");
        assert_eq!(v["keys"].as_array().expect("keys").len(), 1);

        let explicit = add_provider(
            State(state.clone()),
            Json(NewProvider {
                id: Some("ovh-explicit".into()),
                preset_id: Some("ovhcloud".into()),
                auth_kind: Some("api_keys".into()),
                ..Default::default()
            }),
        )
        .await
        .expect("add explicit");
        let bytes = axum::body::to_bytes(explicit.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["auth"]["kind"], "api_keys", "{v}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn add_provider_keyless_rejects_keys() {
        let dir = tmp("keylesskeys");
        let state = AppState::new(&dir).expect("state");
        let r = add_provider(
            State(state),
            Json(NewProvider {
                id: Some("pub".into()),
                base_url: Some("https://pub.dev/v1".into()),
                auth_kind: Some("none".into()),
                keys: vec![KeySpec::Plain("sk-ignored".into())],
                ..Default::default()
            }),
        )
        .await;
        assert!(
            r.is_err(),
            "ключи при auth_kind=none — противоречие, должен быть 400"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn patch_provider_switches_auth_kind_to_none() {
        let dir = tmp("patchauth");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.dev/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk-1".into(),
                is_active: true,
                name: None,
            }],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = patch_provider(
            State(state.clone()),
            Path("groq".to_string()),
            Json(ProviderPatch {
                auth_kind: Some("none".into()),
                ..Default::default()
            }),
        )
        .await
        .expect("patch");
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["auth"]["kind"], "none", "{v}");
        assert_eq!(
            v["keys"].as_array().expect("keys").len(),
            1,
            "ключи при переключении режима не удаляются — возврат должен быть бесплатным"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn delete_key_reports_unknown_key() {
        let dir = tmp("delkey");
        let state = AppState::new(&dir).expect("state");
        let r = delete_key(State(state), Path(("nope".into(), "k1".into()))).await;
        assert!(r.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn delete_provider_reports_unknown_provider() {
        let dir = tmp("delp");
        let state = AppState::new(&dir).expect("state");
        let r = delete_provider(State(state), Path("nope".into())).await;
        assert!(r.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn add_keys_rejects_duplicate_secret() {
        let dir = tmp("dupkey");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk-same".into(),
                is_active: true,
                name: None,
            }],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = add_keys(
            State(state),
            Path("groq".into()),
            Json(NewKeys {
                keys: vec![KeySpec::Plain("gsk-same".into())],
            }),
        )
        .await;
        assert!(
            r.is_err(),
            "дубль секрета должен отвергаться, а не плодить запись"
        );
        assert_eq!(core_store::load(&dir).providers[0].keys.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refresh_models_rejects_provider_without_keys() {
        let dir = tmp("nokeyrefresh");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");
        let r = refresh_models(State(state), Path("groq".into())).await;
        assert!(r.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sync_presets_surfaces_unreachable_source_without_losing_cache() {
        // Недоступный источник не должен оставлять пользователя без каталога.
        let dir = tmp("syncfail");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.presets_sources = vec!["http://127.0.0.1:1/none.json".into()];
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = sync_presets(State(state)).await;
        let err_resp = r.expect_err("sync обязан упасть").into_response();
        let bytes = axum::body::to_bytes(err_resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let err_text = String::from_utf8_lossy(&bytes);
        assert!(
            err_text.contains("127.0.0.1:1"),
            "ошибка обязана назвать виновный URL: {err_text}"
        );
        assert!(
            err_text.contains("нет соединения") || err_text.contains("таймаут"),
            "ошибка обязана назвать вид отказа, а не «builder error»: {err_text}"
        );
        let (catalog, source) = presets::load(&dir);
        assert!(catalog.providers.len() >= 20);
        assert_eq!(source, presets::CatalogSource::Embedded);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_path_tail_strips_scheme_and_host_keeps_path_and_query() {
        // Боевой кейс 23.10.2026: склейка gateway + ПОЛНЫЙ URL источника
        // давала «.../api/gatewayhttps://models.dev/api.json» (нет соединения).
        assert_eq!(source_path_tail("https://models.dev/api.json"), "/api.json");
        assert_eq!(
            source_path_tail(
                "https://raw.githubusercontent.com/BerriAI/litellm/main/prices.json?v=2"
            ),
            "/BerriAI/litellm/main/prices.json?v=2"
        );
        assert_eq!(source_path_tail("http://127.0.0.1:8808/x.json"), "/x.json");
        // Уже путь — вернуться без изменений; адрес без пути — заглушка.
        assert_eq!(source_path_tail("/local.json"), "/local.json");
        assert_eq!(source_path_tail("https://models.dev"), "/catalog");
    }

    #[tokio::test]
    async fn sync_with_schemeless_relay_names_the_field_not_builder() {
        // Кейс 22.10.2026: релей настроен («my-relay.vercel.app», token есть),
        // и каждый источник отвечал «неверный URL запроса (builder) (builder
        // error)» — ноль диагностики. Негодный релей обязан дать отказ до
        // сети с текстом, где чинить.
        let dir = tmp("syncrelay");
        std::fs::create_dir_all(&dir).expect("mkdir");
        // Пишем сырой JSON в обход save: save теперь сам валидирует
        // (invalid config больше невозможен через штатный путь), а кейс
        // воспроизводит именно СТАРЫЙ конфиг на диске, подпорченный раньше.
        std::fs::write(
            core_store::config_path(&dir),
            r#"{"port":20131,"providers":[],"vercel_relay_url":"my-relay.vercel.app","vercel_relay_token":"tok","presets_sources":["http://127.0.0.1:1/none.json"]}"#,
        )
        .expect("write");
        let state = AppState::new(&dir).expect("state");

        let r = sync_presets(State(state)).await;
        let err_resp = r.expect_err("sync обязан упасть").into_response();
        let bytes = axum::body::to_bytes(err_resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let err_text = String::from_utf8_lossy(&bytes);
        assert!(
            err_text.contains("my-relay.vercel.app") && err_text.contains("http:// или https://"),
            "ошибка обязана называть поле релея и нужную схему: {err_text}"
        );
        assert!(!err_text.contains("builder"), "{err_text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Заглушка релея, у которого URL указывает не на воркер: ВСЕ пути
    /// отвечают 200 text/html страницей SSR приложения (как реальный кейс
    /// 23.10.2026: `data-dpl-id` Vercel-страницы на под-пути воркера).
    async fn fake_relay_fallback() -> &'static str {
        "<!DOCTYPE html><html data-dpl-id=\"dpl_test\"><body>next.js page</body></html>"
    }

    #[tokio::test]
    async fn relay_html_falls_back_to_direct_and_syncs() {
        // Кейс 23.10.2026: релей пользователя отдал 200 с HTML-страницей (URL
        // ведёт не на воркер релея), при этом источник каталога доступен
        // напрямую. Sync обязан опознать HTML как провал релей-попытки, взять
        // тело напрямую и отчитаться в attempts ОБЕИМИ ветками, а не
        // упасть с «неизвестный формат тела».
        let (relay_base, source_base) = {
            let html_router = axum::Router::new().fallback(fake_relay_fallback);
            let rl = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind relay");
            let relay_port = rl.local_addr().expect("relay addr").port();
            tokio::spawn(async move {
                let _ = axum::serve(rl, html_router).await;
            });

            let src_router = axum::Router::new().route(
                "/api.json",
                axum::routing::get(|| async {
                    r#"{"groq":{"name":"Groq","api":"https://api.groq.example/openai/v1","models":{"llama-3":{}}}}"#
                }),
            );
            let sl = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind source");
            let src_port = sl.local_addr().expect("source addr").port();
            tokio::spawn(async move {
                let _ = axum::serve(sl, src_router).await;
            });

            (
                format!("http://127.0.0.1:{relay_port}"),
                format!("http://127.0.0.1:{src_port}"),
            )
        };

        let dir = tmp("relayfb");
        std::fs::create_dir_all(&dir).expect("mkdir");
        // Валидный конфиг (релей СО схемой) — кейс: релей «работает» HTTP-wise,
        // но отдаёт не то, ради чего он был заведён.
        std::fs::write(
            core_store::config_path(&dir),
            format!(
                r#"{{"port":20131,"providers":[],"vercel_relay_url":"{relay_base}","vercel_relay_token":"tok","presets_sources":["{source_base}/api.json"]}}"#,
            ),
        )
        .expect("write");
        let state = AppState::new(&dir).expect("state");

        let r = sync_presets(State(state))
            .await
            .expect("sync обязан выжить через фоллбэк");
        assert_eq!(r.attempts.len(), 1, "одна попытка — один источник");
        let a = &r.attempts[0];
        assert!(a.ok, "попытка обязана быть успешной (фоллбэк): {:?}", a);
        assert!(
            a.detail.contains("провайдеров: 1"),
            "успешный разбор обязателен: {:?}",
            a
        );
        assert!(
            a.detail.contains("через релей не вышло") && a.detail.contains("HTML-страница"),
            "detail обязан объяснить фоллбэк и причину провала релея: {:?}",
            a
        );
        // Итоговый каталог = встроенный seed + внешний слой, поэтому
        // absolute-count здесь = invented-number. Проверяем ФАКТ применения
        // мок-источника: провайдер groq обязан появиться в сохранённом кэше.
        let (catalog, _) = presets::load(&dir);
        assert!(
            catalog.providers.iter().any(|p| p.id == "groq"),
            "groq из мок-источника обязан попасть в каталог: {:?}",
            catalog
                .providers
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn health_check_reports_degraded_for_invalid_config() {
        let dir = tmp("health");
        std::fs::create_dir_all(&dir).expect("mkdir");
        // Записываем заведомо плохой конфиг в обход save (он бы не дал).
        std::fs::write(
            core_store::config_path(&dir),
            r#"{"port":20131,"providers":[{"id":"bad/id","name":"x","base_url":"https://a.dev"}]}"#,
        )
        .expect("write");
        let state = AppState::new(&dir).expect("state");
        let r = health_check(State(state)).await;
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["status"], "degraded");
        assert!(!v["problems"].as_array().expect("problems").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn events_endpoint_supports_since_and_tail() {
        let dir = tmp("events");
        // Один и тот же экземпляр состояния: буфер событий живёт в памяти
        // процесса и НЕ перечитывается из файла. Отдельный AppState видел бы
        // пустой журнал — и это правильное поведение (журнал сессионный).
        let state = AppState::new(&dir).expect("state");
        state.events().host_info("первое");
        let mark = state.events().host_info("второе");
        state.events().host_warn("третье");

        let r = get_events(
            State(state.clone()),
            axum::extract::Query(EventsQuery {
                since: Some(mark),
                limit: None,
                audience: None,
            }),
        )
        .await;
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let msgs: Vec<&str> = v["events"]
            .as_array()
            .expect("events")
            .iter()
            .map(|e| e["message"].as_str().expect("msg"))
            .collect();
        assert_eq!(msgs, vec!["третье"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn events_endpoint_can_return_only_host_events() {
        let dir = tmp("events_host");
        let state = AppState::new(&dir).expect("state");
        state.events().info("чужой трафик");
        state.events().host_info("конфиг перечитан");
        state.events().warn("чужой ответ");
        state.events().host_warn("ключ отвергнут");

        let r = get_events(
            State(state.clone()),
            axum::extract::Query(EventsQuery {
                since: Some(0),
                limit: None,
                audience: Some(Audience::Host),
            }),
        )
        .await;
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let msgs: Vec<&str> = v["events"]
            .as_array()
            .expect("events")
            .iter()
            .map(|e| e["message"].as_str().expect("msg"))
            .collect();
        assert_eq!(msgs, vec!["конфиг перечитан", "ключ отвергнут"]);
        // last_seq глобальный: курсор хоста не застревает на отфильтрованном трафике.
        assert_eq!(v["last_seq"], 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failing_admin_request_is_logged_to_event_log() {
        // PRP 23.10.2026, шаг 2: отказ admin-API обязан попадать в журнал
        // событий (и через `EventLog::push` в `gateway.log`). Кейс юзера:
        // «Проверить ключи» упало тостом — а журнал молчал.
        let dir = tmp("errors_logged");
        std::fs::create_dir_all(&dir).expect("mkdir");
        core_store::save(&dir, &GatewayConfig::default()).expect("save");
        let state = AppState::new(&dir).expect("state");
        let app = crate::server::build(state.clone());

        let r = app
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/providers/unknown/keys/check")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(r.status(), StatusCode::NOT_FOUND);

        let events = state.events().tail(10);
        let hit = events.iter().find(|e| {
            e.level == "error"
                && e.message.contains("/api/providers/unknown/keys/check")
                && e.message.contains("404")
        });
        assert!(
            hit.is_some(),
            "404-отказ обязан быть в журнале; журнал: {:?}",
            events
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `POST /api/ui-error` (запрос 25.10.2026, E2): отчёт дашборда об ошибке
    /// JS/сети попадает в RAM-журнал с префиксом `ui:` (дальше его унесёт
    /// зеркало в лог хоста). Пустое/кривое тело — 400 с читаемой причиной:
    /// молчаливый откат маскировал бы сломанного репортёра.
    #[tokio::test]
    async fn ui_error_report_lands_in_event_log() {
        let dir = tmp("ui_error");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let state = AppState::new(&dir).expect("state");

        // Валидный отчёт.
        let r = report_ui_error(
            State(state.clone()),
            axum::body::Bytes::from(
                r#"{"where":"loadEvents","message":"шлюз недоступен: TypeError: Failed to fetch"}"#,
            ),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        let events = state.events().tail(10);
        let hit = events
            .iter()
            .find(|e| e.level == "warn" && e.message.contains("ui: loadEvents:"));
        assert!(
            hit.is_some(),
            "ui-отчёт обязан быть в журнале: {:?}",
            events
        );
        assert!(
            hit.unwrap().message.contains("Failed to fetch"),
            "текст ошибки обязан попасть в журнал: {}",
            hit.unwrap().message
        );

        // Длинный отчёт (кейс 02.11.2026): обрезка — с ГОЛОВЫ, а не с хвоста.
        // Хвост-обрезка убивала начало сообщения и журнал показывал огрызок
        // «ить список моделей…». Начало длинного сообщения обязано дожить в
        // журнале полностью.
        let long = format!("НАЧАЛО-СООБЩЕНИЯ-{}-{}", "м".repeat(100), "х".repeat(400));
        let r = report_ui_error(
            State(state.clone()),
            axum::body::Bytes::from(format!(
                "{{\"where\":\"refreshModels\",\"message\":\"{long}\"}}"
            )),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        let events = state.events().tail(10);
        let hit = events
            .iter()
            .find(|e| e.message.contains("ui: refreshModels:"));
        assert!(
            hit.is_some(),
            "длинный ui-отчёт обязан быть в журнале: {:?}",
            events
        );
        assert!(
            hit.unwrap().message.contains("НАЧАЛО-СООБЩЕНИЯ"),
            "голова сообщения обязана дожить: {}",
            hit.unwrap().message
        );
        assert!(
            !hit.unwrap().message.contains("хххх") || hit.unwrap().message.chars().count() < 320,
            "событие обязано остаться коротким (кап 300 символов + префикс)"
        );

        // Пустое тело — 400.
        let r = report_ui_error(State(state.clone()), axum::body::Bytes::new()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        // Кривой JSON — 400.
        let r = report_ui_error(State(state.clone()), axum::body::Bytes::from("не-json")).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        // Пустой message — 400.
        let r = report_ui_error(
            State(state.clone()),
            axum::body::Bytes::from(r#"{"where":"x","message":"  "}"#),
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Хвост строки — на границе символов, не байт: сообщения дашборда
    /// содержат кириллицу, байтовый срез дал бы панику или мусор.
    /// Голова строки — на границе символов, не байт: сообщения дашборда
    /// содержат кириллицу, байтовый срез дал бы панику или мусор. Голова
    /// вместо хвоста: обрезка хвоста убивала начало сообщения (кейс 02.11.2026).
    #[test]
    fn head_chars_slices_on_char_boundary() {
        assert_eq!(head_chars("короткое", 300), "короткое");
        assert_eq!(head_chars("абвгд", 3), "абв");
        assert_eq!(head_chars("абв", 0), "");
        // Многосимвольная юникод-строка: 🚀 — 4 байта, байтовый срез паниковал бы.
        assert_eq!(head_chars("🚀🚀🚀🚀", 2), "🚀🚀");
    }

    /// Тело `{"models": [...]}` (запрос 25.10.2026): кривой JSON — 400 с
    /// читаемой причиной (не молчаливый откат к дефолту), валидный JSON
    /// доходит до планировщика — отказ «не Gemini» доказывает, что список
    /// распарсился и был передан в key_check.
    #[tokio::test]
    async fn keys_check_accepts_models_body_or_rejects_bad_json() {
        let dir = tmp("keys_check_body");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        // Не-Gemini провайдер: планировщик обязан отказать ДО сети.
        cfg.providers.push(ProviderConfig {
            id: "mock".into(),
            name: "Mock".into(),
            base_url: "https://upstream.example/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "sk-1".into(),
                is_active: true,
                name: None,
            }],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");
        let app = crate::server::build(state);

        let r = app
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/providers/mock/keys/check")
                    .header("content-type", "application/json")
                    .body(Body::from("не json вовсе"))
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "кривой JSON — 400");
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("тело запроса"),
            "причина называет проблему тела: {text}"
        );

        let state2 = AppState::new(&dir).expect("state");
        let app2 = crate::server::build(state2);
        let r = app2
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/providers/mock/keys/check")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"models":["gemini-3.8-flash"]}"#))
                    .expect("req"),
            )
            .await
            .expect("response");
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "апстрим без проверки отклоняется планом"
        );
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("не поддерживается"),
            "валидное тело дошло до планировщика (отказ про апстрим, не про JSON): {text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ─── проверка слота «Релей» (relay_slot_test, 20.11.2026) ───

    /// Режимы мок-воркера: повторяют поведение relay-worker.js (секрет
    /// проверяется ПЕРВЫМ), плюс «чужой сервис» и «без env».
    #[derive(Default, Clone, Copy, PartialEq)]
    enum ProbeWorkerMode {
        /// Наш воркер с RELAY_TOKEN="right": без токена — 401, с токеном и
        /// целью — тело ipify.
        #[default]
        Ok,
        /// Воркер без RELAY_TOKEN в env — 503 fail-closed на любой запрос.
        NoEnv,
        /// Чужой/перехвативший сервис: 200 с HTML без отпечатков воркера.
        Foreign,
    }

    async fn probe_worker_handler(
        State(mode): State<ProbeWorkerMode>,
        headers: axum::http::HeaderMap,
    ) -> Response {
        let get = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string()
        };
        if mode == ProbeWorkerMode::Foreign {
            return (StatusCode::OK, "<html>blocked page</html>").into_response();
        }
        if mode == ProbeWorkerMode::NoEnv {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                r#"{"error":{"message":"relay is not configured: RELAY_TOKEN env var is missing","type":"authentication_error"}}"#,
            )
                .into_response();
        }
        let provided = get("x-relay-token");
        if provided != "right" {
            return (
                StatusCode::UNAUTHORIZED,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                r#"{"error":{"message":"missing or invalid x-relay-token","type":"authentication_error"}}"#,
            )
                .into_response();
        }
        if get(crate::upstream::HDR_TARGET_URL).is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                r#"{"error":{"message":"missing x-target-url header","type":"invalid_request_error"}}"#,
            )
                .into_response();
        }
        (StatusCode::OK, "203.0.113.7").into_response()
    }

    async fn probe_worker_serve(mode: ProbeWorkerMode) -> String {
        let router = axum::Router::new()
            .fallback(probe_worker_handler)
            .with_state(mode);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr: std::net::SocketAddr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    /// Свежий конфиг с одним vercel-слотом; возвращает собранный роутер.
    fn slot_test_app(tag: &str, url: String, secret: Option<&str>) -> axum::Router {
        let dir = tmp(tag);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.relays.push(cloud_routers_core::config::RelaySlot {
            id: "vercel".into(),
            kind: RELAY_KIND_VERCEL.into(),
            url: Some(url),
            relay_secret: secret.map(|s| s.to_string()),
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        crate::server::build(AppState::new(&dir).expect("state"))
    }

    async fn slot_test_json(app: axum::Router, id: &str) -> (StatusCode, serde_json::Value) {
        let r = app
            .oneshot(
                Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/api/relay/slots/test")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(r#"{{"id":"{id}"}}"#)))
                    .expect("req"),
            )
            .await
            .expect("response");
        let status = r.status();
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, serde_json::from_slice(&bytes).expect("json"))
    }

    /// Сквозная проба с верным секретом = путь реального транзита: живой
    /// воркер возвращает IP выхода — статус «проходит».
    #[tokio::test]
    async fn relay_slot_test_worker_passes_end_to_end_with_secret() {
        let base = probe_worker_serve(ProbeWorkerMode::Ok).await;
        let app = slot_test_app("slottest_ok", base, Some("right"));
        let (status, v) = slot_test_json(app, "vercel").await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["ok"], serde_json::Value::Bool(true), "{v}");
        assert_eq!(
            v["ip"], "203.0.113.7",
            "сквозная проба возвращает IP выхода: {v}"
        );
        assert!(v["latency_ms"].as_u64().is_some(), "{v}");
        assert!(v["via"].as_str().is_some(), "{v}");
    }

    /// Воркер жив, но секрет слота не совпал с RELAY_TOKEN деплоя — 400 с
    /// причиной, а не «успех» (молчаливый ложный «проходит» невозможен).
    #[tokio::test]
    async fn relay_slot_test_worker_reports_secret_mismatch() {
        let base = probe_worker_serve(ProbeWorkerMode::Ok).await;
        let app = slot_test_app("slottest_mismatch", base, Some("wrong"));
        let (status, v) = slot_test_json(app, "vercel").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert!(
            v["error"]
                .as_str()
                .is_some_and(|m| m.contains("секрет слота не совпадает")),
            "{v}"
        );
    }

    /// Секрета в слоте нет: доступна только availability-проба. Наш воркер
    /// отвечает 401 (тело содержит «x-relay-token») — ok=true с note, а не
    /// молчаливый успех.
    #[tokio::test]
    async fn relay_slot_test_worker_without_secret_reports_availability() {
        let base = probe_worker_serve(ProbeWorkerMode::Ok).await;
        let app = slot_test_app("slottest_nosecret", base, None);
        let (status, v) = slot_test_json(app, "vercel").await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["ok"], serde_json::Value::Bool(true), "{v}");
        assert!(v["ip"].is_null(), "сквозной IP без секрета невозможен: {v}");
        assert!(
            v["note"]
                .as_str()
                .is_some_and(|m| m.contains("секрет слота не задан")),
            "{v}"
        );
    }

    /// Наш воркер без RELAY_TOKEN на деплое (503 fail-closed) — тот же
    /// «доступен, но сквозной невозможен», с причиной про env деплоя.
    #[tokio::test]
    async fn relay_slot_test_worker_without_env_reports_fail_closed() {
        let base = probe_worker_serve(ProbeWorkerMode::NoEnv).await;
        let app = slot_test_app("slottest_noenv", base, None);
        let (status, v) = slot_test_json(app, "vercel").await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["ok"], serde_json::Value::Bool(true), "{v}");
        assert!(
            v["note"]
                .as_str()
                .is_some_and(|m| m.contains("RELAY_TOKEN на деплое не задан")),
            "{v}"
        );
    }

    /// 200 с HTML без отпечатков воркера — НЕ «проходит»: чужой сервис или
    /// перехват домена. С секретом — тело не похоже на IP; без секрета —
    /// «не наш воркер».
    #[tokio::test]
    async fn relay_slot_test_foreign_service_is_not_pass() {
        let base = probe_worker_serve(ProbeWorkerMode::Foreign).await;
        let app = slot_test_app("slottest_foreign_nosec", base.clone(), None);
        let (status, v) = slot_test_json(app, "vercel").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert!(
            v["error"]
                .as_str()
                .is_some_and(|m| m.contains("не наш воркер")),
            "{v}"
        );

        let app2 = slot_test_app("slottest_foreign_sec", base, Some("right"));
        let (status2, v2) = slot_test_json(app2, "vercel").await;
        assert_eq!(status2, StatusCode::BAD_REQUEST, "{v2}");
        assert!(
            v2["error"]
                .as_str()
                .is_some_and(|m| m.contains("не похоже на IP")),
            "{v2}"
        );
    }

    /// Соединение не установилось (закрытый порт) — честная ошибка
    /// «Релей недоступен», картина блокировки/мёртвого деплоя.
    #[tokio::test]
    async fn relay_slot_test_unreachable_is_honest_error() {
        // Порт, который гарантированно никто не слушает: bind → узнать номер →
        // дропнуть listener.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let app = slot_test_app(
            "slottest_dead",
            format!("http://127.0.0.1:{port}"),
            Some("right"),
        );
        let (status, v) = slot_test_json(app, "vercel").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert!(
            v["error"]
                .as_str()
                .is_some_and(|m| m.contains("Релей недоступен")),
            "{v}"
        );
    }

    /// Регресс 20.11.2026 (починка probe_relay): проба активного релея шла
    /// БЕЗ секрета, а воркер проверяет секрет ПЕРВЫМ — живой воркер отвечал
    /// 401, тело без «x-target-url», и `reachable=false` на исправном релеи.
    /// Теперь probe_relay шлёт `config.relay_token()`, и 400-отпечаток
    /// «missing x-target-url» достижим: наш воркер опознан.
    #[tokio::test]
    async fn probe_relay_recognizes_our_worker_with_secret() {
        let dir = tmp("probe_ok");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let base = probe_worker_serve(ProbeWorkerMode::Ok).await;
        let mut cfg = GatewayConfig::default();
        cfg.relays.push(cloud_routers_core::config::RelaySlot {
            id: "vercel".into(),
            kind: RELAY_KIND_VERCEL.into(),
            url: Some(base),
            relay_secret: Some("right".into()),
            ..Default::default()
        });
        cfg.active_relay = Some("vercel".into());
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let probe = crate::relay::probe_relay(&state).await.expect("probe");
        assert!(
            probe.reachable,
            "наш воркер с верным секретом обязан опознаться: {probe:?}"
        );
        assert_eq!(
            probe.status, 400,
            "проба без цели → 400 missing x-target-url: {probe:?}"
        );
        assert!(probe.detail.contains("x-target-url"), "{probe:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Чужой сервис (200 с HTML без отпечатков воркера) — reachable=false:
    /// «это не наш воркер» вместо молчаливого ложного «наш».
    #[tokio::test]
    async fn probe_relay_marks_foreign_service_unreachable() {
        let dir = tmp("probe_foreign");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let base = probe_worker_serve(ProbeWorkerMode::Foreign).await;
        let mut cfg = GatewayConfig::default();
        cfg.relays.push(cloud_routers_core::config::RelaySlot {
            id: "vercel".into(),
            kind: RELAY_KIND_VERCEL.into(),
            url: Some(base),
            relay_secret: Some("right".into()),
            ..Default::default()
        });
        cfg.active_relay = Some("vercel".into());
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let probe = crate::relay::probe_relay(&state).await.expect("probe");
        assert!(
            !probe.reachable,
            "HTML без отпечатков — не наш воркер: {probe:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Перестановка провайдеров: порядок карточек = порядок `Vec` в конфиге.
    /// Полный маршрут (не только хендлер): up/down меняет порядок и файл на
    /// диске, крайние позиции — no-op, неизвестный id — 404.
    #[tokio::test]
    async fn move_provider_reorders_and_persists() {
        let dir = tmp("move_provider");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        for id in ["a", "b", "c"] {
            cfg.providers.push(ProviderConfig {
                id: id.into(),
                name: id.to_uppercase(),
                base_url: "https://upstream.example/v1".into(),
                ..Default::default()
            });
        }
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");
        let app = crate::server::build(state);

        let call = |id: &str, body: &'static str| {
            let app = app.clone();
            let id = id.to_string();
            async move {
                app.oneshot(
                    Request::builder()
                        .method(axum::http::Method::POST)
                        .uri(format!("/api/providers/{id}/move"))
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .expect("req"),
                )
                .await
                .expect("response")
            }
        };

        // b вверх: b, a, c — и в ответе, и в файле.
        let r = call("b", r#"{"direction":"up"}"#).await;
        assert_eq!(r.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["ids"], serde_json::json!(["b", "a", "c"]));
        let saved: Vec<String> = core_store::load(&dir)
            .providers
            .iter()
            .map(|p| p.id.clone())
            .collect();
        assert_eq!(saved, ["b", "a", "c"], "порядок обязан сохраниться на диск");

        // b уже первый: up — no-op без ошибки.
        let r2 = call("b", r#"{"direction":"up"}"#).await;
        assert_eq!(r2.status(), StatusCode::OK);
        assert_eq!(
            core_store::load(&dir)
                .providers
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            ["b", "a", "c"]
        );

        // c уже последний: down — no-op.
        let r3 = call("c", r#"{"direction":"down"}"#).await;
        assert_eq!(r3.status(), StatusCode::OK);

        // Неизвестный провайдер — честный 404, конфиг не меняется.
        let r4 = call("zzz", r#"{"direction":"up"}"#).await;
        assert_eq!(r4.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            core_store::load(&dir)
                .providers
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            ["b", "a", "c"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (а) Живой баг: после удаления k3 новый ключ получал k4 (нумерация от
    /// `len()`). Теперь id = максимум суффикса + 1, коллизии нет.
    #[tokio::test]
    async fn add_key_after_delete_does_not_collide() {
        let dir = tmp("addafterdel");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "sandbase".into(),
            name: "Sandbase".into(),
            base_url: "https://api.sandbase.dev/v1".into(),
            keys: vec![
                AccountKey {
                    uid: "uid-k1".into(),
                    id: "k1".into(),
                    key: "sk-1".into(),
                    is_active: true,
                    name: None,
                },
                AccountKey {
                    uid: "uid-k2".into(),
                    id: "k2".into(),
                    key: "sk-2".into(),
                    is_active: true,
                    name: None,
                },
                AccountKey {
                    uid: "uid-k3".into(),
                    id: "k3".into(),
                    key: "sk-3".into(),
                    is_active: true,
                    name: None,
                },
                AccountKey {
                    uid: "uid-k4".into(),
                    id: "k4".into(),
                    key: "sk-4".into(),
                    is_active: true,
                    name: None,
                },
            ],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        delete_key(
            State(state.clone()),
            Path(("sandbase".into(), "uid-k3".into())),
        )
        .await
        .expect("delete k3");
        add_keys(
            State(state),
            Path("sandbase".into()),
            Json(NewKeys {
                keys: vec![KeySpec::Plain("sk-new".into())],
            }),
        )
        .await
        .expect("add key");

        let keys = core_store::load(&dir).providers[0].keys.clone();
        let ids: Vec<&str> = keys.iter().map(|k| k.id.as_str()).collect();
        assert_eq!(keys.len(), 4, "k3 удалён, новый добавлен");
        assert!(
            ids.contains(&"k5"),
            "новый id — максимум+1, а не len(): {ids:?}"
        );
        let mut uniq = ids.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), ids.len(), "id уникальны: {ids:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (б) Удаление по uid сносит ровно один ключ, а не все с тем же id.
    #[tokio::test]
    async fn delete_key_by_uid_removes_exactly_one() {
        let dir = tmp("delone");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "sandbase".into(),
            name: "Sandbase".into(),
            base_url: "https://api.sandbase.dev/v1".into(),
            keys: vec![
                AccountKey {
                    uid: "uid-k1".into(),
                    id: "k1".into(),
                    key: "sk-1".into(),
                    is_active: true,
                    name: None,
                },
                AccountKey {
                    uid: "uid-k2".into(),
                    id: "k2".into(),
                    key: "sk-2".into(),
                    is_active: true,
                    name: None,
                },
                AccountKey {
                    uid: "uid-k4".into(),
                    id: "k4".into(),
                    key: "sk-4".into(),
                    is_active: true,
                    name: None,
                },
            ],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        delete_key(State(state), Path(("sandbase".into(), "uid-k4".into())))
            .await
            .expect("delete k4");

        let keys = core_store::load(&dir).providers[0].keys.clone();
        assert_eq!(keys.len(), 2, "удалён ровно один ключ");
        assert!(keys.iter().all(|k| k.id != "k4"), "k4 удалён");
        assert!(keys.iter().any(|k| k.id == "k1") && keys.iter().any(|k| k.id == "k2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// (г) Неоднозначный id (два k4) — 409, а не «первый попавшийся».
    #[test]
    fn resolve_key_index_rejects_ambiguous_id_with_409() {
        let keys = vec![
            AccountKey {
                uid: "uid-a".into(),
                id: "k4".into(),
                key: "sk-a".into(),
                is_active: true,
                name: None,
            },
            AccountKey {
                uid: "uid-b".into(),
                id: "k4".into(),
                key: "sk-b".into(),
                is_active: true,
                name: None,
            },
        ];
        // По uid — однозначно.
        assert_eq!(
            resolve_key_index("sandbase", &keys, "uid-b").expect("uid"),
            1
        );
        // По дублю id — 409.
        let err = resolve_key_index("sandbase", &keys, "k4").expect_err("ambiguous");
        assert_eq!(err.status(), StatusCode::CONFLICT, "дубль id → 409");
        // Неизвестный — 404.
        let err = resolve_key_index("sandbase", &keys, "zzz").expect_err("unknown");
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    /// Сокращения: точные числа остаются в `totals`, подпись — для глаза.
    #[test]
    fn human_tokens_abbreviates_with_k_and_millions() {
        assert_eq!(human_tokens(0), "0");
        assert_eq!(human_tokens(704), "704");
        assert_eq!(human_tokens(999), "999");
        // 1 704 → 1,7К; 15 000 → 15К (ровно); 21 800 → 21,8К.
        assert_eq!(human_tokens(1_704), "1,7К");
        assert_eq!(human_tokens(15_000), "15К");
        assert_eq!(human_tokens(21_800), "21,8К");
        assert_eq!(human_tokens(999_600), "999,6К");
        // 999 600 К и больше — уже миллионы, а не «1000К».
        assert_eq!(human_tokens(1_500_000), "1,5 млн");
        assert_eq!(human_tokens(15_000_000), "15 млн");
        assert_eq!(human_tokens(2_300_000_000), "2,3 млрд");
    }

    /// `/api/usage`: uid-join с конфигом, некэш vs всего, день, удалённый ключ.
    #[tokio::test]
    async fn usage_reports_uncached_and_total_per_key() {
        use cloud_routers_core::usage::UsageSample;

        let dir = tmp("usageapi");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "zro".into(),
            name: "Zro".into(),
            base_url: "https://zro.example/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-a".into(),
                id: "a".into(),
                key: "sk-hidden-a".into(),
                is_active: true,
                name: Some("mihael".into()),
            }],
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        // prompt 21 800 включает 20 096 кэша → всего 21 800, без кэша 1 704.
        state.usage().record_at(
            "2026-12-07",
            "zro",
            "uid-a",
            &UsageSample {
                prompt_tokens: Some(21_800),
                completion_tokens: Some(0),
                cached_tokens: Some(20_096),
                ..Default::default()
            },
        );
        // Ключ удалён из конфига — история обязана остаться.
        state.usage().record_at(
            "2026-12-07",
            "zro",
            "uid-gone",
            &UsageSample {
                prompt_tokens: Some(10),
                completion_tokens: Some(5),
                ..Default::default()
            },
        );
        // Второй день: отказ, чтобы сводка по дням видела failed_requests.
        state.usage().record_at(
            "2026-12-08",
            "zro",
            "uid-a",
            &UsageSample {
                prompt_tokens: Some(100),
                completion_tokens: Some(0),
                failed: true,
                ..Default::default()
            },
        );

        let r = get_usage(
            State(state.clone()),
            axum::extract::Query(UsageQuery {
                days: Some(7),
                provider: None,
            }),
        )
        .await;
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");

        let keys = v["providers"]["zro"]["keys"].as_array().expect("keys");
        let live = keys
            .iter()
            .find(|k| k["uid"] == "uid-a")
            .expect("uid-a есть");
        assert_eq!(live["id"], "a");
        assert_eq!(live["name"], "mihael");
        assert_eq!(live["masked"], mask_secret("sk-hidden-a"));
        // За окно: 21 800 (07.12) + 100 (08.12) = 21 900; без кэша 1 804.
        assert_eq!(live["totals"]["total_tokens"], 21_900);
        assert_eq!(live["totals"]["uncached_tokens"], 1_804);
        assert_eq!(live["totals"]["cached_tokens"], 20_096);
        // Формат владельца: первое — после кэша, второе — всего.
        assert_eq!(live["display"]["line"], "1,8К из 21,9К");
        assert_eq!(
            live["daily"]["2026-12-07"]["display"]["line"],
            "1,7К из 21,8К"
        );
        // Секрет ключа не уходит даже в учёт.
        assert!(!String::from_utf8_lossy(&bytes).contains("sk-hidden-a"));

        // Сводка по дням для графика: по возрастанию даты, сумма по всем ключам.
        let daily = v["daily"].as_array().expect("daily");
        assert_eq!(daily.len(), 2, "два дня с данными");
        assert_eq!(daily[0]["date"], "2026-12-07");
        assert_eq!(daily[0]["totals"]["requests"], 2);
        assert_eq!(daily[0]["totals"]["failed_requests"], 0);
        assert_eq!(daily[1]["date"], "2026-12-08");
        assert_eq!(daily[1]["totals"]["requests"], 1);
        assert_eq!(daily[1]["totals"]["failed_requests"], 1);
        // Разбивка по провайдерам — для панели «за день».
        assert_eq!(daily[0]["providers"]["zro"]["totals"]["requests"], 2);
        assert_eq!(daily[1]["providers"]["zro"]["totals"]["failed_requests"], 1);

        let gone = keys
            .iter()
            .find(|k| k["uid"] == "uid-gone")
            .expect("история удалённого ключа");
        assert_eq!(gone["in_config"], false);
        assert_eq!(gone["id"], serde_json::Value::Null);

        // Фильтр по провайдеру не изобретает пустых строк.
        let r = get_usage(
            State(state),
            axum::extract::Query(UsageQuery {
                days: Some(7),
                provider: Some("nope".into()),
            }),
        )
        .await;
        let bytes = axum::body::to_bytes(r.into_response().into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(v["providers"].as_object().expect("obj").is_empty());
        assert!(
            v["daily"].as_array().expect("daily").is_empty(),
            "фильтр без совпадений не рисует пустых дней"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn send_json(
        app: axum::Router,
        method: axum::http::Method,
        uri: &str,
        body: &str,
    ) -> (StatusCode, serde_json::Value) {
        let r = app
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("req"),
            )
            .await
            .expect("response");
        let status = r.status();
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body");
        let v = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, v)
    }

    #[tokio::test]
    async fn relay_combo_crud_validation_activation_and_patch() {
        let dir = tmp("relay_combo_crud");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        for id in ["s1", "s2"] {
            cfg.relays.push(cloud_routers_core::config::RelaySlot {
                id: id.into(),
                kind: "vercel".into(),
                url: Some(format!("https://{id}.example")),
                ..Default::default()
            });
        }
        cfg.providers.push(ProviderConfig {
            id: "p".into(),
            name: "P".into(),
            base_url: "https://api.example/v1".into(),
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");
        let app = crate::server::build(state.clone());

        let (st, v) = send_json(
            app.clone(),
            axum::http::Method::PUT,
            "/api/relay/combos/chain",
            r#"{"members":["s1","s2"]}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");

        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/relay/combos")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("response");
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body");
        let list: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(list["combos"][0]["name"], "chain");
        assert_eq!(list["combos"][0]["active"], false);

        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::PUT,
            "/api/relay/combos/s1",
            r#"{"members":["s1"]}"#,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "коллизия имени со слотом");

        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::PUT,
            "/api/relay/combos/chain",
            r#"{"members":["nope"]}"#,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "несуществующий слот");

        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/create",
            r#"{"id":"chain","proxy_type":"http","host":"127.0.0.1","port":8080}"#,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "имя комбо занято для слота");

        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/activate",
            r#"{"id":"chain"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/relay/slots")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("response");
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body");
        let slots: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(slots["active_kind"], "combo");
        assert_eq!(slots["combos"][0]["active"], true);

        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::PATCH,
            "/api/providers/p",
            r#"{"relay_id":"chain"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            state.config().providers[0].relay_id.as_deref(),
            Some("chain")
        );

        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/test",
            r#"{}"#,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "активный комбо — тест входящего 400");

        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::DELETE,
            "/api/relay/combos/nope",
            r#"{}"#,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn relay_slot_delete_cascades_relay_combos() {
        let dir = tmp("relay_combo_cascade");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        for id in ["s1", "s2", "s3"] {
            cfg.relays.push(cloud_routers_core::config::RelaySlot {
                id: id.into(),
                kind: "vercel".into(),
                url: Some(format!("https://{id}.example")),
                ..Default::default()
            });
        }
        cfg.relay_combos.push(cloud_routers_core::config::RelayComboConfig {
            name: "trim".into(),
            members: vec!["s1".into(), "s2".into()],
        });
        cfg.relay_combos.push(cloud_routers_core::config::RelayComboConfig {
            name: "gone".into(),
            members: vec!["s3".into()],
        });
        cfg.active_relay = Some("gone".into());
        cfg.providers.push(ProviderConfig {
            id: "p1".into(),
            name: "P1".into(),
            base_url: "https://api.example/v1".into(),
            relay_id: Some("trim".into()),
            ..Default::default()
        });
        cfg.providers.push(ProviderConfig {
            id: "p2".into(),
            name: "P2".into(),
            base_url: "https://api.example/v1".into(),
            relay_id: Some("gone".into()),
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");
        let app = crate::server::build(state.clone());

        let (st, v) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/delete",
            r#"{"id":"s3"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["cleared_active"], true);
        assert!(v["deleted_combos"]
            .as_array()
            .expect("arr")
            .iter()
            .any(|x| x == "gone"));
        assert!(v["unbound_providers"]
            .as_array()
            .expect("arr")
            .iter()
            .any(|x| x == "p2"));
        let cfg = state.config();
        assert!(cfg.active_relay.is_none());
        assert!(cfg.relay_combo("gone").is_none());
        assert_eq!(cfg.provider("p2").expect("p2").relay_id, None);

        let (st, v) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/delete",
            r#"{"id":"s1"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert!(v["trimmed_combos"]
            .as_array()
            .expect("arr")
            .iter()
            .any(|x| x == "trim"));
        let cfg = state.config();
        assert_eq!(
            cfg.relay_combo("trim").expect("trim").members,
            vec!["s2".to_string()]
        );
        assert_eq!(
            cfg.provider("p1").expect("p1").relay_id.as_deref(),
            Some("trim")
        );

        let (st, v) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/delete",
            r#"{"id":"s2"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert!(v["deleted_combos"]
            .as_array()
            .expect("arr")
            .iter()
            .any(|x| x == "trim"));
        let cfg = state.config();
        assert!(cfg.relay_combo("trim").is_none());
        assert_eq!(cfg.provider("p1").expect("p1").relay_id, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn relay_slot_update_renames_cascades_and_validates() {
        let dir = tmp("relay_slot_update");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.relays.push(cloud_routers_core::config::RelaySlot {
            id: "s1".into(),
            kind: RELAY_KIND_VERCEL.into(),
            url: Some("https://old.example".into()),
            relay_secret: Some("old-secret".into()),
            ..Default::default()
        });
        cfg.relays.push(cloud_routers_core::config::RelaySlot {
            id: "s2".into(),
            kind: RELAY_KIND_VERCEL.into(),
            url: Some("https://s2.example".into()),
            ..Default::default()
        });
        cfg.relay_combos
            .push(cloud_routers_core::config::RelayComboConfig {
                name: "chain".into(),
                members: vec!["s1".into(), "s2".into()],
            });
        cfg.active_relay = Some("s1".into());
        cfg.providers.push(ProviderConfig {
            id: "p1".into(),
            name: "P1".into(),
            base_url: "https://api.example/v1".into(),
            relay_id: Some("s1".into()),
            ..Default::default()
        });
        cfg.providers.push(ProviderConfig {
            id: "p2".into(),
            name: "P2".into(),
            base_url: "https://api.example/v1".into(),
            relay_id: Some(cloud_routers_core::config::RELAY_ID_DEFAULT.into()),
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");
        state
            .route_health()
            .note_relay_platform_down("relay:s1", "p1", "platform 403");
        let app = crate::server::build(state.clone());

        // Переименование + новый URL + очистка секрета.
        let (st, v) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/update",
            r#"{"id":"s1","new_id":"s1x","url":"https://new.example","clear_relay_secret":true}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["id"], "s1x");
        assert_eq!(v["renamed"], true);
        let affected: Vec<&str> = v["affected_providers"]
            .as_array()
            .expect("arr")
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        assert!(affected.contains(&"p1"));
        assert!(
            affected.contains(&"p2"),
            "привязка __default__ следует за активным слотом"
        );

        let cfg = state.config();
        let slot = cfg.relays.iter().find(|s| s.id == "s1x").expect("renamed");
        assert_eq!(slot.url.as_deref(), Some("https://new.example"));
        assert!(slot.relay_secret.is_none(), "clear_relay_secret очистил секрет");
        assert_eq!(cfg.active_relay.as_deref(), Some("s1x"));
        assert_eq!(
            cfg.provider("p1").expect("p1").relay_id.as_deref(),
            Some("s1x")
        );
        assert_eq!(
            cfg.provider("p2").expect("p2").relay_id.as_deref(),
            Some(cloud_routers_core::config::RELAY_ID_DEFAULT)
        );
        assert_eq!(
            cfg.relay_combo("chain").expect("chain").members,
            vec!["s1x".to_string(), "s2".to_string()]
        );
        // Старый ключ маршрута мёртв, новый чист: пауза не переезжает на новое имя.
        assert!(!state.route_health().is_degraded("relay:s1"));
        assert!(!state.route_health().is_degraded("relay:s1x"));

        // Имя занято комбо — 400.
        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/update",
            r#"{"id":"s1x","new_id":"chain"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        // Зарезервированное имя — 400.
        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/update",
            r#"{"id":"s1x","new_id":"__default__"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        // Поля прокси у воркера — 400.
        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/update",
            r#"{"id":"s1x","host":"127.0.0.1","port":8080}"#,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        // Несуществующий слот — 404.
        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/update",
            r#"{"id":"nope","new_id":"nope2"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // Прокси-слот: правка параметров и запрет воркер-полей.
        let (st, v) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/create",
            r#"{"id":"px","proxy_type":"http","host":"127.0.0.1","port":8080}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let (st, v) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/update",
            r#"{"id":"px","proxy_type":"socks5","host":"10.0.0.1","port":1080,"username":"u","password":"p"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let cfg = state.config();
        let px = cfg.relays.iter().find(|s| s.id == "px").expect("px");
        assert_eq!(px.proxy_type.as_deref(), Some("socks5"));
        assert_eq!(px.host.as_deref(), Some("10.0.0.1"));
        assert_eq!(px.port, Some(1080));
        assert_eq!(px.proxy_user.as_deref(), Some("u"));
        assert_eq!(px.proxy_password.as_deref(), Some("p"));
        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/update",
            r#"{"id":"px","url":"https://x.example"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "у прокси нет URL воркера");
        let (st, v) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/relay/slots/update",
            r#"{"id":"px","clear_proxy_auth":true}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let cfg = state.config();
        let px = cfg.relays.iter().find(|s| s.id == "px").expect("px");
        assert!(px.proxy_user.is_none() && px.proxy_password.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn relay_slot_test_heals_degraded_route() {
        let base = probe_worker_serve(ProbeWorkerMode::Ok).await;
        let dir = tmp("relay_slot_heal");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.relays.push(cloud_routers_core::config::RelaySlot {
            id: "vercel".into(),
            kind: RELAY_KIND_VERCEL.into(),
            url: Some(base),
            relay_secret: Some("right".into()),
            ..Default::default()
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");
        state
            .route_health()
            .note_relay_platform_down("relay:vercel", "p1", "platform 403");
        assert!(state.route_health().is_degraded("relay:vercel"));

        let app = crate::server::build(state.clone());
        let (st, v) = send_json(
            app,
            axum::http::Method::POST,
            "/api/relay/slots/test",
            r#"{"id":"vercel"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert!(
            !state.route_health().is_degraded("relay:vercel"),
            "успешная проверка слота обязана снять деградацию"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn clients_crud_returns_full_key_once_and_rejects_duplicate() {
        let dir = tmp("clients_crud");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let state = AppState::new(&dir).expect("state");
        let app = crate::server::build(state.clone());

        let (st, v) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/clients",
            r#"{"name":"ZCode"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let uid = v["client"]["uid"].as_str().expect("uid").to_string();
        let key = v["key"].as_str().expect("key").to_string();
        assert!(uid.starts_with("cli_"), "{uid}");
        assert!(key.starts_with("crk_"), "{key}");
        assert!(
            !v["client"].to_string().contains(&key),
            "в объекте client полного ключа нет: {v}"
        );
        assert_eq!(v["client"]["name"], "ZCode");

        // GET отдаёт только маску, полного ключа нет.
        let (st, list) = send_json(app.clone(), axum::http::Method::GET, "/api/clients", "").await;
        assert_eq!(st, StatusCode::OK, "{list}");
        let arr = list["clients"].as_array().expect("clients");
        assert_eq!(arr.len(), 1, "{list}");
        assert_eq!(arr[0]["uid"], uid);
        assert!(arr[0].get("key").is_none(), "{list}");
        assert!(!list.to_string().contains(&key), "ключ не утекает в GET");

        // Дубль ключа → 409.
        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/clients",
            &format!(r#"{{"name":"Other","key":"{key}"}}"#),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        // Пустое имя → 400.
        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::POST,
            "/api/clients",
            r#"{"name":"   "}"#,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // PATCH имени.
        let (st, v) = send_json(
            app.clone(),
            axum::http::Method::PATCH,
            &format!("/api/clients/{uid}"),
            r#"{"name":"ZCode 2"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["client"]["name"], "ZCode 2");

        // PATCH неизвестного → 404.
        let (st, _) = send_json(
            app.clone(),
            axum::http::Method::PATCH,
            "/api/clients/cli_nope",
            r#"{"name":"X"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // DELETE.
        let (st, v) = send_json(
            app.clone(),
            axum::http::Method::DELETE,
            &format!("/api/clients/{uid}"),
            "",
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["deleted"], uid);
        let (st, _) = send_json(
            app,
            axum::http::Method::DELETE,
            &format!("/api/clients/{uid}"),
            "",
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert!(cloud_routers_core::load_config(&dir).clients.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn usage_reports_clients_per_day_and_orphans() {
        let dir = tmp("usage_clients_api");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.clients.push(cloud_routers_core::ClientConfig {
            uid: "cli_a".into(),
            name: "ZCode".into(),
            key: "crk_aaaaaaaaaaaaaaaa".into(),
            created_at_unix: 1,
        });
        cfg.clients.push(cloud_routers_core::ClientConfig {
            uid: "cli_b".into(),
            name: "King Orch".into(),
            key: "crk_bbbbbbbbbbbbbbbb".into(),
            created_at_unix: 1,
        });
        core_store::save(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");
        let today = crate::usage_store::today_utc();
        state.usage().record_client_at(&today, "cli_a", true);
        state.usage().record_client_at(&today, "cli_a", true);
        state.usage().record_client_at(&today, "cli_a", false);
        state.usage().record_client_at(&today, "cli_b", true);
        state
            .usage()
            .record_client_at(&today, cloud_routers_core::usage::UNKNOWN_CLIENT_UID, false);
        state.usage().record_client_at(&today, "cli_gone", true);
        let app = crate::server::build(state.clone());

        let (st, v) = send_json(app, axum::http::Method::GET, "/api/usage?days=7", "").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let rows = v["clients"].as_array().expect("clients");
        let names: Vec<&str> = rows
            .iter()
            .filter_map(|r| r["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["ZCode", "King Orch", "Удалённый ключ", "Без подписи"],
            "порядок: in_config → ok desc, затем осиротевшие: {v}"
        );
        assert_eq!(rows[0]["uid"], "cli_a");
        assert_eq!(rows[0]["ok"], 2);
        assert_eq!(rows[0]["failed"], 1);
        assert_eq!(rows[0]["total"], 3);
        assert_eq!(rows[0]["in_config"], true);
        assert_eq!(rows[2]["in_config"], false);
        assert_eq!(rows[2]["ok"], 1);
        assert_eq!(rows[3]["failed"], 1);
        assert!(
            !v.to_string().contains("crk_aaaaaaaaaaaaaaaa"),
            "полный ключ источника в /api/usage не отдаётся"
        );

        let day = v["daily"]
            .as_array()
            .expect("daily")
            .iter()
            .find(|d| d["date"] == today.as_str())
            .expect("сегодняшний ряд");
        assert_eq!(day["clients"]["cli_a"]["ok"], 2);
        assert_eq!(day["clients"]["cli_a"]["failed"], 1);
        assert_eq!(day["clients"]["cli_a"]["total"], 3);
        assert_eq!(day["clients"]["cli_b"]["ok"], 1);
        assert_eq!(day["client_totals"]["ok"], 4);
        assert_eq!(day["client_totals"]["failed"], 2);
        assert_eq!(day["client_totals"]["total"], 6);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
