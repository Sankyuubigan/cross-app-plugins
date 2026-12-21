//! M13 discovery: автопоиск кандидатов Tier 1–4 (ТЗ v2.1 §4.3.4–4.3.5).
//!
//! Тиры: П (proven) / Р (owner_retired) / С (policy_disabled) / Т (test_only) / К (advisory).
//! Главный принцип: находка обязана объясняться (`reason` + `evidence`), а уверенность
//! обязана быть честной — без related_roots pub-код не может быть «П», weak-рёбра и
//! макро-hazard'ы капают до «К».

use crate::graph::{
    alive_without_spans, reachable_from, test_ref_targets, DeadStatsCache, Graph, NodeKind,
    TargetResolver,
};
use crate::index::{FileClass, FileSummary, Index};
use crate::ir::*;
use crate::model::*;
use crate::policy::{Policy, Scope};
use std::collections::{BTreeMap, BTreeSet};

/// Проиндексированный корень (target или related root) вместе с фактами и графом.
pub struct RootData {
    pub index: Index,
    pub facts: BTreeMap<String, FileFacts>,
    pub graph: Graph,
}

pub struct DiscoveryInput<'a> {
    pub root: &'a RootData,
    pub related: &'a [RootData],
    pub policy: &'a Policy,
    pub scope: &'a Scope,
}

#[derive(Debug, Default)]
pub struct DiscoveryResult {
    pub candidates: Vec<Candidate>,
    pub unchecked: Vec<Unchecked>,
    pub unresolved_targets: Vec<UnresolvedTarget>,
}

fn trace_mark(trace: bool, label: &str, mark: &mut std::time::Instant) {
    if trace {
        eprintln!("[discover] {label}: {} ms", mark.elapsed().as_millis());
        *mark = std::time::Instant::now();
    }
}

