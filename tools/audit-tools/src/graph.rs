//! Граф символов и живость (ТЗ v2.1 §4.3.3):
//! petgraph DiGraph, strong|weak рёбра, roots (generate_handler!/build.rs/entry points),
//! Tarjan SCC (мёртвые циклы-острова), what-if симуляция удаления с учётом строк/зависимостей.
//!
//! Принцип честности: weak-рёбра (методы, макросы) считаются потребителями для живости
//! (консервативно, без ложных удалений), но помечаются `weak_only` — этап 4 капнет
//! такие кандидаты до advisory.

use crate::config_parse::{CargoManifest, NpmManifest};
use crate::index::{FileClass, FileSummary};
use crate::ir::*;
use crate::lines;
use crate::model::{Cycle, LineStats, Span, UnresolvedTarget};
use crate::ts_resolve::{resolve, Resolution, ResolveCtx};
use petgraph::algo::tarjan_scc;
use petgraph::graph::{DiGraph, NodeIndex};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Fn,
    Method,
    Const,
    Enum,
    Struct,
    Trait,
    TsDef,
    TsFile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    pub rel: String,
    pub name: String,
    pub kind: NodeKind,
    pub span: Span,
    pub exported: bool,
    pub stub: Option<StubKind>,
    pub non_exhaustive: bool,
    pub variants: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeKind {
    Strong,
    Weak,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub to: String,
    pub kind: EdgeKind,
    /// Строка места вызова в файле-источнике (0 — рёбра уровня файла/типа).
    /// Нужна M13: рёбра из variant-веток (`if !id.is_native_gateway()`) отключаемы.
    pub line: u32,
}

#[derive(Debug, Default)]
pub struct Graph {
    pub nodes: BTreeMap<String, Node>,
    pub edges: BTreeMap<String, Vec<Edge>>,
    pub roots: BTreeSet<String>,
    /// Достижимо по strong-рёбрам (доказанная живость).
    pub strong_alive: BTreeSet<String>,
    /// Достижимо по любым рёбрам (консервативная живость).
    pub alive: BTreeSet<String>,
    pub cycles: Vec<Cycle>,
    pub dead_islands: Vec<Vec<String>>,
    pub unresolved_targets: Vec<UnresolvedTarget>,
    pub warnings: Vec<String>,
}

impl Graph {
    /// Кандидат жив только по weak-рёбрам (или мёртв) — доказательство живости не strong.
    pub fn weak_only(&self, id: &str) -> bool {
        self.alive.contains(id) && !self.strong_alive.contains(id)
    }

    fn add_edge(&mut self, from: &str, to: &str, kind: EdgeKind) {
        self.add_edge_at(from, to, kind, 0);
    }

    fn add_edge_at(&mut self, from: &str, to: &str, kind: EdgeKind, line: u32) {
        if from == to || !self.nodes.contains_key(from) || !self.nodes.contains_key(to) {
            return;
        }
        let list = self.edges.entry(from.to_string()).or_default();
        let edge = Edge {
            to: to.to_string(),
            kind,
            line,
        };
        if !list.contains(&edge) {
            list.push(edge);
        }
    }
}

pub struct GraphInput<'a> {
    pub facts: &'a BTreeMap<String, FileFacts>,
    pub ctx: &'a ResolveCtx,
    pub manifests: &'a [CargoManifest],
    pub npm: &'a [NpmManifest],
    pub index_files: &'a BTreeMap<String, FileSummary>,
    pub build_commands: &'a BTreeMap<String, Vec<String>>,
}

