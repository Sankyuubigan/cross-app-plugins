//! Гейт этапа 4 (ТЗ v2.1 §4.3.4–4.3.5): discovery M13 Tier 1–4, registry liveness,
//! кросс-репо живость и рейтинг Top-N.

use audit_tools::config_parse::{CargoDep, CargoManifest, DepKind};
use audit_tools::discovery::{discover, DiscoveryInput, RootData};
use audit_tools::graph::{build_graph, GraphInput};
use audit_tools::index::{FileClass, FileKind, FileSummary, Index, IndexOptions, LineCounts};
use audit_tools::ir::{FileFacts, FileLang};
use audit_tools::model::{Candidate, CandidateKind, Confidence, LineStats};
use audit_tools::pipeline::{analyze, load_facts};
use audit_tools::policy::{load_policy, Policy, Scope};
use audit_tools::ranking::rank_candidates;
use audit_tools::rust_extract::extract_rust;
use audit_tools::ts_resolve::ResolveCtx;
use std::collections::BTreeMap;
use std::path::PathBuf;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
}

fn policy() -> Policy {
    load_policy(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/code-audit/policy.toml"),
    )
    .expect("policy.toml")
}

fn empty_scope() -> Scope {
    Scope {
        schema: 1,
        project: "test".into(),
        related_roots: Vec::new(),
        public_api: false,
        dep_ignored: Vec::new(),
        keep: Vec::new(),
        retired: Vec::new(),
    }
}

fn root_from_fixture() -> RootData {
    let mut opts = IndexOptions::new(fixture());
    opts.policy = policy();
    opts.no_cache = true;
    let index = Index::build(opts);
    let facts = load_facts(&index);
    let graph = analyze(&index, &facts);
    RootData { index, facts, graph }
}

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

fn synth_root(sources: &[(&str, &str)], deps: &[&str], lib: bool) -> RootData {
    let facts: BTreeMap<String, FileFacts> = sources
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
        .collect();
    let files: BTreeMap<String, FileSummary> = sources
        .iter()
        .map(|(rel, src)| (rel.to_string(), summary_from_source(rel, src)))
        .collect();
    let manifests = vec![CargoManifest {
        rel_path: "Cargo.toml".into(),
        package: Some("cap".into()),
        crate_name: Some("cap".into()),
        lib: lib.then(|| audit_tools::config_parse::Target {
            name: "cap".into(),
            path: "src/lib.rs".into(),
        }),
        bins: Vec::new(),
        tests: Vec::new(),
        deps: deps
            .iter()
            .map(|d| CargoDep {
                name: d.to_string(),
                use_name: d.replace('-', "_"),
                package: None,
                kind: DepKind::Normal,
                optional: false,
                target: None,
            })
            .collect(),
    }];
    let ctx = ResolveCtx::new(std::collections::BTreeSet::new(), Vec::new(), &[]);
    let graph = build_graph(&GraphInput {
        facts: &facts,
        ctx: &ctx,
        manifests: &manifests,
        npm: &[],
        index_files: &files,
        build_commands: &std::collections::BTreeMap::new(),
    });
    RootData {
        index: Index {
            root: PathBuf::new(),
            files,
            manifests,
            ..Index::default()
        },
        facts,
        graph,
    }
}

