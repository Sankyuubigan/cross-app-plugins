//! Гейт этапа 0: схема `schema = 1` — кириллический confidence, детерминированный JSON,
//! roundtrip, пустые коллекции не сериализуются как null.

use audit_tools::model::*;

fn sample_report() -> AuditReport {
    let mut report = AuditReport::new("D:/Projects/demo", "src");
    report.related_roots = vec!["D:/Projects/host".into()];
    report.policy_file = Some("scripts/code-audit/policy.toml".into());
    report.base_lines = BaseLines {
        prod: 1000,
        tests: 200,
        docs: 50,
        generated: 30,
        config: 20,
        total: 1300,
    };
    report.metrics.insert("m7.unregistered".into(), 2);
    report.candidates.push(Candidate {
        id: "dead_pub_cluster:RouterId::NineRouter@src/router.rs".into(),
        confidence: Confidence::Proven,
        kind: CandidateKind::DeadPubCluster,
        label: "RouterId::NineRouter".into(),
        reason: "единственная живая ветка отключена политикой HIDDEN_ROUTERS".into(),
        lines: LineStats {
            exclusive_prod: 1946,
            exclusive_prod_sloc: 1500,
            exclusive_test: 40,
            shared_edits: 3,
            docs: 10,
            generated: 0,
            ambiguous: 0,
        },
        pct_of_prod: 12.5,
        exclusive_files: vec!["src/router/no_login.rs".into()],
        exclusive_spans: vec![Span::new("src/router/no_login.rs", 1, 120)],
        shared_sites: vec![Span::new("src/lib.rs", 40, 42)],
        freed_deps: vec!["flate2".into()],
        host_touch_files: vec!["king_orch_3/src-tauri/src/api/chat.rs".into()],
        keep_hits: vec![],
        risk: Risk {
            level: RiskLevel::Medium,
            shared_count: 3,
            has_pub_api: true,
            has_host_refs: true,
        },
        evidence: vec![Evidence {
            kind: EvidenceKind::RegistryEntry,
            file: "host/src/utils/model-options.ts".into(),
            line: 28,
            detail: "HIDDEN_ROUTERS содержит \"9router\"".into(),
        }],
    });
    report.unchecked.push(Unchecked {
        check: "m9.cargo_lock".into(),
        reason: "Cargo.lock не найден вверх по workspace".into(),
    });
    report
}

#[test]
fn default_has_actual_schema_and_version() {
    let report = AuditReport::default();
    assert_eq!(report.schema, SCHEMA_VERSION);
    assert!(!report.tool_version.is_empty());
}

#[test]
fn confidence_serializes_cyrillic_and_maps_tiers() {
    assert_eq!(serde_json::to_string(&Confidence::Proven).unwrap(), "\"П\"");
    assert_eq!(serde_json::to_string(&Confidence::OwnerRetired).unwrap(), "\"Р\"");
    assert_eq!(serde_json::to_string(&Confidence::PolicyDisabled).unwrap(), "\"С\"");
    assert_eq!(serde_json::to_string(&Confidence::TestOnly).unwrap(), "\"Т\"");
    assert_eq!(serde_json::to_string(&Confidence::Advisory).unwrap(), "\"К\"");
    assert_eq!(Confidence::Proven.tier(), 1);
    assert_eq!(Confidence::PolicyDisabled.tier(), 2);
    assert_eq!(Confidence::TestOnly.tier(), 3);
    assert_eq!(Confidence::Advisory.tier(), 4);
}

#[test]
fn json_is_deterministic_and_skips_empty_collections() {
    let report = sample_report();
    let first = serde_json::to_string(&report).unwrap();
    let second = serde_json::to_string(&report).unwrap();
    assert_eq!(first, second, "JSON должен быть побайтово детерминирован");
    assert!(first.contains("\"schema\":1"), "{first}");
    assert!(first.contains("\"confidence\":\"П\""), "{first}");
    assert!(!first.contains("\"what_if\":null"), "null-поля не сериализуются: {first}");
    assert!(!first.contains("\"warnings\":[]"), "пустые массивы не сериализуются: {first}");

    let empty = serde_json::to_string(&AuditReport::default()).unwrap();
    assert!(!empty.contains("null"), "пустой отчёт не должен содержать null: {empty}");
    assert!(!empty.contains("[]"), "пустой отчёт не должен содержать []: {empty}");
}

#[test]
fn roundtrip_preserves_report() {
    let report = sample_report();
    let json = serde_json::to_string_pretty(&report).unwrap();
    let back: AuditReport = serde_json::from_str(&json).unwrap();
    assert_eq!(report, back);
}

#[test]
fn candidate_kinds_and_risk_levels_are_snake_case() {
    assert_eq!(serde_json::to_string(&CandidateKind::DeadIsland).unwrap(), "\"dead_island\"");
    assert_eq!(
        serde_json::to_string(&CandidateKind::UnregisteredTauriCmd).unwrap(),
        "\"unregistered_tauri_cmd\""
    );
    assert_eq!(serde_json::to_string(&RiskLevel::High).unwrap(), "\"high\"");
}