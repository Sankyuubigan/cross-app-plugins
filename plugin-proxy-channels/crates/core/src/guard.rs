//! Чистая логика гардов каналов (порт ProxyHydra):
//! - trace-гард WARP/AWG/PAWG/PSIPHON: критерий по kind (`warp=on` или
//!   `loc != RU`), 3 неудачи подряд → WARP ротирует ноду-такси TR, остальные
//!   перезапускаются;
//! - reserve-гард PMASQUE (WG): 204×3 в раунде, 3 проваленных раунда → рестарт;
//! - разбор провайдеров TR и выбор кандидатов (alive, max 15).
//! Живые HTTP-пробы/рестарты — в daemon; здесь решения и разборы.

use serde_json::Value;

/// Лимит сбоев trace-гарда до действия.
pub const GUARD_FAIL_LIMIT: u64 = 3;
/// Лимит проваленных раундов PMASQUE 204-гарда до рестарта.
pub const PMASQUE_FAIL_LIMIT: u32 = 3;
/// Проб 204 в одном раунде PMASQUE.
pub const PROBES_PER_ROUND: usize = 3;
/// Максимум кандидатов на ротацию TR.
pub const TR_CANDIDATES_LIMIT: usize = 15;
/// Таймаут delay-пробы WARP при ротации (мс).
pub const TR_DELAY_TIMEOUT_MS: u32 = 8000;
/// Пауза после PUT /proxies/TR перед delay-пробой.
pub const TR_SETTLE_PAUSE_MS: u64 = 8000;
/// Провайдеры пула нод-такси.
pub const TR_PROVIDERS: [&str; 2] = ["igareck-vless", "igareck-ss"];

pub const KIND_WG: &str = "wg";
pub const KIND_WARP: &str = "warp";
pub const KIND_AWG: &str = "awg";
pub const KIND_PAWG: &str = "pawg";
pub const KIND_PSIPHON: &str = "psiphon";

/// Каналы под trace-гардом.
pub fn guard_kind_ok(kind: &str) -> bool {
    matches!(kind, KIND_WARP | KIND_AWG | KIND_PAWG | KIND_PSIPHON)
}

/// Канал под reserve PMASQUE-гардом (204×3).
pub fn reserve_kind_ok(kind: &str) -> bool {
    kind == KIND_WG
}

pub fn guard_log_tag(kind: &str) -> &'static str {
    match kind {
        KIND_AWG => "[AWG]",
        KIND_PAWG => "[PAWG]",
        KIND_PSIPHON => "[PSIPHON]",
        _ => "[WARP]",
    }
}

/// Критерий здоровья по типу канала (SSOT):
/// WARP/AWG — запрос обязан уйти в туннель (`warp=on`); PAWG/PSIPHON —
/// warp-меток на чужом выходе нет, критерий «гео сменилось» (`loc != RU`).
pub fn probe_healthy(kind: &str, warp: &str, loc: &str) -> Result<(String, String), String> {
    match kind {
        KIND_WARP | KIND_AWG => {
            if warp == "on" {
                Ok((warp.to_string(), loc.to_string()))
            } else {
                Err(format!("проба ушла мимо туннеля (warp={}, loc={})", warp, loc))
            }
        }
        _ => {
            if !loc.is_empty() && loc != "RU" {
                Ok((warp.to_string(), loc.to_string()))
            } else {
                Err(format!("выход не сменился (warp={}, loc={})", warp, loc))
            }
        }
    }
}

/// Результат пробы живого канала для гарда.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    Healthy { warp: String, loc: String },
    Failed(String),
}

/// Что делать после очередной пробы.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardAction {
    /// Канал жив, счётчик сброшен.
    Healthy,
    /// Сбой учтён, ждём следующую пробу.
    Wait,
    /// WARP: три неудачи — ротировать ноду-такси TR.
    RotateTr,
    /// Не-WARP: три неудачи — перезапустить канал.
    Restart,
}

/// Статус trace-гарда конкретной ячейки (per-instance, без глобалов).
#[derive(Debug, Clone, Default)]
pub struct TraceGuardTracker {
    pub fails: u64,
    pub last_ok: bool,
    pub last_error: String,
}

