//! Проверка API-ключей Gemini-провайдера через эндпоинт `:countTokens`.
//!
//! ## Почему именно `:countTokens`
//!
//! Лимиты Google AI Studio у пользователей тарифицируются по запросам к
//! генерации (`generateContent` и прочие). `:countTokens` — служебный эндпоинт,
//! который пользователь подтверждённым вручную рецептом (POST
//! `/v1beta/models/{model}:countTokens` с заголовком `x-goog-api-key`) проверил
//! на практике: аутентификация ключа происходит, а дневной лимит не тратится.
//! Кодовая гарантия против расхода лимита — тест
//! [`tests::target_url_is_count_tokens_only`]: по адресу, отличному от
//! `…:countTokens`, запрос построить нельзя.
//!
//! ## Модели проверки
//!
//! Смысл проверки — «сколько у ключа осталось рабочих лимитов» на конкретной
//! модели, поэтому модель выбирает пользователь в дашборде (запрос 25.10.2026).
//! Без явного списка берётся первый `gemini…` из моделей провайдера, а при
//! пустом списке — [`GEMINI_CHECK_FALLBACK_MODEL`] (страховка, не источник
//! правды: правильный список даёт кнопка «Обновить модели»).
//!
//! ## Правила
//!
//! - Провайдер считается Gemini по host'у `generativelanguage.googleapis.com`
//!   ([`is_gemini_provider`] — SSOT и для поля `is_gemini` в DTO дашборда).
//! - База провайдера — OpenAI-совместимая (`…/v1beta/openai`), нативный
//!   эндпоинт живёт без `/openai`: [`gemini_native_root`] отрезает суффикс
//!   (или дописывает `/v1beta`).
//! - Маршрут подчиняется привязке провайдера к слоту релея `relay_id` (та же
//!   правда, что у прокси чатов): релей берётся из
//!   [`crate::upstream::relay_route_base`], «слот удалён / URL не задан /
//!   без секрета» — жёсткая ошибка, молчаливого прямого запроса нет.
//! - Проверка — диагностика, **не ротация**: конфиг не мутируется, кулдауны
//!   и `is_active` остаются как были.
//! - Запросы последовательные (ключ × модель за раз), таймаут 15 c на запрос,
//!   вердикты классифицирует чистая [`classify_key_check`].

use cloud_routers_core::config::{AccountKey, GatewayConfig, ProviderConfig};
use serde::Serialize;

use crate::app::AppState;
use crate::logbuf::mask_secret;
use crate::upstream::{ResolvedRoute, HDR_RELAY_TOKEN, HDR_TARGET_URL};

/// Запасная модель для проверки, если выбранного/найденного списка нет.
///
/// Обновлена на `gemini-3.8-flash` (инцидент 25.10.2026): `gemini-2.0-flash`
/// отключён upstream — Google в теле 404 прямо рекомендует `gemini-3.8-flash`,
/// и все ключи получали «неизвестно» по вине этой константы, а не ключей.
pub const GEMINI_CHECK_FALLBACK_MODEL: &str = "gemini-3.8-flash";

/// Максимум моделей в одном прогоне проверки (защита от «проверить всё»).
pub const MAX_CHECK_MODELS: usize = 10;

/// Таймаут одного HTTP-запроса.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Хвост, до которого обрезается текст неудачного ответа в `detail`.
const DETAIL_MAX_CHARS: usize = 300;

/// Итог проверки одного ключа по одной модели.
#[derive(Debug, Clone, Serialize)]
pub struct KeyCheckResult {
    /// Неизменяемая идентичность ключа — по ней дашборд сопоставляет строку
    /// результата с ключом даже при дубле `id`.
    pub uid: String,
    pub key_id: String,
    /// Имя, заданное пользователем (может отсутствовать — см. `AccountKey`).
    pub name: Option<String>,
    /// Маска секрета (`AQ.Ab8…`) — секрет целиком наружу не уходит.
    pub masked: String,
    /// Модель, по которой шёл запрос (`models/`-префикс снят); для
    /// OpenRouter — маркер цели `"key"` (эндпоинт ключевой, не модельный).
    pub model: String,
    pub status: Option<u16>,
    pub verdict: CheckVerdict,
    /// Причина по-человечески (начало тела ответа либо ошибка сети).
    /// Для валидного ключа OpenRouter пуста — всё структурно распарсено.
    pub detail: String,
    /// Данные ключа OpenRouter (тир, расход, лимиты) — только для
    /// [`KeyCheckKind::OpenRouterKeyInfo`], иначе `None`.
    pub openrouter: Option<crate::openrouter_check::OpenRouterKeyInfo>,
    /// Остаток бесплатной квоты TokenHarbor — только для
    /// [`KeyCheckKind::TokenHarborAllowance`], иначе `None`.
    ///
    /// Лежит в результате ключа (а не в сводке), потому что дашборд рисует
    /// полосу рядом со строкой ключа. Значение аккаунтное: у разных аккаунтов
    /// блоки разные; только ключи одного аккаунта имеют общий пул.
    pub allowance: Option<crate::tokenharbor_check::TokenHarborAllowanceDto>,
    /// Остаток бесплатных запросов SandBase за сегодня (UTC) — только для
    /// [`KeyCheckKind::SandBaseFreeQuota`], иначе `None`.
    ///
    /// Лежит в результате ключа, потому что показания **per-org**: каждый ключ
    /// SandBase — отдельная организация со своим счётчиком 200/сутки.
    pub sandbase_quota: Option<crate::sandbase_check::SandBaseFreeQuotaDto>,
    /// Баланс и оценка дневного пула `:free` Infron — только для
    /// [`KeyCheckKind::InfronBalance`], иначе `None`.
    ///
    /// Баланс — платформа; счётчик — локальная оценка через шлюз
    /// (группируется по `account_name`, см. [`crate::infron_check`]).
    pub infron_quota: Option<crate::infron_check::InfronQuotaDto>,
}

/// Вердикт по ключу.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckVerdict {
    /// Аутентификация прошла.
    Valid,
    /// Ключ отклонён провайдером (401/403 или явный `API key not valid`).
    Invalid,
    /// Аутентификация прошла, но сейчас сработал лимит (429).
    ValidLimited,
    /// Ответ, по которому вердикт дать нельзя.
    Unknown,
}

/// Свод проверки по провайдеру.
#[derive(Debug, Clone, Serialize)]
pub struct KeyCheckSummary {
    /// Модели, по которым шёл запрос (в порядке прогона).
    pub models: Vec<String>,
    /// Запросы шли через релей (слот релея, привязанный провайдеру).
    pub via_relay: bool,
    /// Счётчик бесплатных (`:free`) запросов на день — только для
    /// OpenRouter-проверки ([`FreeUsageDto`]), иначе `None`.
    pub free_usage: Option<FreeUsageDto>,
    pub results: Vec<KeyCheckResult>,
}

/// Точная дневная квота бесплатных запросов аккаунта OpenRouter
/// (`data.free_model_daily_requests` из `GET /api/v1/key`).
///
/// Источник истины — платформа: учитывает запросы мимо шлюза, сбрасывается
/// в 00:00 UTC. `None` — блок не пришёл (старый API, BYOK, освобождён от
/// лимита) → в UI «лимит неизвестен», а не выдуманная цифра.
#[derive(Debug, Clone, Serialize)]
pub struct FreeUsageDto {
    pub provider_id: String,
    /// Ключ дня (UTC `ГГГГ-ММ-ДД`) — сброс квоты в 00:00 UTC.
    pub ymd: String,
    /// Засчитано платформой за сегодня.
    pub used: u64,
    /// Реальный дневной потолок аккаунта.
    pub limit: u64,
    /// Остаток до сброса — истина платформы, не `limit - used`.
    pub remaining: u64,
}

