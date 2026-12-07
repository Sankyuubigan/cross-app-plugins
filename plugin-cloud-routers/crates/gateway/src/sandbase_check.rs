//! Проверка ключей SandBase: остаток бесплатных запросов `:free`-модели за
//! текущие UTC-сутки и отсчёт до сброса (00:00 UTC).
//!
//! ## Почему так, а не отдельным эндпоинтом квоты
//!
//! У SandBase **нет** публичного эндпоинта «сколько осталось» (проверено 17
//! кандидатов — все 404). Но есть `GET /v1/account/history`, чей `total` —
//! точное число исполнений за окно. Отсюда:
//!
//! ```text
//! used_today = history.total(start_at=00:00 UTC, end_at=now,
//!                            type=llm, model=<полный :free id>)
//! remaining  = daily_limit − used_today
//! ```
//!
//! Проверено живьём 07.12.2026: у всех четырёх активных ключей `total` = 200
//! при лимите 200, и живой `:free`-запрос отвечает 429 с «allows 200 requests
//! per day (UTC)». В `total` входят и неудачные исполнения (failure), а
//! отказы 429 на входе — не входят: в журнале шлюза их сотни, а `total` = 200.
//!
//! ## Ограничение лимита
//!
//! Тир аккаунта (Bronze 200/сутки → Silver 2000 → …) API не отдаёт; лимит
//! называет только текст 429. Поэтому по умолчанию считаем Bronze = 200, а
//! если `used` превысил 200 — честно помечаем `limit_known = false` («лимит
//! выше 200, точное значение неизвестно»), вместо выдуманного остатка.
//!
//! `used` — на **организацию**, а не на ключ: каждый ключ SandBase — отдельная
//! org, поэтому в дашборде показания у ключей будут разными (в отличие от
//! TokenHarbor, где ключи одного аккаунта совпадают).

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use cloud_routers_core::config::{GatewayConfig, ProviderConfig};
use serde::{Deserialize, Serialize};

use crate::key_check::{CheckPlan, CheckVerdict, KeyCheckKind};

/// Дневной лимит бесплатных запросов Bronze (без топ-апов), сброс 00:00 UTC.
///
/// Источник — таблица `/docs/guides/rate-limiting` и текст 429: «allows 200
/// requests per day (UTC) on your account tier … $10+ raises it to 2000».
pub const DEFAULT_FREE_DAILY_LIMIT: u64 = 200;

/// Провайдер — SandBase? Каталог отдаёт `https://api.sandbase.ai/v1`;
/// старые конфиги могли сохранить `api.sandbase.dev` — считаем оба.
pub fn is_sandbase_provider(p: &ProviderConfig) -> bool {
    let base = p.base_url.to_ascii_lowercase();
    base.contains("sandbase.ai") || base.contains("sandbase.dev")
}

/// id `:free`-моделей из каталога провайдера (порядок сохраняется, дубли
/// схлопываются). Пусто — у провайдера нечего считать.
pub fn free_model_ids(p: &ProviderConfig) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in &p.models {
        let id = m.id.trim();
        if id.ends_with(":free") && !out.iter().any(|x| x == id) {
            out.push(id.to_string());
        }
    }
    out
}

/// Начало текущих UTC-суток — с этого момента SandBase считает дневную квоту.
pub fn utc_day_start(now: DateTime<Utc>) -> DateTime<Utc> {
    now.date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("00:00 существует")
        .and_utc()
}

/// Следующая полночь UTC — момент возврата квоты.
pub fn next_utc_midnight(now: DateTime<Utc>) -> DateTime<Utc> {
    utc_day_start(now) + Duration::days(1)
}