pub fn discover(input: &DiscoveryInput) -> DiscoveryResult {
    let root = input.root;
    let related = input.related;
    let policy = input.policy;
    let scope = input.scope;
    let files = &root.index.files;
    let facts = &root.facts;
    let graph = &root.graph;

    let mut result = DiscoveryResult::default();
    let trace = std::env::var_os("AUDIT_TRACE").is_some();
    let mut mark = std::time::Instant::now();
    trace_mark(trace, "0.start", &mut mark);

    // Кросс-репо: кто из related roots ссылается на target (только квалифицированно).
    let cross = collect_cross_refs(root, related);
    let cross_ids: BTreeSet<String> = cross.refs.iter().map(|r| r.target_id.clone()).collect();
    let cross_alive = reachable_from(graph, &cross_ids);
    let mut effective_alive = graph.alive.clone();
    effective_alive.extend(cross_alive.iter().cloned());
    // Узлы/ссылки обходятся один раз на весь discovery, а не на каждого кандидата.
    let stats_cache = DeadStatsCache::new(graph, facts, files, &root.index.manifests);

    // Файлы, где живёт корневой символ/таргет.
    let entry_files: BTreeSet<String> = graph
        .roots
        .iter()
        .filter_map(|id| graph.nodes.get(id).map(|n| n.rel.clone()))
        .collect();
    let lib_only_external = scope.public_api;
    let related_checked = !related.is_empty();
    // Таргеты Cargo — легальные точки входа крейта, даже если на файл нет рёбер:
    // `[lib]`, `[[bin]]`, `[[test]]` (`src-tauri/src/lib.rs` иначе попадает в
    // Tier 1 «файл-сирота» — ложный П на живом коде crate-root'а).
    let crate_roots = crate_root_files(&root.index.manifests);

    trace_mark(trace, "1.islands", &mut mark);
    // 1. Dead islands (SCC) — Tier 1 / К.
    let mut island_files: BTreeSet<String> = BTreeSet::new();
    let mut covered_nodes: BTreeSet<String> = BTreeSet::new();
    for island in &graph.dead_islands {
        // Generated/test/docs (в т.ч. vendor) кандидатов не создают: остров
        // оценивается только по first-party prod-узлам.
        let island_set: BTreeSet<String> = island
            .iter()
            .filter(|id| is_prod_node(graph, files, id))
            .cloned()
            .collect();
        if island_set.is_empty() {
            continue;
        }
        let mut isl_files: BTreeSet<String> = BTreeSet::new();
        let mut has_method = false;
        let mut has_weak_in = false;
        let mut has_hazard = false;
        let mut has_parse_error = false;
        for id in &island_set {
            let Some(node) = graph.nodes.get(id) else { continue };
            isl_files.insert(node.rel.clone());
            if node.kind == NodeKind::Method {
                has_method = true;
            }
            let f = facts.get(&node.rel);
            if let Some(rust) = f.and_then(|f| f.rust.as_ref()) {
                if rust.parse_error.is_some() {
                    has_parse_error = true;
                }
                if rust
                    .hazards
                    .iter()
                    .any(|h| matches!(h.kind, HazardKind::MacroRules | HazardKind::Include))
                {
                    has_hazard = true;
                }
            }
        }
        if has_parse_error {
            result.unchecked.push(Unchecked {
                check: "m13.dead_island".into(),
                reason: format!("остров {:?}: ошибка парсера — доказательство невозможно", isl_files),
            });
            continue;
        }
        // Слабые входящие рёбра снаружи острова (методы/макросы) — не доказано.
        for (from, edges) in &graph.edges {
            if island_set.contains(from) {
                continue;
            }
            if edges
                .iter()
                .any(|e| e.kind == crate::graph::EdgeKind::Weak && island_set.contains(&e.to))
            {
                has_weak_in = true;
                break;
            }
        }
        let confidence = if has_method || has_weak_in || has_hazard || lib_only_external {
            Confidence::Advisory
        } else if !related_checked && crate_has_lib(facts, &root.index.manifests, isl_files.iter()) {
            Confidence::Advisory
        } else {
            Confidence::Proven
        };
        let stats = stats_cache.stats(graph, &island_set, &effective_alive);
        let files_sorted: Vec<String> = isl_files.iter().cloned().collect();
        island_files.extend(files_sorted.iter().cloned());
        covered_nodes.extend(island_set.iter().cloned());
        let label = format!(
            "мёртвый остров: {} ({} узлов)",
            files_sorted.first().cloned().unwrap_or_default(),
            island_set.len()
        );
        let mut evidence = vec![Evidence {
            kind: EvidenceKind::Definition,
            file: files_sorted.first().cloned().unwrap_or_default(),
            line: island
                .first()
                .and_then(|id| graph.nodes.get(id))
                .map(|n| n.span.start_line)
                .unwrap_or(0),
            detail: format!("SCC из {} узлов без пути от roots", island.len()),
        }];
        if has_weak_in {
            evidence.push(Evidence {
                kind: EvidenceKind::DynamicHazard,
                file: files_sorted.first().cloned().unwrap_or_default(),
                line: 0,
                detail: "есть weak-рёбра снаружи острова (метод/макрос) → только advisory".into(),
            });
        }
        result.candidates.push(Candidate {
            id: format!("dead_island:{}@{}", files_sorted.join(","), files_sorted.first().cloned().unwrap_or_default()),
            confidence,
            kind: CandidateKind::DeadIsland,
            label,
            reason: format!(
                "циклическая SCC ({}) недостижима от roots; {} строк prod",
                island.len(),
                stats.lines.exclusive_prod
            ),
            lines: stats.lines,
            pct_of_prod: 0.0,
            exclusive_files: files_sorted,
            freed_deps: stats.freed_deps,
            risk: Risk { level: RiskLevel::Medium, ..Risk::default() },
            evidence,
            ..Candidate::default()
        });
    }

    trace_mark(trace, "2.orphans", &mut mark);
    // 2. Orphan files — Tier 1 / К.
    // Файлы, объявленные под `#[cfg(test)] mod ...;`, достижимы только тестами —
    // это Tier 3 (`test_scratch.rs`), а не сироты: граф не строит рёбер из cfg(test).
    let cfg_test_files = cfg_test_module_files(facts);
    let mut orphan_files: Vec<String> = Vec::new();
    // Одним проходом по рёбрам: файлы с входящими рёбрами снаружи (любыми/weak).
    let mut incoming_any: BTreeSet<String> = BTreeSet::new();
    let mut incoming_weak: BTreeSet<String> = BTreeSet::new();
    for (from, edges) in &graph.edges {
        let Some(from_node) = graph.nodes.get(from) else { continue };
        for edge in edges {
            let Some(to_node) = graph.nodes.get(&edge.to) else { continue };
            if from_node.rel == to_node.rel {
                continue;
            }
            incoming_any.insert(to_node.rel.clone());
            if edge.kind == crate::graph::EdgeKind::Weak {
                incoming_weak.insert(to_node.rel.clone());
            }
        }
    }
    for (rel, summary) in files {
        if summary.class != FileClass::Prod {
            continue;
        }
        if island_files.contains(rel) || entry_files.contains(rel) || crate_roots.contains(rel) {
            continue;
        }
        let Some(file_facts) = facts.get(rel) else { continue };
        let parse_err = file_facts
            .rust
            .as_ref()
            .and_then(|r| r.parse_error.as_ref())
            .or_else(|| file_facts.ts.as_ref().and_then(|t| t.parse_error.as_ref()));
        if parse_err.is_some() {
            continue;
        }
        if cfg_test_files.contains(rel) {
            let dead_nodes: BTreeSet<String> = graph
                .nodes
                .values()
                .filter(|n| n.rel == *rel)
                .map(|n| n.id.clone())
                .collect();
            let stats = stats_cache.stats(graph, &dead_nodes, &effective_alive);
            covered_nodes.extend(dead_nodes.iter().cloned());
            result.candidates.push(Candidate {
                id: format!("test_only_cluster:{rel}@{rel}"),
                confidence: Confidence::TestOnly,
                kind: CandidateKind::TestOnlyCluster,
                label: format!("только для тестов (cfg(test) mod): {rel}"),
                reason: format!(
                    "файл объявлен под #[cfg(test)] — достижим только тестовым кодом; {} строк prod",
                    stats.lines.exclusive_prod
                ),
                lines: stats.lines,
                pct_of_prod: 0.0,
                exclusive_files: vec![rel.clone()],
                freed_deps: stats.freed_deps,
                risk: Risk { level: RiskLevel::Low, ..Risk::default() },
                evidence: vec![Evidence {
                    kind: EvidenceKind::TestReference,
                    file: rel.clone(),
                    line: 0,
                    detail: "#[cfg(test)] mod".into(),
                }],
                ..Candidate::default()
            });
            continue;
        }
        let file_nodes: Vec<&crate::graph::Node> =
            graph.nodes.values().filter(|n| n.rel == *rel).collect();
        if file_nodes.is_empty() {
            continue;
        }
        if file_nodes.iter().any(|n| effective_alive.contains(&n.id)) {
            continue;
        }
        let has_incoming = incoming_any.contains(rel);
        let has_weak_in = incoming_weak.contains(rel);
        let has_hazard = file_facts
            .rust
            .as_ref()
            .is_some_and(|r| {
                r.hazards
                    .iter()
                    .any(|h| matches!(h.kind, HazardKind::MacroRules | HazardKind::Include))
            });
        if has_incoming && !has_weak_in {
            // Файл не сирота: на него есть сильные/иные рёбра (пусть и из мёртвого кода) —
            // его судьбу решает связка/остров, а не orphan_file.
            continue;
        }
        let confidence = if has_weak_in || has_hazard || lib_only_external {
            Confidence::Advisory
        } else if !related_checked && crate_has_lib(facts, &root.index.manifests, std::iter::once(rel)) {
            Confidence::Advisory
        } else {
            Confidence::Proven
        };
        let dead_nodes: BTreeSet<String> = file_nodes.iter().map(|n| n.id.clone()).collect();
        let stats = stats_cache.stats(graph, &dead_nodes, &effective_alive);
        covered_nodes.extend(dead_nodes.iter().cloned());
        orphan_files.push(rel.clone());
        result.candidates.push(Candidate {
            id: format!("orphan_file:{rel}@{rel}"),
            confidence,
            kind: CandidateKind::OrphanFile,
            label: format!("файл-сирота: {rel}"),
            reason: format!(
                "{} узлов файла недостижимы от roots, нет сильных входящих ссылок; {} строк prod",
                file_nodes.len(),
                stats.lines.exclusive_prod
            ),
            lines: stats.lines,
            pct_of_prod: 0.0,
            exclusive_files: vec![rel.clone()],
            freed_deps: stats.freed_deps,
            risk: Risk { level: RiskLevel::Low, ..Risk::default() },
            evidence: vec![Evidence {
                kind: EvidenceKind::Definition,
                file: rel.clone(),
                line: file_nodes
                    .iter()
                    .map(|n| n.span.start_line)
                    .min()
                    .unwrap_or(0),
                detail: "ни один узел файла не достижим от roots".into(),
            }],
            ..Candidate::default()
        });
    }

    trace_mark(trace, "3.commands", &mut mark);
    // 3. Tauri-команды: зарегистрированные/незарегистрированные/невызываемые.
    let registered: BTreeSet<String> = graph
        .roots
        .iter()
        .filter_map(|id| graph.nodes.get(id))
        .filter(|n| is_command_node(n, facts))
        .map(|n| n.name.clone())
        .collect();
    let invoked: BTreeSet<String> = {
        let mut set = BTreeSet::new();
        for file_facts in facts.values() {
            if let Some(ts) = &file_facts.ts {
                for inv in &ts.invokes {
                    set.insert(inv.command.clone());
                }
            }
        }
        for rel_root in related {
            for file_facts in rel_root.facts.values() {
                if let Some(ts) = &file_facts.ts {
                    for inv in &ts.invokes {
                        set.insert(inv.command.clone());
                    }
                }
            }
        }
        set
    };
    let ts_hazard = facts.values().any(|f| {
        f.ts.as_ref()
            .is_some_and(|t| !t.hazards.is_empty())
    }) || related.iter().any(|r| {
        r.facts.values().any(|f| {
            f.ts.as_ref().is_some_and(|t| !t.hazards.is_empty())
        })
    });
    for node in graph.nodes.values() {
        if !is_command_node(node, facts) {
            continue;
        }
        let span_lines = (node.span.end_line + 1).saturating_sub(node.span.start_line) as u64;
        if !registered.contains(&node.name) {
            result.candidates.push(Candidate {
                id: format!("unregistered_tauri_cmd:{}@{}", node.name, node.rel),
                confidence: Confidence::Proven,
                kind: CandidateKind::UnregisteredTauriCmd,
                label: format!("незарегистрированная команда: {}", node.name),
                reason: "#[tauri::command] отсутствует в generate_handler!/build.rs COMMANDS".into(),
                lines: LineStats {
                    exclusive_prod: span_lines,
                    exclusive_prod_sloc: span_lines,
                    ..LineStats::default()
                },
                pct_of_prod: 0.0,
                exclusive_files: vec![node.rel.clone()],
                exclusive_spans: vec![node.span.clone()],
                risk: Risk { level: RiskLevel::Low, ..Risk::default() },
                evidence: vec![Evidence {
                    kind: EvidenceKind::Definition,
                    file: node.rel.clone(),
                    line: node.span.start_line,
                    detail: "атрибут command есть, в списке регистрации нет".into(),
                }],
                ..Candidate::default()
            });
        } else if !invoked.contains(&node.name) {
            if !related_checked {
                // Без related roots не знаем, вызывает ли фронт хоста.
            } else {
                let confidence = if ts_hazard {
                    Confidence::Advisory
                } else {
                    Confidence::Proven
                };
                result.candidates.push(Candidate {
                    id: format!("uninvoked_tauri_cmd:{}@{}", node.name, node.rel),
                    confidence,
                    kind: CandidateKind::UninvokedTauriCmd,
                    label: format!("команда без invoke(): {}", node.name),
                    reason: format!(
                        "зарегистрирована, но invoke(\"{}\") не найден в target и related roots",
                        node.name
                    ),
                    lines: LineStats {
                        exclusive_prod: span_lines,
                        exclusive_prod_sloc: span_lines,
                        ..LineStats::default()
                    },
                    pct_of_prod: 0.0,
                    exclusive_files: vec![node.rel.clone()],
                    exclusive_spans: vec![node.span.clone()],
                    risk: Risk { level: RiskLevel::Medium, ..Risk::default() },
                    evidence: vec![Evidence {
                        kind: EvidenceKind::Definition,
                        file: node.rel.clone(),
                        line: node.span.start_line,
                        detail: "все invoke() проверены по target + related roots".into(),
                    }],
                    ..Candidate::default()
                });
            }
        }
    }
    if !related_checked {
        result.unchecked.push(Unchecked {
            check: "m7.uninvoked_tauri_cmd".into(),
            reason: "related_roots не заданы: вызовы invoke() из хоста не проверены".into(),
        });
    }

    trace_mark(trace, "4.stubs", &mut mark);
    // 4. Заглушки и паттерны (Tier 1 / Tier 4).
    if policy.stub_checks {
        for node in graph.nodes.values() {
            let span_lines = (node.span.end_line + 1).saturating_sub(node.span.start_line) as u64;
            match node.stub {
                Some(StubKind::ErrorOnly) => {
                    let confidence = if graph.weak_only(&node.id) {
                        Confidence::Advisory
                    } else {
                        Confidence::Proven
                    };
                    result.candidates.push(Candidate {
                        id: format!("error_only_stub:{}@{}", node.id, node.rel),
                        confidence,
                        kind: CandidateKind::ErrorOnlyStub,
                        label: format!("заглушка error-only: {}", node.name),
                        reason: "все cfg-ветки тела безусловно Err/todo!/panic!".into(),
                        lines: LineStats {
                            exclusive_prod: span_lines,
                            exclusive_prod_sloc: span_lines,
                            ..LineStats::default()
                        },
                        pct_of_prod: 0.0,
                        exclusive_files: vec![node.rel.clone()],
                        exclusive_spans: vec![node.span.clone()],
                        risk: Risk { level: RiskLevel::Low, ..Risk::default() },
                        evidence: vec![Evidence {
                            kind: EvidenceKind::Definition,
                            file: node.rel.clone(),
                            line: node.span.start_line,
                            detail: "stub: error-only".into(),
                        }],
                        ..Candidate::default()
                    });
                }
                Some(StubKind::EmptyNoop) => {
                    result.candidates.push(Candidate {
                        id: format!("empty_noop_pub:{}@{}", node.id, node.rel),
                        confidence: Confidence::Proven,
                        kind: CandidateKind::EmptyNoopPub,
                        label: format!("пустой pub fn: {}", node.name),
                        reason: "pub fn с пустым телом — no-op".into(),
                        lines: LineStats {
                            exclusive_prod: span_lines,
                            exclusive_prod_sloc: span_lines,
                            ..LineStats::default()
                        },
                        pct_of_prod: 0.0,
                        exclusive_files: vec![node.rel.clone()],
                        exclusive_spans: vec![node.span.clone()],
                        risk: Risk { level: RiskLevel::Low, ..Risk::default() },
                        evidence: vec![Evidence {
                            kind: EvidenceKind::Definition,
                            file: node.rel.clone(),
                            line: node.span.start_line,
                            detail: "stub: empty no-op".into(),
                        }],
                        ..Candidate::default()
                    });
                }
                _ => {}
            }
        }
    }
    // shadowed const param (Tier 4 К).
    for (rel, file_facts) in facts {
        let Some(rust) = &file_facts.rust else { continue };
        for f in &rust.fns {
            if f.shadowed_params.is_empty() || f.is_test {
                continue;
            }
            // Advisory про затенение — сигнал, а не объём: весь span функции
            // (тысячи строк) раздувал рейтинг и вытеснял реальные кластеры.
            let span_lines = 1u64;
            result.candidates.push(Candidate {
                id: format!("shadowed_const_param:{}@{}", f.name, rel),
                confidence: Confidence::Advisory,
                kind: CandidateKind::ShadowedConstParam,
                label: format!("затенение параметра: {}", f.name),
                reason: format!(
                    "параметры {:?} перекрыты let-константой в теле (сигнал на 1 строку, не объём)",
                    f.shadowed_params
                ),
                lines: LineStats {
                    exclusive_prod: span_lines,
                    exclusive_prod_sloc: span_lines,
                    ..LineStats::default()
                },
                pct_of_prod: 0.0,
                exclusive_files: vec![rel.clone()],
                exclusive_spans: vec![Span::new(rel.clone(), f.span.start_line, f.span.start_line)],
                risk: Risk { level: RiskLevel::Medium, ..Risk::default() },
                evidence: vec![Evidence {
                    kind: EvidenceKind::Definition,
                    file: rel.clone(),
                    line: f.span.start_line,
                    detail: "let <param> = const внутри тела".into(),
                }],
                ..Candidate::default()
            });
        }
    }

    trace_mark(trace, "5.registry", &mut mark);
    // 5. M13 Registry liveness (Tier 2 «С») — ядро слепого бэктеста.
    discover_registry_liveness(
        root,
        related,
        policy,
        &stats_cache,
        &cross_ids,
        &effective_alive,
        &mut result,
    );

    trace_mark(trace, "6.dead_flag", &mut mark);
    // 6. dead_flag (Tier 2 «С» / Tier 4 «К»).
    for (rel, file_facts) in facts {
        let Some(rust) = &file_facts.rust else { continue };
        for c in &rust.consts {
            if c.bool_value == Some(false) && !c.cfg.iter().any(|x| x == "test") {
                let span_lines = (c.span.end_line + 1).saturating_sub(c.span.start_line) as u64;
                result.candidates.push(Candidate {
                    id: format!("dead_flag:{}@{}", c.name, rel),
                    confidence: Confidence::PolicyDisabled,
                    kind: CandidateKind::DeadFlag,
                    label: format!("выключенный флаг: {}", c.name),
                    reason: "const bool = false — ветка кода жёстко выключена".into(),
                    lines: LineStats {
                        exclusive_prod: span_lines,
                        exclusive_prod_sloc: span_lines,
                        ..LineStats::default()
                    },
                    pct_of_prod: 0.0,
                    exclusive_files: vec![rel.clone()],
                    exclusive_spans: vec![c.span.clone()],
                    risk: Risk { level: RiskLevel::Low, ..Risk::default() },
                    evidence: vec![Evidence {
                        kind: EvidenceKind::Definition,
                        file: rel.clone(),
                        line: c.span.start_line,
                        detail: "const bool = false".into(),
                    }],
                    ..Candidate::default()
                });
            }
        }
        for cond in &rust.conds {
            if cond.cond == "false" {
                result.candidates.push(Candidate {
                    id: format!("dead_flag:if_false:{}@{}", cond.then_span.start_line, rel),
                    confidence: Confidence::Advisory,
                    kind: CandidateKind::DeadFlag,
                    label: format!("if false: {}:{}", rel, cond.then_span.start_line),
                    reason: "ветка if false недостижима".into(),
                    lines: LineStats {
                        exclusive_prod: (cond.then_span.end_line + 1)
                            .saturating_sub(cond.then_span.start_line)
                            as u64,
                        ..LineStats::default()
                    },
                    pct_of_prod: 0.0,
                    exclusive_files: vec![rel.clone()],
                    exclusive_spans: vec![cond.then_span.clone()],
                    risk: Risk { level: RiskLevel::Low, ..Risk::default() },
                    evidence: vec![Evidence {
                        kind: EvidenceKind::Definition,
                        file: rel.clone(),
                        line: cond.then_span.start_line,
                        detail: "if false".into(),
                    }],
                    ..Candidate::default()
                });
            }
        }
    }

    trace_mark(trace, "7.unused_deps", &mut mark);
    // 7. Unused deps (M8 / per-package, текстовая семантика) — Tier 1 / К.
    // Токены без комментариев/строк по всем first-party .rs: derive-only deps
    // (`#[derive(serde::Serialize)]`) больше не выглядят неиспользуемыми.
    let ignored_deps: BTreeSet<&str> = scope.dep_ignored.iter().map(String::as_str).collect();
    let rs_tok = crate::metrics::rust_token_files(root);
    let gen_globs = crate::metrics::generated_globset(policy);
    for manifest in &root.index.manifests {
        if manifest.package.is_none() || gen_globs.is_match(&manifest.rel_path) {
            continue;
        }
        let dir = dir_of(&manifest.rel_path);
        let manifest_text =
            std::fs::read_to_string(root.index.root.join(&manifest.rel_path)).unwrap_or_default();
        for dep in &manifest.deps {
            // Использование — только в файлах ЭТОГО крейта (пер-крейт, не глобально):
            // иначе deps, оставшиеся от вырезанного кода, маскируются чужими токенами.
            let used = rs_tok
                .get(&dep.use_name)
                .is_some_and(|files| files.iter().any(|f| crate_dir_contains(f, &dir)));
            if ignored_deps.contains(dep.use_name.as_str()) || used {
                continue;
            }
            // `dep:name` в features — консюмер за фичей, не мусор.
            if manifest_text.contains(&format!("dep:{}", dep.name)) {
                continue;
            }
            let confidence = match dep.kind {
                crate::config_parse::DepKind::Build => Confidence::Advisory,
                _ => Confidence::Proven,
            };
            result.candidates.push(Candidate {
                id: format!("unused_dep:{}@{}", dep.use_name, manifest.rel_path),
                confidence,
                kind: CandidateKind::UnusedDep,
                label: format!("неиспользуемая зависимость: {} ({})", dep.use_name, manifest.rel_path),
                reason: "ни один ref/use в коде крейта не ссылается на крейт".into(),
                lines: LineStats::default(),
                pct_of_prod: 0.0,
                exclusive_files: vec![manifest.rel_path.clone()],
                freed_deps: vec![dep.use_name.clone()],
                risk: Risk { level: RiskLevel::Low, ..Risk::default() },
                evidence: vec![Evidence {
                    kind: EvidenceKind::Config,
                    file: manifest.rel_path.clone(),
                    line: 0,
                    detail: format!("dependency {} ({:?})", dep.use_name, dep.kind),
                }],
                ..Candidate::default()
            });
        }
    }
    // npm unused deps (текстовая семантика M10: TS/JS пакета + scripts package.json).
    for manifest in &root.index.npm {
        if gen_globs.is_match(&manifest.rel_path) {
            continue;
        }
        let dir = dir_of(&manifest.rel_path);
        let hay = crate::metrics::npm_hay(root, &dir, &manifest.rel_path);
        for dep in &manifest.deps {
            if ignored_deps.contains(dep.name.as_str()) {
                continue;
            }
            // `tsc`/`biome` в scripts — реальное использование devDependency.
            if crate::metrics::npm_names(&dep.name)
                .iter()
                .any(|c| hay.contains(c))
            {
                continue;
            }
            result.candidates.push(Candidate {
                id: format!("unused_dep:{}@{}", dep.name, manifest.rel_path),
                confidence: Confidence::Proven,
                kind: CandidateKind::UnusedDep,
                label: format!("неиспользуемая npm-зависимость: {} ({})", dep.name, manifest.rel_path),
                reason: "ни один import в пакете не ссылается на модуль".into(),
                lines: LineStats::default(),
                pct_of_prod: 0.0,
                exclusive_files: vec![manifest.rel_path.clone()],
                freed_deps: vec![dep.name.clone()],
                risk: Risk { level: RiskLevel::Low, ..Risk::default() },
                evidence: vec![Evidence {
                    kind: EvidenceKind::Config,
                    file: manifest.rel_path.clone(),
                    line: 0,
                    detail: format!("npm dependency {} ({:?})", dep.name, dep.kind),
                }],
                ..Candidate::default()
            });
        }
    }

    trace_mark(trace, "8.test_only", &mut mark);
    // 8. Test-only кластеры (Tier 3 «Т»). Цели тест-ссылок резолвятся тем же
    // резолвером, что и prod-рёбра — глобального матчинга по именам нет.
    let test_targets = test_ref_targets(facts, &root.index.manifests, files);
    discover_test_only(
        root,
        &stats_cache,
        &test_targets,
        &effective_alive,
        &covered_nodes,
        &mut result,
    );

    trace_mark(trace, "9.owner_retired", &mut mark);
    // 9. owner_retired (Р) из scope.
    discover_owner_retired(root, scope, &mut result);

    trace_mark(trace, "10.advisory", &mut mark);
    // 10. advisory_name_patterns (Tier 4 «К»).
    if !policy.advisory_name_patterns.is_empty() {
        for (rel, summary) in files {
            if summary.class != FileClass::Prod {
                continue;
            }
            let lower = rel.to_ascii_lowercase();
            let hit = policy
                .advisory_name_patterns
                .iter()
                .find(|p| lower.contains(p.as_str()));
            let Some(pattern) = hit else { continue };
            let file_nodes: Vec<&crate::graph::Node> = graph
                .nodes
                .values()
                .filter(|n| n.rel == *rel && !effective_alive.contains(&n.id))
                .collect();
            if file_nodes.is_empty() {
                continue;
            }
            let dead: BTreeSet<String> = file_nodes.iter().map(|n| n.id.clone()).collect();
            let stats = stats_cache.stats(graph, &dead, &effective_alive);
            result.candidates.push(Candidate {
                id: format!("advisory_name:{rel}@{rel}"),
                confidence: Confidence::Advisory,
                kind: CandidateKind::AdvisoryName,
                label: format!("advisory-имя ({pattern}): {rel}"),
                reason: format!("путь подпал под advisory-паттерн {pattern:?}; есть мёртвые узлы"),
                lines: stats.lines,
                pct_of_prod: 0.0,
                exclusive_files: vec![rel.clone()],
                freed_deps: stats.freed_deps,
                risk: Risk { level: RiskLevel::Low, ..Risk::default() },
                evidence: vec![Evidence {
                    kind: EvidenceKind::Definition,
                    file: rel.clone(),
                    line: 0,
                    detail: format!("advisory pattern {pattern}"),
                }],
                ..Candidate::default()
            });
        }
    }

    trace_mark(trace, "10b.host_touch", &mut mark);
    // 10b. host_touch_files: файлы кандидатов, которые напрямую упоминаются related roots.
    {
        let mut cross_by_file: BTreeMap<String, Vec<&CrossRef>> = BTreeMap::new();
        for r in &cross.refs {
            if let Some(node) = graph.nodes.get(&r.target_id) {
                cross_by_file
                    .entry(node.rel.clone())
                    .or_default()
                    .push(r);
            }
        }
        for cand in &mut result.candidates {
            let mut seen_touch: BTreeSet<String> = cand.host_touch_files.iter().cloned().collect();
            for f in &cand.exclusive_files {
                let Some(list) = cross_by_file.get(f) else { continue };
                for r in list {
                    let touch = format!("{}:{}:{}", r.root, r.file, r.line);
                    if seen_touch.insert(touch.clone()) {
                        cand.host_touch_files.push(touch);
                    }
                    cand.risk.has_host_refs = true;
                    let ev = Evidence {
                        kind: EvidenceKind::HostReference,
                        file: format!("{}:{}", r.root, r.file),
                        line: r.line,
                        detail: r.detail.clone(),
                    };
                    if !cand.evidence.contains(&ev) {
                        cand.evidence.push(ev);
                    }
                }
            }
        }
    }

    trace_mark(trace, "11.keep", &mut mark);
    // 11. keep_hits + stale keep.
    result.unresolved_targets.extend(match_keep(
        &mut result.candidates,
        scope,
        &root.index.root,
        facts,
    ));

    trace_mark(trace, "12.finish", &mut mark);
    // 12. retired_config_field — честный SKIP до извлечения полей структур.
    result.unchecked.push(Unchecked {
        check: "m13.retired_config_field".into(),
        reason: "поля структур не извлекаются в IR этапа 4 (честный SKIP)".into(),
    });
    result.unchecked.push(Unchecked {
        check: "m13.allow_dead_code_cluster".into(),
        reason: "аргументы #[allow(..)] не извлекаются в IR этапа 4 (честный SKIP)".into(),
    });

    result
}

