//! Регрессия этапа 6: crate-root файлы (`[lib] src/lib.rs`) — точки входа Cargo,
//! а не «файлы-сироты». Раньше `lib.rs` без входящих рёбер графа попадал в Tier 1 (П).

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
        "audit_crate_root_{tag}_{}_{}",
        std::process::id(),
        nanos
    ));
    std::fs::create_dir_all(dir.join("src")).expect("tmp src");
    dir
}

#[test]
fn lib_target_is_not_an_orphan_candidate() {
    let dir = tmp_dir("lib");
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"lib_only\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nname = \"lib_only\"\npath = \"src/lib.rs\"\n",
    )
    .expect("Cargo.toml");
    std::fs::write(
        dir.join("src/lib.rs"),
        "mod helper;\n\npub fn public_api() {}\n",
    )
    .expect("lib.rs");
    std::fs::write(
        dir.join("src/helper.rs"),
        "pub fn used() {\n    crate::public_api();\n}\n",
    )
    .expect("helper.rs");

    let opts = AuditOptions {
        root: dir,
        policy_path: Some(policy_path()),
        no_cache: true,
        top: 0,
        ..AuditOptions::default()
    };
    let report = run_audit(&opts).expect("audit");

    let lib_orphans: Vec<&str> = report
        .candidates
        .iter()
        .filter(|c| c.kind == audit_tools::model::CandidateKind::OrphanFile)
        .flat_map(|c| c.exclusive_files.iter().map(String::as_str))
        .filter(|rel| *rel == "src/lib.rs")
        .collect();
    assert!(
        lib_orphans.is_empty(),
        "lib.rs — crate-root, не сирота: {:?}",
        report
            .candidates
            .iter()
            .filter(|c| c.kind == audit_tools::model::CandidateKind::OrphanFile)
            .map(|c| c.id.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(report.metrics["m1.rust_orphans"], 0, "lib.rs/helper.rs не сироты");
}