/// Провайдер Gemini? SSOT: используется и хендлером проверки, и полем
/// `is_gemini` в `ProviderDto` (дашборд решает по полю DTO, не по своей копии).
pub fn is_gemini_provider(p: &ProviderConfig) -> bool {
    p.base_url
        .to_ascii_lowercase()
        .contains("generativelanguage.googleapis.com")
}

/// Какая проверка ключей применима к провайдеру.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyCheckKind {
    /// Gemini: `POST /models/{model}:countTokens` с `x-goog-api-key`.
    GeminiCountTokens,
    /// OpenRouter: `GET /key` с `Authorization: Bearer` (см. [`crate::openrouter_check`]).
    OpenRouterKeyInfo,
    /// TokenHarbor: `GET /api/cli/free-tier` с `Authorization: Bearer`
    /// (см. [`crate::tokenharbor_check`]) — остаток бесплатной квоты.
    TokenHarborAllowance,
    /// SandBase: `GET /v1/account/history` за текущие UTC-сутки
    /// (см. [`crate::sandbase_check`]) — использовано/осталось free-запросов.
    SandBaseFreeQuota,
    /// Infron: `GET api.onerouter.pro/v1/balance` с `Authorization: Bearer`
    /// (см. [`crate::infron_check`]) — баланс-гейт ≥ $5 + локальная оценка
    /// дневного пула `:free` (1000/аккаунт) из книги учёта шлюза.
    InfronBalance,
}

impl KeyCheckKind {
    /// Строка для DTO (`key_check` в `ProviderDto`) и дашборда.
    pub fn as_str(self) -> &'static str {
        match self {
            KeyCheckKind::GeminiCountTokens => "gemini",
            KeyCheckKind::OpenRouterKeyInfo => "openrouter",
            KeyCheckKind::TokenHarborAllowance => "tokenharbor",
            KeyCheckKind::SandBaseFreeQuota => "sandbase",
            KeyCheckKind::InfronBalance => "infron",
        }
    }
}

/// Какая проверка применима к провайдеру (SSOT для DTO и хендлера):
/// `None` — апстрим не поддерживает проверку ключей.
pub fn key_check_kind(p: &ProviderConfig) -> Option<KeyCheckKind> {
    if is_gemini_provider(p) {
        Some(KeyCheckKind::GeminiCountTokens)
    } else if crate::openrouter_check::is_openrouter_provider(p) {
        Some(KeyCheckKind::OpenRouterKeyInfo)
    } else if crate::tokenharbor_check::is_tokenharbor_provider(p) {
        Some(KeyCheckKind::TokenHarborAllowance)
    } else if crate::sandbase_check::is_sandbase_provider(p) {
        Some(KeyCheckKind::SandBaseFreeQuota)
    } else if crate::infron_check::is_infron_provider(p) {
        Some(KeyCheckKind::InfronBalance)
    } else {
        None
    }
}

/// Нативный root Gemini для base_url провайдера.
///
/// База провайдера — OpenAI-совместимая: `…/v1beta/openai` (из каталога
/// пресетов). Нативный countTokens-эндпоинт живёт без `/openai`, поэтому:
/// суффикс `/openai` отрезается, а если после этого `/v1beta` нет —
/// дописывается. Завершающие `/` снимает `trim_base_url`.
pub fn gemini_native_root(base_url: &str) -> String {
    let trimmed = cloud_routers_core::config::trim_base_url(base_url);
    let no_openai = trimmed.strip_suffix("/openai").unwrap_or(&trimmed);
    if no_openai.ends_with("/v1beta") {
        no_openai.to_string()
    } else {
        format!("{no_openai}/v1beta")
    }
}

/// Кандидат модели по умолчанию: первый `gemini…` из списка провайдера,
/// префикс `models/` отрезается; списка нет — `GEMINI_CHECK_FALLBACK_MODEL`.
pub fn model_candidate(p: &ProviderConfig) -> String {
    p.models
        .iter()
        .map(|m| m.id.trim())
        // Литеральная запись апстрима вида «models/gemini-2.5-pro» встречается
        // у каталогов: проверим «gemini» уже после отрезания префикса.
        .map(|id| id.strip_prefix("models/").unwrap_or(id))
        .find(|id| id.starts_with("gemini"))
        .map(str::to_string)
        .unwrap_or_else(|| GEMINI_CHECK_FALLBACK_MODEL.to_string())
}

/// Санитайзинг пользовательского списка моделей: трим, снятие префикса
/// `models/`, пустые отбрасываются, дубли схлопываются, кап
/// [`MAX_CHECK_MODELS`] (лишнее молча не теряем — тест закрепляет порядок).
pub fn sanitize_check_models(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(raw.len());
    for m in raw {
        let trimmed = m.trim();
        let id = trimmed.strip_prefix("models/").unwrap_or(trimmed);
        if id.is_empty() || out.iter().any(|x| x == id) {
            continue;
        }
        out.push(id.to_string());
        if out.len() >= MAX_CHECK_MODELS {
            break;
        }
    }
    out
}

/// Чистый классификатор ответа → вердикт.
///
/// Правило не осуждать ключ за «unknown»: 400 без валидного текста ошибки
/// означает нечитаемый запрос, а его обязан исправлять код, а не ключ.
pub fn classify_key_check(status: Option<u16>, body: &str) -> CheckVerdict {
    let low = body.to_ascii_lowercase();
    match status {
        Some(200) => CheckVerdict::Valid,
        Some(429) => CheckVerdict::ValidLimited,
        Some(401 | 403) => CheckVerdict::Invalid,
        Some(400) => {
            if low.contains("api key not valid") || low.contains("api_key_invalid") {
                CheckVerdict::Invalid
            } else {
                CheckVerdict::Unknown
            }
        }
        _ => CheckVerdict::Unknown,
    }
}

/// Маршрут и цели проверки — всё, что вычисляется ДО сети.
#[derive(Debug, Clone)]
pub struct CheckPlan {
    /// Род проверки: определяет метод, авторизацию и классификацию ответа.
    pub kind: KeyCheckKind,
    pub models: Vec<String>,
    pub via_relay: bool,
    /// Сетевой прокси плана (слот вида proxy): URL запроса остаётся прямым,
    /// клиент — выделенный. `None` при воркер-релее и прямых проверках.
    pub proxy: Option<crate::upstream::ProxySpec>,
    /// Абсолютные URL целей: у Gemini `{root}/models/{model}:countTokens` —
    /// по одному на модель; у OpenRouter один `GET {base}/key`.
    pub target_urls: Vec<String>,
}

/// URL цели проверки для одной модели (модульный тест закрепляет его форму).
fn check_target_url(base: &str, model: &str) -> Result<String, String> {
    let base = base.trim();
    if base.is_empty() {
        return Err("у провайдера нет адреса — проверять нечего".to_string());
    }
    Ok(format!(
        "{}/models/{model}:countTokens",
        gemini_native_root(base)
    ))
}