// ---------------------------------------------------------------------------
// Registry liveness (Tier 2 «С»)
// ---------------------------------------------------------------------------

struct DisabledKey {
    key: String,
    raw: String,
    root: String,
    file: String,
    line: u32,
    const_name: String,
}

fn matches_name_pattern(name: &str, pattern: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

fn digit_word(ch: char) -> &'static str {
    match ch {
        '0' => "zero",
        '1' => "one",
        '2' => "two",
        '3' => "three",
        '4' => "four",
        '5' => "five",
        '6' => "six",
        '7' => "seven",
        '8' => "eight",
        '9' => "nine",
        _ => "",
    }
}

/// Нормализация ключа реестра: lowercase, только alnum, цифры → слова
/// (`"9router:"` → `ninerouter`; `NineRouter` → `ninerouter`).
pub fn norm_key(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            out.push_str(digit_word(ch));
        } else if ch.is_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

fn collect_disabled_keys(
    target: &RootData,
    related: &[RootData],
    policy: &Policy,
) -> Vec<DisabledKey> {
    let patterns = &policy.policy_disable_name_patterns;
    if patterns.is_empty() {
        return Vec::new();
    }
    let mut keys = Vec::new();
    let roots: Vec<(String, &RootData)> = related
        .iter()
        .enumerate()
        .map(|(i, r)| (format!("related[{i}]"), r))
        .chain(std::iter::once(("target".to_string(), target)))
        .collect();
    for (root_label, data) in roots {
        for (rel, file_facts) in &data.facts {
            if let Some(rust) = &file_facts.rust {
                for c in &rust.consts {
                    if !patterns.iter().any(|p| matches_name_pattern(&c.name, p)) {
                        continue;
                    }
                    for raw in &c.strings {
                        let key = norm_key(raw);
                        if key.is_empty() {
                            continue;
                        }
                        keys.push(DisabledKey {
                            key: key.clone(),
                            raw: raw.clone(),
                            root: root_label.clone(),
                            file: rel.clone(),
                            line: c.span.start_line,
                            const_name: c.name.clone(),
                        });
                    }
                }
            }
            if let Some(ts) = &file_facts.ts {
                for def in &ts.defs {
                    if def.kind != TsDefKind::Variable {
                        continue;
                    }
                    if !patterns.iter().any(|p| matches_name_pattern(&def.name, p)) {
                        continue;
                    }
                    for raw in &def.strings {
                        let key = norm_key(raw);
                        if key.is_empty() {
                            continue;
                        }
                        keys.push(DisabledKey {
                            key: key.clone(),
                            raw: raw.clone(),
                            root: root_label.clone(),
                            file: rel.clone(),
                            line: def.span.start_line,
                            const_name: def.name.clone(),
                        });
                    }
                }
            }
        }
    }
    keys.sort_by(|a, b| (&a.key, &a.root, &a.file, a.line).cmp(&(&b.key, &b.root, &b.file, b.line)));
    keys.dedup_by(|a, b| a.key == b.key && a.root == b.root && a.file == b.file && a.line == b.line);
    keys
}