#[test]
fn fixture_tiers_and_honest_unchecked() {
    let root = root_from_fixture();
    let policy = policy();
    let scope = empty_scope();
    let result = discover(&DiscoveryInput {
        root: &root,
        related: &[],
        policy: &policy,
        scope: &scope,
    });

    let find = |kind: CandidateKind| -> Vec<&Candidate> {
        result.candidates.iter().filter(|c| c.kind == kind).collect()
    };

    // Tier 1: файл-сирота и мёртвый остров. Без related roots библиотечный крейт
    // не может быть «П» — потолок «К» (честность важнее красоты).
    let orphans = find(CandidateKind::OrphanFile);
    assert!(
        orphans.iter().any(|c| c.exclusive_files.iter().any(|f| f == "src/orphan.rs")),
        "orphan.rs: {:?}",
        orphans.iter().map(|c| c.label.clone()).collect::<Vec<_>>()
    );
    assert!(orphans.iter().all(|c| c.confidence == Confidence::Advisory));

    let islands = find(CandidateKind::DeadIsland);
    assert_eq!(islands.len(), 1, "{:?}", islands);
    assert!(islands[0].lines.exclusive_prod >= 10);
    assert_eq!(islands[0].confidence, Confidence::Advisory);

    // Stub-детекторы.
    let stubs = find(CandidateKind::ErrorOnlyStub);
    assert!(
        stubs.iter().any(|c| c.label.contains("set_api_key")),
        "error_only: {:?}",
        stubs.iter().map(|c| c.label.clone()).collect::<Vec<_>>()
    );
    // install_or_update — НЕ заглушка: desktop-ветка живая.
    assert!(!stubs.iter().any(|c| c.label.contains("install_or_update")));

    let noops = find(CandidateKind::EmptyNoopPub);
    assert!(
        noops.iter().any(|c| c.label.contains("set_app_data_dir_name")),
        "empty_noop: {:?}",
        noops.iter().map(|c| c.label.clone()).collect::<Vec<_>>()
    );

    let shadowed = find(CandidateKind::ShadowedConstParam);
    assert!(shadowed.iter().any(|c| c.label.contains("render_chat")));

    // M8: serde объявлен, но не используется (log используется).
    let unused = find(CandidateKind::UnusedDep);
    assert!(
        unused.iter().any(|c| c.freed_deps.contains(&"serde".to_string())),
        "unused: {:?}",
        unused.iter().map(|c| c.freed_deps.clone()).collect::<Vec<_>>()
    );
    assert!(!unused.iter().any(|c| c.freed_deps.contains(&"log".to_string())));

    // Registry liveness: HIDDEN_ROUTERS = ["9router"] → RouterKind::NineRouter.
    let registry = find(CandidateKind::RegistryLiveness);
    assert!(
        registry.iter().any(|c| c.id.contains("RouterKind::NineRouter")),
        "registry: {:?}",
        registry.iter().map(|c| c.id.clone()).collect::<Vec<_>>()
    );
    assert!(registry.iter().all(|c| c.confidence == Confidence::PolicyDisabled));

    // Честные SKIP-классы присутствуют, а не молчат.
    let checks: Vec<&str> = result.unchecked.iter().map(|u| u.check.as_str()).collect();
    for expected in [
        "m7.uninvoked_tauri_cmd",
        "m13.retired_config_field",
        "m13.allow_dead_code_cluster",
    ] {
        assert!(checks.contains(&expected), "unchecked: {checks:?}");
    }
}

#[test]
fn registry_cluster_disables_variant_branch() {
    // 2-вариантный enum: `is_native()` — метод ДРУГОГО варианта; ключ реестра
    // "9router" связан с Kind::Nine через запись DISABLED_ROUTERS. Ветка под `!is_native`
    // отключается → Nine-only код перестаёт быть живым.
    let sources: &[(&str, &str)] = &[(
        "src/lib.rs",
        r#"
pub const DISABLED_ROUTERS: &[(&str, Kind)] = &[("9router", Kind::Nine)];

pub enum Kind {
    Nine,
    Native,
}

impl Kind {
    fn is_native(&self) -> bool {
        matches!(self, Kind::Native)
    }
}

fn nine_only() -> u32 {
    7
}

pub fn dispatch(kind: &Kind) -> u32 {
    if !kind.is_native() {
        nine_only()
    } else {
        0
    }
}

#[tauri::command]
pub fn entry() -> u32 {
    dispatch(&Kind::Native)
}

pub fn handler() {
    tauri::generate_handler![entry];
}
"#,
    )];
    let root = synth_root(sources, &[], false);
    let policy = policy();
    let result = discover(&DiscoveryInput {
        root: &root,
        related: &[],
        policy: &policy,
        scope: &empty_scope(),
    });
    let cand = result
        .candidates
        .iter()
        .find(|c| c.kind == CandidateKind::RegistryLiveness)
        .unwrap_or_else(|| panic!("registry candidate: {:?}", result.candidates));
    assert!(cand.id.contains("Kind::Nine"), "{}", cand.id);
    assert_eq!(cand.confidence, Confidence::PolicyDisabled);
    // nine_only (4 строки) умирает; dispatch/entry живы.
    assert!(cand.lines.exclusive_prod >= 4, "{:?}", cand.lines);
    assert!(
        cand.evidence.iter().any(|e| e.kind == audit_tools::model::EvidenceKind::RegistryEntry),
        "нет RegistryEntry: {:?}",
        cand.evidence
    );
}

