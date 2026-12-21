//! Регрессия этапа 6: циклический резолв модулей одного файла.
//!
//! `use glob::glob;` + вызов `glob(..)` в единственном файле крейта зацикливал
//! `find_module_deep` ⇄ `resolve_use_module` (та сбрасывала бюджет глубины),
//! что давало переполнение стека на `build.rs` из `llama-cpp-sys`
//! (`D:/Projects/king_orch_3/temp/llamacpp-probe-src/.../build.rs`).

use audit_tools::cli::{run_audit, AuditOptions};
use std::path::PathBuf;

fn policy_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/code-audit/policy.toml")
}

fn tmp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "audit_graph_cycle_{tag}_{}_{}",
        std::process::id(),
        nanos
    ));
    std::fs::create_dir_all(dir.join("src")).expect("tmp src");
    dir
}

#[test]
fn self_use_cycle_does_not_overflow_stack() {
    let dir = tmp_dir("glob");
    std::fs::write(
        dir.join("src/x.rs"),
        "use glob::glob;\n\npub fn f() {\n    let _ = glob(\"*.rs\");\n}\n",
    )
    .expect("fixture");

    let opts = AuditOptions {
        root: dir,
        policy_path: Some(policy_path()),
        no_cache: true,
        top: 1,
        ..AuditOptions::default()
    };
    let report = run_audit(&opts).expect("аудит обязан завершиться, а не упасть по стеку");
    assert_eq!(report.schema, 1);
    assert!(report.metrics.contains_key("m13.candidates"));
}