impl TraceGuardTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Учесть результат пробы; вернуть действие по контракту warp_ops.
    pub fn observe(&mut self, kind: &str, outcome: &ProbeOutcome) -> GuardAction {
        match outcome {
            ProbeOutcome::Healthy { .. } => {
                self.fails = 0;
                self.last_ok = true;
                self.last_error.clear();
                GuardAction::Healthy
            }
            ProbeOutcome::Failed(err) => {
                self.fails = self.fails.saturating_add(1);
                self.last_ok = false;
                self.last_error = err.clone();
                if self.fails >= GUARD_FAIL_LIMIT {
                    if kind == KIND_WARP {
                        GuardAction::RotateTr
                    } else {
                        GuardAction::Restart
                    }
                } else {
                    GuardAction::Wait
                }
            }
        }
    }

    /// После ротации TR / рестарта счётчик сбрасывается.
    pub fn reset_fails(&mut self) {
        self.fails = 0;
    }
}

/// Раунд PMASQUE 204-гарда: здоровье требует ВСЕ пробы раунда.
pub fn pmasque_round_healthy(probes: &[bool]) -> bool {
    !probes.is_empty() && probes.iter().all(|p| *p)
}

/// Состояние PMASQUE-гарда (per-instance): счётчик проваленных раундов и
/// рестартов. `observe_round` вернёт true, когда пора перезапускать канал.
#[derive(Debug, Clone, Default)]
pub struct PmasqueGuardTracker {
    pub fail_rounds: u32,
    pub restarts: u32,
    pub ok: bool,
    pub last_error: String,
    pub exit_cc: String,
}

impl PmasqueGuardTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Учесть раунд: `all_probes_ok` — результат 204×3. Возвращает true,
    /// если достигнут лимит проваленных раундов (пора рестартить).
    pub fn observe_round(&mut self, all_probes_ok: bool) -> bool {
        if all_probes_ok {
            self.fail_rounds = 0;
            self.ok = true;
            self.last_error.clear();
            false
        } else {
            self.fail_rounds = self.fail_rounds.saturating_add(1);
            self.ok = false;
            self.last_error = format!("204×3 провалов подряд: {}", self.fail_rounds);
            self.fail_rounds >= PMASQUE_FAIL_LIMIT
        }
    }

    /// Учесть выполненный рестарт (счётчик раундов сбрасывается).
    pub fn on_restart(&mut self) {
        self.restarts = self.restarts.saturating_add(1);
        self.fail_rounds = 0;
    }
}

/// Живые имена нод одного провайдера из ответа `/providers/proxies/{name}`.
/// `alive` отсутствует → считаем живой (дефолт true, как в ProxyHydra).
pub fn parse_provider_alive_nodes(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = v.get("proxies").and_then(|p| p.as_array()) {
        for p in arr {
            let alive = p.get("alive").and_then(|a| a.as_bool()).unwrap_or(true);
            if alive {
                if let Some(name) = p.get("name").and_then(|n| n.as_str()) {
                    out.push(name.to_string());
                }
            }
        }
    }
    out
}

/// Кандидаты на ротацию TR: живые ноды провайдеров по порядку, без дублей,
/// не больше TR_CANDIDATES_LIMIT.
pub fn tr_candidates(provider_responses: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in provider_responses {
        for name in parse_provider_alive_nodes(v) {
            if !out.contains(&name) {
                out.push(name);
            }
            if out.len() >= TR_CANDIDATES_LIMIT {
                return out;
            }
        }
    }
    out
}

