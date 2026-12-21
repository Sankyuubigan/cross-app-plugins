//! Слепой бэктест M13 (гейт этапа 4, ТЗ v2.1 §4.4):
//! target = 6de12a8^ (cap), related = 5ea1ed8^ (king_orch_3), retired пуст.
//! Ожидание: Top-1 рейтинга — `RouterId::NineRouter` (кластер 9Router, который
//! реально выпилен коммитом 6de12a8); никаких подсказок в scope.
//!
//! Запуск:
//!   cargo run -p audit-tools --example blind_backtest -- \
//!     D:/Projects/tmp/cap-6de12a8 scripts/code-audit/policy.toml D:/Projects/tmp/king-5ea1ed8

use audit_tools::discovery::{discover, DiscoveryInput, RootData};
use audit_tools::index::{Index, IndexOptions};
use audit_tools::pipeline::{analyze, load_facts};
use audit_tools::policy::{load_policy, Policy, Scope};
use audit_tools::ranking::rank_candidates;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn build_root(root: &Path, policy: &Policy) -> RootData {
    let mut opts = IndexOptions::new(root.to_path_buf());
    opts.policy = policy.clone();
    opts.no_cache = true;
    let index = Index::build(opts);
    let facts = load_facts(&index);
    let graph = analyze(&index, &facts);
    RootData { index, facts, graph }
}

fn base_prod(root: &RootData) -> u64 {
    root.index
        .files
        .values()
        .filter(|f| f.class == audit_tools::index::FileClass::Prod)
        .map(|f| f.lines.physical)
        .sum()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!(
            "usage: blind_backtest <target_root> <policy.toml> <related_root> [related_root...]"
        );
        std::process::exit(2);
    }
    let target_root = PathBuf::from(&args[0]);
    let policy = match load_policy(&PathBuf::from(&args[1])) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("policy: {e}");
            std::process::exit(2);
        }
    };
    let related_roots: Vec<PathBuf> = args[2..].iter().map(PathBuf::from).collect();

    let started = Instant::now();
    eprintln!("[backtest] target index/facts/graph: {}", target_root.display());
    let root = build_root(&target_root, &policy);
    eprintln!("[backtest] target done: {} ms", started.elapsed().as_millis());
    let related: Vec<RootData> = related_roots
        .iter()
        .map(|r| {
            eprintln!("[backtest] related index/facts/graph: {}", r.display());
            let t = Instant::now();
            let data = build_root(r, &policy);
            eprintln!("[backtest] related done: {} ms", t.elapsed().as_millis());
            data
        })
        .collect();
    eprintln!("[backtest] discovery...");
    let scope = Scope {
        schema: 1,
        project: "blind-backtest".into(),
        related_roots: related_roots
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect(),
        public_api: false,
        dep_ignored: Vec::new(),
        keep: Vec::new(),
        retired: Vec::new(),
    };
    let input = DiscoveryInput {
        root: &root,
        related: &related,
        policy: &policy,
        scope: &scope,
    };
    let mut result = discover(&input);
    eprintln!(
        "[backtest] discovery done: {} candidates in {} ms",
        result.candidates.len(),
        started.elapsed().as_millis()
    );
    let base = base_prod(&root);
    let top = rank_candidates(&mut result.candidates, base, Some(15));

    println!(
        "target nodes={} edges={} alive={} roots={} dead_islands={}",
        root.graph.nodes.len(),
        root.graph.edges.len(),
        root.graph.alive.len(),
        root.graph.roots.len(),
        root.graph.dead_islands.len()
    );
    println!("base_prod={base} elapsed_ms={}", started.elapsed().as_millis());
    println!("unchecked:");
    for u in &result.unchecked {
        println!("  - {}: {}", u.check, u.reason);
    }
    println!("top-{}:", top.len());
    for (i, c) in top.iter().enumerate() {
        println!(
            "{:>2}. [{}] {:?} prod={} sloc={} files={} deps={} :: {}",
            i + 1,
            serde_json::to_string(&c.confidence).unwrap_or_default(),
            c.kind,
            c.lines.exclusive_prod,
            c.lines.exclusive_prod_sloc,
            c.exclusive_files.len(),
            c.freed_deps.len(),
            c.label
        );
    }
    println!(
        "nine_router_top1={}",
        top.first()
            .map(|c| c.label.contains("NineRouter") || c.id.contains("NineRouter"))
            .unwrap_or(false)
    );
    println!("all candidates:");
    for c in &result.candidates {
        println!(
            "  [{}] {:?} prod={} :: {}",
            serde_json::to_string(&c.confidence).unwrap_or_default(),
            c.kind,
            c.lines.exclusive_prod,
            c.label
        );
    }
}