/// Проверка маршрута и целей ДО сети. Все причины отказа — понятные строки,
/// которые попадают в тост дашборда без доработок. Диспетчер по роду проверки:
/// gemini → прежний план, openrouter → план из [`crate::openrouter_check`].
pub fn build_check_plan(
    provider: &ProviderConfig,
    config: &GatewayConfig,
    requested: Option<&[String]>,
) -> Result<CheckPlan, String> {
    match key_check_kind(provider) {
        Some(KeyCheckKind::GeminiCountTokens) => build_gemini_plan(provider, config, requested),
        Some(KeyCheckKind::OpenRouterKeyInfo) => {
            crate::openrouter_check::build_openrouter_plan(provider, config)
        }
        Some(KeyCheckKind::TokenHarborAllowance) => {
            crate::tokenharbor_check::build_tokenharbor_plan(provider, config)
        }
        Some(KeyCheckKind::SandBaseFreeQuota) => {
            crate::sandbase_check::build_sandbase_plan(provider, config)
        }
        Some(KeyCheckKind::InfronBalance) => {
            crate::infron_check::build_infron_plan(provider, config)
        }
        None => Err(format!(
            "«{}» — проверка ключей для этого апстрима не поддерживается (нужен Gemini, OpenRouter, TokenHarbor, SandBase или Infron)",
            provider.name
        )),
    }
}

/// Gemini-план: `countTokens`-цели по моделям (бывшее тело `build_check_plan`
/// до появления диспетчера — вызов идёт только через него).
fn build_gemini_plan(
    provider: &ProviderConfig,
    config: &GatewayConfig,
    requested: Option<&[String]>,
) -> Result<CheckPlan, String> {
    // Список моделей: явный выбор пользователя; пустой после санитайзинга или
    // не заданный — дефолтный кандидат провайдера.
    let models = match requested.map(sanitize_check_models) {
        Some(list) if !list.is_empty() => list,
        _ => vec![model_candidate(provider)],
    };
    let target_urls = models
        .iter()
        .map(|model| check_target_url(&provider.base_url, model))
        .collect::<Result<Vec<_>, _>>()?;
    let via_relay = provider.relay_id.is_some();
    let proxy = resolve_plan_route(provider, config)?;
    Ok(CheckPlan {
        kind: KeyCheckKind::GeminiCountTokens,
        models,
        via_relay,
        proxy,
        target_urls,
    })
}

/// Разрешение вида слота для плана проверки — SSOT для Gemini- и
/// OpenRouter-планов: прокси-слот даёт спеку прокси, воркер-слот проходит
/// существующий релей-гейт ([`ensure_relay_route`]).
pub fn resolve_plan_route(
    provider: &ProviderConfig,
    config: &GatewayConfig,
) -> Result<Option<crate::upstream::ProxySpec>, String> {
    if provider.relay_id.is_none() {
        return Ok(None);
    }
    let slot = crate::upstream::provider_relay_slot(provider, config)?;
    if slot.kind == cloud_routers_core::config::RELAY_KIND_PROXY {
        Ok(Some(crate::upstream::proxy_spec_from_slot(slot)?))
    } else {
        ensure_relay_route(provider, config)?;
        Ok(None)
    }
}

/// Релей-гейт плана проверки: слот существует (иначе жёсткая ошибка —
/// молчаливого прямого запроса нет), URL валиден, секрет релея задан.
/// Общий для Gemini и OpenRouter — SSOT причины отказа.
pub fn ensure_relay_route(provider: &ProviderConfig, config: &GatewayConfig) -> Result<(), String> {
    // Общий helper релея: «слот удалён / URL не задан / без схемы» —
    // жёсткая ошибка, молчаливого прямого запроса нет.
    crate::upstream::relay_route_base(provider, config)?;
    let token_owned = crate::upstream::relay_route_token(provider, config)?;
    let token = token_owned
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    if token.is_none() {
        return Err(
            "релей настроен, но секрет релея не задан — впишите его в воркер (кнопка \
             «Показать секрет RELAY_TOKEN» на вкладке «Релей») либо отвяжите релей \
             в карточке провайдера"
                .to_string(),
        );
    }
    Ok(())
}

/// Выполнить готовый [`CheckPlan`] против активных ключей провайдера.
///
/// Поднят в отдельную функцию ради интеграционных тестов: mock-апстрим живёт
/// на 127.0.0.1, а значит host-проверку [`is_gemini_provider`] он не проходит;
/// тест свободен собрать план на мок-URL и прогнать реальную сеть.
pub async fn run_plan(
    state: &AppState,
    provider: &ProviderConfig,
    plan: CheckPlan,
) -> Result<KeyCheckSummary, String> {
    run_plan_with_interval(
        state,
        provider,
        plan,
        crate::tokenharbor_check::MIN_ALLOWANCE_INTERVAL,
    )
    .await
}

/// Тестовый вход меняет только локальный минимальный интервал пейсинга.
/// Серверный `Retry-After` по-прежнему читается и применяется без подмены.
#[cfg(test)]
pub(crate) async fn run_plan_with_interval(
    state: &AppState,
    provider: &ProviderConfig,
    plan: CheckPlan,
    tokenharbor_minimum_interval: std::time::Duration,
) -> Result<KeyCheckSummary, String> {
    run_plan_inner(state, provider, plan, tokenharbor_minimum_interval).await
}

#[cfg(not(test))]
async fn run_plan_with_interval(
    state: &AppState,
    provider: &ProviderConfig,
    plan: CheckPlan,
    tokenharbor_minimum_interval: std::time::Duration,
) -> Result<KeyCheckSummary, String> {
    run_plan_inner(state, provider, plan, tokenharbor_minimum_interval).await
}

async fn run_plan_inner(
    state: &AppState,
    provider: &ProviderConfig,
    plan: CheckPlan,
    tokenharbor_minimum_interval: std::time::Duration,
) -> Result<KeyCheckSummary, String> {
    run_plan_inner_sink(
        state,
        provider,
        plan,
        tokenharbor_minimum_interval,
        &mut crate::tokenharbor_check::NoopSink,
        false,
    )
    .await
}

/// Полная проверка провайдера со стримом NDJSON-событий (только TokenHarbor):
/// план строится как обычно, события серии уходят в `sink` по мере готовности
/// ключей. Не-TokenHarbor планы sink не используют (стрим для них не обещан).
pub async fn check_provider_keys_streamed(
    state: &AppState,
    provider: &ProviderConfig,
    requested: Option<&[String]>,
    sink: &mut dyn crate::tokenharbor_check::CheckEventSink,
) -> Result<KeyCheckSummary, String> {
    let plan = build_check_plan(provider, &state.config(), requested)?;
    let minimum = crate::tokenharbor_check::MIN_ALLOWANCE_INTERVAL;
    run_plan_inner_sink(state, provider, plan, minimum, sink, false).await
}

/// Тихая проверка TokenHarbor для фоновой серии обновления снимков квот:
/// те же запросы и пейсер, но без построчных host_info в журнале.
/// События идут в `sink` координатора (подписчики получают прогресс фона).
pub(crate) async fn check_tokenharbor_provider_quiet(
    state: &AppState,
    provider: &ProviderConfig,
    sink: &mut dyn crate::tokenharbor_check::CheckEventSink,
) -> Result<KeyCheckSummary, String> {
    let plan = build_check_plan(provider, &state.config(), None)?;
    let minimum = crate::tokenharbor_check::MIN_ALLOWANCE_INTERVAL;
    run_plan_inner_sink(state, provider, plan, minimum, sink, true).await
}

