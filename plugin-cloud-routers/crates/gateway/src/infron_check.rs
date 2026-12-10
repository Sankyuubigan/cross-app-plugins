//! Проверка ключей Infron (OneRouter): баланс аккаунта + локальная оценка
//! дневного пула `:free`-запросов.
//!
//! ТЗ спеца (10-ответ.md, Вариант A). Платформа не отдаёт точный остаток
//! дневных free-запросов по обычному ключу (проверено живой пробой
//! 10.12.2026): единственный per-key эндпоинт — `GET /v1/balance` →
//! `{account_name, credit_balance}`. Поэтому кнопка показывает две честные
//! цифры: баланс с платформы (и гейт ≥ $5 для `:free`) и локальную оценку
//! «успешные запросы через шлюз за UTC-сутки» из книги учёта шлюза.
//!
//! Живые факты зонда 10.12.2026: `Authorization: Bearer <key>` принимается
//! (HTTP 200); мусорный ключ → 401; ответ без доп. полей. Запрос без
//! `User-Agent` проходит Cloudflare (блюжет только `Python-urllib` UA).

use chrono::{DateTime, SecondsFormat, Utc};
use cloud_routers_core::config::{GatewayConfig, ProviderConfig};
use cloud_routers_core::usage::{TokenTotals, UsageLedger};
use serde::{Deserialize, Serialize};

use crate::key_check::{CheckPlan, CheckVerdict, KeyCheckKind};

/// URL баланса Infron — единственный billing-эндпоинт по обычному ключу.
/// Хост другой, чем inference (`api.onerouter.pro`, а не `llm.onerouter.pro`),
/// поэтому константа, а не склейка из `base_url` провайдера.
pub const BALANCE_TARGET_URL: &str = "https://api.onerouter.pro/v1/balance";

/// Дневной пул стандартных `:free`-моделей Infron: 1000 запросов/день
/// НА АККАУНТ, сброс 00:00 UTC (официальная дока Free Models).
pub const FREE_DAILY_LIMIT: u64 = 1000;

/// Минимальный баланс для стандартных `:free`-моделей (anti-abuse gate,
/// дока: «balance greater than $4.999999»). Сам баланс при этом не тратится.
pub const FREE_MIN_BALANCE: f64 = 5.0;

/// Провайдер Infron по `base_url`: ловит и inference-хост
/// (`llm.onerouter.pro`), и баланс-хост (`api.onerouter.pro`), и бриф
/// (`infron.ai`); с `openrouter.ai` не пересекается.
pub fn is_infron_provider(p: &ProviderConfig) -> bool {
    p.base_url.contains("onerouter.pro") || p.base_url.contains("infron.ai")
}

/// Баланс с платформы по ключу (`GET /v1/balance`). `account_name` нужен
/// ТОЛЬКО для локальной группировки ключей одного аккаунта (Q1) — на клиент
/// (дашборд) почта аккаунта не уходит.
#[derive(Debug, Clone, PartialEq)]
pub struct InfronBalance {
    pub account_name: Option<String>,
    pub credit_balance: f64,
}

/// Разобрать тело `GET /v1/balance`. Честный `None` на мусоре: ошибку
/// баланса классификатор превратит в Unknown, а локальную оценку всё равно
/// положит в DTO (Q6).
pub fn parse_balance(body: &str) -> Option<InfronBalance> {
    #[derive(Deserialize)]
    struct RawBalance {
        account_name: Option<String>,
        credit_balance: f64,
    }
    let raw: RawBalance = serde_json::from_str(body).ok()?;
    Some(InfronBalance {
        account_name: raw.account_name,
        credit_balance: raw.credit_balance,
    })
}

