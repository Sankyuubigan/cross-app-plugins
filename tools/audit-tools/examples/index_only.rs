//! Диагностика этапа 1: только обход + классификация (без AST-экстракторов).
//!
//! ```text
//! cargo run -p audit-tools --release --example index_only -- D:/Projects/cross-app-plugins
//! ```
//!
//! Печатает число файлов по классам, время обхода и кэш-статистику. Нужен, чтобы
//! фиксировать гейт «время на cross-app-plugins» до появления CLI (этап 6).

use audit_tools::index::{FileClass, Index, IndexOptions};
use audit_tools::policy::load_policy;
use std::path::Path;
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let root = args.next().unwrap_or_else(|| ".".to_string());
    let policy_path = args
        .next()
        .unwrap_or_else(|| "scripts/code-audit/policy.toml".to_string());

    let policy = match load_policy(Path::new(&policy_path)) {
        Ok(policy) => policy,
        Err(err) => {
            eprintln!("policy {policy_path}: {err}");
            std::process::exit(2);
        }
    };

    let mut opts = IndexOptions::new(&root);
    opts.policy = policy;
    opts.no_cache = true;

    let started = Instant::now();
    let index = Index::build(opts);
    let elapsed = started.elapsed();

    let mut prod = 0u64;
    let mut tests = 0u64;
    let mut generated = 0u64;
    let mut docs = 0u64;
    let mut config = 0u64;
    for file in index.files.values() {
        match file.class {
            FileClass::Prod => prod += 1,
            FileClass::Test => tests += 1,
            FileClass::Generated => generated += 1,
            FileClass::Docs => docs += 1,
            FileClass::Config => config += 1,
        }
    }
    let base = index.base_lines();
    println!(
        "root={} files={} (prod={prod} test={tests} generated={generated} docs={docs} config={config})",
        index.root.display(),
        index.files.len()
    );
    println!(
        "lines: prod={} tests={} docs={} generated={} config={} total={}",
        base.prod, base.tests, base.docs, base.generated, base.config, base.total
    );
    println!(
        "manifests={} npm={} tsconfig={} tauri={} build.rs={} cargo_lock={:?}",
        index.manifests.len(),
        index.npm.len(),
        index.tsconfigs.len(),
        index.tauri.len(),
        index.build_commands.len(),
        index.cargo_lock
    );
    println!(
        "elapsed={:.3}s cache_hits={} cache_misses={} unchecked={} warnings={}",
        elapsed.as_secs_f64(),
        index.cache_hits,
        index.cache_misses,
        index.unchecked.len(),
        index.warnings.len()
    );
    for warning in index.warnings.iter().take(20) {
        println!("warning: {warning}");
    }
    for unchecked in index.unchecked.iter().take(20) {
        println!("unchecked: {} — {}", unchecked.check, unchecked.reason);
    }
}