async fn run_plan_inner_sink(
    state: &AppState,
    provider: &ProviderConfig,
    plan: CheckPlan,
    tokenharbor_minimum_interval: std::time::Duration,
    sink: &mut dyn crate::tokenharbor_check::CheckEventSink,
    quiet: bool,
) -> Result<KeyCheckSummary, String> {
    if plan.kind == KeyCheckKind::TokenHarborAllowance {
        return crate::tokenharbor_check::run_paced_plan_events(
            state,
            provider,
            plan,
            tokenharbor_minimum_interval,
            sink,
            quiet,
        )
        .await;
    }
    let keys: Vec<AccountKey> = provider
        .keys
        .iter()
        .filter(|k| k.is_active && !k.key.trim().is_empty())
        .cloned()
        .collect();
    if keys.is_empty() {
        return Err(format!(
            "у провайдера «{}» нет активных ключей для проверки",
            provider.name
        ));
    }

    let config = state.config();
    let default_client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|e| {
            format!(
                "не удалось собрать HTTP-клиент: {}",
                crate::neterr::chain_text(&e)
            )
        })?;
    // Кандидаты маршрута строятся один раз на цель: комбо релеев даёт цепочку
    // слотов, одиночная привязка — один слот, без привязки — прямой запрос.
    let mut candidates_by_target: Vec<Vec<CheckCandidate>> =
        Vec::with_capacity(plan.target_urls.len());
    for target in &plan.target_urls {
        let mut candidates =
            build_check_candidates(provider, &config, target, default_client.clone())?;
        // Ручные тестовые планы могут нести прокси-спеку без relay_id.
        if provider.relay_id.is_none() {
            if let Some(spec) = plan.proxy.as_ref() {
                if let Some(first) = candidates.first_mut() {
                    first.route = ResolvedRoute {
                        slot_id: None,
                        combo_name: None,
                        route: crate::upstream::Route::Proxied {
                            url: target.clone(),
                            proxy: spec.clone(),
                        },
                    };
                    first.client = crate::app::build_proxy_client(spec)?;
                    first.route_key = first.route.route_key();
                }
            }
        }
        candidates_by_target.push(candidates);
    }

    // Метод и способ авторизации — по роду проверки: Gemini шлёт POST с
    // JSON-телом (`x-goog-api-key`), OpenRouter — GET без тела (Bearer).
    let (method, auth, json_body): (reqwest::Method, CheckAuth, Option<&str>) = match plan.kind {
        KeyCheckKind::GeminiCountTokens => (
            reqwest::Method::POST,
            CheckAuth::GoogApiKey,
            Some(GEMINI_CHECK_BODY),
        ),
        KeyCheckKind::OpenRouterKeyInfo => (reqwest::Method::GET, CheckAuth::Bearer, None),
        KeyCheckKind::TokenHarborAllowance => (reqwest::Method::GET, CheckAuth::Bearer, None),
        KeyCheckKind::SandBaseFreeQuota => (reqwest::Method::GET, CheckAuth::Bearer, None),
        KeyCheckKind::InfronBalance => (reqwest::Method::GET, CheckAuth::Bearer, None),
    };

    // Infron: локальная оценка дневного пула — снимок книги учёта ОДИН раз
    // перед циклом (не на каждом ключе), день — UTC (сброс пула 00:00 UTC).
    let infron_snapshot = if plan.kind == KeyCheckKind::InfronBalance {
        Some(state.usage().snapshot())
    } else {
        None
    };
    let infron_ymd = crate::usage_store::today_utc();
    // account_name по uid — только для группировки после прогона; наружу
    // (дашборд/журнал) почта аккаунта не уходит.
    let mut infron_accounts: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();

    let mut results = Vec::with_capacity(keys.len() * plan.models.len());
    for item in &keys {
        for (model_idx, model) in plan.models.iter().enumerate() {
            let candidates = &candidates_by_target[model_idx];
            // Последовательно по одному запросу: спешки нет, а «выстрелы
            // пачкой» для релея и лимитов лишние.
            let CheckResponse {
                status,
                body,
                transport,
                ..
            } = send_via_candidates(
                state,
                provider,
                &config,
                candidates,
                // Method не Copy — клон дёшев (внутри Arc).
                method.clone(),
                auth,
                json_body,
                &item.key,
            )
            .await;
            let openrouter_info = match plan.kind {
                KeyCheckKind::OpenRouterKeyInfo => crate::openrouter_check::parse_key_info(&body),
                KeyCheckKind::GeminiCountTokens
                | KeyCheckKind::TokenHarborAllowance
                | KeyCheckKind::SandBaseFreeQuota
                | KeyCheckKind::InfronBalance => None,
            };
            // Остаток квоты TokenHarbor: сырой ответ + серверный срез времени
            // на момент разбора (по нему дашборд считает тикающий отсчёт).
            let allowance_info = match plan.kind {
                KeyCheckKind::TokenHarborAllowance => {
                    crate::tokenharbor_check::parse_allowance(&body).map(|raw| {
                        crate::tokenharbor_check::allowance_dto(&raw, chrono::Utc::now())
                    })
                }
                KeyCheckKind::GeminiCountTokens
                | KeyCheckKind::OpenRouterKeyInfo
                | KeyCheckKind::SandBaseFreeQuota
                | KeyCheckKind::InfronBalance => None,
            };
            // Остаток free-запросов SandBase: `total` истории за UTC-сутки →
            // DTO с лимитом и отсчётом до 00:00 UTC.
            let sandbase_quota = match plan.kind {
                KeyCheckKind::SandBaseFreeQuota => {
                    crate::sandbase_check::parse_history_total(&body).map(|used| {
                        crate::sandbase_check::quota_dto(
                            used,
                            plan.models.clone(),
                            chrono::Utc::now(),
                        )
                    })
                }
                KeyCheckKind::GeminiCountTokens
                | KeyCheckKind::OpenRouterKeyInfo
                | KeyCheckKind::TokenHarborAllowance
                | KeyCheckKind::InfronBalance => None,
            };
            // Infron: баланс с платформы + локальная оценка из снимка книги.
            // DTO строится ДАЖЕ при сбое чтения баланса (Q6): плашка покажет
            // «баланс не прочитан» и локальный счётчик через шлюз.
            let infron_quota_dto = match plan.kind {
                KeyCheckKind::InfronBalance => {
                    let parsed = crate::infron_check::parse_balance(&body);
                    infron_accounts.insert(
                        item.uid.clone(),
                        parsed.as_ref().and_then(|b| b.account_name.clone()),
                    );
                    let totals = infron_snapshot.as_ref().and_then(|ledger| {
                        crate::infron_check::totals_for_key(
                            ledger,
                            &provider.id,
                            &item.uid,
                            &infron_ymd,
                        )
                    });
                    let balance = parsed.map(|b| b.credit_balance);
                    Some(crate::infron_check::quota_dto(
                        balance,
                        totals.as_ref(),
                        chrono::Utc::now(),
                    ))
                }
                KeyCheckKind::GeminiCountTokens
                | KeyCheckKind::OpenRouterKeyInfo
                | KeyCheckKind::TokenHarborAllowance
                | KeyCheckKind::SandBaseFreeQuota => None,
            };
            let verdict = match plan.kind {
                KeyCheckKind::GeminiCountTokens => classify_key_check(status, &body),
                KeyCheckKind::OpenRouterKeyInfo => {
                    crate::openrouter_check::classify_openrouter(status, &body)
                }
                KeyCheckKind::TokenHarborAllowance => {
                    crate::tokenharbor_check::classify_tokenharbor(status, &body)
                }
                KeyCheckKind::SandBaseFreeQuota => {
                    crate::sandbase_check::classify_sandbase(status, &body)
                }
                KeyCheckKind::InfronBalance => crate::infron_check::classify_infron(status, &body),
            };
            let masked = mask_secret(&item.key);
            // Лейбл ключа в журнале: uid + id/имя + маска секрета. Без uid
            // строка «ключ k4» не говорит, какой из двух ключей с одинаковым
            // id проверялся (живой баг: два `k4` у sandbase).
            let key_label = match item.name.as_deref() {
                Some(n) => format!("{} «{n}» uid={} ({masked})", item.id, item.uid),
                None => format!("{} uid={} ({masked})", item.id, item.uid),
            };
            // Лейбл цели в журнале: у Gemini это модель, у OpenRouter —
            // ключевой эндпоинт с тиром («модель key» вводило бы в заблуждение).
            let target_label = match plan.kind {
                KeyCheckKind::GeminiCountTokens => format!("модель {model}"),
                KeyCheckKind::OpenRouterKeyInfo => {
                    let tier = openrouter_info
                        .as_ref()
                        .and_then(|i| i.is_free_tier)
                        .map(|f| if f { "free" } else { "paid" })
                        .unwrap_or("неизвестен");
                    // Дневную квоту :free-моделей печатаем рядом с тиром (по
                    // образцу TokenHarbor/SandBase): из журнала видно, откуда
                    // взялись «0 из 1000» и 429. Секретов тут нет — только
                    // счётчики аккаунта.
                    match openrouter_info
                        .as_ref()
                        .and_then(|i| i.free_model_daily_requests.as_ref())
                    {
                        Some(q) => format!(
                            "/key, тир {tier}, free-запросы: {}/{} (осталось {})",
                            q.used, q.limit, q.remaining
                        ),
                        None => format!("/key, тир {tier}"),
                    }
                }
                KeyCheckKind::TokenHarborAllowance => match allowance_info.as_ref() {
                    Some(a) => format!(
                        "/api/cli/free-tier, осталось {}% (сброс через {})",
                        a.remaining_pct, a.time_left_text
                    ),
                    None => "/api/cli/free-tier".to_string(),
                },
                KeyCheckKind::SandBaseFreeQuota => match sandbase_quota.as_ref() {
                    Some(q) if q.limit_known => format!(
                        "free-запросы за сегодня: {}/{} (сброс через {})",
                        q.used, q.limit, q.time_left_text
                    ),
                    Some(q) => format!(
                        "free-запросы за сегодня: {} (лимит выше {}, сброс через {})",
                        q.used, q.limit, q.time_left_text
                    ),
                    None => "/account/history".to_string(),
                },
                KeyCheckKind::InfronBalance => match infron_quota_dto.as_ref() {
                    // В журнале — только баланс и счётчики: account_name
                    // (почта аккаунта) в лог не пишем.
                    Some(q) => match q.credit_balance {
                        Some(b) if q.limit_known => format!(
                            "/v1/balance, баланс ${b:.2}, через шлюз: {}/{} (осталось ≈ {}, сброс через {})",
                            q.used, q.limit, q.remaining, q.time_left_text
                        ),
                        Some(b) => format!(
                            "/v1/balance, баланс ${b:.2}, через шлюз: {} (лимит выше {}, сброс через {})",
                            q.used, q.limit, q.time_left_text
                        ),
                        None => format!(
                            "/v1/balance не прочитан, через шлюз: {}/{} (сброс через {})",
                            q.used, q.limit, q.time_left_text
                        ),
                    },
                    None => "/v1/balance".to_string(),
                },
            };
            // Для валидного ключа структурированных проверок (OpenRouter,
            // TokenHarbor) тело 200 — распарсенный JSON: в detail его не тащим
            // (структурные поля показывает дашборд); Invalid/Unknown оставляют
            // тело — там объяснение причины.
            let structured = matches!(
                plan.kind,
                KeyCheckKind::OpenRouterKeyInfo
                    | KeyCheckKind::TokenHarborAllowance
                    | KeyCheckKind::SandBaseFreeQuota
                    | KeyCheckKind::InfronBalance
            );
            let detail = if structured && verdict == CheckVerdict::Valid {
                String::new()
            } else {
                truncate_detail(&body)
            };
            // Тело ошибки апстрима (например, 404 «model … is no longer
            // available») обязано доживать в журнале — только по вердиктам,
            // где оно объясняет причину (запрос 25.10.2026).
            let _ = match verdict {
                CheckVerdict::Valid => state.events().host_info(format!(
                    "ключ {} {key_label}: {target_label}: валиден (HTTP {})",
                    provider.id,
                    status.unwrap_or(0)
                )),
                CheckVerdict::ValidLimited => state.events().host_info(format!(
                    "ключ {} {key_label}: {target_label}: валиден, сейчас в лимите (HTTP 429)",
                    provider.id
                )),
                CheckVerdict::Invalid => state.events().host_warn(format!(
                    "ключ {} {key_label}: {target_label}: отвергнут (HTTP {}) — {detail}",
                    provider.id,
                    status.unwrap_or(0)
                )),
                CheckVerdict::Unknown => state.events().host_error(format!(
                    "ключ {} {key_label}: {target_label}: непонятный ответ (HTTP {}) — ключ не осуждён — {detail}",
                    provider.id,
                    status.unwrap_or(0)
                )),
            };
            results.push(KeyCheckResult {
                uid: item.uid.clone(),
                key_id: item.id.clone(),
                name: item.name.clone(),
                masked,
                model: model.clone(),
                status,
                verdict,
                detail,
                openrouter: openrouter_info,
                allowance: allowance_info,
                sandbase_quota,
                infron_quota: infron_quota_dto,
            });
        }
    }

    // SandBase: при нескольких `:free`-моделях каталога план даёт по строке на
    // модель, а дневной счётчик общий на организацию → суммируем `used` внутри
    // uid ключа и оставляем одну строку на ключ (у ключей SandBase разные org,
    // поэтому между ключами не суммируем).
    if plan.kind == KeyCheckKind::SandBaseFreeQuota {
        let mut sums: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
        for r in &results {
            if let Some(q) = &r.sandbase_quota {
                *sums.entry(r.uid.clone()).or_insert(0) += q.used;
            }
        }
        let mut kept: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut i = 0;
        while i < results.len() {
            let first = kept.insert(results[i].uid.clone());
            if !first {
                results.remove(i);
                continue;
            }
            let uid = results[i].uid.clone();
            if let Some(q) = results[i].sandbase_quota.as_mut() {
                let total = sums.get(&uid).copied().unwrap_or(q.used);
                q.set_used(total);
            }
            i += 1;
        }
    }

    // Infron: пул 1000/день — аккаунтный. Ключи с одинаковым account_name
    // суммируем в общий счётчик (Q1 спеца); разный/непрочитанный — отдельно.
    if plan.kind == KeyCheckKind::InfronBalance {
        if let Some(ledger) = infron_snapshot.as_ref() {
            let mut totals_by_uid: std::collections::HashMap<String, (u64, u64, Option<u64>)> =
                std::collections::HashMap::new();
            for r in &results {
                let t =
                    crate::infron_check::totals_for_key(ledger, &provider.id, &r.uid, &infron_ymd);
                let (used, failed, first) = match &t {
                    Some(x) => (
                        x.requests.saturating_sub(x.failed_requests),
                        x.failed_requests,
                        x.first_limit_hit_unix,
                    ),
                    None => (0, 0, None),
                };
                totals_by_uid.insert(r.uid.clone(), (used, failed, first));
            }
            let mut grouped: Vec<(String, Option<String>, crate::infron_check::InfronQuotaDto)> =
                results
                    .iter()
                    .filter_map(|r| {
                        r.infron_quota.as_ref().map(|q| {
                            (
                                r.uid.clone(),
                                infron_accounts.get(&r.uid).cloned().flatten(),
                                q.clone(),
                            )
                        })
                    })
                    .collect();
            crate::infron_check::apply_account_group(&mut grouped, &totals_by_uid);
            for (uid, _, dto) in grouped {
                if let Some(r) = results.iter_mut().find(|r| r.uid == uid) {
                    if let Some(q) = r.infron_quota.as_mut() {
                        *q = dto;
                    }
                }
            }
        }
    }

    let (valid, limited, invalid, unknown) = counts(&results);
    let through = match plan.proxy.as_ref() {
        Some(spec) => format!("прокси {}", spec.describe()),
        None if plan.via_relay => "релей".to_string(),
        None => "напрямую".to_string(),
    };
    state.events().host_info(format!(
        "проверка ключей «{}» (моделей {}) через {through}: валидных {valid}, в лимите {limited}, невалидных {invalid}, неизвестно {unknown}",
        provider.name,
        plan.models.len()
    ));

    // Квота бесплатных запросов — аккаунтная, а не per-key: все ключи одного
    // аккаунта вернут одинаковый блок. Берём ПЕРВЫЙ валидный и не суммируем.
    let free_usage = match plan.kind {
        KeyCheckKind::OpenRouterKeyInfo => results
            .iter()
            .find_map(|r| r.openrouter.as_ref()?.free_model_daily_requests.clone())
            .map(|q| FreeUsageDto {
                provider_id: provider.id.clone(),
                ymd: crate::openrouter_check::today_ymd(),
                used: q.used,
                limit: q.limit,
                remaining: q.remaining,
            }),
        KeyCheckKind::GeminiCountTokens
        | KeyCheckKind::TokenHarborAllowance
        | KeyCheckKind::SandBaseFreeQuota
        | KeyCheckKind::InfronBalance => None,
    };

    Ok(KeyCheckSummary {
        models: plan.models,
        via_relay: plan.via_relay,
        free_usage,
        results,
    })
}

