//! `audit-tools gate` — сверка метрик с `baseline.json` (ТЗ v2.1 §3.2-8, этап 6).
//!
//! Семантика сравнения повторяет `scripts/code-audit/code_audit_gate.py`:
//! НОВЫЙ / МОЛЧИТ / ХУЖЕ → регрессия (exit 1); ЛУЧШЕ / норма → 0; битый
//! baseline или аргументы → 2.
//!
//! Отличия (осознанные, по ТЗ):
//! - `--update` перезаписывает ТОЛЬКО ключи выбранных владельцев (фикс wipeout:
//!   `--only audit --update` больше не затирает `deny.*`/`knip.*`/`jscpd.*`).
//!   Явно пропущенные (SKIP) показатели сохраняют старую норму и пишутся в
//!   `unchecked[]` — непроверенное не считается успехом, но и не теряет норму.
//! - Tier 1 (П) + Tier 2 (С/Р) + `audit.M8.unused` + рост `audit.keep_count`
//!   гейтятся всегда (exit 1). Tier 3 (Т) по умолчанию warn (`--gate-tiers 1,2`),
//!   жёстко — флагом `--gate-tiers 1,2,3`. Tier 4 (К) и M12 — всегда advisory.
//! - Новые ключи имеют префикс `audit.` — Python-гейт их игнорирует
//!   (`key_owner` возвращает `?`), т.е. общий baseline.json не ломается.
//! - Логи внешних тулов пишутся только по явному `--logs DIR` (read-only к
//!   аудируемому репо: по умолчанию ничего не создаётся).

use crate::cli::{parse_audit_args, resolve_policy_path, root_basename, run_audit, AuditOptions};
use crate::model::AuditReport;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Человекочитаемая подпись baseline → ключ `report.metrics`.
const AUDIT_METRIC_MAP: &[(&str, &str)] = &[
    ("M1.файлы-сироты", "m1.rust_orphans"),
    ("M2.глушители-dead_code", "m2.sites"),
    ("M3.pub-мёртвые", "m3.dead_pub"),
    ("M3.pub-только-в-текстах", "m3.docs_only"),
    ("M3.только-тесты", "m3.tests_only"),
    ("M5.дубли-диапазонов", "m5.ranges"),
    ("M6.дубли-литералов", "m6.literals"),
    ("M9.версий-пакета-дубли", "m9.dup_names"),
    ("M10.npm-зависимости-без-упоминаний", "m10.unused"),
    ("M11.экспорты-без-импортёров", "m11.dead"),
];

/// Явно отложенные/неизмеряемые показатели: `report.unchecked.check` → подпись baseline.
const AUDIT_SKIP_MAP: &[(&str, &str)] = &[
    ("m4.duplicate_bodies", "M4.дубли-тел"),
    ("m9.lock_duplicates", "M9.версий-пакета-дубли"),
];

const TIER_KEYS: &[(&str, u8)] = &[
    ("audit.tier1", 1),
    ("audit.tier2", 2),
    ("audit.tier3", 3),
];

const DENY_KINDS: &[&str] = &[
    "vulnerability",
    "unmaintained",
    "unsound",
    "yanked",
    "rejected",
    "wildcard",
    "duplicate",
    "unlicensed",
];

pub const GATE_HELP: &str = "\
audit-tools gate — сверка метрик с baseline.json (schema=1)

Использование:
  audit-tools gate [--root DIR] [--src DIRS] [--related-root DIR]...
                   [--policy FILE] [--scope FILE] [--no-cache] [--respect-gitignore]
                   [--baseline FILE] [--name NAME] [--update]
                   [--only audit,deny,knip,jscpd] [--gate-tiers 1,2]
                   [--logs DIR] [--timeout SECS] [--json]

--only         какие проверки запускать (по умолчанию audit; code_audit — алиас audit).
--update       записать текущие числа как норму ТОЛЬКО выбранных проверок.
--gate-tiers   тиры кандидатов, ломающие гейт (по умолчанию 1,2; Tier 3 — warn).
--baseline     по умолчанию <каталог policy>/baseline.json.

Коды возврата: 0 — регрессий нет; 1 — регрессия/новый показатель без нормы;
2 — ошибка аргументов/конфига/baseline.
";

#[derive(Debug, Clone)]
pub struct GateOptions {
    pub audit: AuditOptions,
    pub baseline: Option<PathBuf>,
    pub name: Option<String>,
    pub update: bool,
    pub only: Vec<String>,
    pub gate_tiers: Vec<u8>,
    pub logs: Option<PathBuf>,
    pub timeout_secs: u64,
}

