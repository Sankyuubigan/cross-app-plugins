//! Диагностика графа: `cargo run --release -p audit-tools --example graph_report -- \
//!   <root> <policy.toml> [rel_prefix ...]`
//! Печатает по файлам: живые/мёртвые узлы и строки; агрегаты dead_islands.

use audit_tools::index::{Index, IndexOptions};
use audit_tools::pipeline::{analyze, load_facts};
use audit_tools::policy::load_policy;
use std::collections::BTreeMap;
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: graph_report <root> <policy.toml> [rel_prefix ...]");
        std::process::exit(2);
    }
    let root = PathBuf::from(&args[0]);
    let policy = load_policy(&PathBuf::from(&args[1])).expect("policy");
    let filters: Vec<String> = args[2..].to_vec();

    let mut opts = IndexOptions::new(root);
    opts.policy = policy;
    opts.no_cache = true;
    let index = Index::build(opts);
    let facts = load_facts(&index);
    let graph = analyze(&index, &facts);

    #[derive(Default)]
    struct Agg {
        alive: usize,
        dead: usize,
        alive_lines: u64,
        dead_lines: u64,
    }
    let mut per_file: BTreeMap<&str, Agg> = BTreeMap::new();
    for node in graph.nodes.values() {
        if node.kind == audit_tools::graph::NodeKind::TsFile {
            continue;
        }
        let e = per_file.entry(node.rel.as_str()).or_default();
        let lines = (node.span.end_line + 1).saturating_sub(node.span.start_line) as u64;
        if graph.alive.contains(&node.id) {
            e.alive += 1;
            e.alive_lines += lines;
        } else {
            e.dead += 1;
            e.dead_lines += lines;
        }
    }
    for (rel, a) in &per_file {
        if !filters.is_empty() && !filters.iter().any(|f| rel.starts_with(f.as_str())) {
            continue;
        }
        println!(
            "{rel}: alive={} ({} строк), dead={} ({} строк)",
            a.alive, a.alive_lines, a.dead, a.dead_lines
        );
    }
    println!("\ndead_islands={}", graph.dead_islands.len());
    let mut island_lines: Vec<(u64, &Vec<String>)> = graph
        .dead_islands
        .iter()
        .map(|island| {
            let lines: u64 = island
                .iter()
                .filter_map(|id| graph.nodes.get(id))
                .map(|n| (n.span.end_line + 1).saturating_sub(n.span.start_line) as u64)
                .sum();
            (lines, island)
        })
        .collect();
    island_lines.sort_by(|a, b| b.0.cmp(&a.0));
    for (lines, island) in island_lines.iter().take(10) {
        println!("  island {lines} строк: {:?}", island);
    }
    println!("nodes={} alive={} weak_only={}", graph.nodes.len(), graph.alive.len(),
        graph.nodes.keys().filter(|id| graph.weak_only(id)).count());
}