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
//! Квота **аккаунтная**, а не per-key: все ключи одного аккаунта вернут один
//! и тот же блок. Суммировать нельзя — это не ошибка, а свойство платформы
//! (та же оговорка стоит у `free_model_daily_requests` OpenRouter).
//!
//! Окно — 7 дней. `activated = false` означает, что окно ещё не стартовало
//! (первого запроса не было): `*_at` приходят `null`, проценты — 0.

use chrono::{DateTime, Utc};
use cloud_routers_core::config::{GatewayConfig, ProviderConfig};
use serde::{Deserialize, Serialize};

use crate::key_check::{CheckPlan, CheckVerdict, KeyCheckKind};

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

/// Классификация ответа TokenHarbor: 200 «валиден» только с распарсиваемым
/// блоком квоты — мусорный 200 ключ не осуждает.
pub fn classify_tokenharbor(status: Option<u16>, body: &str) -> CheckVerdict {
    match status {
        Some(200) if parse_allowance(body).is_some() => CheckVerdict::Valid,
        Some(401 | 403) => CheckVerdict::Invalid,
        Some(429) => CheckVerdict::ValidLimited,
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

/// Достроить DTO из сырого ответа на момент `now`.
pub fn allowance_dto(raw: &TokenHarborAllowance, now: DateTime<Utc>) -> TokenHarborAllowanceDto {
    let used = raw.used_pct.unwrap_or(0.0).clamp(0.0, 100.0);
    let used_pct = used.round() as u8;
    let reset_at = raw
        .reset_at
        .as_ref()
        .or(raw.period_ends_at.as_ref())
        .cloned();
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
            classify_tokenharbor(Some(429), r#"{"error":"rate_limit"}"#),
            CheckVerdict::ValidLimited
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
}