impl Default for GateOptions {
    fn default() -> Self {
        Self {
            audit: AuditOptions::default(),
            baseline: None,
            name: None,
            update: false,
            only: vec!["audit".into()],
            gate_tiers: vec![1, 2],
            logs: None,
            timeout_secs: 1800,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GateResult {
    pub key: String,
    pub owner: String,
    /// norm | better | worse | new | missing | skip | advisory
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GateUnchecked {
    pub check: String,
    pub reason: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct GateReport {
    pub schema: u32,
    pub tool: String,
    pub repo: String,
    pub root: String,
    pub baseline_file: String,
    pub checks: Vec<String>,
    pub gate_tiers: Vec<u8>,
    pub updated: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub current: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub baseline_norm: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<GateResult>,
    pub regressions: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unchecked: Vec<GateUnchecked>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Результат прогона гейта (для тестов и CLI).
pub struct GateOutcome {
    pub exit_code: i32,
    pub report: GateReport,
}

pub fn parse_and_run_gate(args: &[String]) -> i32 {
    match parse_gate_args(args) {
        Ok(None) => {
            println!("{GATE_HELP}");
            0
        }
        Err(e) => {
            eprintln!("аргументы: {e}\n\n{GATE_HELP}");
            2
        }
        Ok(Some(opts)) => {
            let json = opts.audit.json;
            match run_gate_collect(&opts) {
                Ok(outcome) => {
                    if json {
                        match render_gate_json(&outcome.report) {
                            Ok(s) => print!("{s}"),
                            Err(e) => {
                                eprintln!("json: {e}");
                                return 2;
                            }
                        }
                    } else {
                        print!("{}", render_gate_text(&outcome.report));
                    }
                    outcome.exit_code
                }
                Err(e) => {
                    eprintln!("ошибка: {e}");
                    2
                }
            }
        }
    }
}

pub fn parse_gate_args(args: &[String]) -> Result<Option<GateOptions>, String> {
    let mut opts = GateOptions::default();
    let mut audit_args: Vec<String> = Vec::new();
    let mut only_set = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let mut next = |name: &str| -> Result<String, String> {
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("флаг {name} требует значения"))
        };
        match arg {
            "-h" | "--help" => return Ok(None),
            "--baseline" => opts.baseline = Some(PathBuf::from(next("--baseline")?)),
            "--name" => opts.name = Some(next("--name")?),
            "--update" => opts.update = true,
            "--logs" => opts.logs = Some(PathBuf::from(next("--logs")?)),
            "--timeout" => {
                let v = next("--timeout")?;
                opts.timeout_secs = v
                    .parse::<u64>()
                    .map_err(|_| format!("--timeout: не число: {v:?}"))?;
            }
            "--only" => {
                if !only_set {
                    opts.only.clear();
                    only_set = true;
                }
                for item in next("--only")?.split(',') {
                    let item = item.trim();
                    if !item.is_empty() {
                        opts.only.push(item.to_string());
                    }
                }
            }
            "--gate-tiers" => {
                let raw = next("--gate-tiers")?;
                let mut tiers = Vec::new();
                for item in raw.split(',') {
                    let item = item.trim();
                    if item.is_empty() {
                        continue;
                    }
                    let t = item
                        .parse::<u8>()
                        .map_err(|_| format!("--gate-tiers: не число: {item:?}"))?;
                    if !(1..=4).contains(&t) {
                        return Err(format!("--gate-tiers: тир вне 1..4: {t}"));
                    }
                    tiers.push(t);
                }
                if tiers.is_empty() {
                    return Err("--gate-tiers: пустой список".into());
                }
                tiers.sort_unstable();
                tiers.dedup();
                opts.gate_tiers = tiers;
            }
            _ => audit_args.push(args[i].clone()),
        }
        i += 1;
    }
    let mut audit = parse_audit_args(&audit_args)?.ok_or_else(|| "help".to_string())?;
    // Гейту нужны ВСЕ кандидаты (для счёта тиров), --json принадлежит гейту.
    audit.top = 0;
    audit.timing = false;
    opts.audit = audit;
    Ok(Some(opts))
}

/// Владелец ключа baseline (как `key_owner` в Python-гейте, но `audit`).
pub fn key_owner(key: &str) -> &'static str {
    if key.starts_with("deny.") {
        "deny"
    } else if key.starts_with("knip.") {
        "knip"
    } else if key.starts_with("jscpd.") {
        "jscpd"
    } else if key.starts_with("audit.") || key.starts_with('M') {
        "audit"
    } else {
        "?"
    }
}

struct CheckOutcome {
    owner: &'static str,
    metrics: BTreeMap<String, u64>,
    /// Подписи, которые проверка осознанно не измерила (SKIP): норма сохраняется.
    skip_keys: BTreeSet<String>,
    unchecked: Vec<GateUnchecked>,
    warnings: Vec<String>,
}

fn skipped_check(owner: &'static str, reason: String) -> CheckOutcome {
    CheckOutcome {
        owner,
        metrics: BTreeMap::new(),
        skip_keys: BTreeSet::new(),
        unchecked: vec![GateUnchecked {
            check: owner.to_string(),
            reason,
        }],
        warnings: Vec::new(),
    }
}

pub fn run_gate_collect(opts: &GateOptions) -> Result<GateOutcome, String> {
    let root = &opts.audit.root;
    if !root.is_dir() {
        return Err(format!("нет папки {}", root.display()));
    }
    let policy_path = resolve_policy_path(&opts.audit);
    let baseline_path = opts.baseline.clone().unwrap_or_else(|| {
        policy_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("baseline.json")
    });
    let repo = opts.name.clone().unwrap_or_else(|| root_basename(root));

    let mut baseline = load_baseline(&baseline_path)?;
    let baseline_dir = baseline_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    // Нормализация списка проверок: code_audit → audit (Python-совместимый алиас).
    let mut checks: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    for raw in &opts.only {
        let c = if raw == "code_audit" { "audit" } else { raw.as_str() };
        if !matches!(c, "audit" | "deny" | "knip" | "jscpd") {
            notes.push(format!("SKIP: неизвестная проверка «{raw}»"));
            continue;
        }
        if !checks.iter().any(|x| x == c) {
            checks.push(c.to_string());
        }
    }

    let mut current: BTreeMap<String, u64> = BTreeMap::new();
    let mut skip_keys: BTreeSet<String> = BTreeSet::new();
    let mut unchecked: Vec<GateUnchecked> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut owner_metrics: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();

    for check in &checks {
        let outcome = match check.as_str() {
            "audit" => run_audit_check(opts)?,
            "deny" => run_deny_check(opts, &baseline_dir),
            "knip" => run_knip_check(opts, &baseline_dir),
            "jscpd" => run_jscpd_check(opts, &baseline_dir),
            _ => unreachable!(),
        };
        if !outcome.metrics.is_empty() {
            owner_metrics.insert(outcome.owner.to_string(), outcome.metrics.clone());
            current.extend(outcome.metrics);
        }
        skip_keys.extend(outcome.skip_keys);
        unchecked.extend(outcome.unchecked);
        warnings.extend(outcome.warnings);
    }

    // --- --update: перезаписываем ТОЛЬКО ключи измеренных выбранных владельцев.
    if opts.update {
        let entry = baseline
            .entry(repo.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        let obj = entry
            .as_object_mut()
            .ok_or_else(|| format!("baseline.json повреждён: запись «{repo}» не объект"))?;
        let selected_owners: BTreeSet<String> = checks
            .iter()
            .map(|c| key_owner(&format!("{c}.")).to_string())
            .filter(|o| o != "?")
            .collect();
        for owner in &selected_owners {
            let Some(metrics) = owner_metrics.get(owner) else {
                // Владелец выбран, но ничего не измерил (SKIP) — норму НЕ трогаем.
                continue;
            };
            let old_keys: Vec<String> = obj
                .keys()
                .filter(|k| key_owner(k) == owner)
                .cloned()
                .collect();
            for key in old_keys {
                // Явно пропущенные показатели (M4 и т.п.) сохраняют старую норму.
                if !skip_keys.contains(&key) {
                    obj.remove(&key);
                }
            }
            for (key, value) in metrics {
                obj.insert(key.clone(), Value::from(*value));
            }
        }
        write_baseline(&baseline_path, &baseline)?;

        let mut report = GateReport {
            schema: 1,
            tool: "audit-tools-gate".into(),
            repo: repo.clone(),
            root: root.to_string_lossy().replace('\\', "/"),
            baseline_file: baseline_path.to_string_lossy().replace('\\', "/"),
            checks,
            gate_tiers: opts.gate_tiers.clone(),
            updated: true,
            current,
            baseline_norm: BTreeMap::new(),
            results: Vec::new(),
            regressions: 0,
            unchecked,
            notes,
            warnings,
        };
        report
            .notes
            .push(format!("Записана норма для «{repo}» в {}", report.baseline_file));
        return Ok(GateOutcome {
            exit_code: 0,
            report,
        });
    }

    // --- Первый прогон без нормы.
    let Some(baseline_repo) = baseline.get(&repo) else {
        let mut report = GateReport {
            schema: 1,
            tool: "audit-tools-gate".into(),
            repo: repo.clone(),
            root: root.to_string_lossy().replace('\\', "/"),
            baseline_file: baseline_path.to_string_lossy().replace('\\', "/"),
            checks,
            gate_tiers: opts.gate_tiers.clone(),
            updated: false,
            current,
            baseline_norm: BTreeMap::new(),
            results: Vec::new(),
            regressions: 0,
            unchecked,
            notes,
            warnings,
        };
        report.notes.push(format!(
            "В baseline нет записи для «{repo}». Зафиксируй норму: --update"
        ));
        return Ok(GateOutcome {
            exit_code: 1,
            report,
        });
    };
    let baseline_norm = parse_repo_entry(&repo, baseline_repo)?;

    let selected: BTreeSet<String> = checks
        .iter()
        .map(|c| key_owner(&format!("{c}.")).to_string())
        .filter(|o| o != "?")
        .collect();
    let tiers: BTreeSet<u8> = opts.gate_tiers.iter().copied().collect();
    let (results, regressions, mut gate_warnings) =
        compare(&current, &baseline_norm, &selected, &tiers, &skip_keys);
    warnings.append(&mut gate_warnings);

    // SKIP-показатели без нормы всё равно обязаны быть видны в unchecked[].
    for key in &skip_keys {
        if !unchecked.iter().any(|u| u.check == *key) {
            unchecked.push(GateUnchecked {
                check: key.clone(),
                reason: "показатель явно пропущен (SKIP) — не считается успехом".into(),
            });
        }
    }

    let exit_code = if regressions > 0 { 1 } else { 0 };
    Ok(GateOutcome {
        exit_code,
        report: GateReport {
            schema: 1,
            tool: "audit-tools-gate".into(),
            repo,
            root: root.to_string_lossy().replace('\\', "/"),
            baseline_file: baseline_path.to_string_lossy().replace('\\', "/"),
            checks,
            gate_tiers: opts.gate_tiers.clone(),
            updated: false,
            current,
            baseline_norm,
            results,
            regressions,
            unchecked,
            notes,
            warnings,
        },
    })
}

/// Аудит-часть гейта: полный `run_audit` (top=0) → метрики baseline + тиры.
fn run_audit_check(opts: &GateOptions) -> Result<CheckOutcome, String> {
    let audit_opts = AuditOptions {
        top: 0,
        json: false,
        timing: false,
        ..opts.audit.clone()
    };
    let report = run_audit(&audit_opts)?;
    Ok(audit_check_from_report(&report))
}

fn audit_check_from_report(report: &AuditReport) -> CheckOutcome {
    let mut metrics = BTreeMap::new();
    let mut skip_keys = BTreeSet::new();
    let mut unchecked = Vec::new();
    let mut warnings = Vec::new();

    for (label, key) in AUDIT_METRIC_MAP {
        match report.metrics.get(*key) {
            Some(v) => {
                metrics.insert((*label).to_string(), *v);
            }
            None => {
                let skip_entry = AUDIT_SKIP_MAP
                    .iter()
                    .find(|(chk, lbl)| lbl == label && report.unchecked.iter().any(|u| u.check == *chk));
                let reason = skip_entry
                    .and_then(|(chk, _)| report.unchecked.iter().find(|u| u.check == *chk))
                    .map(|u| u.reason.clone())
                    .unwrap_or_else(|| format!("метрика {key} отсутствует в отчёте"));
                if skip_entry.is_some() {
                    skip_keys.insert((*label).to_string());
                }
                unchecked.push(GateUnchecked {
                    check: (*label).to_string(),
                    reason,
                });
            }
        }
    }

    // Отложенные показатели (M4 и т.п.), которых нет в AUDIT_METRIC_MAP:
    // явный SKIP с сохранением старой нормы (для Python-совместимости baseline).
    for (chk, label) in AUDIT_SKIP_MAP {
        if metrics.contains_key(*label) {
            continue;
        }
        if let Some(u) = report.unchecked.iter().find(|u| u.check == *chk) {
            skip_keys.insert((*label).to_string());
            if !unchecked.iter().any(|x| x.check == *label) {
                unchecked.push(GateUnchecked {
                    check: (*label).to_string(),
                    reason: u.reason.clone(),
                });
            }
        }
    }

    // Тиры кандидатов (П=1, Р/С=2, Т=3, К=4). Tier 4 — всегда advisory, в baseline не идёт.
    let mut tier_counts = [0u64; 5];
    for cand in &report.candidates {
        let tier = cand.confidence.tier() as usize;
        if tier < tier_counts.len() {
            tier_counts[tier] += 1;
        }
    }
    for (key, tier) in TIER_KEYS {
        metrics.insert((*key).to_string(), tier_counts[*tier as usize]);
    }
    if tier_counts[4] > 0 {
        warnings.push(format!(
            "Tier 4 (К) advisory: {} кандидатов — не гейтятся",
            tier_counts[4]
        ));
    }

    match report.metrics.get("m8.unused") {
        Some(v) => {
            metrics.insert("audit.M8.unused".into(), *v);
        }
        None => {
            unchecked.push(GateUnchecked {
                check: "audit.M8.unused".into(),
                reason: "метрика m8.unused отсутствует в отчёте".into(),
            });
        }
    }
    match report.metrics.get("m13.keep_count") {
        Some(v) => {
            metrics.insert("audit.keep_count".into(), *v);
        }
        None => {
            unchecked.push(GateUnchecked {
                check: "audit.keep_count".into(),
                reason: "метрика m13.keep_count отсутствует в отчёте".into(),
            });
        }
    }

    CheckOutcome {
        owner: "audit",
        metrics,
        skip_keys,
        unchecked,
        warnings,
    }
}

/// Сравнение текущих метрик с нормой. Возвращает (строки-результаты, регрессии, предупреждения).
pub fn compare(
    current: &BTreeMap<String, u64>,
    baseline_norm: &BTreeMap<String, u64>,
    selected: &BTreeSet<String>,
    tiers: &BTreeSet<u8>,
    skip_keys: &BTreeSet<String>,
) -> (Vec<GateResult>, u64, Vec<String>) {
    let keys: BTreeSet<String> = current
        .keys()
        .chain(baseline_norm.keys())
        .filter(|k| selected.contains(key_owner(k)))
        .cloned()
        .collect();
    let mut results = Vec::new();
    let mut regressions = 0u64;
    let mut warnings = Vec::new();

    for key in keys {
        let now = current.get(&key).copied();
        let before = baseline_norm.get(&key).copied();
        let owner = key_owner(&key).to_string();

        // Тиры вне --gate-tiers: advisory (warn при росте, не регрессия).
        if let Some((_, tier)) = TIER_KEYS.iter().find(|(k, _)| *k == key) {
            if !tiers.contains(tier) {
                if let (Some(n), Some(b)) = (now, before) {
                    if n > b {
                        warnings.push(format!(
                            "Tier {tier} (advisory, вне --gate-tiers): {key} {b} -> {n}"
                        ));
                    }
                }
                results.push(GateResult {
                    key,
                    owner,
                    status: "advisory".into(),
                    now,
                    before,
                });
                continue;
            }
        }

        if before.is_none() {
            results.push(GateResult {
                key,
                owner,
                status: "new".into(),
                now,
                before,
            });
            regressions += 1;
            continue;
        }
        if now.is_none() {
            if skip_keys.contains(&key) {
                results.push(GateResult {
                    key,
                    owner,
                    status: "skip".into(),
                    now,
                    before,
                });
            } else {
                results.push(GateResult {
                    key,
                    owner,
                    status: "missing".into(),
                    now,
                    before,
                });
                regressions += 1;
            }
            continue;
        }
        let now_v = now.unwrap();
        let before_v = before.unwrap();
        if now_v > before_v {
            results.push(GateResult {
                key,
                owner,
                status: "worse".into(),
                now,
                before,
            });
            regressions += 1;
        } else if now_v < before_v {
            results.push(GateResult {
                key,
                owner,
                status: "better".into(),
                now,
                before,
            });
        } else {
            results.push(GateResult {
                key,
                owner,
                status: "norm".into(),
                now,
                before,
            });
        }
    }
    (results, regressions, warnings)
}

// ------------------------------ baseline I/O ------------------------------

fn load_baseline(path: &Path) -> Result<Map<String, Value>, String> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("baseline.json не читается ({}): {e}", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| format!("baseline.json повреждён: {e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "baseline.json повреждён: корень не объект".to_string())?;
    // Валидируем все записи сразу: битый baseline — это exit 2, а не молчание.
    for (repo, entry) in obj {
        parse_repo_entry(repo, entry)?;
    }
    Ok(obj.clone())
}

fn parse_repo_entry(repo: &str, value: &Value) -> Result<BTreeMap<String, u64>, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| format!("baseline.json повреждён: запись «{repo}» не объект"))?;
    let mut out = BTreeMap::new();
    for (key, v) in obj {
        let n = v
            .as_u64()
            .ok_or_else(|| format!("baseline.json повреждён: «{repo}»[{key}] не целое число"))?;
        out.insert(key.clone(), n);
    }
    Ok(out)
}

fn write_baseline(path: &Path, data: &Map<String, Value>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("не создать каталог {}: {e}", parent.display()))?;
        }
    }
    let text = serde_json::to_string_pretty(data).map_err(|e| format!("baseline.json: {e}"))?
        + "\n";
    std::fs::write(path, text)
        .map_err(|e| format!("baseline.json не записать ({}): {e}", path.display()))
}