pub fn build_graph(input: &GraphInput) -> Graph {
    let mut graph = Graph::default();
    let rt = RustCtx::new(input.facts, input.manifests);

    // 1. Узлы.
    for (rel, file_facts) in input.facts {
        if let Some(rust) = &file_facts.rust {
            for f in rust.fns.iter().filter(|f| !f.is_test) {
                let id = match &f.in_impl {
                    Some(ty) => format!("{rel}::{ty}::{}", f.name),
                    None => format!("{rel}::{}", f.name),
                };
                insert_node(
                    &mut graph,
                    Node {
                        id,
                        rel: rel.clone(),
                        name: f.name.clone(),
                        kind: if f.in_impl.is_some() { NodeKind::Method } else { NodeKind::Fn },
                        span: f.span.clone(),
                        exported: f.is_pub,
                        stub: f.stub,
                        non_exhaustive: false,
                        variants: Vec::new(),
                    },
                );
            }
            for c in rust.consts.iter().filter(|c| !c.cfg.iter().any(|x| x == "test")) {
                insert_node(
                    &mut graph,
                    Node {
                        id: format!("{rel}::{}", c.name),
                        rel: rel.clone(),
                        name: c.name.clone(),
                        kind: NodeKind::Const,
                        span: c.span.clone(),
                        exported: c.is_pub,
                        stub: None,
                        non_exhaustive: false,
                        variants: Vec::new(),
                    },
                );
            }
            for e in rust.enums.iter().filter(|e| !e.cfg.iter().any(|x| x == "test")) {
                insert_node(
                    &mut graph,
                    Node {
                        id: format!("{rel}::{}", e.name),
                        rel: rel.clone(),
                        name: e.name.clone(),
                        kind: NodeKind::Enum,
                        span: e.span.clone(),
                        exported: e.is_pub,
                        stub: None,
                        non_exhaustive: e.non_exhaustive,
                        variants: e.variants.clone(),
                    },
                );
            }
            for s in rust.structs.iter().filter(|s| !s.cfg.iter().any(|x| x == "test")) {
                insert_node(
                    &mut graph,
                    Node {
                        id: format!("{rel}::{}", s.name),
                        rel: rel.clone(),
                        name: s.name.clone(),
                        kind: NodeKind::Struct,
                        span: s.span.clone(),
                        exported: s.is_pub,
                        stub: None,
                        non_exhaustive: false,
                        variants: Vec::new(),
                    },
                );
            }
            for t in rust.traits.iter().filter(|t| !t.cfg.iter().any(|x| x == "test")) {
                insert_node(
                    &mut graph,
                    Node {
                        id: format!("{rel}::{}", t.name),
                        rel: rel.clone(),
                        name: t.name.clone(),
                        kind: NodeKind::Trait,
                        span: t.span.clone(),
                        exported: t.is_pub,
                        stub: None,
                        non_exhaustive: false,
                        variants: Vec::new(),
                    },
                );
            }
        }
        if let Some(ts) = &file_facts.ts {
            let last_line = input
                .index_files
                .get(rel)
                .map(|f| f.lines.physical as u32)
                .unwrap_or(1)
                .max(1);
            graph.nodes.insert(
                rel.clone(),
                Node {
                    id: rel.clone(),
                    rel: rel.clone(),
                    name: rel.clone(),
                    kind: NodeKind::TsFile,
                    span: Span::new(rel.clone(), 1, last_line),
                    exported: true,
                    stub: None,
                    non_exhaustive: false,
                    variants: Vec::new(),
                },
            );
            for def in &ts.defs {
                let id = format!("{rel}::{}", def.name);
                if graph.nodes.contains_key(&id) {
                    continue;
                }
                graph.nodes.insert(
                    id.clone(),
                    Node {
                        id,
                        rel: rel.clone(),
                        name: def.name.clone(),
                        kind: NodeKind::TsDef,
                        span: def.span.clone(),
                        exported: def.exported,
                        stub: None,
                        non_exhaustive: false,
                        variants: Vec::new(),
                    },
                );
            }
        }
    }

    // 2. Roots: зарегистрированные команды (generate_handler!/build.rs), fn main, TS entry points.
    let mut commands: BTreeSet<String> = BTreeSet::new();
    for file_facts in input.facts.values() {
        if let Some(rust) = &file_facts.rust {
            commands.extend(rust.handler_commands.iter().cloned());
        }
    }
    for list in input.build_commands.values() {
        commands.extend(list.iter().cloned());
    }
    for command in &commands {
        for id in rt.ids_for(command) {
            if rt.fn_has_attr(id, "command") && graph.nodes.contains_key(id) {
                graph.roots.insert(id.clone());
            }
        }
    }
    for manifest in input.manifests {
        let dir = dir_of(&manifest.rel_path);
        for bin in &manifest.bins {
            let rel = join_rel(&dir, &bin.path);
            let id = format!("{rel}::main");
            if graph.nodes.contains_key(&id) {
                graph.roots.insert(id);
            }
        }
    }
    for manifest in input.npm {
        let dir = dir_of(&manifest.rel_path);
        for entry in &manifest.entry_points {
            // `main: dist-js/index.js` — сгенерированный артефакт; живость
            // доказывает его TS-источник (`guest-js/index.ts` по tsconfig).
            let Some(rel) = npm_entry_ts_source(input.facts, &dir, entry) else {
                continue;
            };
            if graph.nodes.contains_key(&rel) {
                graph.roots.insert(rel.clone());
                if let Some(ts) = input.facts[&rel].ts.as_ref() {
                    for def in &ts.defs {
                        let id = format!("{rel}::{}", def.name);
                        if graph.nodes.contains_key(&id) {
                            graph.roots.insert(id);
                        }
                    }
                }
            }
        }
    }

    // 3. Рёбра Rust: refs внутри функций.
    let rust_files: Vec<String> = input
        .facts
        .iter()
        .filter(|(_, f)| f.is_rust())
        .map(|(rel, _)| rel.clone())
        .collect();
    for rel in &rust_files {
        let Some(rust) = input.facts[rel].rust.as_ref() else { continue };
        let external = likely_external(input.manifests, rel);
        for name_ref in &rust.refs {
            let Some(from) = enclosing_fn_id(rust, rel, name_ref) else { continue };
            if let Some((to, kind)) =
                resolve_rust_ref(rel, rust, name_ref, &external, &rust_files, &rt)
            {
                graph.add_edge_at(&from, &to, kind, name_ref.span.start_line);
            }
        }
    }

    // 4. Рёбра TS: def → file, file → импорты/invoke.
    for (rel, file_facts) in input.facts {
        let Some(ts) = &file_facts.ts else { continue };
        for def in &ts.defs {
            let id = format!("{rel}::{}", def.name);
            if graph.nodes.contains_key(&id) {
                graph.add_edge(&id, rel, EdgeKind::Strong);
            }
        }
        for import in &ts.imports {
            if !import.used || import.is_type {
                continue;
            }
            match resolve(input.ctx, rel, &import.module) {
                Resolution::File(target) => match &import.imported {
                    TsImported::Named(name) => {
                        let id = format!("{target}::{name}");
                        if graph.nodes.contains_key(&id) {
                            graph.add_edge(rel, &id, EdgeKind::Strong);
                        } else if graph.nodes.contains_key(&target) {
                            graph.add_edge(rel, &target, EdgeKind::Strong);
                        } else {
                            graph.unresolved_targets.push(UnresolvedTarget {
                                anchor: format!("{rel}:{}", import.span.start_line),
                                reason: format!("импорт {name} из {} не найден", import.module),
                            });
                        }
                    }
                    _ => {
                        if graph.nodes.contains_key(&target) {
                            graph.add_edge(rel, &target, EdgeKind::Strong);
                        }
                    }
                },
                Resolution::WorkspacePackage(pkg) => {
                    if let Some(manifest) =
                        input.npm.iter().find(|m| m.name.as_deref() == Some(pkg.as_str()))
                    {
                        let dir = dir_of(&manifest.rel_path);
                        for entry in &manifest.entry_points {
                            if let Some(target) = npm_entry_ts_source(input.facts, &dir, entry) {
                                if graph.nodes.contains_key(&target) {
                                    graph.add_edge(rel, &target, EdgeKind::Strong);
                                }
                            }
                        }
                    }
                }
                Resolution::External(_) => {}
                Resolution::Unresolved(spec) => graph.unresolved_targets.push(UnresolvedTarget {
                    anchor: format!("{rel}:{}", import.span.start_line),
                    reason: format!("импорт {spec} не резолвится"),
                }),
            }
        }
        for invoke in &ts.invokes {
            let candidates: Vec<String> = rt
                .ids_for(&invoke.command)
                .iter()
                .filter(|id| rt.fn_has_attr(id, "command") && graph.nodes.contains_key(*id))
                .cloned()
                .collect();
            if candidates.is_empty() {
                graph.unresolved_targets.push(UnresolvedTarget {
                    anchor: format!("{rel}:{}", invoke.span.start_line),
                    reason: format!("invoke(\"{}\") — команда не найдена", invoke.command),
                });
                } else {
                    for id in candidates {
                        graph.add_edge_at(rel, &id, EdgeKind::Strong, invoke.span.start_line);
                    }
                }
        }
    }

    // 5. Живость: BFS по strong и по всем рёбрам.
    graph.strong_alive = bfs(&graph, &graph.roots, true);
    graph.alive = bfs(&graph, &graph.roots, false);

    // 6. Tarjan SCC: циклы и мёртвые острова.
    let mut index: BTreeMap<&str, NodeIndex> = BTreeMap::new();
    let mut digraph: DiGraph<&str, ()> = DiGraph::new();
    for id in graph.nodes.keys() {
        let idx = digraph.add_node(id.as_str());
        index.insert(id.as_str(), idx);
    }
    for (from, edges) in &graph.edges {
        let Some(&from_idx) = index.get(from.as_str()) else { continue };
        for edge in edges {
            if let Some(&to_idx) = index.get(edge.to.as_str()) {
                digraph.add_edge(from_idx, to_idx, ());
            }
        }
    }
    for component in tarjan_scc(&digraph) {
        if component.len() < 2 {
            continue;
        }
        let mut names: Vec<String> = component
            .iter()
            .map(|&idx| digraph[idx].to_string())
            .collect();
        names.sort();
        if names.iter().all(|id| !graph.alive.contains(id)) {
            graph.dead_islands.push(names.clone());
        }
        graph.cycles.push(Cycle { nodes: names });
    }
    graph.cycles.sort_by(|a, b| a.nodes.cmp(&b.nodes));
    graph.dead_islands.sort();

    graph
        .unresolved_targets
        .sort_by(|a, b| (&a.anchor, &a.reason).cmp(&(&b.anchor, &b.reason)));
    graph.unresolved_targets.dedup();
    graph
}

fn insert_node(graph: &mut Graph, node: Node) {
    if let Some(existing) = graph.nodes.get_mut(&node.id) {
        // Два cfg-варианта одной fn: сливаем в один узел; stub остаётся, только если у ВСЕХ.
        if node.stub.is_none() {
            existing.stub = None;
        }
        if node.span.start_line < existing.span.start_line {
            existing.span = node.span;
        }
        existing.non_exhaustive |= node.non_exhaustive;
        if existing.variants.is_empty() {
            existing.variants = node.variants;
        }
    } else {
        graph.nodes.insert(node.id.clone(), node);
    }
}

fn bfs(graph: &Graph, roots: &BTreeSet<String>, strong_only: bool) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut queue: VecDeque<String> = roots.iter().cloned().collect();
    while let Some(id) = queue.pop_front() {
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(edges) = graph.edges.get(&id) {
            for edge in edges {
                if strong_only && edge.kind != EdgeKind::Strong {
                    continue;
                }
                if !seen.contains(&edge.to) {
                    queue.push_back(edge.to.clone());
                }
            }
        }
    }
    seen
}

/// Живость с отключёнными variant-ветками (M13): рёбра, чья строка вызова попадает
/// в `disabled`-спаны файла-источника, живость не проводят («что останется, если
/// записи реестра не существует»). Рёбра без строки (0) не отключаются.
pub fn alive_without_spans(
    graph: &Graph,
    extra_roots: &BTreeSet<String>,
    disabled: &BTreeMap<String, Vec<(u32, u32)>>,
) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut queue: VecDeque<String> = graph
        .roots
        .iter()
        .chain(extra_roots.iter())
        .cloned()
        .collect();
    while let Some(id) = queue.pop_front() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let rel = graph.nodes.get(&id).map(|n| n.rel.as_str()).unwrap_or("");
        let spans = disabled.get(rel);
        if let Some(edges) = graph.edges.get(&id) {
            for edge in edges {
                let disabled_edge = edge.line != 0
                    && spans.is_some_and(|list| {
                        list.iter().any(|&(s, e)| edge.line >= s && edge.line <= e)
                    });
                if disabled_edge || seen.contains(&edge.to) {
                    continue;
                }
                queue.push_back(edge.to.clone());
            }
        }
    }
    seen
}