#[test]
fn cross_repo_qualified_ref_revives_target() {
    let target = synth_root(
        &[
            ("src/lib.rs", "pub fn run() -> u32 {\n    1\n}\n"),
            ("src/other.rs", "pub fn sib() -> u32 {\n    2\n}\n"),
        ],
        &[],
        true,
    );
    let related = synth_root(
        &[(
            "src/main.rs",
            "fn boot() -> u32 {\n    cap::run()\n}\n\nfn main() {\n    boot();\n}\n",
        )],
        &[],
        false,
    );
    let policy = policy();
    let result = discover(&DiscoveryInput {
        root: &target,
        related: &[related],
        policy: &policy,
        scope: &empty_scope(),
    });
    let orphans: Vec<&str> = result
        .candidates
        .iter()
        .filter(|c| c.kind == CandidateKind::OrphanFile)
        .flat_map(|c| c.exclusive_files.iter().map(String::as_str))
        .collect();
    assert!(!orphans.contains(&"src/lib.rs"), "cross-ref оживил lib.rs: {orphans:?}");
    assert!(orphans.contains(&"src/other.rs"), "other.rs — сирота: {orphans:?}");
    // lib.rs теперь «П»: related roots проверены, weak/hazard нет.
    let other = result
        .candidates
        .iter()
        .find(|c| c.kind == CandidateKind::OrphanFile && c.exclusive_files[0] == "src/other.rs")
        .unwrap();
    assert_eq!(other.confidence, Confidence::Proven);
    // Кросс-ссылка попадает в evidence/host_touch_files самого кандидата не обязана
    // (файл src/lib.rs не кандидат), но unresolved_targets пуст.
    assert!(root_no_unresolved(&result));
}

fn root_no_unresolved(result: &audit_tools::discovery::DiscoveryResult) -> bool {
    result.unresolved_targets.is_empty()
}

#[test]
fn ranking_order_pct_and_dedup() {
    let cand = |id: &str, prod: u64, tier: Confidence, deps: Vec<String>| Candidate {
        id: id.into(),
        confidence: tier,
        kind: CandidateKind::OrphanFile,
        label: id.into(),
        lines: LineStats {
            exclusive_prod: prod,
            ..LineStats::default()
        },
        freed_deps: deps,
        ..Candidate::default()
    };
    let mut list = vec![
        cand("b", 100, Confidence::Advisory, vec![]),
        cand("a", 100, Confidence::Proven, vec![]),
        cand("c", 200, Confidence::Proven, vec![]),
        cand("d", 100, Confidence::Proven, vec!["x".into()]),
        cand("a", 100, Confidence::Proven, vec![]), // дубль id — сливается
    ];
    let ranked = rank_candidates(&mut list, 400, Some(3));
    assert_eq!(
        ranked.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        vec!["c", "d", "a"],
        "порядок: prod → tier → freed_deps → id"
    );
    assert!((ranked[0].pct_of_prod - 50.0).abs() < 1e-9);
}