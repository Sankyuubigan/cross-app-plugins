//! Гейт этапа 1: обход не теряет Cargo.lock, class/generated/test корректны,
//! manifest-таргеты и авто-дискавери работают, кэш читается/не пишется при --no-cache.

use audit_tools::config_parse::DepKind;
use audit_tools::index::{FileClass, FileKind, Index, IndexOptions};
use audit_tools::policy::{load_policy, Policy};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static UNIQ: AtomicU64 = AtomicU64::new(0);

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
}

fn policy() -> Policy {
    load_policy(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/code-audit/policy.toml"),
    )
    .expect("policy.toml")
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "audit-tools-{tag}-{}-{}",
        std::process::id(),
        UNIQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn options(cache_dir: &Path) -> IndexOptions {
    let mut opts = IndexOptions::new(fixture());
    opts.policy = policy();
    opts.cache_dir = Some(cache_dir.to_path_buf());
    opts
}

#[test]
fn classes_kinds_and_lock_are_not_skipped() {
    let cache = temp_dir("classes");
    let index = Index::build(options(&cache));

    assert_eq!(index.files["Cargo.lock"].class, FileClass::Config);
    assert_eq!(index.files["Cargo.lock"].kind, FileKind::Lock, "Cargo.lock обязан индексироваться (M9)");
    assert_eq!(index.files["Cargo.toml"].class, FileClass::Config);
    assert_eq!(index.files["src/bin/cli.rs"].class, FileClass::Prod, "src/bin — легитимный Cargo-таргет");
    assert_eq!(index.files["src/bin/cli.rs"].kind, FileKind::Rust);
    assert_eq!(index.files["dist-js/index.js"].class, FileClass::Generated);
    assert_eq!(index.files["README.md"].class, FileClass::Docs);
    assert_eq!(index.files["src/scratch_tests.rs"].class, FileClass::Test);
    // test_scratch.rs не матчится тест-глобами — его пометит AST-этап 2.
    assert_eq!(index.files["src/test_scratch.rs"].class, FileClass::Prod);
    assert_eq!(index.files["web/src/main.ts"].class, FileClass::Prod);
    assert!(!index.files.contains_key(".audit-cache/index.json"), "кэш не индексируется");

    let base = index.base_lines();
    let sum: u64 = index.files.values().map(|f| f.lines.physical).sum();
    assert_eq!(base.total, sum, "base_lines.total = сумма физических строк");
    assert!(base.prod > 0 && base.tests > 0 && base.generated > 0 && base.docs > 0);
}

#[test]
fn manifests_auto_targets_and_lock_upward() {
    let cache = temp_dir("manifests");
    let index = Index::build(options(&cache));

    let manifest = index
        .manifests
        .iter()
        .find(|m| m.rel_path == "Cargo.toml")
        .expect("манифест mini");
    assert_eq!(manifest.package.as_deref(), Some("mini"));
    assert_eq!(manifest.crate_name.as_deref(), Some("mini"));
    assert_eq!(manifest.lib.as_ref().unwrap().path, "src/lib.rs");
    assert!(
        manifest.bins.iter().any(|b| b.path == "src/bin/cli.rs"),
        "[[bin]]/авто-дискавери: {:?}",
        manifest.bins
    );
    assert!(manifest.deps.iter().any(|d| d.name == "log" && d.kind == DepKind::Normal));
    assert!(manifest.deps.iter().any(|d| d.name == "serde"));
    assert!(
        index.cargo_lock.as_deref().is_some_and(|p| p.ends_with("Cargo.lock")),
        "Cargo.lock: {:?}",
        index.cargo_lock
    );
}

#[test]
fn configs_are_parsed_as_data() {
    let cache = temp_dir("configs");
    let index = Index::build(options(&cache));

    assert_eq!(
        index.build_commands.get("build.rs").cloned().unwrap_or_default(),
        vec!["install_or_update".to_string()]
    );

    let npm = index
        .npm
        .iter()
        .find(|n| n.rel_path == "web/package.json")
        .expect("package.json");
    assert!(npm.deps.iter().any(|d| d.name == "lodash" && d.kind == DepKind::Normal));
    assert!(npm.deps.iter().any(|d| d.name == "typescript" && d.kind == DepKind::Dev));
    assert!(
        npm.entry_points.iter().any(|p| p == "src/main.ts"),
        "exports/main: {:?}",
        npm.entry_points
    );

    let ts = index
        .tsconfigs
        .iter()
        .find(|t| t.rel_path == "web/tsconfig.json")
        .expect("tsconfig");
    assert!(ts.paths.contains_key("@core/*"), "paths: {:?}", ts.paths);

    let tauri = index
        .tauri
        .iter()
        .find(|t| t.rel_path == "tauri.conf.json")
        .expect("tauri.conf.json");
    assert_eq!(tauri.identifier.as_deref(), Some("com.example.mini"));
}

#[test]
fn second_build_uses_cache() {
    let cache = temp_dir("cache");
    let first = Index::build(options(&cache));
    assert!(first.cache_misses > 0, "первый прогон — промахи");
    assert!(cache.join("index.json").is_file(), "кэш записан");

    let second = Index::build(options(&cache));
    assert!(second.cache_hits > 0, "второй прогон читает кэш");
    assert_eq!(second.files.len(), first.files.len());
    assert!(
        !second.warnings.iter().any(|w| w.contains("cache")),
        "ошибки кэша: {:?}",
        second.warnings
    );
    assert_eq!(second.base_lines(), first.base_lines());
}

#[test]
fn no_cache_writes_nothing() {
    let cache = temp_dir("nocache");
    let mut opts = options(&cache);
    opts.no_cache = true;
    let index = Index::build(opts);
    assert_eq!(index.cache_hits, 0);
    assert!(!cache.join("index.json").exists(), "--no-cache не пишет на диск");
}