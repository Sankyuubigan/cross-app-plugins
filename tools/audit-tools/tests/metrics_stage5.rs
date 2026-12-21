//! Гейт этапа 5 (ТЗ v2.1 §4.3.6): метрики M1–M12, рендеры и детерминизм JSON.
//! Фикстура `mini` держит по одной ловушке на метрику (см. stage 0 fixture_present).

use audit_tools::cli::{build_root, run_audit, AuditOptions};
use audit_tools::metrics::{compute_metrics, MetricsInput};
use audit_tools::model::SCHEMA_VERSION;
use audit_tools::policy::{load_policy, Policy, Scope};
use std::path::{Path, PathBuf};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
}

fn policy_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/code-audit/policy.toml")
}

fn policy() -> Policy {
    load_policy(&policy_path()).expect("policy.toml")
}

fn empty_scope() -> Scope {
    Scope {
        schema: SCHEMA_VERSION,
        project: "mini".into(),
        related_roots: Vec::new(),
        public_api: false,
        dep_ignored: Vec::new(),
        keep: Vec::new(),
        retired: Vec::new(),
    }
}

fn metrics_with_scope(scope: &Scope) -> audit_tools::metrics::MetricsResult {
    let policy = policy();
    let root = build_root(&fixture(), &policy, true, false, &[]);
    compute_metrics(&MetricsInput {
        root: &root,
        related: &[],
        policy: &policy,
        scope,
    })
}

fn has_dep(details: &serde_json::Value, section: &str, dep: &str) -> bool {
    details[section]
        .as_array()
        .is_some_and(|items| items.iter().any(|x| x["dep"] == dep))
}

#[test]
fn m8_per_crate_deps_and_dep_ignored() {
    let m = metrics_with_scope(&empty_scope());
    let m8 = m.details.get("m8").expect("m8 details");
    // serde объявлен, но ни один .rs его не упоминает; log используется (`use log::info`).
    assert!(has_dep(m8, "unused", "serde"), "serde должен быть unused: {m8}");
    assert!(!has_dep(m8, "unused", "log"), "log используется");
    assert_eq!(m.metrics["m8.dep_ignored"], 0);

    let mut scope = empty_scope();
    scope.dep_ignored.push("serde".into());
    let ignored = metrics_with_scope(&scope);
    let m8i = ignored.details.get("m8").expect("m8 details");
    assert!(!has_dep(m8i, "unused", "serde"), "dep_ignored прячет serde");
    assert_eq!(ignored.metrics["m8.dep_ignored"], 1);
}

#[test]
fn m1_ts_orphans_and_generated() {
    let m = metrics_with_scope(&empty_scope());
    let m1 = m.details.get("m1").expect("m1 details");
    let orphans: Vec<&str> = m1["ts_orphans"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(orphans, vec!["host/src/utils/model-options.ts", "web/src/dead.ts"]);
    // dist-js сгенерён — не в orphan и не доказывает живость.
    assert!(!orphans.iter().any(|r| r.starts_with("dist-js/")));
    assert_eq!(m.metrics["m1.rust_orphans"], 2, "src/orphan.rs + src/scratch_tests.rs (тест-сирота)");
}

#[test]
fn m7_commands_and_build_rs_mismatch() {
    let m = metrics_with_scope(&empty_scope());
    // install_or_update (mobile + desktop) + set_api_key = 3 команды, обе в handler.
    assert_eq!(m.metrics["m7.commands"], 3);
    assert_eq!(m.metrics["m7.registered"], 3, "обе версии install_or_update + set_api_key");
    assert_eq!(m.metrics["m7.unregistered"], 0);
    let m7 = m.details.get("m7").expect("m7 details");
    let mismatches = m7["build_mismatches"].as_array().unwrap();
    assert_eq!(mismatches.len(), 1, "build.rs знает только install_or_update");
    assert!(mismatches[0]["missing_in_build_rs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "set_api_key"));
}

#[test]
fn m9_duplicate_versions_from_lock() {
    let m = metrics_with_scope(&empty_scope());
    assert_eq!(m.metrics["m9.dup_names"], 1, "log в двух версиях");
}

#[test]
fn m10_npm_deps_with_scripts() {
    let m = metrics_with_scope(&empty_scope());
    let m10 = m.details.get("m10").expect("m10 details");
    assert!(has_dep(m10, "unused", "lodash"), "lodash не импортируется");
    assert!(!has_dep(m10, "unused", "react"), "react импортируется");
}

#[test]
fn render_json_is_deterministic_and_text_is_compact() {
    let opts = AuditOptions {
        root: fixture(),
        policy_path: Some(policy_path()),
        no_cache: true,
        top: 0,
        json: true,
        ..AuditOptions::default()
    };
    let first = run_audit(&opts).expect("audit run 1");
    let second = run_audit(&opts).expect("audit run 2");
    let json1 = audit_tools::render::render_json(&first).expect("json 1");
    let json2 = audit_tools::render::render_json(&second).expect("json 2");
    assert_eq!(json1, json2, "JSON без --timing должен быть побайтово равен");
    assert!(!json1.contains("timing_ms"), "timing только по флагу");
    assert!(json1.contains("\"schema\": 1"));

    let text = audit_tools::render::render_text(&first);
    assert!(text.starts_with("=== code_audit (audit-tools) ==="));
    assert!(text.contains("schema=1"));
}

#[test]
fn run_audit_reports_paths_and_metrics() {
    let opts = AuditOptions {
        root: fixture(),
        policy_path: Some(policy_path()),
        no_cache: true,
        top: 3,
        ..AuditOptions::default()
    };
    let report = run_audit(&opts).expect("audit");
    assert_eq!(report.schema, SCHEMA_VERSION);
    assert!(report.metrics.contains_key("m13.candidates"));
    assert!(report.candidates.len() <= 3);
    assert!(Path::new(&report.root).exists() || report.root.contains("mini"));
}