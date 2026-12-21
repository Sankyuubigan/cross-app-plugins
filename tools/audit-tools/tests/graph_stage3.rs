//! Гейт этапа 3 (ТЗ v2.1 §4.3.3): граф/SCC/живость, what-if с union-спанами,
//! dominator-правила wildcard/OR/non_exhaustive/pub/cfg/macro_hazard.

use audit_tools::config_parse::{CargoDep, CargoManifest, DepKind};
use audit_tools::dominator::{compute_enum_dominance, ArmVerdict};
use audit_tools::graph::{build_graph, what_if, Graph, GraphInput};
use audit_tools::index::{FileClass, FileKind, FileSummary, Index, IndexOptions, LineCounts};
use audit_tools::ir::{FileFacts, FileLang};
use audit_tools::policy::load_policy;
use audit_tools::rust_extract::extract_rust;
use audit_tools::ts_extract::extract_ts;
use audit_tools::ts_resolve::ResolveCtx;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static UNIQ: AtomicU64 = AtomicU64::new(0);

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
}

fn policy() -> audit_tools::policy::Policy {
    load_policy(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/code-audit/policy.toml"),
    )
    .expect("policy.toml")
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "audit-tools-graph-{tag}-{}-{}",
        std::process::id(),
        UNIQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture_index(tag: &str) -> Index {
    let cache = temp_dir(tag);
    let mut opts = IndexOptions::new(fixture());
    opts.policy = policy();
    opts.cache_dir = Some(cache);
    Index::build(opts)
}

/// Факты по всем исходникам индекса (ровно то, что дальше делает pipeline).
fn extract_all(index: &Index) -> BTreeMap<String, FileFacts> {
    let mut facts = BTreeMap::new();
    for (rel, summary) in &index.files {
        let source = match std::fs::read_to_string(index.root.join(rel)) {
            Ok(src) => src,
            Err(_) => continue,
        };
        match summary.kind {
            FileKind::Rust => {
                facts.insert(
                    rel.clone(),
                    FileFacts {
                        rel: rel.clone(),
                        lang: FileLang::Rust,
                        rust: Some(extract_rust(rel, &source)),
                        ts: None,
                    },
                );
            }
            FileKind::TypeScript | FileKind::Tsx => {
                facts.insert(
                    rel.clone(),
                    FileFacts {
                        rel: rel.clone(),
                        lang: FileLang::TypeScript,
                        rust: None,
                        ts: Some(extract_ts(rel, &source)),
                    },
                );
            }
            _ => {}
        }
    }
    facts
}

/// FileSummary с РЕАЛЬНЫМ количеством строк из исходника (what-if считает
/// целиком мёртвые файлы по физическим строкам).
fn summary_from_source(rel: &str, source: &str) -> FileSummary {
    FileSummary {
        rel_path: rel.to_string(),
        len: source.len() as u64,
        mtime_nanos: 0,
        class: FileClass::Prod,
        kind: FileKind::Rust,
        lines: LineCounts {
            physical: source.lines().count() as u64,
            non_empty: source.lines().filter(|l| !l.trim().is_empty()).count() as u64,
        },
        sha256: None,
    }
}

fn summaries(rels: &[&str]) -> BTreeMap<String, FileSummary> {
    rels.iter()
        .map(|rel| {
            (
                rel.to_string(),
                FileSummary {
                    rel_path: rel.to_string(),
                    len: 0,
                    mtime_nanos: 0,
                    class: FileClass::Prod,
                    kind: FileKind::Rust,
                    lines: LineCounts {
                        physical: 100,
                        non_empty: 100,
                    },
                    sha256: None,
                },
            )
        })
        .collect()
}

fn rust_facts(sources: &[(&str, &str)]) -> BTreeMap<String, FileFacts> {
    sources
        .iter()
        .map(|(rel, source)| {
            (
                rel.to_string(),
                FileFacts {
                    rel: rel.to_string(),
                    lang: FileLang::Rust,
                    rust: Some(extract_rust(rel, source)),
                    ts: None,
                },
            )
        })
        .collect()
}

fn synth_graph<'a>(
    facts: &'a BTreeMap<String, FileFacts>,
    manifests: &'a [CargoManifest],
    npm: &'a [audit_tools::config_parse::NpmManifest],
    ctx: &'a ResolveCtx,
    index_files: &'a BTreeMap<String, FileSummary>,
) -> Graph {
    build_graph(&GraphInput {
        facts,
        ctx,
        manifests,
        npm,
        index_files,
        build_commands: &BTreeMap::new(),
    })
}