fn discover_registry_liveness(
    root: &RootData,
    related: &[RootData],
    policy: &Policy,
    stats_cache: &DeadStatsCache,
    cross_ids: &BTreeSet<String>,
    effective_alive: &BTreeSet<String>,
    result: &mut DiscoveryResult,
) {
    let keys = collect_disabled_keys(root, related, policy);
    if keys.is_empty() {
        if related.is_empty() {
            result.unchecked.push(Unchecked {
                check: "m13.registry_liveness".into(),
                reason: "related_roots не заданы: реестры HIDDEN_*/DISABLED_* хоста не проверены".into(),
            });
        }
        return;
    }
    let facts = &root.facts;
    let graph = &root.graph;
    let files = &root.index.files;

    // Все enum-варианты target: norm(вариант) → [(enum_name, variant, file, span)].
    let mut variants_by_norm: BTreeMap<String, Vec<(String, String, String, Span)>> =
        BTreeMap::new();
    for (rel, file_facts) in facts {
        let Some(rust) = &file_facts.rust else { continue };
        for e in &rust.enums {
            for v in &e.variants {
                variants_by_norm
                    .entry(norm_key(v))
                    .or_default()
                    .push((e.name.clone(), v.clone(), rel.clone(), e.span.clone()));
            }
        }
    }

    let mut seen_keys: BTreeSet<String> = BTreeSet::new();
    for dk in &keys {
        if !seen_keys.insert(dk.key.clone()) {
            continue;
        }
        // 1) Прямое совпадение ключа с вариантом enum (9router → NineRouter).
        let mut linked: Vec<(String, String, String, Span)> = variants_by_norm
            .get(&dk.key)
            .cloned()
            .unwrap_or_default();
        // 2) Ключ в записи реестра-константы (ROUTERS[i].id = "9router") → путь в записи
        //    (RouterKind::NodeBundle) → вариант enum.
        let mut registry_evidence: Vec<Evidence> = Vec::new();
        for (rel, file_facts) in facts {
            let Some(rust) = &file_facts.rust else { continue };
            for c in &rust.consts {
                for item in &c.items {
                    if !item.strings.iter().any(|s| norm_key(s) == dk.key) {
                        continue;
                    }
                    registry_evidence.push(Evidence {
                        kind: EvidenceKind::RegistryEntry,
                        file: rel.clone(),
                        line: item.span.start_line,
                        detail: format!(
                            "{}: запись с ключом {:?}",
                            c.name,
                            item.strings
                                .iter()
                                .find(|s| norm_key(s) == dk.key)
                                .cloned()
                                .unwrap_or_default()
                        ),
                    });
                    for path in &item.paths {
                        if let Some(hits) = variants_by_norm.get(&norm_key(path)) {
                            linked.extend(hits.iter().cloned());
                        }
                    }
                }
            }
        }
        linked.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
        linked.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
        if linked.is_empty() {
            continue;
        }

        // Один кластер на ключ: id-вариант (RouterId::NineRouter) и kind-вариант из
        // записи реестра (RouterKind::NodeBundle) выключаются одновременно — это ОДНА
        // функциональность («9router»), поэтому и кандидат один.
        let mut spans: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
        for (enum_name, variant, _, _) in &linked {
            for (file, list) in variant_disabled_spans(root, enum_name, variant) {
                spans.entry(file).or_default().extend(list);
            }
        }
        for list in spans.values_mut() {
            list.sort();
            list.dedup();
        }
        let conditional_alive = alive_without_spans(graph, cross_ids, &spans);
        let cluster: BTreeSet<String> = effective_alive
            .iter()
            .filter(|id| !conditional_alive.contains(*id) && is_prod_node(graph, files, id))
            .cloned()
            .collect();
        let stats = stats_cache.stats(graph, &cluster, &conditional_alive);
        let primary = linked
            .iter()
            .find(|(e, v, _, _)| e == "RouterId" && norm_key(v) == dk.key)
            .or_else(|| linked.iter().find(|(_, v, _, _)| norm_key(v) == dk.key))
            .or_else(|| linked.iter().find(|(e, _, _, _)| e == "RouterId"))
            .unwrap_or(&linked[0]);
        let linked_names: Vec<String> = linked
            .iter()
            .map(|(e, v, _, _)| format!("{e}::{v}"))
            .collect();
        let mut evidence = vec![
            Evidence {
                kind: EvidenceKind::HostReference,
                file: format!("{}:{}", dk.root, dk.file),
                line: dk.line,
                detail: format!(
                    "{} = {:?} — хост скрывает ключ {:?}",
                    dk.const_name, dk.raw, dk.raw
                ),
            },
            Evidence {
                kind: EvidenceKind::Definition,
                file: primary.2.clone(),
                line: primary.3.start_line,
                detail: format!("enum {}::{}", primary.0, primary.1),
            },
        ];
        evidence.extend(registry_evidence.iter().cloned());
        let arm_count = spans.values().map(|v| v.len()).sum::<usize>();
        evidence.push(Evidence {
            kind: EvidenceKind::Reference,
            file: primary.2.clone(),
            line: 0,
            detail: format!(
                "variant-веток отключено: {arm_count}, узлов кластера: {}",
                cluster.len()
            ),
        });
        result.candidates.push(Candidate {
            id: format!("registry_liveness:{}::{}@{}", primary.0, primary.1, primary.2),
            confidence: Confidence::PolicyDisabled,
            kind: CandidateKind::RegistryLiveness,
            label: format!("{} (ключ хоста {:?})", linked_names.join(" + "), dk.raw),
            reason: format!(
                "хост скрывает {:?} ({}:{} {}); кластер {}: {} строк prod, {} файлов целиком",
                dk.raw,
                dk.root,
                dk.file,
                dk.const_name,
                linked_names.join("+"),
                stats.lines.exclusive_prod,
                stats.dead_files.len()
            ),
            lines: stats.lines,
            pct_of_prod: 0.0,
            exclusive_files: stats.dead_files.clone(),
            freed_deps: stats.freed_deps,
            risk: Risk {
                level: RiskLevel::Medium,
                shared_count: stats.shared_lines,
                ..Risk::default()
            },
            evidence,
            ..Candidate::default()
        });
    }
}