/// Полная проверка провайдера: план → запуск. Её вызывает хендлер админки.
pub async fn check_provider_keys(
    state: &AppState,
    provider: &ProviderConfig,
    requested: Option<&[String]>,
) -> Result<KeyCheckSummary, String> {
    let plan = build_check_plan(provider, &state.config(), requested)?;
    run_plan(state, provider, plan).await
}

/// Тело Gemini-проверки: `countTokens` принимает `contents`; текст «check» —
/// заглушка, дневной лимит генерации не расходуется.
const GEMINI_CHECK_BODY: &str = r#"{"contents":[{"parts":[{"text":"check"}]}]}"#;

/// Способ передачи секрета в запросе проверки (каждый апстрим ждёт свой).
#[derive(Debug, Clone, Copy)]
pub(crate) enum CheckAuth {
    /// Gemini: `x-goog-api-key` (рецепт, который юзер проверял вручную).
    GoogApiKey,
    /// OpenRouter: `Authorization: Bearer <секрет>`.
    Bearer,
}

/// Один HTTP-запрос проверки. Ответ — `(статус, тело)`; сеть упала —
/// `(None, причина)`, вердикт такой же вариант, как у нечитаемого ответа.
///
/// Обобщён на «метод + способ авторизации + тело»: Gemini — POST с JSON-телом
/// и `x-goog-api-key`, OpenRouter — GET без тела с Bearer. Единый хелпер, а не
/// копия на каждый протокол (SSOT: релей-заголовки и обработка сети живут
/// здесь один раз).
pub(crate) struct CheckResponse {
    pub status: Option<u16>,
    pub body: String,
    pub retry_after: Option<String>,
    /// До-HTTP транспортный отказ (is_connect / TLS-eof / DNS / refused /
    /// connect-timeout): RouteHealth обязан знать его отдельно от «HTTP нет»,
    /// иначе мёртвый SOCKS в проверке ключей невидим для маршрута.
    pub transport: bool,
}