/// Достижимость от произвольных seed-узлов по всем рёбрам графа (кросс-репо живость).
pub fn reachable_from(graph: &Graph, seeds: &BTreeSet<String>) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut queue: VecDeque<String> = seeds.iter().cloned().collect();
    while let Some(id) = queue.pop_front() {
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(edges) = graph.edges.get(&id) {
            for edge in edges {
                if !seen.contains(&edge.to) {
                    queue.push_back(edge.to.clone());
                }
            }
        }
    }
    seen
}

/// Кросс-репозиторный резолв: квалифицированная ссылка из related root на крейт
/// target'а (`plugin_cloud_routers::router::client::chat_completion_stream`,
/// `cloud_routers_core::store::load`) → узел target-графа. Голое имя не считается
/// доказательством (ТЗ §0.11). Ищем модульный файл в скоупе крейта по lib-пути.
pub struct TargetResolver {
    rt: RustCtx,
    rust_files: Vec<String>,
    /// имя крейта → (каталог крейта, rel lib-файла)
    crate_of: BTreeMap<String, (String, String)>,
}

impl TargetResolver {
    pub fn new(facts: &BTreeMap<String, FileFacts>, manifests: &[CargoManifest]) -> Self {
        let crate_dirs = manifest_dirs(manifests);
        let mut crate_of = BTreeMap::new();
        for manifest in manifests {
            let Some(lib) = &manifest.lib else { continue };
            let dir = dir_of(&manifest.rel_path);
            let lib_rel = join_rel(&dir, &lib.path);
            let scope = crate_prefix(&lib_rel, &crate_dirs);
            if let Some(name) = &manifest.crate_name {
                crate_of.insert(name.clone(), (scope.clone(), lib_rel.clone()));
            }
            crate_of.insert(lib.name.replace('-', "_"), (scope, lib_rel));
        }
        let rust_files: Vec<String> = facts
            .iter()
            .filter(|(_, f)| f.is_rust())
            .map(|(rel, _)| rel.clone())
            .collect();
        Self {
            rt: RustCtx::new(facts, manifests),
            rust_files,
            crate_of,
        }
    }

    pub fn knows_crate(&self, name: &str) -> bool {
        self.crate_of.contains_key(name)
    }

    /// `path` начинается с имени крейта target'а; `name` — последний сегмент.
    pub fn resolve_ref(&self, path: &str, name: &str) -> Option<String> {
        let segs: Vec<&str> = path.split("::").filter(|s| !s.is_empty()).collect();
        if segs.len() < 2 {
            return None;
        }
        let (scope, lib_rel) = self.crate_of.get(segs[0])?;
        let mut want = module_path(lib_rel);
        want.extend(segs[1..segs.len() - 1].iter().map(|s| s.to_string()));
        let mut hits: Vec<String> = self
            .rust_files
            .iter()
            .filter(|f| {
                crate_prefix(f, &self.rt.crate_dirs) == *scope && module_path(f) == want
            })
            .cloned()
            .collect();
        hits.sort();
        hits.dedup();
        if hits.len() != 1 {
            return None;
        }
        let target_file = hits.pop()?;
        let id = format!("{target_file}::{name}");
        if self.rt.contains(&id) {
            return Some(id);
        }
        resolve_reexport(&target_file, name, &self.rust_files, &self.rt)
    }
}

// ---------------------------------------------------------------------------
// Резолв Rust-ссылок
// ---------------------------------------------------------------------------

/// Индекс Rust-символов для быстрых лукапов.
struct RustCtx {
    by_name: BTreeMap<String, Vec<String>>,
    attrs: BTreeMap<String, BTreeSet<String>>,
    /// id'шники enum/struct/trait — цели путей `Type::Variant`/`Type::CONST`.
    type_names: BTreeSet<String>,
    /// Каталоги крейтов (manifest rel_path → dir) — для скоупа резолва.
    crate_dirs: BTreeMap<String, String>,
    /// Имя крейта workspace (lib.name / package) → каталог: путь
    /// `llama_engine_core::engine::x` резолвится в файл ДРУГОГО крейта репо.
    crate_by_name: BTreeMap<String, String>,
    /// use-пути по файлу — для резолва реэкспортов (`pub use cli::run`).
    uses_by_file: BTreeMap<String, Vec<String>>,
    /// (каталог крейта, модульный путь "a::b") → файл; неоднозначные выброшены.
    module_index: BTreeMap<(String, String), String>,
    /// Все id узлов одним множеством: O(1) contains (линейный скан душил resolve).
    ids: std::collections::HashSet<String>,
    /// (каталог крейта, имя метода) → id. Линейный скан methods душил резолв.
    methods_index: BTreeMap<(String, String), String>,
    /// Имя метода → единственный id во всём репо (для кросс-крейтовых `.method()`).
    methods_unique: BTreeMap<String, String>,
}

impl RustCtx {
    fn new(facts: &BTreeMap<String, FileFacts>, manifests: &[CargoManifest]) -> Self {
        let crate_dirs = manifest_dirs(manifests);
        let mut crate_by_name: BTreeMap<String, String> = BTreeMap::new();
        for m in manifests {
            let dir = dir_of(&m.rel_path);
            if let Some(name) = &m.crate_name {
                crate_by_name.insert(name.replace('-', "_"), dir.clone());
            }
            if let Some(pkg) = &m.package {
                crate_by_name.insert(pkg.replace('-', "_"), dir.clone());
            }
            if let Some(lib) = &m.lib {
                crate_by_name.insert(lib.name.replace('-', "_"), dir.clone());
            }
        }
        let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut attrs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut type_names: BTreeSet<String> = BTreeSet::new();
        let mut methods = Vec::new();
        let mut uses_by_file: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (rel, file_facts) in facts {
            let Some(rust) = &file_facts.rust else { continue };
            let crate_dir = crate_prefix(rel, &crate_dirs);
            let uses = uses_by_file.entry(rel.clone()).or_default();
            for u in &rust.uses {
                uses.extend(u.paths.iter().cloned());
            }
            for f in rust.fns.iter().filter(|f| !f.is_test) {
                let id = match &f.in_impl {
                    Some(ty) => format!("{rel}::{ty}::{}", f.name),
                    None => format!("{rel}::{}", f.name),
                };
                if f.in_impl.is_some() {
                    methods.push((id.clone(), crate_dir.clone(), f.name.clone()));
                }
                push_unique(by_name.entry(f.name.clone()).or_default(), &id);
                let entry = attrs.entry(id).or_default();
                for a in &f.attrs {
                    entry.insert(a.clone());
                }
            }
            for c in rust.consts.iter().filter(|c| !c.cfg.iter().any(|x| x == "test")) {
                push_unique(
                    by_name.entry(c.name.clone()).or_default(),
                    &format!("{rel}::{}", c.name),
                );
            }
            for e in rust.enums.iter().filter(|e| !e.cfg.iter().any(|x| x == "test")) {
                let id = format!("{rel}::{}", e.name);
                type_names.insert(id.clone());
                push_unique(by_name.entry(e.name.clone()).or_default(), &id);
            }
            for s in rust.structs.iter().filter(|s| !s.cfg.iter().any(|x| x == "test")) {
                let id = format!("{rel}::{}", s.name);
                type_names.insert(id.clone());
                push_unique(by_name.entry(s.name.clone()).or_default(), &id);
            }
            for t in rust.traits.iter().filter(|t| !t.cfg.iter().any(|x| x == "test")) {
                let id = format!("{rel}::{}", t.name);
                type_names.insert(id.clone());
                push_unique(by_name.entry(t.name.clone()).or_default(), &id);
            }
        }
        let mut module_index: BTreeMap<(String, String), Option<String>> = BTreeMap::new();
        for rel in facts.iter().filter(|(_, f)| f.is_rust()).map(|(rel, _)| rel) {
            let key = (crate_prefix(rel, &crate_dirs), module_path(rel).join("::"));
            match module_index.get_mut(&key) {
                None => {
                    module_index.insert(key, Some(rel.clone()));
                }
                Some(slot) => *slot = None,
            }
        }
        let module_index: BTreeMap<(String, String), String> = module_index
            .into_iter()
            .filter_map(|(k, v)| v.map(|file| (k, file)))
            .collect();
        let ids: std::collections::HashSet<String> = by_name
            .values()
            .flat_map(|v| v.iter().cloned())
            .collect();
        let mut methods_index: BTreeMap<(String, String), String> = BTreeMap::new();
        let mut methods_unique: BTreeMap<String, String> = BTreeMap::new();
        let mut methods_seen: BTreeMap<String, u32> = BTreeMap::new();
        for (id, dir, method) in &methods {
            methods_index
                .entry((dir.clone(), method.clone()))
                .or_insert_with(|| id.clone());
            let count = methods_seen.entry(method.clone()).or_insert(0);
            *count += 1;
            if *count == 1 {
                methods_unique.insert(method.clone(), id.clone());
            } else {
                methods_unique.remove(method);
            }
        }
        Self {
            by_name,
            attrs,
            type_names,
            crate_dirs,
            crate_by_name,
            uses_by_file,
            module_index,
            ids,
            methods_index,
            methods_unique,
        }
    }