/// Спаны variant-веток (then/else у `if`-условий и тела match-arms), относящиеся
/// к варианту `variant` enum'а `enum_name`. Для 2-вариантного enum учитывается
/// и отрицание/ветка «остатка» (`if !id.is_native_gateway() { node-код }`).
fn variant_disabled_spans(
    root: &RootData,
    enum_name: &str,
    variant: &str,
) -> BTreeMap<String, Vec<(u32, u32)>> {
    let mut spans: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
    let enum_variants: Vec<String> = root
        .facts
        .values()
        .filter_map(|f| f.rust.as_ref())
        .flat_map(|r| r.enums.iter())
        .find(|e| e.name == enum_name)
        .map(|e| e.variants.clone())
        .unwrap_or_default();
    let variant_norm = norm_key(variant);
    let other_variants: Vec<String> = enum_variants
        .iter()
        .filter(|v| v.as_str() != variant)
        .map(|v| norm_key(v))
        .collect();
    let two_variant = enum_variants.len() == 2;

    let mut push = |span: &Span| {
        spans
            .entry(span.file.clone())
            .or_default()
            .push((span.start_line, span.end_line));
    };

    for (rel, file_facts) in &root.facts {
        let Some(rust) = &file_facts.rust else { continue };
        // (a) if-условия.
        for cond in &rust.conds {
            let text_norm = norm_key(&cond.cond);
            let negated = cond.cond.starts_with("not ");
            if text_norm.contains(&variant_norm) {
                // Условие прямо проверяет вариант: negated → ветка else.
                if negated {
                    if let Some(span) = &cond.else_span {
                        push(span);
                    }
                } else {
                    push(&cond.then_span);
                }
            } else if two_variant
                && other_variants.iter().any(|o| text_norm.contains(o.as_str()))
            {
                // Условие проверяет ДРУГОЙ вариант (2-вариантный enum):
                // `if is_native_gateway { .. } else { NODE }` → else;
                // `if !is_native_gateway { NODE }` → then.
                if negated {
                    push(&cond.then_span);
                } else if let Some(span) = &cond.else_span {
                    push(span);
                }
            }
        }
        // (b) match-arms: все не-wildcard альтернативы — этот вариант.
        for arm in &rust.match_arms {
            if arm.alternatives.is_empty() || arm.alternatives.iter().any(|a| a.wildcard) {
                continue;
            }
            let all_variant = arm.alternatives.iter().all(|alt| {
                alt.path
                    .as_deref()
                    .and_then(|p| p.rsplit("::").next())
                    .map(|last| norm_key(last) == variant_norm)
                    .unwrap_or(false)
            });
            if all_variant {
                push(&arm.span);
            }
        }
        let _ = rel;
    }
    for list in spans.values_mut() {
        list.sort();
        list.dedup();
    }
    spans
}