/// URL истории исполнений с фильтром на free-модель.
///
/// `model` уходит как есть (`deepseek/deepseek-v4.1-flash:free`): `/` и `:`
/// допустимы в query без percent-кодирования, а сервер принимает именно такой
/// вид (проверено вручную). База каталога уже оканчивается на `/v1`; если
/// конфиг без него — дописываем, чтобы не получить `/account/history` вместо
/// `/v1/account/history`.
pub fn history_target_url(
    base_url: &str,
    model: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<String, String> {
    let trimmed = cloud_routers_core::config::trim_base_url(base_url);
    if trimmed.is_empty() {
        return Err("у провайдера нет адреса — проверять нечего".to_string());
    }
    let api = if trimmed.ends_with("/v1") {
        trimmed
    } else {
        format!("{trimmed}/v1")
    };
    let start = start.to_rfc3339_opts(SecondsFormat::Secs, true);
    let end = end.to_rfc3339_opts(SecondsFormat::Secs, true);
    Ok(format!(
        "{api}/account/history?type=llm&model={model}&start_at={start}&end_at={end}&page_size=1"
    ))
}

/// Ответ `GET /v1/account/history` — нужен только `total`.
///
/// Поле `Option`: тело ошибки (`{"error": …}`) — тоже валидный JSON и не
/// должно выглядеть как «исполнений 0».
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SandBaseHistoryPage {
    pub total: Option<u64>,
}

/// `total` из тела истории; `None` — не история (ошибка/HTML/мусор).
pub fn parse_history_total(body: &str) -> Option<u64> {
    serde_json::from_str::<SandBaseHistoryPage>(body)
        .ok()?
        .total
}

/// Классификация ответа: 200 «валиден» только с читаемым `total`.
pub fn classify_sandbase(status: Option<u16>, body: &str) -> CheckVerdict {
    match status {
        Some(200) if parse_history_total(body).is_some() => CheckVerdict::Valid,
        Some(401 | 403) => CheckVerdict::Invalid,
        Some(429) => CheckVerdict::ValidLimited,
        _ => CheckVerdict::Unknown,
    }
}

/// Готовый блок для дашборда: использовано/лимит + абсолютное время сброса.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SandBaseFreeQuotaDto {
    /// Исполнений free-модели за сегодня (UTC), включая неудачные.
    pub used: u64,
    /// Дневной лимит, который мы знаем (Bronze = 200).
    pub limit: u64,
    /// Остаток — `limit − used` (0, если использовано больше).
    pub remaining: u64,
    /// false — `used > limit`: тир выше Bronze, точный лимит неизвестен,
    /// остаток не показываем, чтобы не выдумывать цифру.
    pub limit_known: bool,
    /// Квота на сегодня исчерпана (`used >= limit`).
    pub exhausted: bool,
    /// `:free`-модели, по которым считали (обычно одна).
    pub models: Vec<String>,
    /// Момент сброса — следующая полночь UTC (ISO 8601).
    pub reset_at: String,
    /// Серверное «сейчас» на момент ответа (ISO 8601) — база тикающего отсчёта.
    pub server_now: String,
    /// Готовый текст «12 ч 0 мин» (срез на момент ответа).
    pub time_left_text: String,
}

impl SandBaseFreeQuotaDto {
    /// Пересчитать производные поля после суммирования по моделям.
    pub fn set_used(&mut self, used: u64) {
        self.used = used;
        self.remaining = self.limit.saturating_sub(used);
        self.exhausted = used >= self.limit;
        self.limit_known = used <= self.limit;
    }
}

/// DTO на момент `now` для `used` исполнений.
pub fn quota_dto(used: u64, models: Vec<String>, now: DateTime<Utc>) -> SandBaseFreeQuotaDto {
    let reset = next_utc_midnight(now);
    let mut dto = SandBaseFreeQuotaDto {
        used,
        limit: DEFAULT_FREE_DAILY_LIMIT,
        remaining: 0,
        limit_known: true,
        exhausted: false,
        models,
        reset_at: reset.to_rfc3339_opts(SecondsFormat::Secs, true),
        server_now: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        // Тот же формат отсчёта, что у TokenHarbor: «N ч M мин» / «сброс просрочен».
        time_left_text: crate::tokenharbor_check::format_time_left_from(reset, now),
    };
    dto.set_used(used);
    dto
}