    fn crate_prefix(&self, rel: &str) -> String {
        crate_prefix(rel, &self.crate_dirs)
    }

    fn crate_dir_of_name(&self, name: &str) -> Option<&str> {
        self.crate_by_name
            .get(&name.replace('-', "_"))
            .map(String::as_str)
    }

    fn ids_for(&self, name: &str) -> &[String] {
        self.by_name.get(name).map(Vec::as_slice).unwrap_or(&[])
    }

    fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    /// Тип (enum/struct/trait) по имени: сначала свой файл, потом единственный в крейте.
    fn type_id(&self, rel: &str, name: &str) -> Option<String> {
        let same = format!("{rel}::{name}");
        if self.type_names.contains(&same) {
            return Some(same);
        }
        let ids: Vec<&String> = self
            .by_name
            .get(name)
            .map(|ids| ids.iter().filter(|id| self.type_names.contains(*id)).collect())
            .unwrap_or_default();
        if ids.len() == 1 {
            Some(ids[0].clone())
        } else {
            None
        }
    }

    fn fn_has_attr(&self, id: &str, attr: &str) -> bool {
        self.attrs.get(id).is_some_and(|a| a.contains(attr))
    }
}

fn push_unique(list: &mut Vec<String>, id: &str) {
    if !list.iter().any(|x| x == id) {
        list.push(id.to_string());
    }
}

fn enclosing_fn_id(rust: &RustFacts, rel: &str, name_ref: &NameRef) -> Option<String> {
    rust.fns
        .iter()
        .filter(|f| {
            !f.is_test
                && f.span.start_line <= name_ref.span.start_line
                && name_ref.span.end_line <= f.span.end_line
        })
        .min_by_key(|f| f.span.end_line.saturating_sub(f.span.start_line))
        .map(|f| match &f.in_impl {
            Some(ty) => format!("{rel}::{ty}::{}", f.name),
            None => format!("{rel}::{}", f.name),
        })
}

fn likely_external(manifests: &[CargoManifest], rel: &str) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = ["std", "core", "alloc", "crate", "self", "super"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let manifest = manifests
        .iter()
        .filter(|m| rel.starts_with(&dir_prefix(&m.rel_path)))
        .max_by_key(|m| m.rel_path.len());
    if let Some(manifest) = manifest {
        for dep in &manifest.deps {
            names.insert(dep.use_name.clone());
        }
    }
    names
}

fn resolve_rust_ref(
    rel: &str,
    rust: &RustFacts,
    name_ref: &NameRef,
    external: &BTreeSet<String>,
    rust_files: &[String],
    rt: &RustCtx,
) -> Option<(String, EdgeKind)> {
    let name = name_ref.name.as_str();
    if name.is_empty() || is_primitive(name) {
        return None;
    }
    let segs: Vec<&str> = name_ref
        .path
        .split("::")
        .filter(|s| !s.is_empty() && !matches!(*s, "crate" | "self" | "super"))
        .collect();

    // (1) Тот же файл; `Type::method` — метод своего типа.
    if segs.len() == 2 {
        let id = format!("{rel}::{}::{}", segs[0], segs[1]);
        if rt.contains(&id) {
            return Some((id, EdgeKind::Strong));
        }
    }
    if segs.len() <= 1 {
        let id = format!("{rel}::{name}");
        if rt.contains(&id) {
            return Some((id, EdgeKind::Strong));
        }
    }

    // (1b) Путь через тип: `PrivateKind::New`, `router::RouterKind::Desktop`.
    // Тип обязан оживать от конструирования/сопоставления его вариантов.
    if segs.len() >= 2 {
        let type_name = segs[segs.len() - 2];
        if let Some(type_id) = rt.type_id(rel, type_name) {
            // `Type::method` — оживляем сам метод (если узел есть), иначе тип.
            let method_id = format!("{type_id}::{}", segs[segs.len() - 1]);
            if rt.contains(&method_id) {
                return Some((method_id, EdgeKind::Strong));
            }
            return Some((type_id, EdgeKind::Strong));
        }
    }

    // (2) Многосегментный путь через модуль-файл: `commands::get_status`;
    // `installer::deps_present` из `use crate::router::installer`;
    // кросс-крейтовый `llama_engine_core::engine::config::load_config`
    // (крейт workspace, не внешняя зависимость).
    if segs.len() >= 2 {
        if let Some(dir) = rt.crate_dir_of_name(segs[0]) {
            let module: Vec<String> = segs[1..segs.len() - 1]
                .iter()
                .map(|s| s.to_string())
                .collect();
            if let Some(target_file) = find_module_deep(rust_files, rt, dir, &module, 3) {
                let id = format!("{target_file}::{name}");
                if rt.contains(&id) {
                    return Some((id, EdgeKind::Strong));
                }
                if let Some(id) = resolve_reexport(&target_file, name, rust_files, rt) {
                    return Some((id, EdgeKind::Strong));
                }
            }
            return None;
        }
        if external.contains(segs[0]) {
            return None;
        }
        let module: Vec<String> = segs[..segs.len() - 1]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if let Some(target_file) = find_module_deep(rust_files, rt, &rt.crate_prefix(rel), &module, 3) {
            let id = format!("{target_file}::{name}");
            if rt.contains(&id) {
                return Some((id, EdgeKind::Strong));
            }
            // Реэкспорт: `codemap::run` → `pub use cli::run` в codemap/mod.rs.
            if let Some(id) = resolve_reexport(&target_file, name, rust_files, rt) {
                return Some((id, EdgeKind::Strong));
            }
        }
        // `mod`-декларация этого файла: `consult::run` в tools/mod.rs — это
        // `crate::tools::consult::run`; без этого диспетчеры (`Tool::run`)
        // оставляли все подмодули «сиротами».
        if rust.mods.iter().any(|m| m.name == segs[0]) {
            let mut want = module_path(rel);
            want.push(segs[0].to_string());
            want.extend(segs[1..segs.len() - 1].iter().map(|s| s.to_string()));
            if let Some(target_file) =
                find_module_deep(rust_files, rt, &rt.crate_prefix(rel), &want, 3)
            {
                let id = format!("{target_file}::{name}");
                if rt.contains(&id) {
                    return Some((id, EdgeKind::Strong));
                }
                if let Some(id) = resolve_reexport(&target_file, name, rust_files, rt) {
                    return Some((id, EdgeKind::Strong));
                }
            }
        }
        for use_decl in &rust.uses {
            for path in &use_decl.paths {
                if path.rsplit("::").next() != Some(segs[0]) {
                    continue;
                }
                if let Some(target_file) = resolve_use_module(rel, path, rust_files, rt) {
                    let id = format!("{target_file}::{name}");
                    if rt.contains(&id) {
                        return Some((id, EdgeKind::Strong));
                    }
                }
            }
        }
    }

    // (3) Импорт символа через use: `use crate::x::leaf; leaf()`.
    if segs.len() <= 1 {
        for use_decl in &rust.uses {
            for path in &use_decl.paths {
                let Some((module_str, last)) = path.rsplit_once("::") else {
                    continue;
                };
                if last != name {
                    continue;
                }
                if let Some(target_file) = resolve_use_module(rel, module_str, rust_files, rt) {
                    let id = format!("{target_file}::{name}");
                    if rt.contains(&id) {
                        return Some((id, EdgeKind::Strong));
                    }
                    if let Some(id) = resolve_reexport(&target_file, name, rust_files, rt) {
                        return Some((id, EdgeKind::Strong));
                    }
                }
            }
        }
    }

    // (4) Метод-вызов: методы с тем же именем в крейте → weak (консервативно).
    if name_ref.kind == RefKind::Method {
        let crate_dir = rt.crate_prefix(rel);
        if let Some(id) = rt.methods_index.get(&(crate_dir, name.to_string())) {
            return Some((id.clone(), EdgeKind::Weak));
        }
        // Кросс-крейтовый вызов метода (`engine.run_chat_completions()` из
        // фасада в core): имя уникально во всём репо → weak-ребро.
        if let Some(id) = rt.methods_unique.get(name) {
            return Some((id.clone(), EdgeKind::Weak));
        }
    }

    // (5) Макро-ссылки в том же файле: weak.
    if name_ref.kind == RefKind::Macro {
        let id = format!("{rel}::{name}");
        if rt.contains(&id) {
            return Some((id, EdgeKind::Weak));
        }
    }

    None
}