// ---------------------------------------------------------------------------
// Cross-repo ссылки
// ---------------------------------------------------------------------------

struct CrossRef {
    target_id: String,
    root: String,
    file: String,
    line: u32,
    detail: String,
}

#[derive(Default)]
struct CrossRefs {
    refs: Vec<CrossRef>,
}

fn collect_cross_refs(target: &RootData, related: &[RootData]) -> CrossRefs {
    let mut out = CrossRefs::default();
    if related.is_empty() {
        return out;
    }
    let resolver = TargetResolver::new(&target.facts, &target.index.manifests);
    // Плагин-имена target'а (для invoke("plugin:<name>|cmd") из related TS).
    let mut plugin_names: BTreeSet<String> = BTreeSet::new();
    for npm in &target.index.npm {
        if let Some(name) = &npm.name {
            let short = name.rsplit('/').next().unwrap_or(name);
            let short = short
                .strip_prefix("plugin-")
                .or_else(|| short.strip_prefix("tauri-plugin-"))
                .unwrap_or(short);
            plugin_names.insert(short.to_string());
        }
    }
    let command_ids: BTreeMap<String, Vec<String>> = {
        let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (rel, file_facts) in &target.facts {
            let Some(rust) = &file_facts.rust else { continue };
            for f in &rust.fns {
                if f.attrs.iter().any(|a| a == "command") {
                    map.entry(f.name.clone())
                        .or_default()
                        .push(format!("{rel}::{}", f.name));
                }
            }
        }
        map
    };

    for (i, rel_root) in related.iter().enumerate() {
        let label = format!("related[{i}]");
        for (rel, file_facts) in &rel_root.facts {
            if let Some(rust) = &file_facts.rust {
                for r in &rust.refs {
                    let first = r.path.split("::").next().unwrap_or("");
                    if !resolver.knows_crate(first) {
                        continue;
                    }
                    if let Some(id) = resolver.resolve_ref(&r.path, &r.name) {
                        out.refs.push(CrossRef {
                            target_id: id,
                            root: label.clone(),
                            file: rel.clone(),
                            line: r.span.start_line,
                            detail: format!("Rust ref {}", r.path),
                        });
                    }
                }
            }
            if let Some(ts) = &file_facts.ts {
                // TS-импорт пакета target'а → точки входа npm-манифеста.
                for import in &ts.imports {
                    if !import.used || import.is_type {
                        continue;
                    }
                    let module = import.module.as_str();
                    let pkg = module.split('/').next().unwrap_or(module);
                    let full = if module.starts_with('@') {
                        let mut it = module.splitn(3, '/');
                        match (it.next(), it.next()) {
                            (Some(scope), Some(name)) => format!("{scope}/{name}"),
                            _ => module.to_string(),
                        }
                    } else {
                        pkg.to_string()
                    };
                    if let Some(npm) = target.index.npm.iter().find(|m| m.name.as_deref() == Some(full.as_str())) {
                        let dir = dir_of(&npm.rel_path);
                        for entry in &npm.entry_points {
                            let target_rel = join_rel(&dir, entry);
                            if target.facts.contains_key(&target_rel) {
                                out.refs.push(CrossRef {
                                    target_id: target_rel.clone(),
                                    root: label.clone(),
                                    file: rel.clone(),
                                    line: import.span.start_line,
                                    detail: format!("TS import {full}"),
                                });
                            }
                        }
                    }
                }
                // invoke("plugin:<name>|cmd") из related TS.
                for inv in &ts.invokes {
                    let Some(plugin) = &inv.plugin else { continue };
                    if !plugin_names.contains(plugin) {
                        continue;
                    }
                    if let Some(ids) = command_ids.get(&inv.command) {
                        for id in ids {
                            out.refs.push(CrossRef {
                                target_id: id.clone(),
                                root: label.clone(),
                                file: rel.clone(),
                                line: inv.span.start_line,
                                detail: format!("TS invoke plugin:{plugin}|{}", inv.command),
                            });
                        }
                    }
                }
            }
        }
    }
    out.refs.sort_by(|a, b| (&a.target_id, &a.root, &a.file, a.line).cmp(&(&b.target_id, &b.root, &b.file, b.line)));
    out.refs.dedup_by(|a, b| a.target_id == b.target_id && a.root == b.root && a.file == b.file && a.line == b.line);
    out
}