/// Кандидат маршрута проверки ключей: фактический слот + собранный клиент.
pub(crate) struct CheckCandidate {
    pub route: ResolvedRoute,
    pub client: reqwest::Client,
    pub route_key: String,
}

/// Все кандидаты маршрута для target URL: прямой, слот или цепочка комбо.
/// Прокси-слоты получают выделенный клиент; прямой и воркер-релей — общий.
pub(crate) fn build_check_candidates(
    provider: &ProviderConfig,
    config: &GatewayConfig,
    target: &str,
    default_client: reqwest::Client,
) -> Result<Vec<CheckCandidate>, String> {
    let routes = crate::upstream::routes_with_relay_slots(
        provider,
        config,
        target.to_string(),
        "",
    )?;
    let mut out = Vec::with_capacity(routes.len());
    for route in routes {
        // Проверка — одноразовая проба: короткие таймауты (connect 5с, общий
        // 12с), чтобы мёртвый прокси-слот не растягивал проверку на минуты.
        let client = match route.proxy() {
            Some(spec) => crate::app::build_check_proxy_client(spec)?,
            None => default_client.clone(),
        };
        let route_key = route.route_key();
        out.push(CheckCandidate {
            route,
            client,
            route_key,
        });
    }
    Ok(out)
}

/// Отправить запрос проверки по кандидатам с переключением на отказ канала.
/// RouteHealth ведётся по фактическому слоту каждого кандидата.
pub(crate) async fn send_via_candidates(
    state: &AppState,
    provider: &ProviderConfig,
    config: &GatewayConfig,
    candidates: &[CheckCandidate],
    method: reqwest::Method,
    auth: CheckAuth,
    json_body: Option<&str>,
    secret: &str,
) -> CheckResponse {
    let total = candidates.len();
    let mut last: Option<CheckResponse> = None;
    let mut notes: Vec<String> = Vec::new();
    for (idx, candidate) in candidates.iter().enumerate() {
        let guard = match state.route_health().try_acquire_route(&candidate.route_key) {
            crate::route_health::RoutePick::Ready(g) => g,
            crate::route_health::RoutePick::Degraded { remaining, reason } => {
                notes.push(format!(
                    "{}: пауза ещё {} ({reason})",
                    candidate.route.describe(None),
                    remaining.as_secs()
                ));
                continue;
            }
        };
        let response = send_one(
            &candidate.client,
            candidate.route.request_url(),
            candidate.route.is_relay(),
            candidate.route.target_url(),
            candidate.route.relay_token(),
            method.clone(),
            auth,
            json_body,
            secret,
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
                    .map(std::time::Duration::from_secs),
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
        }
        let switchable = channel_down || response.transport || response.status.is_none();
        if switchable && idx + 1 < total {
            notes.push(format!(
                "{}: {}",
                candidate.route.describe(None),
                response.body.chars().take(200).collect::<String>()
            ));
            last = Some(response);
            continue;
        }
        return response;
    }
    if let Some(r) = last {
        return r;
    }
    CheckResponse {
        status: None,
        body: format!(
            "ни один кандидат маршрута не доступен: {}",
            notes.join("; ")
        ),
        retry_after: None,
        transport: true,
    }
}