/// Вердикт по балансу: валидный разобранный 200 → Valid (даже при балансе
/// < $5: ключ жив, гейт `:free` покажет плашка), 401/403 → Invalid,
/// 429 → ValidLimited, остальное (включая 200 с мусором) → Unknown.
pub fn classify_infron(status: Option<u16>, body: &str) -> CheckVerdict {
    match status {
        Some(200) if parse_balance(body).is_some() => CheckVerdict::Valid,
        Some(401 | 403) => CheckVerdict::Invalid,
        Some(429) => CheckVerdict::ValidLimited,
        _ => CheckVerdict::Unknown,
    }
}

/// DTO строки ключа Infron для дашборда. Баланс — платформа; счётчик —
/// локальная оценка через шлюз (честно подписана в UI, не «истина»).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InfronQuotaDto {
    /// Баланс аккаунта, $ (платформа). `None` — баланс не прочитан
    /// (сеть/401/мусор): UI показывает «неизвестно», оценку всё равно несёт.
    pub credit_balance: Option<f64>,
    /// `credit_balance >= 5` — гейт стандартных `:free`. При `None` — false
    /// (гейт не подтверждён), но это не «баланс мал», а «не прочли».
    pub balance_ok: bool,
    /// Успешные запросы через шлюз за UTC-сутки (`requests − failed`):
    /// отклонённые 429/ретраи квоту не сжигают (Q2). Сгруппировано по
    /// аккаунту, если `account_name` прочитался у нескольких ключей.
    pub used: u64,
    /// Дневной пул аккаунта (1000) — константа доки.
    pub limit: u64,
    /// Остаток по оценке (`limit − used`, 0 если перебрали).
    pub remaining: u64,
    /// false при `used > limit`: оценка выше документированного пула —
    /// либо запросы шли мимо шлюза, либо лимит не 1000; остаток не
    /// выдумываем (образец SandBase).
    pub limit_known: bool,
    /// Отдельно: сколько попыток упало сегодня (отклонённые/ретраи) —
    /// в тултипе, чтобы `used` не выглядел «всего попыток».
    pub failed_today: u64,
    /// Первый limit-hit дня (402/429) unix-времени, если был.
    pub first_limit_hit_unix: Option<u64>,
    /// Сколько ключей вошло в аккаунтную группу (1 — по ключу).
    pub account_keys: u32,
    /// Момент сброса пула — следующая полночь UTC (ISO 8601).
    pub reset_at: String,
    /// Серверное «сейчас» на момент ответа (ISO 8601) — база тикающего отсчёта.
    pub server_now: String,
    /// Готовый текст «12 ч 0 мин» (срез на момент ответа).
    pub time_left_text: String,
}

/// Локальные попытки по одному ключу из книги за день (`ymd`, UTC):
/// (used = успешные, failed, first_limit_hit).
fn key_day_counters(totals: Option<&TokenTotals>) -> (u64, u64, Option<u64>) {
    match totals {
        Some(t) => (
            t.requests.saturating_sub(t.failed_requests),
            t.failed_requests,
            t.first_limit_hit_unix,
        ),
        None => (0, 0, None),
    }
}

/// Собрать DTO по одному ключу: баланс (или None при сбое чтения) + его
/// собственная локальная оценка за день. Группировка по аккаунту делается
/// поверх этого [`apply_account_group`] после ответов всех ключей.
pub fn quota_dto(
    balance: Option<f64>,
    totals: Option<&TokenTotals>,
    now: DateTime<Utc>,
) -> InfronQuotaDto {
    let (used, failed, first_hit) = key_day_counters(totals);
    let reset = crate::sandbase_check::next_utc_midnight(now);
    let mut dto = InfronQuotaDto {
        credit_balance: balance,
        balance_ok: balance.map(|b| b >= FREE_MIN_BALANCE).unwrap_or(false),
        used,
        limit: FREE_DAILY_LIMIT,
        remaining: 0,
        limit_known: true,
        failed_today: failed,
        first_limit_hit_unix: first_hit,
        account_keys: 1,
        reset_at: reset.to_rfc3339_opts(SecondsFormat::Secs, true),
        server_now: now.to_rfc3339_opts(SecondsFormat::Secs, true),
        time_left_text: crate::tokenharbor_check::format_time_left_from(reset, now),
    };
    dto.set_used(used);
    dto
}