fn dep(name: &str) -> CargoDep {
    CargoDep {
        name: name.to_string(),
        use_name: name.replace('-', "_"),
        package: None,
        kind: DepKind::Normal,
        optional: false,
        target: None,
    }
}

fn manifest(deps: &[&str]) -> CargoManifest {
    CargoManifest {
        rel_path: "Cargo.toml".to_string(),
        package: Some("mini".to_string()),
        crate_name: Some("mini".to_string()),
        lib: None,
        bins: Vec::new(),
        tests: Vec::new(),
        deps: deps.iter().map(|d| dep(d)).collect(),
    }
}

#[test]
fn fixture_graph_roots_island_and_unresolved() {
    let index = fixture_index("fixture");
    let facts = extract_all(&index);
    let ctx = ResolveCtx::new(
        index.files.keys().cloned().collect(),
        index.tsconfigs.clone(),
        &index.npm,
    );
    let graph = synth_graph(&facts, &index.manifests, &index.npm, &ctx, &index.files);

    // Roots: зарегистрированные команды + [[bin]] main + TS entry points.
    assert!(graph.roots.contains("src/lib.rs::install_or_update"), "roots: {:?}", graph.roots);
    assert!(graph.roots.contains("src/lib.rs::set_api_key"));
    assert!(graph.roots.contains("src/bin/cli.rs::main"));
    assert!(graph.roots.contains("web/src/main.ts"));
    assert!(graph.roots.contains("web/src/main.ts::boot"));

    // TS-импорты активируют цели (usedFn/HIDDEN_MINI) — только used-импорты.
    assert!(graph.strong_alive.contains("web/src/util.ts::usedFn"));
    assert!(graph.strong_alive.contains("web/src/registry.ts::HIDDEN_MINI"));
    assert!(!graph.alive.contains("web/src/util.ts::unusedExport"), "unusedExport — сирота");

    // Мёртвый цикл A↔B: Tarjan SCC + dead_island.
    assert_eq!(graph.cycles.len(), 1, "cycles: {:?}", graph.cycles);
    assert_eq!(
        graph.dead_islands,
        vec![vec![
            "src/island_a.rs::start".to_string(),
            "src/island_b.rs::pump".to_string()
        ]]
    );
    assert_eq!(graph.cycles[0].nodes, graph.dead_islands[0]);
    assert!(!graph.alive.contains("src/island_a.rs::start"));
    assert!(!graph.weak_only("src/island_a.rs::start"));

    // M3-ловушка: `new` в router.rs не должен оживать по совпадению имени.
    assert!(graph.nodes.contains_key("src/router.rs::new"));
    assert!(!graph.alive.contains("src/router.rs::new"));
    assert!(!graph.alive.contains("src/orphan.rs::orphan_entry"));
    // test_scratch подключён через #[cfg(test)] #[path] — не корень.
    assert!(!graph.roots.iter().any(|r| r.starts_with("src/test_scratch.rs")));

    assert!(graph.unresolved_targets.is_empty(), "{:?}", graph.unresolved_targets);
}

#[test]
fn fixture_whatif_island_lines() {
    let index = fixture_index("whatif");
    let facts = extract_all(&index);
    let ctx = ResolveCtx::new(
        index.files.keys().cloned().collect(),
        index.tsconfigs.clone(),
        &index.npm,
    );
    let graph = synth_graph(&facts, &index.manifests, &index.npm, &ctx, &index.files);

    let remove = vec![
        "src/island_a.rs::start".to_string(),
        "src/island_b.rs::pump".to_string(),
    ];
    let result = what_if(&graph, &facts, &index.files, &index.manifests, &remove);

    assert_eq!(result.removed.len(), 2);
    assert!(result.cascaded.is_empty(), "остров уже был мёртв, каскада нет: {:?}", result.cascaded);
    assert_eq!(
        result.dead_files,
        vec!["src/island_a.rs".to_string(), "src/island_b.rs".to_string()]
    );
    // Оба файла умирают целиком: 7 + 5 физических строк (с комментариями
    // и пустыми), ровно как покажет git diff при их удалении.
    assert_eq!(result.lines.exclusive_prod, 12, "{:?}", result.lines);
    assert_eq!(result.lines.exclusive_prod_sloc, 9, "{:?}", result.lines);
    assert_eq!(result.shared_lines, 0);
    assert!(result.freed_deps.is_empty(), "{:?}", result.freed_deps);
}