pub(crate) async fn send_one(
    client: &reqwest::Client,
    request_url: &str,
    via_relay: bool,
    target_url: &str,
    relay_token: Option<&str>,
    method: reqwest::Method,
    auth: CheckAuth,
    json_body: Option<&str>,
    secret: &str,
) -> CheckResponse {
    let mut req = match method {
        reqwest::Method::GET => client.get(request_url),
        _ => client.post(request_url),
    };
    if via_relay {
        // Релей шлёт fetch по абсолютному target URL — путь самой отправки
        // важности не имеет, важен заголовок цели.
        req = req
            .header(HDR_TARGET_URL, target_url)
            .header(HDR_RELAY_TOKEN, relay_token.unwrap_or_default());
    }
    // Секрет — тем заголовком, которого ждёт апстрим.
    let mut req = match auth {
        CheckAuth::GoogApiKey => req.header("x-goog-api-key", secret),
        CheckAuth::Bearer => req.header("authorization", format!("Bearer {secret}")),
    };
    if let Some(body) = json_body {
        req = req
            .header("content-type", "application/json")
            .body(body.to_string());
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let body = resp.text().await.unwrap_or_default();
            CheckResponse {
                status: Some(status),
                body,
                retry_after,
                transport: false,
            }
        }
        Err(e) => CheckResponse {
            status: None,
            body: format!("сеть: {}", crate::neterr::describe(&e)),
            retry_after: None,
            transport: crate::neterr::is_route_transport_error(&e),
        },
    }
}

fn truncate_detail(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() <= DETAIL_MAX_CHARS {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(DETAIL_MAX_CHARS).collect();
        format!("{head}…")
    }
}

type CountsTuple = (usize, usize, usize, usize);