fn is_primitive(name: &str) -> bool {
    matches!(
        name,
        "String"
            | "str"
            | "Vec"
            | "Option"
            | "Result"
            | "Box"
            | "Some"
            | "None"
            | "Ok"
            | "Err"
            | "bool"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "usize"
            | "i32"
            | "i64"
            | "f32"
            | "f64"
            | "char"
            | "format"
            | "println"
            | "vec"
            | "json"
            | "Self"
            | "self"
    )
}

/// Модульный путь файла: `src/lib.rs` → [], `src/commands.rs` → ["commands"],
/// `src/router/config.rs` → ["router","config"].
fn module_path(rel: &str) -> Vec<String> {
    let mut parts: Vec<&str> = rel.split('/').collect();
    if let Some(src_idx) = parts.iter().position(|p| *p == "src") {
        parts = parts[src_idx + 1..].to_vec();
    }
    let last = parts.pop().unwrap_or("");
    let stem = last.strip_suffix(".rs").unwrap_or(last);
    if stem != "lib" && stem != "main" && stem != "mod" && !stem.is_empty() {
        parts.push(stem);
    }
    parts.into_iter().map(str::to_string).collect()
}

/// Точный module_path в скоупе крейта — через предвычисленный индекс (O(log)).
/// Уникальность обязательна (M3): неоднозначные пути выброшены из индекса.
fn find_module_scoped(rt: &RustCtx, scope: &str, want: &[String]) -> Option<String> {
    rt.module_index
        .get(&(scope.to_string(), want.iter().cloned().collect::<Vec<_>>().join("::")))
        .cloned()
}

/// Модуль-файл по пути сегментов с учётом кросс-крейтовых имён workspace и
/// glob-реэкспортов (`pub use llama_engine_core::engine::*`): фасады плагинов
/// ре-экспортят ядро другого крейта, и `crate::engine::gpu_detector` обязан
/// резолвиться в `core/src/engine/gpu_detector.rs`.
fn find_module_deep(
    rust_files: &[String],
    rt: &RustCtx,
    scope: &str,
    want: &[String],
    depth: u8,
) -> Option<String> {
    if let Some(found) = find_module_scoped(rt, scope, want) {
        return Some(found);
    }
    if depth == 0 || want.is_empty() {
        return None;
    }
    // Путь начинается с имени workspace-крейта → резолвим в его скоупе.
    if let Some(dir) = rt.crate_dir_of_name(&want[0]) {
        return find_module_deep(rust_files, rt, dir, &want[1..], depth - 1);
    }
    // Glob-реэкспорт: файл префикса пути разворачивает `pub use X::*`.
    for k in (1..want.len()).rev() {
        let Some(base_file) = find_module_scoped(rt, scope, &want[..k]) else {
            continue;
        };
        let Some(paths) = rt.uses_by_file.get(&base_file) else {
            continue;
        };
        for path in paths {
            let Some(prefix_str) = path.strip_suffix("::*") else {
                continue;
            };
            let glob_segs: Vec<String> = prefix_str
                .split("::")
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            if glob_segs.is_empty() {
                continue;
            }
            let (new_scope, mut new_want) = if let Some(dir) = rt.crate_dir_of_name(&glob_segs[0]) {
                (dir.to_string(), glob_segs[1..].to_vec())
            } else {
                // Относительный glob (`pub use crate::foo::*`) — модуль того же крейта.
                match module_path_of_use(&base_file, prefix_str) {
                    Some(base) => (rt.crate_prefix(&base_file), base),
                    None => continue,
                }
            };
            new_want.extend(want[k..].iter().cloned());
            if let Some(found) =
                find_module_deep(rust_files, rt, &new_scope, &new_want, depth - 1)
            {
                return Some(found);
            }
        }
    }
    // Реэкспорт МОДУЛЯ: `pub use media_gen_core::engine;` в корне крейта —
    // `crate::engine::x` обязан резолвиться в `core/src/engine/x.rs`.
    // k=0 — сам корень крейта (lib.rs), k>0 — файл префикса пути.
    for k in (0..want.len()).rev() {
        let base_file = match k {
            0 => find_module_scoped(rt, scope, &[]),
            _ => find_module_scoped(rt, scope, &want[..k]),
        };
        let Some(base_file) = base_file else { continue };
        let Some(paths) = rt.uses_by_file.get(&base_file) else { continue };
        for path in paths {
            if path.rsplit("::").next() != Some(want[k].as_str()) {
                continue;
            }
            let Some((module_str, _)) = path.rsplit_once("::") else { continue };
            let Some(target) = resolve_use_module_depth(
                &base_file,
                module_str,
                rust_files,
                rt,
                depth.saturating_sub(1),
            ) else {
                continue;
            };
            let mut new_want = module_path(&target);
            new_want.push(want[k].clone());
            new_want.extend(want[k + 1..].iter().cloned());
            let new_scope = if let Some(dir) = rt.crate_dir_of_name(
                path.split("::").next().unwrap_or(""),
            ) {
                dir.to_string()
            } else {
                rt.crate_prefix(&target)
            };
            if let Some(found) = find_module_deep(
                rust_files,
                rt,
                &new_scope,
                &new_want,
                depth.saturating_sub(1),
            ) {
                return Some(found);
            }
        }
    }
    None
}

/// Модульный файл по use-пути с учётом `crate::` / `self::` / `super::`
/// относительно модуля файла `rel`. Голый путь (`use cli::run` в mod.rs)
/// трактуется как относительный; путь с именем workspace-крейта — кросс-крейтовый.
fn resolve_use_module(
    rel: &str,
    path: &str,
    rust_files: &[String],
    rt: &RustCtx,
) -> Option<String> {
    resolve_use_module_depth(rel, path, rust_files, rt, 2)
}

/// То же, но с явным бюджетом глубины: `find_module_deep` ↔ `resolve_use_module`
/// вызывают друг друга, поэтому бюджет обязан течь сквозь оба (иначе циклические
/// `use`-пути одного файла дают бесконечную рекурсию и переполнение стека).
fn resolve_use_module_depth(
    rel: &str,
    path: &str,
    rust_files: &[String],
    rt: &RustCtx,
    depth: u8,
) -> Option<String> {
    let segs: Vec<&str> = path.split("::").filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return None;
    }
    if let Some(dir) = rt.crate_dir_of_name(segs[0]) {
        let want: Vec<String> = segs[1..].iter().map(|s| s.to_string()).collect();
        return find_module_deep(rust_files, rt, dir, &want, depth);
    }
    let base = module_path_of_use(rel, path)?;
    find_module_deep(rust_files, rt, &rt.crate_prefix(rel), &base, depth)
}