// ---------------------------------------------------------------------------
// Test-only кластеры (Tier 3 «Т»)
// ---------------------------------------------------------------------------

fn discover_test_only(
    root: &RootData,
    stats_cache: &DeadStatsCache,
    test_targets: &BTreeSet<String>,
    effective_alive: &BTreeSet<String>,
    covered_nodes: &BTreeSet<String>,
    result: &mut DiscoveryResult,
) {
    let graph = &root.graph;
    if test_targets.is_empty() {
        return;
    }
    let mut by_file: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for node in graph.nodes.values() {
        if node.kind == NodeKind::TsFile || node.kind == NodeKind::TsDef {
            continue;
        }
        if !test_targets.contains(&node.id) {
            continue;
        }
        if effective_alive.contains(&node.id) || covered_nodes.contains(&node.id) {
            continue;
        }
        if !is_prod_node(graph, &root.index.files, &node.id) {
            continue;
        }
        by_file
            .entry(node.rel.clone())
            .or_default()
            .insert(node.id.clone());
    }
    for (rel, ids) in by_file {
        let stats = stats_cache.stats(graph, &ids, effective_alive);
        result.candidates.push(Candidate {
            id: format!("test_only_cluster:{rel}@{rel}"),
            confidence: Confidence::TestOnly,
            kind: CandidateKind::TestOnlyCluster,
            label: format!("только для тестов: {rel}"),
            reason: format!(
                "{} символов не достижимы из prod, но упоминаются в тестах; {} строк prod",
                ids.len(),
                stats.lines.exclusive_prod
            ),
            lines: stats.lines,
            pct_of_prod: 0.0,
            exclusive_files: vec![rel.clone()],
            freed_deps: stats.freed_deps,
            risk: Risk { level: RiskLevel::Low, ..Risk::default() },
            evidence: vec![Evidence {
                kind: EvidenceKind::TestReference,
                file: rel.clone(),
                line: 0,
                detail: format!("{} символов упомянуты в тестовом коде", ids.len()),
            }],
            ..Candidate::default()
        });
    }
}

// ---------------------------------------------------------------------------
// owner_retired (Р)
// ---------------------------------------------------------------------------

fn discover_owner_retired(root: &RootData, scope: &Scope, result: &mut DiscoveryResult) {
    for anchor in &scope.retired {
        let Some(summary) = root.index.files.get(&anchor.path) else {
            result.unresolved_targets.push(UnresolvedTarget {
                anchor: format!("retired:{}", anchor.path),
                reason: "файл retired-якоря не найден в индексе".into(),
            });
            continue;
        };
        let facts = root.facts.get(&anchor.path);
        let mut matched: Vec<(String, Span)> = Vec::new();
        if let Some(symbol) = &anchor.symbol {
            let sym = symbol.as_str();
            let short = sym.rsplit("::").next().unwrap_or(sym);
            if let Some(file_facts) = facts {
                if let Some(rust) = &file_facts.rust {
                    for f in &rust.fns {
                        let qualified = match &f.in_impl {
                            Some(ty) => format!("{ty}::{}", f.name),
                            None => f.name.clone(),
                        };
                        if f.name == short || qualified == sym || sym.ends_with(&format!("::{}", f.name)) {
                            matched.push((f.name.clone(), f.span.clone()));
                        }
                    }
                    for c in &rust.consts {
                        if c.name == short || sym.ends_with(&format!("::{}", c.name)) {
                            matched.push((c.name.clone(), c.span.clone()));
                        }
                    }
                    for e in &rust.enums {
                        if e.name == short {
                            matched.push((e.name.clone(), e.span.clone()));
                        }
                    }
                }
            }
        } else if let Some(needle) = &anchor.contains {
            if let Ok(text) = std::fs::read_to_string(root.index.root.join(&anchor.path)) {
                for (idx, line) in text.lines().enumerate() {
                    if !line.contains(needle.as_str()) {
                        continue;
                    }
                    let line_no = idx as u32 + 1;
                    let span = facts
                        .and_then(|f| f.rust.as_ref())
                        .and_then(|r| {
                            r.fns
                                .iter()
                                .find(|f| {
                                    f.span.start_line <= line_no && line_no <= f.span.end_line
                                })
                                .map(|f| f.span.clone())
                        })
                        .unwrap_or_else(|| Span::new(anchor.path.clone(), line_no, line_no));
                    matched.push((needle.clone(), span));
                }
            }
        }
        if matched.is_empty() {
            result.unresolved_targets.push(UnresolvedTarget {
                anchor: format!(
                    "retired:{}:{}",
                    anchor.path,
                    anchor
                        .symbol
                        .clone()
                        .or_else(|| anchor.contains.clone())
                        .unwrap_or_default()
                ),
                reason: "retired-якорь не сматчил ни один символ".into(),
            });
            continue;
        }
        let spans: Vec<Span> = matched.iter().map(|(_, s)| s.clone()).collect();
        let lines_count: u64 = spans
            .iter()
            .map(|s| (s.end_line + 1).saturating_sub(s.start_line) as u64)
            .sum();
        result.candidates.push(Candidate {
            id: format!(
                "owner_retired:{}@{}",
                anchor
                    .symbol
                    .clone()
                    .or_else(|| anchor.contains.clone())
                    .unwrap_or_else(|| anchor.path.clone()),
                anchor.path
            ),
            confidence: Confidence::OwnerRetired,
            kind: CandidateKind::OwnerRetired,
            label: format!("retired владельцем: {} ({})", anchor.path, anchor.symbol.clone().or_else(|| anchor.contains.clone()).unwrap_or_default()),
            reason: format!("{} (since {})", anchor.reason, anchor.since),
            lines: LineStats {
                exclusive_prod: lines_count,
                exclusive_prod_sloc: lines_count,
                ..LineStats::default()
            },
            pct_of_prod: 0.0,
            exclusive_files: vec![anchor.path.clone()],
            exclusive_spans: spans,
            risk: Risk { level: RiskLevel::Medium, ..Risk::default() },
            evidence: vec![Evidence {
                kind: EvidenceKind::Config,
                file: anchor.path.clone(),
                line: 0,
                detail: format!("scope.retired since {}", anchor.since),
            }],
            ..Candidate::default()
        });
        let _ = summary;
    }
}