fn counts(results: &[KeyCheckResult]) -> CountsTuple {
    let mut counts = (0usize, 0usize, 0usize, 0usize);
    for r in results {
        match r.verdict {
            CheckVerdict::Valid => counts.0 += 1,
            CheckVerdict::ValidLimited => counts.1 += 1,
            CheckVerdict::Invalid => counts.2 += 1,
            CheckVerdict::Unknown => counts.3 += 1,
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use cloud_routers_core::config::DiscoveredModel;

    fn provider(base: &str, models: &[&str]) -> ProviderConfig {
        ProviderConfig {
            id: "google".into(),
            name: "Google".into(),
            base_url: base.into(),
            is_enabled: true,
            relay_id: None,
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "AQ.Ab8RN6-test".into(),
                is_active: true,
                name: None,
            }],
            models: models
                .iter()
                .map(|m| DiscoveredModel {
                    id: m.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn is_gemini_recognized_by_host_variants() {
        assert!(is_gemini_provider(&provider(
            "https://generativelanguage.googleapis.com/v1beta/openai",
            &[]
        )));
        assert!(!is_gemini_provider(&provider(
            "https://api.groq.com/openai/v1",
            &[]
        )));
        assert!(
            !is_gemini_provider(&provider("", &[])),
            "пустая база не Gemini"
        );
    }

    /// `key_check_kind` — SSOT: от него зависит и род проверки в хендлере, и
    /// появление кнопки в дашборде (`ProviderDto.key_check`). Три провайдера с
    /// проверкой и чужой апстрим без неё.
    #[test]
    fn key_check_kind_picks_provider_specific_check() {
        assert_eq!(
            key_check_kind(&provider(
                "https://generativelanguage.googleapis.com/v1beta/openai",
                &[]
            )),
            Some(KeyCheckKind::GeminiCountTokens)
        );
        assert_eq!(
            key_check_kind(&provider("https://openrouter.ai/api/v1", &[])),
            Some(KeyCheckKind::OpenRouterKeyInfo)
        );
        assert_eq!(
            key_check_kind(&provider("https://tokenharbor.ai/v1", &[])),
            Some(KeyCheckKind::TokenHarborAllowance)
        );
        assert_eq!(
            key_check_kind(&provider("https://tokenharbor.ai/v1", &[])).map(KeyCheckKind::as_str),
            Some("tokenharbor"),
            "строка DTO совпадает с веткой дашборда"
        );
        assert_eq!(
            key_check_kind(&provider("https://api.sandbase.ai/v1", &[])),
            Some(KeyCheckKind::SandBaseFreeQuota),
            "SandBase — остаток free-запросов за UTC-сутки"
        );
        assert_eq!(
            key_check_kind(&provider("https://api.sandbase.ai/v1", &[])).map(KeyCheckKind::as_str),
            Some("sandbase"),
            "строка DTO совпадает с веткой дашборда"
        );
        assert_eq!(
            key_check_kind(&provider("https://api.groq.com/openai/v1", &[])),
            None,
            "у остальных проверки ключей нет — кнопки быть не должно"
        );
    }

    /// Регресс базы: три реальных вида base_url Gemini-провайдера — голый хост,
    /// задокументированный каталогом `…/v1beta`, OpenAI-совместимый
    /// `…/v1beta/openai`. Все три обязаны дать один нативный root.
    #[test]
    fn gemini_native_root_variants() {
        assert_eq!(
            gemini_native_root("https://generativelanguage.googleapis.com"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(
            gemini_native_root("https://generativelanguage.googleapis.com/v1beta/"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
        assert_eq!(
            gemini_native_root("https://generativelanguage.googleapis.com/v1beta/openai"),
            "https://generativelanguage.googleapis.com/v1beta"
        );
    }

    #[test]
    fn model_candidate_prefers_provider_models_and_strips_model_prefix() {
        let mut p = provider("https://generativelanguage.googleapis.com", &[]);
        assert_eq!(
            model_candidate(&p),
            GEMINI_CHECK_FALLBACK_MODEL,
            "списка нет — fallback"
        );

        p.models = vec![
            DiscoveredModel {
                id: "chat-iron".into(),
                ..Default::default()
            },
            DiscoveredModel {
                id: "models/gemini-3.8-flash".into(),
                ..Default::default()
            },
            DiscoveredModel {
                id: "gemini-2.5-pro".into(),
                ..Default::default()
            },
        ];
        // Первый gemini в списке побеждает («chat-iron» ничем не помогает),
        // литеральный префикс models/ снимается.
        assert_eq!(model_candidate(&p), "gemini-3.8-flash");
    }

    /// Санитайзинг пользовательского списка: трим, снятие `models/`, пустые
    /// и дубли отбрасываются, порядок сохраняется, кап — MAX_CHECK_MODELS.
    #[test]
    fn sanitize_check_models_trims_strips_dedups_caps() {
        let raw: Vec<String> = vec![
            "  gemini-3.8-flash  ".into(),
            "models/gemini-2.5-pro".into(),
            "".into(),
            "   ".into(),
            "gemini-3.8-flash".into(), // дубль после снятия префикса/трима
        ];
        assert_eq!(
            sanitize_check_models(&raw),
            vec!["gemini-3.8-flash", "gemini-2.5-pro"]
        );

        let many: Vec<String> = (0..25).map(|i| format!("gemini-m{i}")).collect();
        let got = sanitize_check_models(&many);
        assert_eq!(got.len(), MAX_CHECK_MODELS, "кап обязателен");
        assert_eq!(
            got.first().map(String::as_str),
            Some("gemini-m0"),
            "порядок сохранён"
        );
    }

    /// Кодовая гарантия нулевого расхода лимита: построить цель, отличную
    /// от `…:countTokens`, нельзя — ни `generateContent`, ни `embedContent`.
    #[test]
    fn target_url_is_count_tokens_only() {
        let base = "https://generativelanguage.googleapis.com/v1beta/openai";
        for model in ["gemini-2.5-flash", "gemini-3.8-flash"] {
            let target = check_target_url(base, model).expect("plan");
            assert!(
                target.ends_with(":countTokens"),
                "цель обязана быть ровно countTokens: {target}"
            );
            assert!(
                target.contains("generativelanguage.googleapis.com"),
                "{target}"
            );
            assert!(!target.contains("generateContent"), "{target}");
            assert!(!target.contains("embedContent"), "{target}");
            assert!(
                !target.contains("openai"),
                "нативный путь без /openai: {target}"
            );
        }
    }

    /// Явный список пользователя попадает в план по одному URL на модель;
    /// без списка работает прежний кандидат провайдера.
    #[test]
    fn build_check_plan_uses_requested_models_and_defaults_to_candidate() {
        let config = GatewayConfig::default();
        let p = provider(
            "https://generativelanguage.googleapis.com/v1beta/openai",
            &["models/gemini-9.9-pro", "gemini-3.8-flash"],
        );

        let requested = vec![
            "models/gemini-3.8-flash".to_string(),
            " gemini-2.5-pro ".to_string(),
        ];
        let plan = build_check_plan(&p, &config, Some(&requested)).expect("plan");
        assert_eq!(plan.models, vec!["gemini-3.8-flash", "gemini-2.5-pro"]);
        assert_eq!(plan.target_urls.len(), plan.models.len());
        for (url, model) in plan.target_urls.iter().zip(&plan.models) {
            assert!(
                url.ends_with(&format!("/models/{model}:countTokens")),
                "{url}"
            );
        }

        // Санитайзинг съел всё явное (пустые строки) — дефолтный кандидат.
        let empty: Vec<String> = vec!["   ".into(), String::new()];
        let plan = build_check_plan(&p, &config, Some(&empty)).expect("plan");
        assert_eq!(
            plan.models,
            vec!["gemini-9.9-pro"],
            "первый gemini из списка провайдера"
        );

        // Тела нет вовсе — прежнее поведение.
        let plan = build_check_plan(&p, &config, None).expect("plan");
        assert_eq!(plan.models, vec!["gemini-9.9-pro"]);
    }

    #[test]
    fn classify_key_check_verdicts() {
        assert_eq!(classify_key_check(Some(200), "{}"), CheckVerdict::Valid);
        assert_eq!(
            classify_key_check(
                Some(400),
                r#"{"error":{"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}"#
            ),
            CheckVerdict::Invalid,
            "текст ошибки Google распознаётся без регистра"
        );
        assert_eq!(
            classify_key_check(Some(400), r#"{"error":"bad request shape"}"#),
            CheckVerdict::Unknown,
            "прочий 400 — вина запроса, ключ не осуждаем"
        );
        assert_eq!(
            classify_key_check(Some(401), "unauthorized"),
            CheckVerdict::Invalid
        );
        assert_eq!(
            classify_key_check(Some(403), "forbidden"),
            CheckVerdict::Invalid
        );
        assert_eq!(
            classify_key_check(Some(429), "rate limited"),
            CheckVerdict::ValidLimited
        );
        assert_eq!(classify_key_check(Some(500), "boom"), CheckVerdict::Unknown);
        assert_eq!(
            classify_key_check(None, "сеть: timeout"),
            CheckVerdict::Unknown
        );
    }

    #[test]
    fn build_check_plan_rejects_nongemini_and_broken_relay() {
        let config = GatewayConfig::default();
        // Не-Gemini апстрим — отказ до сети.
        let wrong = provider("https://api.groq.com/openai/v1", &[]);
        assert!(build_check_plan(&wrong, &config, None).is_err());

        // Gemini без ключей: план строится (ключевые условия проверяет
        // run_plan перед сетью), отказ планирования — только про маршрут.
        let mut no_keys = provider(
            "https://generativelanguage.googleapis.com/v1beta/openai",
            &[],
        );
        no_keys.keys[0].is_active = false;
        assert!(build_check_plan(&no_keys, &config, None).is_ok());

        // Релей назначен привязкой к слоту, которого в конфиге нет — жёсткая
        // ошибка (слот удалён?), прямой запрос молча не выполняется.
        let mut relayed = provider(
            "https://generativelanguage.googleapis.com/v1beta/openai",
            &[],
        );
        relayed.relay_id = Some("ghost".into());
        let err = build_check_plan(&relayed, &config, None)
            .expect_err("релей без слота обязан не пустить");
        assert!(err.contains("ghost"), "{err}");
    }

    /// Диспетчер по роду проверки: gemini → countTokens-план,
    /// openrouter → одна ключевая цель /key, чужой апстрим → None.
    #[test]
    fn build_check_plan_dispatches_kinds() {
        let config = GatewayConfig::default();

        let gem = provider(
            "https://generativelanguage.googleapis.com/v1beta/openai",
            &["gemini-3.8-flash"],
        );
        assert_eq!(key_check_kind(&gem), Some(KeyCheckKind::GeminiCountTokens));
        let plan = build_check_plan(&gem, &config, None).expect("plan");
        assert_eq!(plan.kind, KeyCheckKind::GeminiCountTokens);
        assert!(
            plan.target_urls[0].ends_with(":countTokens"),
            "{:?}",
            plan.target_urls
        );

        let or = provider("https://openrouter.ai/api/v1", &[]);
        assert_eq!(key_check_kind(&or), Some(KeyCheckKind::OpenRouterKeyInfo));
        let plan = build_check_plan(&or, &config, None).expect("plan");
        assert_eq!(plan.kind, KeyCheckKind::OpenRouterKeyInfo);
        assert_eq!(plan.models, vec!["key"], "эндпоинт ключевой — маркер цели");
        assert_eq!(plan.target_urls, vec!["https://openrouter.ai/api/v1/key"]);
        assert!(!plan.via_relay, "без привязки — напрямую");

        assert_eq!(
            key_check_kind(&provider("https://api.groq.com/openai/v1", &[])),
            None,
            "чужой апстрим — проверка не поддерживается"
        );
    }

    #[test]
    fn detail_is_truncated() {
        let long = "x".repeat(1000);
        let cut = truncate_detail(&long);
        assert!(
            cut.chars().count() <= DETAIL_MAX_CHARS + 1,
            "{}",
            cut.chars().count()
        );
        assert!(
            truncate_detail("  ok  ") == "ok",
            "края тела не сохраняются"
        );
    }
}