// --------------------------- адаптеры deny/knip/jscpd ---------------------------

fn run_deny_check(opts: &GateOptions, baseline_dir: &Path) -> CheckOutcome {
    let root = &opts.audit.root;
    let cargo_dir = if root.join("src-tauri/Cargo.toml").is_file() {
        root.join("src-tauri")
    } else if root.join("Cargo.toml").is_file() {
        root.clone()
    } else {
        return skipped_check("deny", "нет Cargo.toml — это не Rust-репозиторий".into());
    };
    let config = baseline_dir.join("deny.toml");
    if which("cargo").is_none() {
        return skipped_check("deny", "cargo не установлен".into());
    }
    if !config.is_file() {
        return skipped_check(
            "deny",
            format!("нет конфига {}", config.to_string_lossy().replace('\\', "/")),
        );
    }
    let args = vec![
        "deny".to_string(),
        "--config".to_string(),
        config.to_string_lossy().replace('\\', "/"),
        "check".to_string(),
    ];
    let (code, text) = match run_capture("cargo", &args, &cargo_dir, opts.timeout_secs) {
        Ok(r) => r,
        Err(e) => return skipped_check("deny", format!("не запустить cargo: {e}")),
    };
    if let Some(logs) = &opts.logs {
        let _ = write_log(&logs.join("deny.log"), &text);
    }
    if text.contains("failed to fetch advisory database")
        || text.contains("failed to load advisory database")
    {
        return skipped_check(
            "deny",
            "база уязвимостей не загрузилась (нет сети) — прогон не состоялся".into(),
        );
    }
    if text.contains("no such command") || text.contains("is not installed") {
        return skipped_check(
            "deny",
            "cargo-deny не установлен (cargo install cargo-deny)".into(),
        );
    }
    if code == -1 || code == -2 {
        return skipped_check("deny", text.trim().chars().take(200).collect());
    }

    let mut counters: BTreeMap<(String, String), u64> = BTreeMap::new();
    for line in text.lines() {
        let line = strip_ansi(line);
        let (level, rest) = if let Some(r) = line.strip_prefix("error[") {
            ("error", r)
        } else if let Some(r) = line.strip_prefix("warning[") {
            ("warning", r)
        } else {
            continue;
        };
        let Some(kind) = rest.split(']').next() else {
            continue;
        };
        if !kind.is_empty() && kind.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
            *counters
                .entry((level.to_string(), kind.to_string()))
                .or_default() += 1;
        }
    }
    let mut metrics = BTreeMap::new();
    for kind in DENY_KINDS {
        metrics.insert(
            format!("deny.{kind}"),
            *counters
                .get(&("error".to_string(), (*kind).to_string()))
                .unwrap_or(&0),
        );
        let warn = *counters
            .get(&("warning".to_string(), (*kind).to_string()))
            .unwrap_or(&0);
        if warn > 0 {
            metrics.insert(format!("deny.предупр.{kind}"), warn);
        }
    }
    let total_warnings: u64 = counters
        .iter()
        .filter(|((level, _), _)| level == "warning")
        .map(|(_, n)| *n)
        .sum();
    metrics.insert("deny.предупр.всего".into(), total_warnings);
    CheckOutcome {
        owner: "deny",
        metrics,
        skip_keys: BTreeSet::new(),
        unchecked: Vec::new(),
        warnings: Vec::new(),
    }
}