impl InfronQuotaDto {
    /// Пересчитать remaining/limit_known под новый `used` (свои или
    /// аккаунтной группы) — тот же инвариант, что в `SandBaseFreeQuotaDto`.
    pub fn set_used(&mut self, used: u64) {
        self.used = used;
        self.limit_known = used <= self.limit;
        self.remaining = self.limit.saturating_sub(used);
    }
}

/// Группировка по аккаунту (Q1): ключи с одинаковым непустым `account_name`
/// делят пул 1000 — суммируем их успешные счётчики в каждый DTO группы и
/// пишем, сколько ключей вошло (`account_keys`). Ключи с разным именем
/// аккаунта (и без имени) остаются независимыми. `totals` — уже на ключ:
/// `totals_by_uid[uid]`.
pub fn apply_account_group(
    dtos: &mut [(String, Option<String>, InfronQuotaDto)],
    totals_by_uid: &std::collections::HashMap<String, (u64, u64, Option<u64>)>,
) {
    let mut group_used: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut group_failed: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut group_count: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut group_first_hit: std::collections::HashMap<String, Option<u64>> =
        std::collections::HashMap::new();

    for (uid, account, _) in dtos.iter() {
        let Some(name) = account.as_deref().filter(|n| !n.trim().is_empty()) else {
            continue;
        };
        let (used, failed, first) = totals_by_uid.get(uid).copied().unwrap_or((0, 0, None));
        *group_used.entry(name.to_string()).or_insert(0) += used;
        *group_failed.entry(name.to_string()).or_insert(0) += failed;
        *group_count.entry(name.to_string()).or_insert(0) += 1;
        let slot = group_first_hit.entry(name.to_string()).or_insert(None);
        *slot = match (*slot, first) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }

    for (uid, account, dto) in dtos.iter_mut() {
        let Some(name) = account.as_deref().filter(|n| !n.trim().is_empty()) else {
            continue;
        };
        let count = group_count.get(name).copied().unwrap_or(1);
        if count <= 1 {
            continue;
        }
        let _ = uid;
        dto.set_used(group_used.get(name).copied().unwrap_or(dto.used));
        dto.failed_today = group_failed.get(name).copied().unwrap_or(dto.failed_today);
        dto.first_limit_hit_unix = group_first_hit.get(name).copied().flatten();
        dto.account_keys = count;
    }
}

/// Достать счётчики одного ключа из снимка книги за день `ymd` провайдера.
/// Нет провайдера/ключа/суток — нули (честный «через шлюз сегодня пусто»).
pub fn totals_for_key(
    ledger: &UsageLedger,
    provider_id: &str,
    key_uid: &str,
    ymd: &str,
) -> Option<TokenTotals> {
    ledger
        .days
        .get(ymd)
        .and_then(|d| d.providers.get(provider_id))
        .and_then(|p| p.keys.get(key_uid))
        .cloned()
}