/// План проверки SandBase: по одному `GET …/account/history` на каждую
/// `:free`-модель каталога (сейчас она одна).
pub fn build_sandbase_plan(
    provider: &ProviderConfig,
    config: &GatewayConfig,
) -> Result<CheckPlan, String> {
    let models = free_model_ids(provider);
    if models.is_empty() {
        return Err(format!(
            "у «{}» в каталоге нет :free-моделей — остаток бесплатных запросов считать не по чему",
            provider.name
        ));
    }
    let now = Utc::now();
    let start = utc_day_start(now);
    let target_urls = models
        .iter()
        .map(|m| history_target_url(&provider.base_url, m, start, now))
        .collect::<Result<Vec<_>, _>>()?;
    let via_relay = provider.relay_id.is_some();
    let proxy = crate::key_check::resolve_plan_route(provider, config)?;
    Ok(CheckPlan {
        kind: KeyCheckKind::SandBaseFreeQuota,
        models,
        via_relay,
        proxy,
        target_urls,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cloud_routers_core::config::DiscoveredModel;

    fn provider(base: &str, models: &[&str]) -> ProviderConfig {
        ProviderConfig {
            id: "sb".into(),
            name: "SandBase".into(),
            base_url: base.into(),
            models: models
                .iter()
                .map(|id| DiscoveredModel {
                    id: (*id).into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn dt(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn detects_provider_by_base_url() {
        assert!(is_sandbase_provider(&provider(
            "https://api.sandbase.ai/v1",
            &[]
        )));
        assert!(is_sandbase_provider(&provider(
            "https://api.sandbase.dev/v1",
            &[]
        )));
        assert!(is_sandbase_provider(&provider(
            "https://SandBase.AI/v1",
            &[]
        )));
        assert!(!is_sandbase_provider(&provider(
            "https://api.openai.com/v1",
            &[]
        )));
        assert!(!is_sandbase_provider(&provider(
            "https://sandbase.example/v1",
            &[]
        )));
    }

    #[test]
    fn collects_only_free_models() {
        let p = provider(
            "https://api.sandbase.ai/v1",
            &[
                "deepseek/deepseek-v4.1-flash:free",
                "openai/gpt-6.2-sol",
                "deepseek/deepseek-v4.1-flash:free",
                "mimo-v2.5:free",
            ],
        );
        assert_eq!(
            free_model_ids(&p),
            vec![
                "deepseek/deepseek-v4.1-flash:free".to_string(),
                "mimo-v2.5:free".to_string()
            ],
            "только :free, без дублей, в порядке каталога"
        );
        assert!(free_model_ids(&provider("https://api.sandbase.ai/v1", &[])).is_empty());
    }

    #[test]
    fn day_window_is_utc_midnight() {
        let now = dt("2026-12-07T11:51:33+00:00");
        assert_eq!(utc_day_start(now), dt("2026-12-07T00:00:00+00:00"));
        assert_eq!(next_utc_midnight(now), dt("2026-12-08T00:00:00+00:00"));
        // Ровно полночь: сброс — завтра, а не «сейчас».
        let midnight = dt("2026-12-08T00:00:00+00:00");
        assert_eq!(next_utc_midnight(midnight), dt("2026-12-09T00:00:00+00:00"));
    }

    #[test]
    fn history_url_starts_at_utc_midnight() {
        let start = dt("2026-12-07T00:00:00+00:00");
        let end = dt("2026-12-07T11:51:33+00:00");
        let url = history_target_url("https://api.sandbase.ai/v1", "deepseek/x:free", start, end)
            .unwrap();
        assert_eq!(
            url,
            "https://api.sandbase.ai/v1/account/history?type=llm&model=deepseek/x:free\
             &start_at=2026-12-07T00:00:00Z&end_at=2026-12-07T11:51:33Z&page_size=1"
        );
        // База без /v1 — путь всё равно /v1/account/history.
        let url = history_target_url("https://api.sandbase.ai", "m:free", start, end).unwrap();
        assert!(
            url.starts_with("https://api.sandbase.ai/v1/account/history?"),
            "{url}"
        );
        // Хвостовой слэш снимается trim_base_url.
        let url = history_target_url("https://api.sandbase.ai/v1/", "m:free", start, end).unwrap();
        assert!(
            url.starts_with("https://api.sandbase.ai/v1/account/history?"),
            "{url}"
        );
        assert!(history_target_url("   ", "m:free", start, end).is_err());
    }

    #[test]
    fn parses_total_only_from_history() {
        assert_eq!(
            parse_history_total(r#"{"items":[],"total":37,"page":1,"page_size":1}"#),
            Some(37)
        );
        assert_eq!(
            parse_history_total(r#"{"items":[],"total":0,"page":1,"page_size":1}"#),
            Some(0)
        );
        assert_eq!(parse_history_total(r#"{"error":"invalid API key"}"#), None);
        assert_eq!(parse_history_total("{}"), None);
        assert_eq!(parse_history_total("<html>relay</html>"), None);
        assert_eq!(parse_history_total(""), None);
    }

    #[test]
    fn dto_counts_remaining_and_exhaustion() {
        let now = dt("2026-12-07T11:51:33+00:00");
        let dto = quota_dto(37, vec!["m:free".into()], now);
        assert_eq!(dto.used, 37);
        assert_eq!(dto.limit, DEFAULT_FREE_DAILY_LIMIT);
        assert_eq!(dto.remaining, 163);
        assert!(dto.limit_known);
        assert!(!dto.exhausted);
        assert_eq!(dto.reset_at, "2026-12-08T00:00:00Z");
        assert_eq!(dto.server_now, "2026-12-07T11:51:33Z");
        assert_eq!(dto.time_left_text, "12 ч 8 мин");

        let full = quota_dto(200, vec!["m:free".into()], now);
        assert_eq!(full.remaining, 0);
        assert!(full.limit_known, "200 = ровно лимит, он известен");
        assert!(full.exhausted, "200/200 — квота исчерпана");

        // Тир выше Bronze: точного лимита не знаем — не выдумываем остаток.
        let over = quota_dto(250, vec!["m:free".into()], now);
        assert_eq!(over.remaining, 0);
        assert!(!over.limit_known);
        assert!(over.exhausted);
    }

    #[test]
    fn classifies_statuses() {
        let ok = r#"{"items":[],"total":3,"page":1,"page_size":1}"#;
        assert_eq!(classify_sandbase(Some(200), ok), CheckVerdict::Valid);
        assert_eq!(
            classify_sandbase(Some(401), r#"{"error":"invalid API key"}"#),
            CheckVerdict::Invalid
        );
        assert_eq!(
            classify_sandbase(Some(403), r#"{"error":"forbidden"}"#),
            CheckVerdict::Invalid
        );
        assert_eq!(
            classify_sandbase(Some(429), "{}"),
            CheckVerdict::ValidLimited
        );
        assert_eq!(classify_sandbase(Some(500), "{}"), CheckVerdict::Unknown);
        // Мусорный 200 ключ не осуждает и не выдаёт «0 исполнений».
        assert_eq!(
            classify_sandbase(Some(200), "<html></html>"),
            CheckVerdict::Unknown
        );
        assert_eq!(classify_sandbase(None, "timeout"), CheckVerdict::Unknown);
    }

    #[test]
    fn plan_requires_free_models_and_builds_urls() {
        let config = GatewayConfig::default();
        let err = build_sandbase_plan(
            &provider("https://api.sandbase.ai/v1", &["openai/gpt-6.2-sol"]),
            &config,
        )
        .expect_err("без :free-моделей план не строим");
        assert!(err.contains(":free"), "{err}");

        let plan = build_sandbase_plan(
            &provider("https://api.sandbase.ai/v1", &["deepseek/x:free"]),
            &config,
        )
        .expect("план");
        assert_eq!(plan.kind, KeyCheckKind::SandBaseFreeQuota);
        assert_eq!(plan.models, vec!["deepseek/x:free".to_string()]);
        assert_eq!(plan.target_urls.len(), 1);
        assert!(
            plan.target_urls[0].starts_with("https://api.sandbase.ai/v1/account/history?"),
            "{}",
            plan.target_urls[0]
        );
        assert!(
            plan.target_urls[0].contains("model=deepseek/x:free"),
            "фильтр — полное имя free-модели: {}",
            plan.target_urls[0]
        );
    }
}