fn run_knip_check(opts: &GateOptions, baseline_dir: &Path) -> CheckOutcome {
    let root = &opts.audit.root;
    if !root.join("package.json").is_file() {
        return skipped_check("knip", "нет package.json".into());
    }
    if which("npx").is_none() {
        return skipped_check("knip", "npx не установлен".into());
    }
    let config = baseline_dir.join("knip.json");
    if !config.is_file() {
        return skipped_check(
            "knip",
            format!("нет конфига {}", config.to_string_lossy().replace('\\', "/")),
        );
    }
    let args = vec![
        "--no-install".to_string(),
        "knip".to_string(),
        "--config".to_string(),
        config.to_string_lossy().replace('\\', "/"),
    ];
    let (code, text) = match run_capture("npx", &args, root, opts.timeout_secs) {
        Ok(r) => r,
        Err(e) => return skipped_check("knip", format!("не запустить npx: {e}")),
    };
    if let Some(logs) = &opts.logs {
        let _ = write_log(&logs.join("knip.log"), &text);
    }
    if text.contains("command not found") || text.contains("could not determine executable") {
        return skipped_check("knip", "пакет knip не установлен в этом репозитории".into());
    }
    if code == -1 || code == -2 {
        return skipped_check("knip", text.trim().chars().take(200).collect());
    }
    let mut sections: BTreeMap<String, u64> = BTreeMap::new();
    for line in text.lines() {
        let line = strip_ansi(line);
        if let Some((name, count)) = parse_knip_section(line.trim()) {
            sections.insert(name, count);
        }
    }
    let mut unchecked = Vec::new();
    if sections.is_empty() && !text.contains("No issues found") {
        unchecked.push(GateUnchecked {
            check: "knip".into(),
            reason: "ни одной секции не найдено — формат вывода изменился, показатель не проверен"
                .into(),
        });
    }
    let total: u64 = sections
        .iter()
        .filter(|(name, _)| !name.to_lowercase().contains("hints"))
        .map(|(_, c)| *c)
        .sum();
    let mut metrics = BTreeMap::new();
    metrics.insert("knip.всего-находок".into(), total);
    for (name, count) in &sections {
        metrics.insert(format!("knip.{name}"), *count);
    }
    CheckOutcome {
        owner: "knip",
        metrics,
        skip_keys: BTreeSet::new(),
        unchecked,
        warnings: Vec::new(),
    }
}