/// Путь delay-пробы WARP при ротации TR.
pub fn tr_delay_path(trace_url: &str) -> String {
    format!(
        "/proxies/WARP/delay?url={}&timeout={}",
        crate::mihomo_api::enc(trace_url),
        TR_DELAY_TIMEOUT_MS
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trace_guard_rotates_warp_and_restarts_others_after_three_failures() {
        let mut warp = TraceGuardTracker::new();
        let fail = ProbeOutcome::Failed("нет trace".into());
        assert_eq!(warp.observe(KIND_WARP, &fail), GuardAction::Wait);
        assert_eq!(warp.observe(KIND_WARP, &fail), GuardAction::Wait);
        assert_eq!(warp.observe(KIND_WARP, &fail), GuardAction::RotateTr);
        warp.reset_fails();
        assert_eq!(warp.fails, 0);

        let mut awg = TraceGuardTracker::new();
        for _ in 0..2 {
            assert_eq!(awg.observe(KIND_AWG, &fail), GuardAction::Wait);
        }
        assert_eq!(awg.observe(KIND_AWG, &fail), GuardAction::Restart);

        // Успех сбрасывает серию и не даёт дёрнуть действие.
        let mut psi = TraceGuardTracker::new();
        assert_eq!(psi.observe(KIND_PSIPHON, &fail), GuardAction::Wait);
        assert_eq!(psi.observe(KIND_PSIPHON, &fail), GuardAction::Wait);
        let ok = ProbeOutcome::Healthy {
            warp: "off".into(),
            loc: "DE".into(),
        };
        assert_eq!(psi.observe(KIND_PSIPHON, &ok), GuardAction::Healthy);
        assert_eq!(psi.fails, 0);
        assert_eq!(psi.observe(KIND_PSIPHON, &fail), GuardAction::Wait);
    }

    #[test]
    fn probe_healthy_criteria_per_kind() {
        assert!(probe_healthy(KIND_WARP, "on", "DE").is_ok());
        assert!(probe_healthy(KIND_AWG, "on", "RU").is_ok());
        assert!(probe_healthy(KIND_WARP, "off", "DE").is_err());
        assert!(probe_healthy(KIND_AWG, "plus", "DE").is_err());
        // PAWG/PSIPHON: warp-метка не важна, важна смена гео.
        assert!(probe_healthy(KIND_PAWG, "off", "NL").is_ok());
        assert!(probe_healthy(KIND_PSIPHON, "off", "DE").is_ok());
        assert!(probe_healthy(KIND_PSIPHON, "off", "RU").is_err());
        assert!(probe_healthy(KIND_PAWG, "off", "").is_err());
    }

    #[test]
    fn pmasque_round_needs_all_probes_and_restarts_after_three_rounds() {
        assert!(pmasque_round_healthy(&[true, true, true]));
        assert!(!pmasque_round_healthy(&[true, false, true]));
        assert!(!pmasque_round_healthy(&[]));

        let mut g = PmasqueGuardTracker::new();
        assert!(!g.observe_round(false));
        assert!(!g.observe_round(true));
        assert_eq!(g.fail_rounds, 0);
        assert!(g.ok);
        assert!(!g.observe_round(false));
        assert!(!g.observe_round(false));
        assert!(g.observe_round(false));
        g.on_restart();
        assert_eq!(g.restarts, 1);
        assert_eq!(g.fail_rounds, 0);
    }

    #[test]
    fn tr_candidates_filter_alive_dedupe_and_cap() {
        let p1 = json!({"proxies": [
            {"name": "a", "alive": true},
            {"name": "dead", "alive": false},
            {"name": "b"} // alive отсутствует -> живой
        ]});
        let p2 = json!({"proxies": [
            {"name": "a", "alive": true},
            {"name": "c", "alive": true}
        ]});
        assert_eq!(
            tr_candidates(&[p1.clone(), p2]),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        let many = json!({"proxies": (0..30).map(|i| json!({"name": format!("n{}", i), "alive": true})).collect::<Vec<_>>()});
        assert_eq!(tr_candidates(&[many]).len(), TR_CANDIDATES_LIMIT);
        assert!(parse_provider_alive_nodes(&json!({})).is_empty());
    }

    #[test]
    fn tr_delay_path_encodes_trace_url() {
        let p = tr_delay_path("https://www.cloudflare.com/cdn-cgi/trace");
        assert!(p.starts_with("/proxies/WARP/delay?url=https%3A%2F%2Fwww.cloudflare.com"), "{}", p);
        assert!(p.ends_with("&timeout=8000"), "{}", p);
    }

    #[test]
    fn kind_tables() {
        assert!(guard_kind_ok(KIND_WARP) && guard_kind_ok(KIND_AWG) && guard_kind_ok(KIND_PAWG) && guard_kind_ok(KIND_PSIPHON));
        assert!(!guard_kind_ok(KIND_WG));
        assert!(reserve_kind_ok(KIND_WG));
        assert!(!reserve_kind_ok(KIND_WARP));
        assert_eq!(guard_log_tag(KIND_PSIPHON), "[PSIPHON]");
        assert_eq!(guard_log_tag("unknown"), "[WARP]");
    }
}