/// Модульный путь use-пути ОТНОСИТЕЛЬНО его файла, без поиска по диску:
/// `crate::engine::config` из `src/commands.rs` → ["engine","config"].
fn module_path_of_use(rel: &str, path: &str) -> Option<Vec<String>> {
    let segs: Vec<&str> = path.split("::").filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return None;
    }
    if segs[0] == "*" {
        return None;
    }
    let mut base = module_path(rel);
    let mut idx = 0;
    match segs[0] {
        "crate" => {
            base.clear();
            idx = 1;
        }
        "self" => {
            idx = 1;
        }
        "super" => {
            while idx < segs.len() && segs[idx] == "super" {
                base.pop();
                idx += 1;
            }
        }
        // Голый путь: относительно модуля (`use cli::run` внутри codemap/mod.rs).
        _ => {}
    }
    for s in &segs[idx..] {
        base.push((*s).to_string());
    }
    Some(base)
}

/// Символ `name`, реэкспортированный файлом `file` (`pub use cli::run`,
/// `pub use llama_engine_core::engine::*`): ищем use-путь файла, оканчивающийся
/// на `name` (или glob-источник), и следуем ему.
fn resolve_reexport(
    file: &str,
    name: &str,
    rust_files: &[String],
    rt: &RustCtx,
) -> Option<String> {
    resolve_reexport_depth(file, name, rust_files, rt, 3)
}

fn resolve_reexport_depth(
    file: &str,
    name: &str,
    rust_files: &[String],
    rt: &RustCtx,
    depth: u8,
) -> Option<String> {
    let paths = rt.uses_by_file.get(file)?;
    let try_target = |target_file: &str| -> Option<String> {
        let id = format!("{target_file}::{name}");
        if rt.contains(&id) {
            return Some(id);
        }
        if depth > 0 {
            return resolve_reexport_depth(target_file, name, rust_files, rt, depth - 1);
        }
        None
    };
    for path in paths {
        if path.rsplit("::").next() != Some(name) {
            continue;
        }
        let Some((module_str, _)) = path.rsplit_once("::") else {
            continue;
        };
        if let Some(target_file) = resolve_use_module(file, module_str, rust_files, rt) {
            if let Some(id) = try_target(&target_file) {
                return Some(id);
            }
        }
    }
    // Glob-реэкспорт: имя ищем в модуле-источнике `pub use X::*`.
    for path in paths {
        let Some(prefix_str) = path.strip_suffix("::*") else {
            continue;
        };
        if let Some(target_file) = resolve_use_module(file, prefix_str, rust_files, rt) {
            if let Some(id) = try_target(&target_file) {
                return Some(id);
            }
        }
    }
    None
}

fn manifest_dirs(manifests: &[CargoManifest]) -> BTreeMap<String, String> {
    manifests
        .iter()
        .map(|m| (m.rel_path.clone(), dir_of(&m.rel_path)))
        .collect()
}

fn crate_prefix(rel: &str, crate_dirs: &BTreeMap<String, String>) -> String {
    crate_dirs
        .values()
        .filter(|dir| dir.is_empty() || rel.starts_with(&format!("{dir}/")))
        .max_by_key(|dir| dir.len())
        .cloned()
        .unwrap_or_default()
}

fn dir_of(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
}

fn dir_prefix(manifest_rel: &str) -> String {
    let dir = dir_of(manifest_rel);
    if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    }
}

fn join_rel(base: &str, path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.strip_prefix("./").unwrap_or(&path);
    if base.is_empty() {
        path.to_string()
    } else {
        format!("{base}/{path}")
    }
}