const CASCADE_SOURCES: &[(&str, &str)] = &[
    (
        "src/lib.rs",
        "use log::info;\n\
         \n\
         #[tauri::command]\n\
         pub fn root() -> u32 {\n\
             info!(\"root\");\n\
             b::user()\n\
         }\n\
         \n\
         pub fn handler() {\n\
             tauri::generate_handler![root];\n\
         }\n",
    ),
    (
        "src/a.rs",
        "use serde_json::Value;\n\
         \n\
         pub fn leaf() -> u32 {\n\
             1\n\
         }\n",
    ),
    (
        "src/b.rs",
        "pub fn user() -> u32 {\n\
             crate::a::leaf()\n\
         }\n",
    ),
];

#[test]
fn whatif_cascade_and_freed_deps() {
    let facts = rust_facts(CASCADE_SOURCES);
    let manifests = vec![manifest(&["log", "serde_json"])];
    let ctx = ResolveCtx::new(BTreeSet::new(), Vec::new(), &[]);
    let index_files: BTreeMap<String, FileSummary> = CASCADE_SOURCES
        .iter()
        .map(|(rel, src)| (rel.to_string(), summary_from_source(rel, src)))
        .collect();
    let graph = synth_graph(&facts, &manifests, &[], &ctx, &index_files);

    assert_eq!(
        graph.alive,
        ["src/a.rs::leaf", "src/b.rs::user", "src/lib.rs::root"]
            .into_iter()
            .map(str::to_string)
            .collect::<BTreeSet<_>>(),
        "живость: root → user → leaf"
    );

    // Удаляем лист: каскада нет, freed — только dep мёртвого файла.
    let leaf_cut = what_if(
        &graph,
        &facts,
        &index_files,
        &manifests,
        &["src/a.rs::leaf".to_string()],
    );
    assert!(leaf_cut.cascaded.is_empty(), "{:?}", leaf_cut.cascaded);
    assert_eq!(leaf_cut.dead_files, vec!["src/a.rs".to_string()]);
    // a.rs умирает целиком: 5 физических строк (use + пустая + fn leaf).
    assert_eq!(leaf_cut.lines.exclusive_prod, 5, "{:?}", leaf_cut.lines);
    assert_eq!(leaf_cut.freed_deps, vec!["serde_json".to_string()]);
    assert!(leaf_cut.lines.exclusive_test == 0);

    // Удаляем корень: каскад user+leaf, freed оба dep.
    let root_cut = what_if(
        &graph,
        &facts,
        &index_files,
        &manifests,
        &["src/lib.rs::root".to_string()],
    );
    assert_eq!(
        root_cut.cascaded,
        vec!["src/a.rs::leaf".to_string(), "src/b.rs::user".to_string()]
    );
    assert_eq!(
        root_cut.dead_files,
        vec![
            "src/a.rs".to_string(),
            "src/b.rs".to_string(),
            "src/lib.rs".to_string()
        ]
    );
    // Все три файла умирают целиком: lib.rs 11 + a.rs 5 + b.rs 3 физических строк.
    assert_eq!(root_cut.lines.exclusive_prod, 19, "{:?}", root_cut.lines);
    assert_eq!(
        root_cut.freed_deps,
        vec!["log".to_string(), "serde_json".to_string()]
    );
}

const DOMINANCE_SOURCES: &[(&str, &str)] = &[(
    "src/lib.rs",
    r#"
pub enum PublicKind {
    Old,
    New,
}

enum PrivateKind {
    Old,
    New,
}

#[non_exhaustive]
enum ExhaustiveKind {
    Old,
    New,
}

enum Tri {
    Old,
    Gone,
    New,
}

pub fn use_new() -> PrivateKind {
    PrivateKind::New
}

fn use_tri() -> Tri {
    Tri::New
}

fn handle_private(k: PrivateKind) -> &'static str {
    match k {
        PrivateKind::Old => "old",
        PrivateKind::New => "new",
        _ => "other",
    }
}

fn handle_or(k: Tri) -> &'static str {
    match k {
        Tri::Old | Tri::Gone => "dead",
        Tri::New => "new",
    }
}