/// Секция knip вида `Unused dependencies (1)`.
fn parse_knip_section(line: &str) -> Option<(String, u64)> {
    let inner = line.strip_suffix(')')?;
    let open = inner.rfind('(')?;
    let name = inner[..open].trim_end();
    let digits = &inner[open + 1..];
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut chars = name.chars();
    let first = chars.next()?;
    if !first.is_ascii_uppercase() {
        return None;
    }
    let rest: Vec<char> = chars.collect();
    if rest.len() < 3 || rest.len() > 60 {
        return None;
    }
    if !rest
        .iter()
        .all(|c| c.is_ascii_alphabetic() || matches!(c, ' ' | '/' | '-'))
    {
        return None;
    }
    Some((name.to_string(), digits.parse().ok()?))
}

fn run_jscpd_check(opts: &GateOptions, baseline_dir: &Path) -> CheckOutcome {
    let root = &opts.audit.root;
    // detect_ts_src как в Python-гейте: src, scripts, иначе корень.
    let ts_src = ["src", "scripts"]
        .iter()
        .find(|rel| root.join(rel).is_dir())
        .copied()
        .unwrap_or(".");
    if which("npx").is_none() {
        return skipped_check("jscpd", "npx не установлен".into());
    }
    let config = baseline_dir.join("jscpd.json");
    if !config.is_file() {
        return skipped_check(
            "jscpd",
            format!("нет конфига {}", config.to_string_lossy().replace('\\', "/")),
        );
    }
    let args = vec![
        "--no-install".to_string(),
        "jscpd".to_string(),
        "--config".to_string(),
        config.to_string_lossy().replace('\\', "/"),
        ts_src.to_string(),
    ];
    let (code, text) = match run_capture("npx", &args, root, opts.timeout_secs) {
        Ok(r) => r,
        Err(e) => return skipped_check("jscpd", format!("не запустить npx: {e}")),
    };
    if let Some(logs) = &opts.logs {
        let _ = write_log(&logs.join("jscpd.log"), &text);
    }
    if text.contains("command not found") || text.contains("could not determine executable") {
        return skipped_check("jscpd", "пакет jscpd не установлен в этом репозитории".into());
    }
    if code == -1 || code == -2 {
        return skipped_check("jscpd", text.trim().chars().take(200).collect());
    }
    let clean = strip_ansi(&text);
    match parse_jscpd_clones(&clean) {
        Some(clones) => {
            let mut metrics = BTreeMap::new();
            metrics.insert("jscpd.клоны".into(), clones);
            CheckOutcome {
                owner: "jscpd",
                metrics,
                skip_keys: BTreeSet::new(),
                unchecked: Vec::new(),
                warnings: Vec::new(),
            }
        }
        None => CheckOutcome {
            owner: "jscpd",
            metrics: BTreeMap::new(),
            skip_keys: BTreeSet::new(),
            unchecked: vec![GateUnchecked {
                check: "jscpd".into(),
                reason: "не найдена строка «Found N clones» — показатель не проверен".into(),
            }],
            warnings: Vec::new(),
        },
    }
}