/// План проверки Infron: один `GET /v1/balance` на ключ. Маркер модели
/// `"balance"` — эндпоинт ключевой, не модельный (zip в run_plan).
pub fn build_infron_plan(
    provider: &ProviderConfig,
    config: &GatewayConfig,
) -> Result<CheckPlan, String> {
    let via_relay = provider.relay_id.is_some();
    let proxy = crate::key_check::resolve_plan_route(provider, config)?;
    Ok(CheckPlan {
        kind: KeyCheckKind::InfronBalance,
        models: vec!["balance".into()],
        via_relay,
        proxy,
        target_urls: vec![BALANCE_TARGET_URL.to_string()],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cloud_routers_core::config::DiscoveredModel;

    fn provider(base: &str) -> ProviderConfig {
        ProviderConfig {
            id: "infron".into(),
            name: "infron".into(),
            base_url: base.into(),
            models: vec![DiscoveredModel {
                id: "deepseek/deepseek-v4.1-flash:free".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn dt(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn totals(requests: u64, failed: u64) -> TokenTotals {
        TokenTotals {
            requests,
            failed_requests: failed,
            ..Default::default()
        }
    }

    #[test]
    fn infron_detected_by_base_url_variants() {
        assert!(is_infron_provider(&provider(
            "https://llm.onerouter.pro/v1"
        )));
        assert!(is_infron_provider(&provider(
            "https://api.onerouter.pro/v1"
        )));
        assert!(is_infron_provider(&provider("https://infron.ai/v1")));
        // openrouter.ai — сосед, но не Infron: детектор их не путает.
        assert!(!is_infron_provider(&provider(
            "https://openrouter.ai/api/v1"
        )));
        assert!(!is_infron_provider(&provider("https://api.openai.com/v1")));
    }

    #[test]
    fn balance_target_url_is_constant_not_from_base() {
        assert_eq!(BALANCE_TARGET_URL, "https://api.onerouter.pro/v1/balance");
        // План всегда на баланс-хост, даже если inference на llm-хосте.
        let plan = build_infron_plan(
            &provider("https://llm.onerouter.pro/v1"),
            &GatewayConfig::default(),
        )
        .unwrap();
        assert_eq!(plan.kind, KeyCheckKind::InfronBalance);
        assert_eq!(plan.models, vec!["balance".to_string()]);
        assert_eq!(
            plan.target_urls,
            vec!["https://api.onerouter.pro/v1/balance".to_string()]
        );
    }

    #[test]
    fn parse_balance_reads_account_and_balance_none_on_garbage() {
        let b = parse_balance(r#"{"account_name":"dev@example.com","credit_balance":5}"#)
            .expect("валидный баланс");
        assert_eq!(b.account_name.as_deref(), Some("dev@example.com"));
        assert_eq!(b.credit_balance, 5.0);
        // Живой 401-формат и мусор — None (баланс не прочитан, оценка живёт).
        assert_eq!(
            parse_balance(
                r#"{"error":{"message":"The token status is not available","type":"infron_ai_error"}}"#
            ),
            None
        );
        assert_eq!(parse_balance("<html>cloudflare</html>"), None);
        assert_eq!(parse_balance(""), None);
        assert_eq!(parse_balance(r#"{"credit_balance":"many"}"#), None);
    }

    #[test]
    fn classify_infron_verdicts() {
        let ok = r#"{"account_name":"dev@example.com","credit_balance":12.5}"#;
        assert_eq!(classify_infron(Some(200), ok), CheckVerdict::Valid);
        // Баланс < $5 при 200 — ключ валиден (гейт :free покажет плашка).
        assert_eq!(
            classify_infron(Some(200), r#"{"account_name":"d@x.z","credit_balance":3}"#),
            CheckVerdict::Valid
        );
        assert_eq!(
            classify_infron(Some(200), "<html>not json</html>"),
            CheckVerdict::Unknown
        );
        assert_eq!(classify_infron(Some(401), "x"), CheckVerdict::Invalid);
        assert_eq!(classify_infron(Some(403), "x"), CheckVerdict::Invalid);
        assert_eq!(classify_infron(Some(429), "x"), CheckVerdict::ValidLimited);
        assert_eq!(classify_infron(Some(500), "x"), CheckVerdict::Unknown);
        assert_eq!(classify_infron(None, "x"), CheckVerdict::Unknown);
    }

    #[test]
    fn quota_dto_counts_only_successful_and_gates_balance() {
        let now = dt("2026-12-10T12:00:00Z");
        // Успешные = requests − failed (Q2 спеца): ретраи/429 не сжигают квоту.
        let dto = quota_dto(Some(10.0), Some(&totals(120, 20)), now);
        assert_eq!(dto.used, 100);
        assert_eq!(dto.failed_today, 20);
        assert_eq!(dto.remaining, 900);
        assert!(dto.limit_known);
        assert!(dto.balance_ok);
        assert_eq!(dto.credit_balance, Some(10.0));

        // Баланс < $5 — гейт красного цвета, но оценка всё равно посчитана.
        let low = quota_dto(Some(3.0), Some(&totals(5, 0)), now);
        assert!(!low.balance_ok);
        assert_eq!(low.used, 5);

        // Сбой баланса (None): баланс не прочитан, локальная оценка в DTO (Q6).
        let nob = quota_dto(None, Some(&totals(7, 7)), now);
        assert_eq!(nob.credit_balance, None);
        assert!(!nob.balance_ok);
        assert_eq!(nob.used, 0);
        assert_eq!(nob.failed_today, 7);

        // Нет записей сегодня — нули, а не мусор.
        let empty = quota_dto(Some(5.0), None, now);
        assert_eq!(empty.used, 0);
        assert_eq!(empty.remaining, 1000);
    }

    #[test]
    fn quota_dto_above_limit_is_unknown_not_invented_remaining() {
        let now = dt("2026-12-10T12:00:00Z");
        let dto = quota_dto(Some(9.0), Some(&totals(1500, 0)), now);
        assert_eq!(dto.used, 1500);
        assert!(!dto.limit_known, "used > 1000 — лимит не подтверждён");
        assert_eq!(dto.remaining, 0);
    }

    #[test]
    fn account_group_sums_same_account_keeps_different() {
        let now = dt("2026-12-10T12:00:00Z");
        let mut totals_by_uid: std::collections::HashMap<String, (u64, u64, Option<u64>)> =
            std::collections::HashMap::new();
        totals_by_uid.insert("u1".into(), (300, 10, Some(111)));
        totals_by_uid.insert("u2".into(), (200, 5, Some(222)));
        totals_by_uid.insert("u3".into(), (50, 0, None));

        let mut dtos: Vec<(String, Option<String>, InfronQuotaDto)> = vec![
            (
                "u1".into(),
                Some("a@x.z".into()),
                quota_dto(Some(6.0), Some(&totals(310, 10)), now),
            ),
            (
                "u2".into(),
                Some("a@x.z".into()),
                quota_dto(Some(6.0), Some(&totals(205, 5)), now),
            ),
            (
                "u3".into(),
                Some("b@x.z".into()),
                quota_dto(Some(8.0), Some(&totals(50, 0)), now),
            ),
            ("u4".into(), None, quota_dto(None, Some(&totals(0, 0)), now)),
        ];
        apply_account_group(&mut dtos, &totals_by_uid);

        // u1+u2 — один аккаунт: общий пул 1000, сумма успешных.
        assert_eq!(dtos[0].2.used, 500);
        assert_eq!(dtos[0].2.account_keys, 2);
        assert_eq!(dtos[0].2.failed_today, 15);
        assert_eq!(dtos[0].2.first_limit_hit_unix, Some(111));
        assert_eq!(dtos[1].2.used, 500);
        // u3 — другой аккаунт: независимый счётчик.
        assert_eq!(dtos[2].2.used, 50);
        assert_eq!(dtos[2].2.account_keys, 1);
        // u4 — account_name не прочитался: независимо, как был.
        assert_eq!(dtos[3].2.used, 0);
        assert_eq!(dtos[3].2.account_keys, 1);
    }

    #[test]
    fn totals_for_key_reads_today_utc_snapshot() {
        use cloud_routers_core::usage::UsageLedger;
        let mut ledger = UsageLedger::default();
        let sample = cloud_routers_core::usage::UsageSample {
            failed: false,
            ..Default::default()
        };
        ledger.record("2026-12-10", "infron", "u1", &sample);
        ledger.record("2026-12-10", "infron", "u1", &sample);
        let t = totals_for_key(&ledger, "infron", "u1", "2026-12-10").unwrap();
        assert_eq!(t.requests, 2);
        assert!(totals_for_key(&ledger, "infron", "u1", "2026-12-09").is_none());
        assert!(totals_for_key(&ledger, "other", "u1", "2026-12-10").is_none());
    }
}