/// Точка входа npm (`main: dist-js/index.js`) может указывать на сгенерированный
/// артефакт, которого нет в индексе, — живость доказывает TS-источник из того же
/// пакета (`guest-js/index.ts`: tsconfig rootDir → outDir). Отображаем
/// generated-путь на проиндексированный TS-файл, ничего не запуская.
pub(crate) fn npm_entry_ts_source(
    facts: &BTreeMap<String, FileFacts>,
    dir: &str,
    entry: &str,
) -> Option<String> {
    let direct = join_rel(dir, entry);
    if facts.get(&direct).is_some_and(|f| f.is_ts()) {
        return Some(direct);
    }
    let stem = [".d.ts", ".d.mts", ".d.cts", ".js", ".mjs", ".cjs", ".jsx"]
        .iter()
        .find_map(|ext| entry.strip_suffix(ext))?;
    const SRC_DIRS: [&str; 4] = ["guest-js", "src", "ts", "source"];
    const BUILD_DIRS: [&str; 7] = ["dist-js", "dist", "build", "lib", "out", "esm", "cjs"];
    let mut bases: Vec<String> = Vec::new();
    let segs: Vec<&str> = stem.split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() >= 2 && BUILD_DIRS.contains(&segs[0]) {
        let rest = segs[1..].join("/");
        for src in SRC_DIRS {
            bases.push(format!("{src}/{rest}"));
        }
    }
    bases.push(stem.to_string());
    for base in bases {
        for ext in [".ts", ".tsx"] {
            let rel = join_rel(dir, &format!("{base}{ext}"));
            if facts.get(&rel).is_some_and(|f| f.is_ts()) {
                return Some(rel);
            }
        }
        let index = join_rel(dir, &format!("{base}/index.ts"));
        if facts.get(&index).is_some_and(|f| f.is_ts()) {
            return Some(index);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// What-if: симуляция удаления и каскад
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct WhatIfResult {
    pub removed: Vec<String>,
    pub cascaded: Vec<String>,
    pub dead_files: Vec<String>,
    pub lines: LineStats,
    pub shared_lines: u64,
    pub freed_deps: Vec<String>,
}

/// Симуляция удаления узлов `remove`: кто умрёт каскадом, сколько строк освободится
/// (union спанов, prod/test раздельно), какие Cargo-зависимости освободятся.
pub fn what_if(
    graph: &Graph,
    facts: &BTreeMap<String, FileFacts>,
    index_files: &BTreeMap<String, FileSummary>,
    manifests: &[CargoManifest],
    remove: &[String],
) -> WhatIfResult {
    let removed: BTreeSet<String> = remove
        .iter()
        .filter(|id| graph.nodes.contains_key(*id))
        .cloned()
        .collect();
    let alive2 = bfs_excluding(graph, &graph.roots, &removed);

    let removed_sorted: Vec<String> = removed.iter().cloned().collect();

    // Каскад: символы, живые до удаления, но мёртвые после (кроме удалённых вручную).
    let cascaded: Vec<String> = graph
        .alive
        .iter()
        .filter(|id| {
            let node = &graph.nodes[*id];
            node.kind != NodeKind::TsFile && !alive2.contains(*id) && !removed.contains(*id)
        })
        .cloned()
        .collect();
    let dead: BTreeSet<String> = removed.iter().chain(cascaded.iter()).cloned().collect();
    let stats = stats_for_dead(graph, facts, index_files, manifests, &dead, &alive2);
    let dead_files: BTreeSet<String> = stats.dead_files.iter().cloned().collect();

    WhatIfResult {
        removed: removed_sorted,
        cascaded,
        dead_files: dead_files.into_iter().collect(),
        lines: stats.lines,
        shared_lines: stats.shared_lines,
        freed_deps: stats.freed_deps,
    }
}

/// Статистика удаления для произвольного множества мёртвых узлов `dead`
/// (кластер M13, dead island и т.п.): строки (union спанов, целые файлы —
/// целиком), общие строки с выжившими узлами, освободившиеся deps.
#[derive(Debug, Clone, Default)]
pub struct DeadStats {
    pub lines: LineStats,
    pub shared_lines: u64,
    pub dead_files: Vec<String>,
    pub freed_deps: Vec<String>,
}

pub fn stats_for_dead(
    graph: &Graph,
    facts: &BTreeMap<String, FileFacts>,
    index_files: &BTreeMap<String, FileSummary>,
    manifests: &[CargoManifest],
    dead: &BTreeSet<String>,
    alive: &BTreeSet<String>,
) -> DeadStats {
    // Файлы с мёртвыми/живыми узлами: целиком мёртвый файл при удалении
    // теряет ВСЕ свои строки (как в `git diff`), частично мёртвый — спаны.
    let file_has_dead: BTreeSet<&str> = dead
        .iter()
        .filter_map(|id| graph.nodes.get(id).map(|n| n.rel.as_str()))
        .collect();
    let file_has_alive: BTreeSet<&str> = alive
        .iter()
        .filter_map(|id| graph.nodes.get(id).map(|n| n.rel.as_str()))
        .collect();

    // Строки: по файлам, prod/test раздельно.
    let mut removed_prod: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
    let mut removed_test: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
    let mut surviving: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
    for id in dead {
        let Some(node) = graph.nodes.get(id) else { continue };
        let class = index_files
            .get(&node.rel)
            .map(|f| f.class)
            .unwrap_or(FileClass::Prod);
        let span = (node.span.start_line, node.span.end_line);
        match class {
            FileClass::Test => removed_test.entry(node.rel.clone()).or_default().push(span),
            _ => removed_prod.entry(node.rel.clone()).or_default().push(span),
        }
    }
    for id in alive {
        let Some(node) = graph.nodes.get(id) else { continue };
        if node.kind == NodeKind::TsFile {
            continue;
        }
        surviving
            .entry(node.rel.clone())
            .or_default()
            .push((node.span.start_line, node.span.end_line));
    }

    let mut stats = LineStats::default();
    let mut shared_lines = 0u64;
    for (rel, spans) in removed_prod.iter().chain(removed_test.iter()) {
        let Some(summary) = index_files.get(rel) else { continue };
        if !file_has_alive.contains(rel.as_str()) {
            // Целый мёртвый файл: при удалении уходят все строки файла.
            // SLOC = non_empty; комментарии вычтет этап 5 (по содержимому).
            match summary.class {
                FileClass::Test => stats.exclusive_test += summary.lines.physical,
                _ => {
                    stats.exclusive_prod += summary.lines.physical;
                    stats.exclusive_prod_sloc += summary.lines.non_empty;
                }
            }
            continue;
        }
        let surv = surviving.get(rel).map(Vec::as_slice).unwrap_or(&[]);
        let exclusive_len = lines::union_len(&lines::subtract(spans, surv));
        match summary.class {
            FileClass::Test => stats.exclusive_test += exclusive_len,
            _ => {
                stats.exclusive_prod += exclusive_len;
                // SLOC по содержимому уточняется этапом 5; здесь — физические уникальные строки.
                stats.exclusive_prod_sloc += exclusive_len;
            }
        }
        if summary.class != FileClass::Test {
            shared_lines += lines::union_len(&lines::intersection(spans, surv));
        }
    }
    stats.shared_edits = shared_lines;

    // Файлы, в которых после вырезания не осталось живых узлов.
    let dead_files: Vec<String> = file_has_dead
        .iter()
        .filter(|rel| {
            !file_has_alive.contains(**rel)
                && index_files.get(**rel).map(|f| f.class) == Some(FileClass::Prod)
        })
        .map(|rel| rel.to_string())
        .collect();

    // Освободившиеся Cargo-зависимости: ссылки на крейт были только в мёртвом
    // КОДЕ этого крейта (узлы/целые файлы), а в живом коде ссылок нет.
    // Учитываем именно узлы: refs внутри удалённой функции не делают dep живым,
    // даже если рядом в файле остались живые функции.
    let mut alive_spans: BTreeMap<&str, Vec<(u32, u32)>> = BTreeMap::new();
    let mut dead_spans: BTreeMap<&str, Vec<(u32, u32)>> = BTreeMap::new();
    for node in graph.nodes.values() {
        if node.kind == NodeKind::TsFile {
            continue;
        }
        let span = (node.span.start_line, node.span.end_line);
        if alive.contains(&node.id) {
            alive_spans.entry(node.rel.as_str()).or_default().push(span);
        }
        if dead.contains(&node.id) {
            dead_spans.entry(node.rel.as_str()).or_default().push(span);
        }
    }
    let mut freed: BTreeSet<String> = BTreeSet::new();
    for manifest in manifests {
        let prefix = dir_prefix(&manifest.rel_path);
        let (live_dep_refs, dead_dep_refs) =
            dep_refs_by_liveness(facts, &prefix, &alive_spans, &dead_spans);
        for dep in &manifest.deps {
            if dead_dep_refs.contains(&dep.use_name) && !live_dep_refs.contains(&dep.use_name) {
                freed.insert(dep.use_name.clone());
            }
        }
    }

    DeadStats {
        lines: stats,
        shared_lines,
        dead_files,
        freed_deps: freed.into_iter().collect(),
    }
}

/// Кеш тяжёлых частей `stats_for_dead` для discovery: узлы и ссылки обходятся
/// ОДИН раз, а не на каждого кандидата (на большом репо — разница в десятки секунд).
pub struct DeadStatsCache<'a> {
    index_files: &'a BTreeMap<String, FileSummary>,
    manifests: &'a [CargoManifest],
    /// rel → узлы файла (без TS-файловых псевдоузлов).
    nodes_by_file: BTreeMap<String, Vec<&'a Node>>,
    /// rel → каталог крейта ("" для корня).
    prefix_of: BTreeMap<String, String>,
    /// (каталог крейта, dep use_name) → [(rel, строка ссылки)].
    dep_refs: BTreeMap<(String, String), Vec<(String, u32)>>,
}

impl<'a> DeadStatsCache<'a> {
    pub fn new(
        graph: &'a Graph,
        facts: &'a BTreeMap<String, FileFacts>,
        index_files: &'a BTreeMap<String, FileSummary>,
        manifests: &'a [CargoManifest],
    ) -> Self {
        let mut nodes_by_file: BTreeMap<String, Vec<&'a Node>> = BTreeMap::new();
        for node in graph.nodes.values() {
            if node.kind == NodeKind::TsFile {
                continue;
            }
            nodes_by_file
                .entry(node.rel.clone())
                .or_default()
                .push(node);
        }
        let dirs: Vec<String> = manifests.iter().map(|m| dir_of(&m.rel_path)).collect();
        let mut prefix_of: BTreeMap<String, String> = BTreeMap::new();
        let mut dep_refs: BTreeMap<(String, String), Vec<(String, u32)>> = BTreeMap::new();
        for (rel, file_facts) in facts {
            let Some(rust) = &file_facts.rust else { continue };
            let Some(prefix) = dirs
                .iter()
                .filter(|d| d.is_empty() || rel.starts_with(&format!("{d}/")))
                .max_by_key(|d| d.len())
            else {
                continue;
            };
            prefix_of.insert(rel.clone(), prefix.clone());
            if !nodes_by_file.contains_key(rel) {
                continue;
            }
            let Some(manifest) = manifests.iter().find(|m| dir_of(&m.rel_path) == *prefix) else {
                continue;
            };
            if manifest.deps.is_empty() {
                continue;
            }
            let deps: BTreeSet<&str> = manifest.deps.iter().map(|d| d.use_name.as_str()).collect();
            let mut push = |path: &str, line: u32| {
                let Some(first) = path.split("::").next() else { return };
                if first.is_empty() {
                    return;
                }
                let name = first.replace('-', "_");
                if deps.contains(name.as_str()) {
                    dep_refs
                        .entry((prefix.clone(), name))
                        .or_default()
                        .push((rel.clone(), line));
                }
            };
            for name_ref in &rust.refs {
                push(&name_ref.path, name_ref.span.start_line);
            }
            for use_decl in &rust.uses {
                for path in &use_decl.paths {
                    push(path, use_decl.span.start_line);
                }
            }
        }
        DeadStatsCache {
            index_files,
            manifests,
            nodes_by_file,
            prefix_of,
            dep_refs,
        }
    }

    /// Семантика идентична `stats_for_dead`, но без повторного обхода графа/фактов.
    pub fn stats(&self, graph: &Graph, dead: &BTreeSet<String>, alive: &BTreeSet<String>) -> DeadStats {
        let mut removed_prod: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
        let mut removed_test: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
        let mut dead_spans_by_file: BTreeMap<String, Vec<(u32, u32)>> = BTreeMap::new();
        for id in dead {
            let Some(node) = graph.nodes.get(id) else { continue };
            let class = self
                .index_files
                .get(&node.rel)
                .map(|f| f.class)
                .unwrap_or(FileClass::Prod);
            let span = (node.span.start_line, node.span.end_line);
            match class {
                FileClass::Test => removed_test.entry(node.rel.clone()).or_default().push(span),
                _ => removed_prod.entry(node.rel.clone()).or_default().push(span),
            }
            dead_spans_by_file
                .entry(node.rel.clone())
                .or_default()
                .push(span);
        }

        let mut dead_rels: BTreeSet<String> = removed_prod
            .keys()
            .chain(removed_test.keys())
            .cloned()
            .collect();
        dead_rels.extend(dead_spans_by_file.keys().cloned());

        let mut file_has_alive: BTreeSet<String> = BTreeSet::new();
        for rel in &dead_rels {
            if self
                .nodes_by_file
                .get(rel)
                .is_some_and(|nodes| nodes.iter().any(|n| alive.contains(&n.id)))
            {
                file_has_alive.insert(rel.clone());
            }
        }

        let mut stats = LineStats::default();
        let mut shared_lines = 0u64;
        for (rel, spans) in removed_prod.iter().chain(removed_test.iter()) {
            let Some(summary) = self.index_files.get(rel) else { continue };
            if !file_has_alive.contains(rel) {
                match summary.class {
                    FileClass::Test => stats.exclusive_test += summary.lines.physical,
                    _ => {
                        stats.exclusive_prod += summary.lines.physical;
                        stats.exclusive_prod_sloc += summary.lines.non_empty;
                    }
                }
                continue;
            }
            let surv: Vec<(u32, u32)> = self
                .nodes_by_file
                .get(rel)
                .map(|nodes| {
                    nodes
                        .iter()
                        .filter(|n| alive.contains(&n.id))
                        .map(|n| (n.span.start_line, n.span.end_line))
                        .collect()
                })
                .unwrap_or_default();
            let exclusive_len = lines::union_len(&lines::subtract(spans, &surv));
            match summary.class {
                FileClass::Test => stats.exclusive_test += exclusive_len,
                _ => {
                    stats.exclusive_prod += exclusive_len;
                    stats.exclusive_prod_sloc += exclusive_len;
                }
            }
            if summary.class != FileClass::Test {
                shared_lines += lines::union_len(&lines::intersection(spans, &surv));
            }
        }
        stats.shared_edits = shared_lines;

        let dead_files: Vec<String> = dead_rels
            .iter()
            .filter(|rel| {
                !file_has_alive.contains(*rel)
                    && self.index_files.get(*rel).map(|f| f.class) == Some(FileClass::Prod)
            })
            .cloned()
            .collect();
        let dead_files_set: BTreeSet<&str> = dead_files.iter().map(String::as_str).collect();

        let mut freed: BTreeSet<String> = BTreeSet::new();
        let prefixes: BTreeSet<&str> = dead_rels
            .iter()
            .filter_map(|rel| self.prefix_of.get(rel).map(String::as_str))
            .collect();
        for manifest in self.manifests {
            let dir = dir_of(&manifest.rel_path);
            if !prefixes.contains(dir.as_str()) {
                continue;
            }
            for dep in &manifest.deps {
                let Some(refs) = self.dep_refs.get(&(dir.clone(), dep.use_name.clone())) else {
                    continue;
                };
                let mut has_dead = false;
                let mut has_live = false;
                for (rel, line) in refs {
                    let whole = dead_files_set.contains(rel.as_str());
                    let in_dead = dead_spans_by_file.get(rel).is_some_and(|spans| {
                        spans.iter().any(|&(s, e)| *line >= s && *line <= e)
                    });
                    if whole || in_dead {
                        has_dead = true;
                    } else {
                        has_live = true;
                    }
                }
                if has_dead && !has_live {
                    freed.insert(dep.use_name.clone());
                }
            }
        }

        DeadStats {
            lines: stats,
            shared_lines,
            dead_files,
            freed_deps: freed.into_iter().collect(),
        }
    }
}

/// Цели ссылок из тестовых функций/файлов — Tier 3 «только для тестов».
/// Резолвится тем же резолвером, что и prod-рёбра: глобального матчинга по именам
/// (и ложных межкрейтовых срабатываний) нет.
pub fn test_ref_targets(
    facts: &BTreeMap<String, FileFacts>,
    manifests: &[CargoManifest],
    index_files: &BTreeMap<String, FileSummary>,
) -> BTreeSet<String> {
    let rt = RustCtx::new(facts, manifests);
    let rust_files: Vec<String> = facts
        .iter()
        .filter(|(_, f)| f.is_rust())
        .map(|(rel, _)| rel.clone())
        .collect();
    let mut out: BTreeSet<String> = BTreeSet::new();
    for rel in &rust_files {
        let Some(rust) = facts[rel].rust.as_ref() else { continue };
        let is_test_file = index_files
            .get(rel)
            .map(|f| f.class == FileClass::Test)
            .unwrap_or(false);
        if !is_test_file && !rust.fns.iter().any(|f| f.is_test) {
            continue;
        }
        let mut test_spans: Vec<(u32, u32)> = rust
            .fns
            .iter()
            .filter(|f| f.is_test)
            .map(|f| (f.span.start_line, f.span.end_line))
            .collect();
        test_spans.sort();
        let external = likely_external(manifests, rel);
        for name_ref in &rust.refs {
            let line = name_ref.span.start_line;
            if !is_test_file && !test_spans.iter().any(|&(s, e)| s <= line && line <= e) {
                continue;
            }
            if let Some((to, _)) =
                resolve_rust_ref(rel, rust, name_ref, &external, &rust_files, &rt)
            {
                out.insert(to);
            }
        }
    }
    out
}

fn bfs_excluding(
    graph: &Graph,
    roots: &BTreeSet<String>,
    excluded: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut queue: VecDeque<String> = roots
        .iter()
        .filter(|r| !excluded.contains(*r))
        .cloned()
        .collect();
    while let Some(id) = queue.pop_front() {
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(edges) = graph.edges.get(&id) {
            for edge in edges {
                if !excluded.contains(&edge.to) && !seen.contains(&edge.to) {
                    queue.push_back(edge.to.clone());
                }
            }
        }
    }
    seen
}

/// Имена крейтов, на которые ссылается живой и мёртвый код крейта (по префиксу
/// его каталога). Ref/use приписывается узлу по строке: внутри мёртвого узла —
/// мёртв, иначе (в т.ч. top-level use и вне любых узлов) — жив.
fn dep_refs_by_liveness(
    facts: &BTreeMap<String, FileFacts>,
    prefix: &str,
    alive_spans: &BTreeMap<&str, Vec<(u32, u32)>>,
    dead_spans: &BTreeMap<&str, Vec<(u32, u32)>>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut live = BTreeSet::new();
    let mut dead = BTreeSet::new();
    let in_spans = |line: u32, spans: Option<&Vec<(u32, u32)>>| {
        spans.is_some_and(|list| list.iter().any(|&(s, e)| line >= s && line <= e))
    };
    for (rel, file_facts) in facts {
        if !rel.starts_with(prefix) {
            continue;
        }
        let Some(rust) = &file_facts.rust else { continue };
        let alive = alive_spans.get(rel.as_str());
        let dead_node_spans = dead_spans.get(rel.as_str());
        // Файл без живых узлов, но с мёртвыми — умирает целиком: все refs мёртвые.
        let file_fully_dead = dead_node_spans.is_some() && alive.is_none();
        let mut push = |path: &str, line: u32| {
            let Some(first) = path.split("::").next() else { return };
            if matches!(first, "crate" | "self" | "super" | "") {
                return;
            }
            let name = first.replace('-', "_");
            if file_fully_dead || in_spans(line, dead_node_spans) {
                dead.insert(name);
            } else {
                live.insert(name);
            }
        };
        for name_ref in &rust.refs {
            push(&name_ref.path, name_ref.span.start_line);
        }
        for use_decl in &rust.uses {
            for path in &use_decl.paths {
                push(path, use_decl.span.start_line);
            }
        }
    }
    (live, dead)
}