fn parse_jscpd_clones(text: &str) -> Option<u64> {
    let idx = text.find("Found ")?;
    let rest = &text[idx + "Found ".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let after = rest[digits.len()..].trim_start();
    if after.starts_with("clones") {
        digits.parse().ok()
    } else {
        None
    }
}

// --------------------------- запуск внешних тулов ---------------------------

/// Поиск исполняемого файла в PATH (Windows: учитываем PATHEXT).
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path) {
        for ext in &exts {
            let candidate = if ext.is_empty() {
                dir.join(name)
            } else {
                dir.join(format!("{name}{ext}"))
            };
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Запуск с объединённым stdout+stderr и таймаутом. Err — процесс не стартовал.
fn run_capture(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout_secs: u64,
) -> Result<(i32, String), String> {
    let exe = which(program).ok_or_else(|| format!("не найден: {program}"))?;
    let mut child = Command::new(&exe)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_thread = std::thread::spawn(move || read_all(stdout));
    let err_thread = std::thread::spawn(move || read_all(stderr));
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break None;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(_) => break None,
        }
    };
    let stdout_text = out_thread.join().unwrap_or_default();
    let stderr_text = err_thread.join().unwrap_or_default();
    let mut text = stdout_text;
    if !stderr_text.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&stderr_text);
    }
    if timed_out {
        return Ok((-2, format!("таймаут {timeout_secs} с")));
    }
    let code = status.and_then(|s| s.code()).unwrap_or(-1);
    Ok((code, text))
}