fn handle_exh(k: ExhaustiveKind) -> &'static str {
    match k {
        ExhaustiveKind::Old => "old",
        _ => "x",
    }
}

fn handle_public(k: PublicKind) -> &'static str {
    match k {
        PublicKind::Old => "old",
        _ => "x",
    }
}

#[cfg(test)]
mod tests {
    fn test_arm(k: PrivateKind) -> &'static str {
        match k {
            PrivateKind::Old => "old",
        }
    }
}

#[tauri::command]
pub fn entry() {
    let _ = use_new();
    let _ = use_tri();
    let _ = handle_private(PrivateKind::New);
    let _ = handle_or(Tri::New);
    let _ = handle_exh(ExhaustiveKind::New);
    let _ = handle_public(PublicKind::New);
}

pub fn handler() {
    tauri::generate_handler![entry];
}
"#,
)];

#[test]
fn dominance_wildcard_or_non_exhaustive_pub_cfg() {
    let facts = rust_facts(DOMINANCE_SOURCES);
    let manifests = vec![manifest(&[])];
    let ctx = ResolveCtx::new(BTreeSet::new(), Vec::new(), &[]);
    let index_files = summaries(&["src/lib.rs"]);
    let graph = synth_graph(&facts, &manifests, &[], &ctx, &index_files);
    let dominance = compute_enum_dominance(&facts, &graph, &graph.alive);

    // private enum: Old нигде не конструируется в живом коде → pruned; New жив.
    assert_eq!(
        dominance.pruned_variants["src/lib.rs::PrivateKind"],
        ["Old".to_string()].into_iter().collect::<BTreeSet<_>>()
    );
    // OR-альтернативы Tri::Old|Tri::Gone: обе pruned.
    assert_eq!(
        dominance.pruned_variants["src/lib.rs::Tri"],
        ["Old".to_string(), "Gone".to_string()]
            .into_iter()
            .collect::<BTreeSet<_>>()
    );
    // non_exhaustive и pub — не доказуемы.
    assert_eq!(dominance.blocked["src/lib.rs::ExhaustiveKind"], "non_exhaustive");
    assert_eq!(dominance.blocked["src/lib.rs::PublicKind"], "public_api");
    assert!(!dominance.pruned_variants.contains_key("src/lib.rs::PublicKind"));

    let count = |verdict: ArmVerdict| {
        dominance.arms.iter().filter(|a| a.verdict == verdict).count()
    };
    // Removable: PrivateKind::Old и OR-ветка Tri::Old|Tri::Gone.
    // cfg(test)-ветка в счёт не идёт — иначе было бы 3.
    assert_eq!(count(ArmVerdict::Removable), 2, "arms: {:?}", dominance.arms);
    // `_` в handle_private/handle_exh/handle_public — никогда.
    assert_eq!(count(ArmVerdict::KeptWildcard), 3);
    assert_eq!(count(ArmVerdict::KeptAlternativeAlive), 2);
    assert_eq!(count(ArmVerdict::KeptNonExhaustive), 1);
    assert_eq!(count(ArmVerdict::KeptEnumPublicOrUnknown), 1);
    assert_eq!(dominance.arms.len(), 9);
}

#[test]
fn dominance_macro_hazard_blocks_proof() {
    let sources: &[(&str, &str)] = &[(
        "src/lib.rs",
        r#"
macro_rules! make_kind {
    () => {
        Kind::Old
    };
}

enum Kind {
    Old,
    New,
}

#[tauri::command]
pub fn entry() {
    let _ = Kind::New;
}

pub fn handler() {
    tauri::generate_handler![entry];
}
"#,
    )];
    let facts = rust_facts(sources);
    let manifests = vec![manifest(&[])];
    let ctx = ResolveCtx::new(BTreeSet::new(), Vec::new(), &[]);
    let index_files = summaries(&["src/lib.rs"]);
    let graph = synth_graph(&facts, &manifests, &[], &ctx, &index_files);

    let dominance = compute_enum_dominance(&facts, &graph, &graph.alive);
    assert_eq!(dominance.blocked["src/lib.rs::Kind"], "macro_hazard");
    assert!(
        dominance.pruned_variants.is_empty(),
        "макрос может конструировать варианты скрыто: {:?}",
        dominance.pruned_variants
    );
}