//! Диагностика what-if (этап 3).
//!
//! Режим 1 — список файлов:
//!   whatif_only <root> <policy.toml> --files <rel_file> [rel_file...]
//!
//! Режим 2 — исторический бэктест: удалить все узлы, которые убил реальный
//! коммит (есть в parent-графе, отсутствуют в post-графе):
//!   whatif_only <parent_root> <policy.toml> --diff-since <post_root> [--prefix <p>]
//!
//! Гейт этапа 3: бэктест 6de12a8^ vs 6de12a8 → 5 файлов (1946 строк) + 4 deps.

use audit_tools::graph::what_if;
use audit_tools::index::{Index, IndexOptions};
use audit_tools::pipeline::{analyze, load_facts};
use audit_tools::policy::{load_policy, Policy};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn build_index(root: &Path, policy: &Policy) -> Index {
    let mut opts = IndexOptions::new(root.to_path_buf());
    opts.policy = policy.clone();
    opts.no_cache = true;
    Index::build(opts)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: whatif_only <root> <policy.toml> --files <rel>... | --diff-since <post_root> [--prefix <p>]");
        std::process::exit(2);
    }
    let root = PathBuf::from(&args[0]);
    let policy = match load_policy(&PathBuf::from(&args[1])) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("policy: {e}");
            std::process::exit(2);
        }
    };

    let started = Instant::now();
    let index = build_index(&root, &policy);
    let facts = load_facts(&index);
    let graph = analyze(&index, &facts);

    let removed: Vec<String>;
    let mut prefix = String::new();
    if args[2] == "--diff-since" {
        let post_root = PathBuf::from(&args[3]);
        let post_index = build_index(&post_root, &policy);
        let post_facts = load_facts(&post_index);
        let post_graph = analyze(&post_index, &post_facts);
        if let Some(pos) = args.iter().position(|a| a == "--prefix") {
            prefix = args[pos + 1].clone();
        }
        removed = graph
            .nodes
            .keys()
            .filter(|id| {
                !post_graph.nodes.contains_key(*id)
                    && (prefix.is_empty() || id.starts_with(&prefix))
            })
            .cloned()
            .collect();
        println!(
            "diff-since: post nodes={} (parent nodes={})",
            post_graph.nodes.len(),
            graph.nodes.len()
        );
    } else {
        // args[2] == "--files"
        let files: BTreeSet<String> = args[3..].iter().cloned().collect();
        removed = graph
            .nodes
            .values()
            .filter(|n| files.contains(&n.rel))
            .map(|n| n.id.clone())
            .collect();
    }
    let removed_count = removed.len();

    let result = what_if(&graph, &facts, &index.files, &index.manifests, &removed);

    println!("root: {}", index.root.display());
    println!(
        "files={} nodes={} roots={} strong_alive={} alive={}",
        index.files.len(),
        graph.nodes.len(),
        graph.roots.len(),
        graph.strong_alive.len(),
        graph.alive.len()
    );
    println!(
        "removed={} cascaded={} dead_files={:?}",
        removed_count,
        result.cascaded.len(),
        result.dead_files
    );
    println!(
        "lines: prod={} prod_sloc={} test={} shared={}",
        result.lines.exclusive_prod,
        result.lines.exclusive_prod_sloc,
        result.lines.exclusive_test,
        result.shared_lines
    );
    println!("freed_deps={:?}", result.freed_deps);
    println!(
        "cycles={} dead_islands={}",
        graph.cycles.len(),
        graph.dead_islands.len()
    );
    println!("elapsed={:?}", started.elapsed());
}