// ---------------------------------------------------------------------------
// keep
// ---------------------------------------------------------------------------

fn match_keep(
    candidates: &mut [Candidate],
    scope: &Scope,
    root: &std::path::Path,
    facts: &BTreeMap<String, FileFacts>,
) -> Vec<UnresolvedTarget> {
    let mut stale = Vec::new();
    for anchor in &scope.keep {
        let mut hits = 0usize;
        let file_text: Option<String> = if anchor.symbol.is_none() {
            std::fs::read_to_string(root.join(&anchor.path)).ok()
        } else {
            None
        };
        for cand in candidates.iter_mut() {
            let path_hit = cand.exclusive_files.iter().any(|f| f == &anchor.path)
                || cand.label.contains(&anchor.path)
                || cand.id.contains(&anchor.path);
            if !path_hit {
                continue;
            }
            let selector_hit = if let Some(symbol) = &anchor.symbol {
                let short = symbol.rsplit("::").next().unwrap_or(symbol);
                cand.label.contains(short) || cand.id.contains(short)
            } else if let Some(needle) = &anchor.contains {
                file_text
                    .as_deref()
                    .map(|t| t.contains(needle.as_str()))
                    .unwrap_or(false)
                    || cand.label.contains(needle.as_str())
            } else {
                false
            };
            if selector_hit {
                hits += 1;
                let key = format!("{}:{}", anchor.path, anchor.symbol.clone().or_else(|| anchor.contains.clone()).unwrap_or_default());
                if !cand.keep_hits.contains(&key) {
                    cand.keep_hits.push(key);
                }
                cand.risk.has_pub_api = cand.risk.has_pub_api || false;
            }
        }
        // Якорь, который матчит файл по symbol/contains, но не попал в кандидаты, —
        // проверяем, существует ли символ/подстрока вообще (stale_keep).
        if hits == 0 {
            let exists = if let Some(symbol) = &anchor.symbol {
                let short = symbol.rsplit("::").next().unwrap_or(symbol);
                facts.get(&anchor.path).and_then(|f| f.rust.as_ref()).is_some_and(|r| {
                    r.fns.iter().any(|f| f.name == short)
                        || r.consts.iter().any(|c| c.name == short)
                        || r.enums.iter().any(|e| e.name == short)
                        || r.structs.iter().any(|s| s.name == short)
                })
            } else if let Some(needle) = &anchor.contains {
                file_text
                    .as_deref()
                    .map(|t| t.contains(needle.as_str()))
                    .unwrap_or(false)
            } else {
                false
            };
            if !exists {
                stale.push(UnresolvedTarget {
                    anchor: format!(
                        "keep:{}:{}",
                        anchor.path,
                        anchor.symbol.clone().or_else(|| anchor.contains.clone()).unwrap_or_default()
                    ),
                    reason: "якорь keep больше ничего не матчит (stale_keep)".into(),
                });
            }
        }
    }
    stale
}

// ---------------------------------------------------------------------------
// Утилиты
// ---------------------------------------------------------------------------

/// Кандидаты считаются только по first-party боевому коду: generated/test/docs
/// (в т.ч. вендоренные копии) не доказывают и не создают находок.
fn is_prod_node(graph: &Graph, files: &BTreeMap<String, FileSummary>, id: &str) -> bool {
    graph
        .nodes
        .get(id)
        .and_then(|n| files.get(&n.rel))
        .map(|f| f.class == FileClass::Prod)
        .unwrap_or(false)
}

fn dir_of(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
}

fn crate_dir_contains(rel: &str, dir: &str) -> bool {
    dir.is_empty() || rel.starts_with(&format!("{dir}/"))
}

/// Файлы, объявленные как `#[cfg(test)] mod name;` (или с `#[path]`): тест-модули,
/// чьи исходники индексируются как Prod, но достижимы только из тестового кода.
fn cfg_test_module_files(facts: &BTreeMap<String, FileFacts>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (rel, file_facts) in facts {
        let Some(rust) = &file_facts.rust else { continue };
        let dir = dir_of(rel);
        for m in &rust.mods {
            if m.inline || !m.cfg.iter().any(|c| c == "test") {
                continue;
            }
            if let Some(path) = &m.path_attr {
                out.insert(join_rel(&dir, path));
            } else {
                out.insert(join_rel(&dir, &format!("{}.rs", m.name)));
                out.insert(join_rel(&dir, &format!("{}/mod.rs", m.name)));
            }
        }
    }
    out
}

fn join_rel(dir: &str, path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.strip_prefix("./").unwrap_or(&path);
    if dir.is_empty() {
        path.to_string()
    } else {
        format!("{dir}/{path}")
    }
}

/// Файлы-таргеты Cargo (`[lib]`/`[[bin]]`/`[[test]]`) в rel-путях репо.
fn crate_root_files(manifests: &[crate::config_parse::CargoManifest]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for m in manifests {
        let dir = dir_of(&m.rel_path);
        if let Some(lib) = &m.lib {
            out.insert(join_rel(&dir, &lib.path));
        }
        for t in m.bins.iter().chain(m.tests.iter()) {
            out.insert(join_rel(&dir, &t.path));
        }
    }
    out
}

fn crate_has_lib<'a>(
    facts: &BTreeMap<String, FileFacts>,
    manifests: &[crate::config_parse::CargoManifest],
    files: impl IntoIterator<Item = &'a String>,
) -> bool {
    let _ = facts;
    files.into_iter().any(|rel| {
        manifests.iter().any(|m| {
            let dir = dir_of(&m.rel_path);
            m.lib.is_some() && crate_dir_contains(rel, &dir)
        })
    })
}

fn is_command_node(node: &crate::graph::Node, facts: &BTreeMap<String, FileFacts>) -> bool {
    let Some(rust) = facts.get(&node.rel).and_then(|f| f.rust.as_ref()) else {
        return false;
    };
    rust.fns.iter().any(|f| {
        f.name == node.name
            && f.in_impl.is_none()
            && f.attrs.iter().any(|a| a == "command")
            && (f.span.start_line == node.span.start_line
                || (f.span.start_line <= node.span.start_line && node.span.end_line <= f.span.end_line))
    })
}