fn read_all<R: std::io::Read>(pipe: Option<R>) -> String {
    let Some(mut pipe) = pipe else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = pipe.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_string()
}

fn strip_ansi(line: &str) -> String {
    // Достаточно снять ESC[...m: вывод cargo/npx в лог идёт с цветом.
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for ch in chars.by_ref() {
                    if ch.is_ascii_alphabetic() {
                        break;
                    }
                }
                continue;
            }
        }
        out.push(c);
    }
    out
}

fn write_log(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, text)
}

// ------------------------------ рендеры ------------------------------

pub fn render_gate_json(report: &GateReport) -> Result<String, String> {
    let mut s = serde_json::to_string_pretty(report).map_err(|e| e.to_string())?;
    s.push('\n');
    Ok(s)
}

pub fn render_gate_text(report: &GateReport) -> String {
    let mut out = String::new();
    out.push_str("=== code_audit gate (audit-tools) ===\n");
    out.push_str(&format!(
        "repo={} root={} checks={} tiers={} baseline={}\n",
        report.repo,
        report.root,
        report.checks.join(","),
        report
            .gate_tiers
            .iter()
            .map(|t| t.to_string())
            .collect::<Vec<_>>()
            .join(","),
        report.baseline_file
    ));
    if report.updated {
        out.push_str(&format!(
            "ОБНОВЛЕНО: норма записана ({} показателей)\n",
            report.current.len()
        ));
    } else if !report.results.is_empty() {
        out.push_str(&format!("\nСверка с baseline («{}»):\n", report.repo));
        for r in &report.results {
            let now = r
                .now
                .map(|v| v.to_string())
                .unwrap_or_else(|| "—".to_string());
            let before = r
                .before
                .map(|v| v.to_string())
                .unwrap_or_else(|| "—".to_string());
            let label = match r.status.as_str() {
                "norm" => "норма  ",
                "better" => "ЛУЧШЕ  ",
                "worse" => "ХУЖЕ   ",
                "new" => "НОВЫЙ  ",
                "missing" => "МОЛЧИТ ",
                "skip" => "SKIP   ",
                "advisory" => "ADVIS. ",
                _ => "?      ",
            };
            out.push_str(&format!(
                "  {label} {:<42} {before} -> {now}\n",
                r.key
            ));
        }
    }
    if !report.current.is_empty() && (report.updated || report.results.is_empty()) {
        out.push_str("\nТекущие показатели:\n");
        for (k, v) in &report.current {
            out.push_str(&format!("  {:<42} {v}\n", k));
        }
    }
    if !report.unchecked.is_empty() {
        out.push_str("\nЧто не проверено:\n");
        for u in &report.unchecked {
            out.push_str(&format!("  - {}: {}\n", u.check, u.reason));
        }
    }
    if !report.warnings.is_empty() {
        out.push_str("\nПредупреждения:\n");
        for w in &report.warnings {
            out.push_str(&format!("  - {w}\n"));
        }
    }
    if !report.notes.is_empty() {
        out.push_str("\nЗаметки:\n");
        for n in &report.notes {
            out.push_str(&format!("  - {n}\n"));
        }
    }
    if report.updated {
        out.push_str("\nИТОГ: норма обновлена.\n");
    } else if report.regressions > 0 {
        out.push_str(&format!(
            "\nИТОГ: регрессий {} — технический долг вырос.\n",
            report.regressions
        ));
    } else if report.results.is_empty() && report.notes.iter().any(|n| n.contains("--update")) {
        out.push_str("\nИТОГ: нормы нет — зафиксируй через --update.\n");
    } else {
        out.push_str("\nИТОГ: регрессий нет.\n");
    }
    out
}
