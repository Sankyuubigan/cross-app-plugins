//! Метрики M1–M12 (ТЗ спеца v2.1 §4.4, этап 5): исправленные относительно Python
//! референса (`scripts/code-audit/code_audit.py`):
//! - M1: Cargo-таргеты из `cargo_toml` (`[[bin]]`/`[[test]]`/lib/auto-targets) + orphan TS;
//! - M2: `#[allow(dead_code)]` с размером и учётом `impl`-блоков;
//! - M3: pub-контракт без ссылок: cross-repo (related roots), docs_only, tests_only, cfg(test);
//! - M5: окна ≥W нормализованных строк, ключ — 8-байтовый хеш SHA-256 (детерминизм);
//! - M6: дубли строковых литералов ≥N символов в ≥2 файлах;
//! - M7: tauri-команды (`::`-хвост, build.rs COMMANDS, TS invoke);
//! - M8: Cargo-deps per-crate (владелец файла — ближайший манифест) + `dep_ignored`;
//! - M9: дубли версий по workspace `Cargo.lock` (вверх по предкам — уже в индексе);
//! - M10/M11: npm-deps и TS-экспорты без generated-файлов (generated не доказывает живость);
//! - M12: advisory-чеклист гигиены репозитория.
//! M4 (дубли тел) — этап 7 (token winnowing, ТЗ §5), честно в `unchecked[]`.

use crate::config_parse::DepKind;
use crate::discovery::RootData;
use crate::graph::npm_entry_ts_source;
use crate::index::{FileClass, FileKind};
use crate::ir::{FileFacts, FnDef};
use crate::model::Unchecked;
use crate::policy::{Policy, Scope};
use crate::ts_resolve::{resolve, Resolution, ResolveCtx};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub struct MetricsInput<'a> {
    pub root: &'a RootData,
    pub related: &'a [RootData],
    pub policy: &'a Policy,
    pub scope: &'a Scope,
}

#[derive(Debug, Default)]
pub struct MetricsResult {
    pub metrics: BTreeMap<String, u64>,
    pub details: BTreeMap<String, Value>,
    pub unchecked: Vec<Unchecked>,
}

pub fn compute_metrics(input: &MetricsInput) -> MetricsResult {
    let mut out = MetricsResult::default();
    // Один разбор исходников на все метрики (M5/M6/M8): скан дорогой (лексер
    // комментариев/литералов), повторять его трижды на 400k строк нельзя.
    let scans = collect_scans(input.root);
    m1_orphans(input, &mut out);
    m2_allow_dead_code(input, &mut out);
    m3_dead_pub(input, &mut out);
    m4_deferred(&mut out);
    m5_duplicate_windows(input, &scans, &mut out);
    m6_duplicate_literals(input, &scans, &mut out);
    m7_tauri_commands(input, &mut out);
    m8_cargo_deps(input, &mut out);
    m9_lock_duplicates(input, &mut out);
    m10_npm_deps(input, &mut out);
    m11_ts_exports(input, &mut out);
    m12_hygiene(input, &mut out);
    out
}

/// Скан всех Rust/TS/JS исходников, кроме Generated (вендор/дист не доказывает
/// живость). Ключ — rel-путь; M5/M6 берут только Prod/Test, M8 — все Rust.
fn collect_scans(root: &RootData) -> BTreeMap<String, Scanned> {
    let mut scans = BTreeMap::new();
    for (rel, summary) in &root.index.files {
        if summary.class == FileClass::Generated {
            continue;
        }
        if summary.kind == FileKind::Rust || is_ts_file(summary.kind) {
            let source = read_rel(&root.index.root, rel);
            scans.insert(rel.clone(), scan_code(&source));
        }
    }
    scans
}

/// Токены (без комментариев/строк) всех first-party .rs → файлы, где встречаются.
/// Общая семантика M8 и M13-UnusedDep: use-имя крейта должно встретиться хоть
/// где-то в исходниках (Python-референс), иначе derive-only deps дают ложные «unused».
pub(crate) fn rust_token_files(root: &RootData) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (rel, summary) in &root.index.files {
        if summary.kind != FileKind::Rust || summary.class == FileClass::Generated {
            continue;
        }
        let source = read_rel(&root.index.root, rel);
        for token in tokenize(&scan_code(&source).lines.join("\n"), false) {
            out.entry(token).or_default().insert(rel.clone());
        }
    }
    out
}

/// GlobSet сгенерированного из policy (для проверок, где нет FileSummary).
pub(crate) fn generated_globset(policy: &Policy) -> globset::GlobSet {
    let mut builder = globset::GlobSetBuilder::new();
    for pattern in &policy.generated_globs {
        if let Ok(glob) = globset::Glob::new(pattern) {
            builder.add(glob);
        }
    }
    builder.build().unwrap_or_else(|_| globset::GlobSet::empty())
}

/// Тест-файл по правилу Python-референса (`is_test_path`): НАМЕРЕННО узко —
/// `test.rs`/`*_test.rs` остаются боевым кодом, тесты — каталог `tests/`,
/// `*tests.rs`, для TS — `*.test.ts`/`*.spec.ts`.
fn is_test_path(rel: &str) -> bool {
    rel.contains("/tests/")
        || rel.ends_with("tests.rs")
        || rel.contains("/tests.")
        || rel.ends_with(".test.ts")
        || rel.ends_with(".test.tsx")
        || rel.contains(".spec.")
}

// ---------------------------------------------------------------------------
// Общие хелперы
// ---------------------------------------------------------------------------

fn read_rel(root: &Path, rel: &str) -> String {
    std::fs::read_to_string(root.join(rel)).unwrap_or_default()
}

fn dir_of(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
}

fn join_norm(base: &str, rel: &str) -> String {
    let joined = if base.is_empty() {
        rel.to_string()
    } else if rel.is_empty() {
        base.to_string()
    } else {
        format!("{base}/{rel}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn is_ts_file(kind: FileKind) -> bool {
    matches!(
        kind,
        FileKind::TypeScript | FileKind::Tsx | FileKind::JavaScript | FileKind::Jsx
    )
}

/// Плоский список (файл, line, name) по рефам Rust-фактов.
fn rust_ref_files(facts: &BTreeMap<String, FileFacts>) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (rel, file_facts) in facts {
        let Some(rust) = &file_facts.rust else { continue };
        for r in &rust.refs {
            out.entry(r.name.clone()).or_default().insert(rel.clone());
        }
        for u in &rust.uses {
            for p in &u.paths {
                let leaf = p.rsplit("::").next().unwrap_or(p);
                if !leaf.is_empty() && leaf != "*" {
                    out.entry(leaf.to_string()).or_default().insert(rel.clone());
                }
            }
        }
    }
    out
}

fn tokenize(text: &str, dollar: bool) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut cur = String::new();
    for ch in text.chars() {
        let ok = ch.is_ascii_alphanumeric()
            || ch == '_'
            || (dollar && ch == '$');
        if ok && !(cur.is_empty() && ch.is_ascii_digit()) {
            cur.push(ch);
        } else {
            if !cur.is_empty() {
                out.insert(std::mem::take(&mut cur));
            }
        }
    }
    if !cur.is_empty() {
        out.insert(cur);
    }
    out
}

// ---------------------------------------------------------------------------
// M1 — orphan-файлы (Cargo targets + orphan TS)
// ---------------------------------------------------------------------------

fn m1_orphans(input: &MetricsInput, out: &mut MetricsResult) {
    let root = input.root;
    let files = &root.index.files;
    let facts = &root.facts;

    // 1) Cargo-таргеты (явные + auto): файл-таргет НЕ сирота даже без `mod`.
    let mut cargo_targets: BTreeSet<String> = BTreeSet::new();
    let mut crate_dirs: Vec<String> = Vec::new();
    for manifest in &root.index.manifests {
        let dir = dir_of(&manifest.rel_path);
        crate_dirs.push(dir.clone());
        if manifest.package.is_none() {
            continue;
        }
        if let Some(lib) = &manifest.lib {
            cargo_targets.insert(join_norm(&dir, &lib.path));
        }
        for t in manifest.bins.iter().chain(manifest.tests.iter()) {
            if !t.path.is_empty() {
                cargo_targets.insert(join_norm(&dir, &t.path));
            }
        }
        cargo_targets.insert(join_norm(&dir, "build.rs"));
    }
    for rel in files.keys() {
        if !rel.ends_with(".rs") {
            continue;
        }
        for crate_dir in &crate_dirs {
            let sub = if crate_dir.is_empty() {
                rel.as_str()
            } else {
                let Some(rest) = rel.strip_prefix(&format!("{crate_dir}/")) else {
                    continue;
                };
                rest
            };
            if sub == "src/main.rs"
                || sub == "src/lib.rs"
                || sub == "build.rs"
                || sub.starts_with("src/bin/")
                || sub.starts_with("tests/")
                || sub.starts_with("benches/")
                || sub.starts_with("examples/")
            {
                cargo_targets.insert(rel.clone());
            }
        }
    }

    // 2) `mod`-декларации и `#[path = "..."]` из фактов.
    let mut declared_in_file: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut declared_in_dir: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut path_targets: BTreeSet<String> = BTreeSet::new();
    for (rel, file_facts) in facts {
        let Some(rust) = &file_facts.rust else { continue };
        let dir = dir_of(rel);
        for m in &rust.mods {
            if m.inline {
                continue;
            }
            if let Some(path_attr) = &m.path_attr {
                path_targets.insert(join_norm(&dir, path_attr));
            } else {
                declared_in_dir.entry(dir.clone()).or_default().insert(m.name.clone());
                declared_in_file.entry(rel.clone()).or_default().insert(m.name.clone());
            }
        }
    }

    let mut rust_orphans: Vec<String> = Vec::new();
    for (rel, summary) in files {
        if summary.kind != FileKind::Rust
            || !matches!(summary.class, FileClass::Prod | FileClass::Test)
        {
            continue;
        }
        let base = rel.rsplit('/').next().unwrap_or(rel);
        if matches!(base, "mod.rs" | "main.rs" | "lib.rs" | "build.rs") {
            continue;
        }
        let stem = base.strip_suffix(".rs").unwrap_or(base);
        let dir = dir_of(rel);
        if cargo_targets.contains(rel) || path_targets.contains(rel) {
            continue;
        }
        let mut ok = declared_in_dir
            .get(&dir)
            .is_some_and(|names| names.contains(stem));
        if !ok {
            for cand in [format!("{dir}.rs"), join_norm(&dir, "mod.rs")] {
                let cand = if dir.is_empty() {
                    cand.trim_start_matches('/').to_string()
                } else {
                    cand
                };
                if declared_in_file
                    .get(&cand)
                    .is_some_and(|names| names.contains(stem))
                {
                    ok = true;
                    break;
                }
            }
        }
        if !ok {
            rust_orphans.push(rel.clone());
        }
    }

    // 3) TS/JS-сироты: не импортированы ни одним файлом и не entry point package.json.
    let ctx = ResolveCtx::new(
        files.keys().cloned().collect(),
        root.index.tsconfigs.clone(),
        &root.index.npm,
    );
    let mut imported: BTreeSet<String> = BTreeSet::new();
    for (rel, file_facts) in facts {
        let Some(ts) = &file_facts.ts else { continue };
        for imp in &ts.imports {
            match resolve(&ctx, rel, &imp.module) {
                Resolution::File(target) => {
                    imported.insert(target);
                }
                Resolution::WorkspacePackage(name) => {
                    if let Some(manifest) = root.index.npm.iter().find(|m| m.name.as_deref() == Some(name.as_str())) {
                        let dir = dir_of(&manifest.rel_path);
                        for entry in &manifest.entry_points {
                            if let Some(src) = npm_entry_ts_source(facts, &dir, entry) {
                                imported.insert(src);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    for manifest in &root.index.npm {
        let dir = dir_of(&manifest.rel_path);
        for entry in &manifest.entry_points {
            if let Some(src) = npm_entry_ts_source(facts, &dir, entry) {
                imported.insert(src);
            }
        }
    }
    // TS/JS-файл, упомянутый в конфиге/HTML билд-скриптов своего npm-пакета, — не
    // сирота: index не читает .html/.yaml (не в FileKind), а bundler-entry и
    // dashboard-ассеты живут именно там. Текст пакета = package.json + html/yaml
    // из его дерева (skip_dirs уважаем, generated не читаем — index их знает).
    let skip_dirs: BTreeSet<String> = input.policy.skip_dirs.iter().cloned().collect();
    let mut package_texts: Vec<(String, String)> = Vec::new();
    for manifest in &root.index.npm {
        let dir = dir_of(&manifest.rel_path);
        let mut text = read_rel(&root.index.root, &manifest.rel_path);
        let mut aux: Vec<String> = Vec::new();
        walk_ext(&root.index.root.join(&dir), &["html", "htm", "yaml", "yml"], &skip_dirs, 0, &mut aux);
        for rel_aux in aux {
            text.push('\n');
            text.push_str(&read_rel(&root.index.root, &rel_aux));
        }
        package_texts.push((dir, text));
    }
    let config_mentioned = |rel: &str| -> bool {
        let base = rel.rsplit('/').next().unwrap_or(rel);
        let stem = base
            .strip_suffix(".ts")
            .or_else(|| base.strip_suffix(".tsx"))
            .or_else(|| base.strip_suffix(".js"))
            .or_else(|| base.strip_suffix(".jsx"))
            .unwrap_or(base);
        let rel_stem = rel
            .strip_suffix(".ts")
            .or_else(|| rel.strip_suffix(".tsx"))
            .or_else(|| rel.strip_suffix(".js"))
            .or_else(|| rel.strip_suffix(".jsx"))
            .unwrap_or(rel);
        let dir = dir_of(rel);
        package_texts
            .iter()
            .filter(|(pkg_dir, _)| pkg_dir.is_empty() || dir == *pkg_dir || dir.starts_with(&format!("{pkg_dir}/")))
            .any(|(_, text)| {
                text.contains(rel)
                    || text.contains(rel_stem)
                    || (stem.len() >= 4 && stem != "index" && text.contains(stem))
            })
    };

    let mut ts_orphans: Vec<String> = Vec::new();
    for (rel, summary) in files {
        if !is_ts_file(summary.kind)
            || !matches!(summary.class, FileClass::Prod | FileClass::Test)
        {
            continue;
        }
        if imported.contains(rel) || config_mentioned(rel) {
            continue;
        }
        ts_orphans.push(rel.clone());
    }

    out.metrics.insert("m1.rust_orphans".into(), rust_orphans.len() as u64);
    out.metrics.insert("m1.ts_orphans".into(), ts_orphans.len() as u64);
    out.details.insert(
        "m1".into(),
        json!({ "rust_orphans": rust_orphans, "ts_orphans": ts_orphans }),
    );
}

// ---------------------------------------------------------------------------
// M2 — `#[allow(dead_code)]`: сайты + размер + impl
// ---------------------------------------------------------------------------

fn m2_allow_dead_code(input: &MetricsInput, out: &mut MetricsResult) {
    let root = input.root;
    let mut sites: Vec<Value> = Vec::new();
    let mut site_count = 0u64;
    for (rel, file_facts) in &root.facts {
        let Some(summary) = root.index.files.get(rel) else { continue };
        if summary.class == FileClass::Generated {
            continue;
        }
        let Some(rust) = &file_facts.rust else { continue };
        for f in &rust.fns {
            if f.allow_dead_code {
                site_count += 1;
                sites.push(json!({
                    "file": rel,
                    "line": f.span.start_line,
                    "symbol": f.name,
                    "kind": if f.in_impl.is_some() { "method" } else { "fn" },
                    "lines": f.span.end_line.saturating_sub(f.span.start_line) + 1,
                }));
            }
        }
        for imp in &rust.impls {
            if !imp.allow_dead_code {
                continue;
            }
            site_count += 1;
            let methods: Vec<&FnDef> = rust
                .fns
                .iter()
                .filter(|f| {
                    f.in_impl.as_deref() == Some(imp.self_ty.as_str())
                        && f.span.start_line >= imp.span.start_line
                        && f.span.end_line <= imp.span.end_line
                })
                .collect();
            sites.push(json!({
                "file": rel,
                "line": imp.span.start_line,
                "symbol": imp.self_ty,
                "kind": "impl",
                "lines": imp.span.end_line.saturating_sub(imp.span.start_line) + 1,
                "methods": methods.iter().map(|m| m.name.clone()).collect::<Vec<_>>(),
            }));
        }
        for item in rust.structs.iter().chain(rust.traits.iter()) {
            if item.allow_dead_code {
                site_count += 1;
                sites.push(json!({
                    "file": rel, "line": item.span.start_line, "symbol": item.name,
                    "kind": "item",
                    "lines": item.span.end_line.saturating_sub(item.span.start_line) + 1,
                }));
            }
        }
        for en in &rust.enums {
            if en.allow_dead_code {
                site_count += 1;
                sites.push(json!({
                    "file": rel, "line": en.span.start_line, "symbol": en.name,
                    "kind": "enum",
                    "lines": en.span.end_line.saturating_sub(en.span.start_line) + 1,
                }));
            }
        }
        for c in &rust.consts {
            if c.allow_dead_code {
                site_count += 1;
                sites.push(json!({
                    "file": rel, "line": c.span.start_line, "symbol": c.name,
                    "kind": "const",
                    "lines": c.span.end_line.saturating_sub(c.span.start_line) + 1,
                }));
            }
        }
    }
    sites.sort_by(|a, b| {
        let key = |v: &Value| {
            (
                v["file"].as_str().unwrap_or("").to_string(),
                v["line"].as_u64().unwrap_or(0),
                v["symbol"].as_str().unwrap_or("").to_string(),
            )
        };
        key(a).cmp(&key(b))
    });
    out.metrics.insert("m2.sites".into(), site_count);
    out.details.insert("m2".into(), json!({ "sites": sites }));
}

// ---------------------------------------------------------------------------
// M3 — pub-контракт без ссылок: D1/docs_only/tests_only/cfg(test)/cross-repo
// ---------------------------------------------------------------------------

fn m3_dead_pub(input: &MetricsInput, out: &mut MetricsResult) {
    let root = input.root;
    let files = &root.index.files;
    let code_occ = rust_ref_files(&root.facts);

    // Текстовые упоминания (доки/конфиги) — target + related, без generated.
    let mut text_occ: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut scan_text = |data: &RootData| {
        for (rel, summary) in &data.index.files {
            if summary.class == FileClass::Generated {
                continue;
            }
            let is_text = matches!(
                summary.kind,
                FileKind::Json | FileKind::Toml | FileKind::Markdown | FileKind::Text
            ) || matches!(summary.class, FileClass::Docs | FileClass::Config);
            if !is_text {
                continue;
            }
            let text = read_rel(&data.index.root, rel);
            for name in tokenize(&text, false) {
                text_occ.entry(name).or_default().insert(rel.clone());
            }
        }
    };
    scan_text(root);
    for rel_root in input.related {
        scan_text(rel_root);
    }

    // Код related-корней: рефы Rust + invoke()-команды TS.
    let mut related_code: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for rel_root in input.related {
        let occ = rust_ref_files(&rel_root.facts);
        for (name, set) in occ {
            related_code.entry(name).or_default().extend(set);
        }
        for (rel, file_facts) in &rel_root.facts {
            if let Some(ts) = &file_facts.ts {
                for inv in &ts.invokes {
                    related_code
                        .entry(inv.command.clone())
                        .or_default()
                        .insert(rel.clone());
                }
            }
        }
    }

    let mut dead: Vec<Value> = Vec::new();
    let mut docs_only: Vec<Value> = Vec::new();
    let mut tests_only: Vec<Value> = Vec::new();
    let mut cfg_test: Vec<Value> = Vec::new();
    let mut decls_total = 0u64;
    let mut file_local = 0u64;
    let mut cross_saved = 0u64;

    let mut check = |name: &str,
                     rel: &str,
                     line: u32,
                     kind: &str,
                     cfg: &[String],
                     is_test: bool,
                     out_metrics: &mut MetricsResult| {
        let _ = out_metrics;
        if cfg.iter().any(|c| c == "test") || is_test {
            cfg_test.push(json!({ "name": name, "file": rel, "line": line, "kind": kind }));
            return;
        }
        decls_total += 1;
        let outside: BTreeSet<&String> = code_occ
            .get(name)
            .map(|set| set.iter().filter(|f| f.as_str() != rel).collect())
            .unwrap_or_default();
        if !outside.is_empty() {
            let non_test = outside.iter().any(|f| {
                files
                    .get(f.as_str())
                    .map(|s| s.class != FileClass::Test)
                    .unwrap_or(true)
            });
            if !non_test {
                tests_only.push(json!({
                    "name": name, "file": rel, "line": line, "kind": kind,
                    "test_files": outside.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                }));
            }
            return;
        }
        // Нет кодовых ссылок в target: проверяем related-корни (хост).
        if related_code.contains_key(name) {
            cross_saved += 1;
            return;
        }
        // Файл-локальное использование (собственные рефы + декларация).
        let own_refs = root
            .facts
            .get(rel)
            .and_then(|f| f.rust.as_ref())
            .map(|r| r.refs.iter().filter(|x| x.name == name).count())
            .unwrap_or(0);
        if own_refs > 0 {
            file_local += 1;
            return;
        }
        if let Some(hits) = text_occ.get(name) {
            docs_only.push(json!({
                "name": name, "file": rel, "line": line, "kind": kind,
                "text_files": hits.iter().take(5).collect::<Vec<_>>(),
            }));
            return;
        }
        dead.push(json!({ "name": name, "file": rel, "line": line, "kind": kind }));
    };

    for (rel, file_facts) in &root.facts {
        let Some(summary) = files.get(rel) else { continue };
        if summary.class != FileClass::Prod {
            continue;
        }
        let Some(rust) = &file_facts.rust else { continue };
        for f in &rust.fns {
            if f.is_pub {
                check(&f.name, rel, f.span.start_line, "fn", &f.cfg, f.is_test, out);
            }
        }
        for c in &rust.consts {
            if c.is_pub {
                check(&c.name, rel, c.span.start_line, "const", &c.cfg, false, out);
            }
        }
        for e in &rust.enums {
            if e.is_pub {
                check(&e.name, rel, e.span.start_line, "enum", &e.cfg, false, out);
            }
        }
        for s in rust.structs.iter().chain(rust.traits.iter()) {
            if s.is_pub {
                check(&s.name, rel, s.span.start_line, "type", &s.cfg, false, out);
            }
        }
    }

    let sort_by_key = |v: &mut Vec<Value>| {
        v.sort_by(|a, b| {
            let k = |x: &Value| {
                (
                    x["file"].as_str().unwrap_or("").to_string(),
                    x["line"].as_u64().unwrap_or(0),
                    x["name"].as_str().unwrap_or("").to_string(),
                )
            };
            k(a).cmp(&k(b))
        });
    };
    sort_by_key(&mut dead);
    sort_by_key(&mut docs_only);
    sort_by_key(&mut tests_only);
    sort_by_key(&mut cfg_test);

    out.metrics.insert("m3.decls".into(), decls_total);
    out.metrics.insert("m3.dead_pub".into(), dead.len() as u64);
    out.metrics.insert("m3.docs_only".into(), docs_only.len() as u64);
    out.metrics.insert("m3.tests_only".into(), tests_only.len() as u64);
    out.metrics.insert("m3.cfg_test".into(), cfg_test.len() as u64);
    out.metrics.insert("m3.file_local_pub".into(), file_local);
    out.metrics.insert("m3.cross_repo_saved".into(), cross_saved);
    out.details.insert(
        "m3".into(),
        json!({
            "dead_pub": dead,
            "docs_only": docs_only,
            "tests_only": tests_only,
            "cfg_test": cfg_test,
        }),
    );
}

fn m4_deferred(out: &mut MetricsResult) {
    out.unchecked.push(Unchecked {
        check: "m4.duplicate_bodies".into(),
        reason: "M4 AST-клоны перенесены в этап 7 (token winnowing, ТЗ §5)".into(),
    });
}

// ---------------------------------------------------------------------------
// Лексер: комментарии/строки стираются, структура строк сохраняется
// ---------------------------------------------------------------------------

struct Scanned {
    lines: Vec<String>,
    literals: Vec<(u32, String)>,
}

fn scan_code(source: &str) -> Scanned {
    let chars: Vec<char> = source.chars().collect();
    let n = chars.len();
    let mut out: Vec<char> = chars.clone();
    let mut literals = Vec::new();
    let mut i = 0usize;
    let mut line: u32 = 1;

    let blank = |out: &mut Vec<char>, idx: usize| {
        if out[idx] != '\n' {
            out[idx] = ' ';
        }
    };

    while i < n {
        let c = chars[i];
        if c == '/' && i + 1 < n && chars[i + 1] == '/' {
            while i < n && chars[i] != '\n' {
                blank(&mut out, i);
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < n && chars[i + 1] == '*' {
            let mut depth = 0usize;
            while i < n {
                if i + 1 < n && chars[i] == '/' && chars[i + 1] == '*' {
                    depth += 1;
                    blank(&mut out, i);
                    blank(&mut out, i + 1);
                    i += 2;
                    continue;
                }
                if i + 1 < n && chars[i] == '*' && chars[i + 1] == '/' {
                    depth -= 1;
                    blank(&mut out, i);
                    blank(&mut out, i + 1);
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                    continue;
                }
                if chars[i] == '\n' {
                    line += 1;
                }
                blank(&mut out, i);
                i += 1;
            }
            continue;
        }
        // Rust raw string: r"..." / r#"..."#
        if c == 'r' && (i == 0 || !(chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_')) {
            let mut j = i + 1;
            let mut hashes = 0usize;
            while j < n && chars[j] == '#' {
                hashes += 1;
                j += 1;
            }
            if j < n && chars[j] == '"' {
                let start_line = line;
                let content_start = j + 1;
                let mut k = content_start;
                let mut end = n;
                while k < n {
                    if chars[k] == '"' {
                        let mut close = 0usize;
                        while k + 1 + close < n
                            && close < hashes
                            && chars[k + 1 + close] == '#'
                        {
                            close += 1;
                        }
                        if close == hashes {
                            end = k;
                            k = k + 1 + hashes;
                            break;
                        }
                    }
                    k += 1;
                }
                let content: String = chars[content_start..end.min(n)].iter().collect();
                literals.push((start_line, content));
                for idx in i..k.min(n) {
                    if chars[idx] == '\n' {
                        line += 1;
                    }
                    blank(&mut out, idx);
                }
                i = k.min(n);
                continue;
            }
        }
        if c == '"' {
            let start_line = line;
            let mut buf = String::new();
            blank(&mut out, i);
            i += 1;
            while i < n {
                if chars[i] == '\\' {
                    if i + 1 < n && chars[i + 1] == '\n' {
                        line += 1;
                        blank(&mut out, i);
                        blank(&mut out, i + 1);
                        i += 2;
                        continue;
                    }
                    if i + 1 < n {
                        buf.push(chars[i + 1]);
                        blank(&mut out, i);
                        blank(&mut out, i + 1);
                    }
                    i += 2;
                    continue;
                }
                if chars[i] == '"' {
                    blank(&mut out, i);
                    i += 1;
                    break;
                }
                if chars[i] == '\n' {
                    line += 1;
                    i += 1;
                    continue;
                }
                buf.push(chars[i]);
                blank(&mut out, i);
                i += 1;
            }
            literals.push((start_line, buf));
            continue;
        }
        if c == '\'' {
            // Rust lifetime `'a` vs char `'a'` vs строка `'...'` (TS/JS).
            let next = chars.get(i + 1).copied();
            let after = chars.get(i + 2).copied();
            if next.is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_') {
                if after == Some('\'') {
                    // char literal 'a'
                    blank(&mut out, i);
                    blank(&mut out, i + 1);
                    blank(&mut out, i + 2);
                    i += 3;
                    continue;
                }
                if next == Some('\\') || after == Some('\\') {
                    // escaped char literal — ниже общий путь строки/литерала
                } else {
                    // lifetime
                    i += 1;
                    continue;
                }
            }
            let start_line = line;
            let mut buf = String::new();
            blank(&mut out, i);
            i += 1;
            while i < n {
                if chars[i] == '\\' {
                    if i + 1 < n {
                        buf.push(chars[i + 1]);
                        blank(&mut out, i);
                        blank(&mut out, i + 1);
                    }
                    i += 2;
                    continue;
                }
                if chars[i] == '\'' {
                    blank(&mut out, i);
                    i += 1;
                    break;
                }
                if chars[i] == '\n' {
                    line += 1;
                    i += 1;
                    continue;
                }
                buf.push(chars[i]);
                blank(&mut out, i);
                i += 1;
            }
            literals.push((start_line, buf));
            continue;
        }
        if c == '\n' {
            line += 1;
        }
        i += 1;
    }

    let text: String = out.into_iter().collect();
    let lines = text.split('\n').map(str::to_string).collect();
    Scanned { lines, literals }
}

fn norm_ws(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// M5 — дубли блоков (окна W строк между разными файлами)
// ---------------------------------------------------------------------------

fn m5_duplicate_windows(
    input: &MetricsInput,
    scans: &BTreeMap<String, Scanned>,
    out: &mut MetricsResult,
) {
    const W: usize = 10;
    let root = input.root;
    let mut file_list: Vec<String> = Vec::new();
    for (rel, summary) in &root.index.files {
        if matches!(summary.class, FileClass::Prod | FileClass::Test)
            && (summary.kind == FileKind::Rust || is_ts_file(summary.kind))
        {
            file_list.push(rel.clone());
        }
    }

    // hash → [(file_idx, start_line)]
    let mut windows: BTreeMap<u64, Vec<(u32, u32)>> = BTreeMap::new();
    for (idx, rel) in file_list.iter().enumerate() {
        let Some(scanned) = scans.get(rel) else { continue };
        let mut lines: Vec<(u32, String)> = Vec::new();
        for (i, raw) in scanned.lines.iter().enumerate() {
            let norm = norm_ws(raw);
            if !norm.chars().any(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
                continue;
            }
            lines.push((i as u32 + 1, norm));
        }
        if lines.len() < W {
            continue;
        }
        for start in 0..=lines.len() - W {
            let mut hasher = Sha256::new();
            for (_, l) in &lines[start..start + W] {
                hasher.update(l.as_bytes());
                hasher.update(b"\n");
            }
            let digest = hasher.finalize();
            let key = u64::from_be_bytes(digest[..8].try_into().expect("8 bytes"));
            windows.entry(key).or_default().push((idx as u32, lines[start].0));
        }
    }

    // pair → [(start1, start2)]
    let mut pairs: BTreeMap<(u32, u32), Vec<(u32, u32)>> = BTreeMap::new();
    for entries in windows.values() {
        if entries.len() < 2 {
            continue;
        }
        let mut by_file: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (f, l) in entries {
            by_file.entry(*f).or_default().push(*l);
        }
        let fs: Vec<u32> = by_file.keys().copied().collect();
        if fs.len() < 2 {
            continue;
        }
        for a in 0..fs.len() {
            for b in a + 1..fs.len() {
                for l1 in &by_file[&fs[a]] {
                    for l2 in &by_file[&fs[b]] {
                        pairs
                            .entry((fs[a], fs[b]))
                            .or_default()
                            .push((*l1, *l2));
                    }
                }
            }
        }
    }

    struct Range {
        f1: String,
        a1: u32,
        b1: u32,
        f2: String,
        a2: u32,
        b2: u32,
        lines: u32,
    }
    let mut ranges: Vec<Range> = Vec::new();
    for ((f1, f2), list) in pairs {
        let mut by_delta: BTreeMap<i64, Vec<u32>> = BTreeMap::new();
        for (a1, a2) in list {
            by_delta.entry(a2 as i64 - a1 as i64).or_default().push(a1);
        }
        for (delta, mut starts) in by_delta {
            starts.sort_unstable();
            starts.dedup();
            let mut cur: Vec<u32> = vec![starts[0]];
            let mut flush = |cur: &[u32]| {
                let first = cur[0];
                let last = *cur.last().unwrap();
                ranges.push(Range {
                    f1: file_list[f1 as usize].clone(),
                    a1: first,
                    b1: last + W as u32 - 1,
                    f2: file_list[f2 as usize].clone(),
                    a2: (first as i64 + delta) as u32,
                    b2: (last as i64 + delta) as u32 + W as u32 - 1,
                    lines: last - first + W as u32,
                });
            };
            for s in starts.into_iter().skip(1) {
                if s - *cur.last().unwrap() <= W as u32 {
                    cur.push(s);
                } else {
                    flush(&cur);
                    cur = vec![s];
                }
            }
            flush(&cur);
        }
    }
    ranges.sort_by(|a, b| {
        b.lines
            .cmp(&a.lines)
            .then_with(|| (&a.f1, a.a1, &a.f2, a.a2).cmp(&(&b.f1, b.a1, &b.f2, b.a2)))
    });
    let detail: Vec<Value> = ranges
        .iter()
        .take(50)
        .map(|r| {
            json!({
                "lines": r.lines,
                "file1": r.f1, "start1": r.a1, "end1": r.b1,
                "file2": r.f2, "start2": r.a2, "end2": r.b2,
            })
        })
        .collect();
    out.metrics.insert("m5.ranges".into(), ranges.len() as u64);
    out.details.insert("m5".into(), json!({ "window": W, "ranges": detail }));
}

// ---------------------------------------------------------------------------
// M6 — дубли строковых литералов
// ---------------------------------------------------------------------------

fn m6_duplicate_literals(
    input: &MetricsInput,
    scans: &BTreeMap<String, Scanned>,
    out: &mut MetricsResult,
) {
    const MIN_LEN: usize = 40;
    let root = input.root;
    let mut map: BTreeMap<String, Vec<(String, u32)>> = BTreeMap::new();
    for (rel, summary) in &root.index.files {
        if !matches!(summary.class, FileClass::Prod | FileClass::Test)
            || !(summary.kind == FileKind::Rust || is_ts_file(summary.kind))
        {
            continue;
        }
        let Some(scanned) = scans.get(rel) else { continue };
        for (line, literal) in &scanned.literals {
            let t = literal.trim();
            if t.chars().count() >= MIN_LEN {
                map.entry(t.to_string())
                    .or_default()
                    .push((rel.clone(), *line));
            }
        }
    }
    let mut multi: Vec<(String, Vec<(String, u32)>)> = map
        .into_iter()
        .filter(|(_, v)| {
            let files: BTreeSet<&String> = v.iter().map(|(f, _)| f).collect();
            files.len() > 1
        })
        .collect();
    multi.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    let detail: Vec<Value> = multi
        .iter()
        .take(30)
        .map(|(literal, hits)| {
            let files: BTreeSet<&String> = hits.iter().map(|(f, _)| f).collect();
            json!({
                "literal": literal.chars().take(100).collect::<String>(),
                "files": files.len(),
                "sites": hits.iter().take(6).map(|(f, l)| format!("{f}:{l}")).collect::<Vec<_>>(),
            })
        })
        .collect();
    out.metrics.insert("m6.literals".into(), multi.len() as u64);
    out.details
        .insert("m6".into(), json!({ "min_len": MIN_LEN, "literals": detail }));
}

// ---------------------------------------------------------------------------
// M7 — tauri-команды: регистрация + build.rs COMMANDS
// ---------------------------------------------------------------------------

fn m7_tauri_commands(input: &MetricsInput, out: &mut MetricsResult) {
    let root = input.root;
    let mut commands: Vec<(String, String, u32)> = Vec::new();
    let mut handlers: BTreeSet<String> = BTreeSet::new();
    for (rel, file_facts) in &root.facts {
        let Some(rust) = &file_facts.rust else { continue };
        for f in &rust.fns {
            if f.attrs.iter().any(|a| a == "command") && !f.is_test {
                commands.push((f.name.clone(), rel.clone(), f.span.start_line));
            }
        }
        for h in &rust.handler_commands {
            handlers.insert(h.clone());
        }
    }
    let mut unregistered: Vec<Value> = Vec::new();
    let mut registered = 0u64;
    for (name, rel, line) in &commands {
        if handlers.contains(name) {
            registered += 1;
        } else {
            unregistered.push(json!({ "name": name, "file": rel, "line": line }));
        }
    }
    unregistered.sort_by(|a, b| {
        (a["file"].as_str(), a["line"].as_u64(), a["name"].as_str())
            .cmp(&(b["file"].as_str(), b["line"].as_u64(), b["name"].as_str()))
    });

    // build.rs COMMANDS ↔ команды крейта (ближайший манифест).
    let mut manifest_dirs: Vec<String> = root
        .index
        .manifests
        .iter()
        .filter(|m| m.package.is_some())
        .map(|m| dir_of(&m.rel_path))
        .collect();
    manifest_dirs.sort_by_key(|d| std::cmp::Reverse(d.len()));
    let owner_dir = |rel: &str| -> String {
        manifest_dirs
            .iter()
            .find(|d| d.is_empty() || rel.starts_with(&format!("{d}/")))
            .cloned()
            .unwrap_or_default()
    };

    let mut build_total = 0u64;
    let mut mismatches: Vec<Value> = Vec::new();
    let mut mismatch_count = 0u64;
    for (build_rel, list) in &root.index.build_commands {
        let crate_dir = owner_dir(build_rel);
        let crate_cmds: BTreeSet<&str> = commands
            .iter()
            .filter(|(_, rel, _)| owner_dir(rel) == crate_dir)
            .map(|(n, _, _)| n.as_str())
            .collect();
        let listed: BTreeSet<&str> = list.iter().map(String::as_str).collect();
        let missing: Vec<String> = crate_cmds
            .iter()
            .filter(|n| !listed.contains(*n))
            .map(|s| s.to_string())
            .collect();
        let extra: Vec<String> = listed
            .iter()
            .filter(|n| !crate_cmds.contains(*n))
            .map(|s| s.to_string())
            .collect();
        build_total += list.len() as u64;
        if !missing.is_empty() || !extra.is_empty() {
            mismatch_count += (missing.len() + extra.len()) as u64;
            mismatches.push(json!({
                "build_rs": build_rel,
                "missing_in_build_rs": missing,
                "extra_in_build_rs": extra,
            }));
        }
    }

    out.metrics.insert("m7.commands".into(), commands.len() as u64);
    out.metrics.insert("m7.registered".into(), registered);
    out.metrics
        .insert("m7.unregistered".into(), unregistered.len() as u64);
    out.metrics
        .insert("m7.build_commands".into(), build_total);
    out.metrics
        .insert("m7.build_mismatch".into(), mismatch_count);
    out.details.insert(
        "m7".into(),
        json!({
            "commands": commands.len(),
            "registered": registered,
            "handler_names": handlers.len(),
            "unregistered": unregistered,
            "build_mismatches": mismatches,
        }),
    );
}

// ---------------------------------------------------------------------------
// M8 — Cargo-deps per-crate + dep_ignored
// ---------------------------------------------------------------------------

fn m8_cargo_deps(input: &MetricsInput, out: &mut MetricsResult) {
    let root = input.root;
    let ignored: BTreeSet<&str> = input
        .scope
        .dep_ignored
        .iter()
        .map(String::as_str)
        .collect();

    // Глобальная карта токен → файлы по всем first-party .rs (Generated пропущен).
    // Текст без комментариев/строк — поэтому `thiserror` в `#[derive(thiserror::Error)]`
    // виден, а упоминание в комментарии нет. Проверка ПЕР-КРЕЙТ: файл принадлежит
    // самому длинному манифесту-префиксу, и токен ищется только в его файлах.
    let rs_tok = rust_token_files(root);
    let gen_globs = generated_globset(input.policy);
    let mut manifest_dirs: Vec<String> = root
        .index
        .manifests
        .iter()
        .filter(|m| m.package.is_some())
        .map(|m| dir_of(&m.rel_path))
        .collect();
    manifest_dirs.sort_by_key(|d| std::cmp::Reverse(d.len()));
    let owner_dir = |rel: &str| -> String {
        manifest_dirs
            .iter()
            .find(|d| d.is_empty() || rel.starts_with(&format!("{d}/")))
            .cloned()
            .unwrap_or_default()
    };

    let mut deps_total = 0u64;
    let mut unused: Vec<Value> = Vec::new();
    let mut only_tests: Vec<Value> = Vec::new();
    let mut feature_only: Vec<Value> = Vec::new();
    let mut ignored_hits = 0u64;

    for manifest in &root.index.manifests {
        if manifest.package.is_none() {
            continue;
        }
        // Вендоренные/сгенерированные манифесты не аудируем: их живость решает upstream
        // (`gpui-kit/vendor/**` давал ложные «unused» на чужом коде).
        if gen_globs.is_match(&manifest.rel_path)
            || root
                .index
                .files
                .get(&manifest.rel_path)
                .is_some_and(|s| s.class == FileClass::Generated)
        {
            continue;
        }
        let crate_dir = dir_of(&manifest.rel_path);
        let manifest_text = read_rel(&root.index.root, &manifest.rel_path);
        for dep in &manifest.deps {
            deps_total += 1;
            if ignored.contains(dep.name.as_str())
                || ignored.contains(dep.use_name.as_str())
                || dep
                    .package
                    .as_deref()
                    .is_some_and(|p| ignored.contains(p))
            {
                ignored_hits += 1;
                continue;
            }
            let where_used = rs_tok.get(&dep.use_name);
            let used_any = where_used
                .is_some_and(|files| files.iter().any(|f| owner_dir(f) == crate_dir));
            let used_prod = where_used.is_some_and(|files| {
                files
                    .iter()
                    .any(|f| owner_dir(f) == crate_dir && !is_test_path(f))
            });
            let section = match dep.kind {
                DepKind::Normal => "dependencies",
                DepKind::Dev => "dev-dependencies",
                DepKind::Build => "build-dependencies",
                DepKind::Peer => "peer",
                DepKind::Optional => "optional",
            };
            if !used_any {
                let feature_needle = format!("dep:{}", dep.name);
                if manifest_text.contains(&feature_needle) {
                    feature_only.push(json!({
                        "manifest": manifest.rel_path, "dep": dep.name,
                    }));
                } else {
                    unused.push(json!({
                        "manifest": manifest.rel_path,
                        "section": section,
                        "dep": dep.name,
                        "use_name": dep.use_name,
                        "package": dep.package,
                        "optional": dep.optional,
                        "target": dep.target,
                    }));
                }
            } else if dep.kind == DepKind::Normal && !used_prod {
                only_tests.push(json!({
                    "manifest": manifest.rel_path, "dep": dep.name,
                }));
            }
        }
    }

    out.metrics.insert("m8.deps_total".into(), deps_total);
    out.metrics.insert("m8.unused".into(), unused.len() as u64);
    out.metrics
        .insert("m8.only_tests".into(), only_tests.len() as u64);
    out.metrics
        .insert("m8.feature_only".into(), feature_only.len() as u64);
    out.metrics.insert("m8.dep_ignored".into(), ignored_hits);
    out.details.insert(
        "m8".into(),
        json!({
            "unused": unused,
            "only_tests": only_tests,
            "feature_only": feature_only,
        }),
    );
}

// ---------------------------------------------------------------------------
// M9 — дубли версий по Cargo.lock
// ---------------------------------------------------------------------------

fn m9_lock_duplicates(input: &MetricsInput, out: &mut MetricsResult) {
    let root = input.root;
    let Some(lock_path) = &root.index.cargo_lock else {
        out.unchecked.push(Unchecked {
            check: "m9.lock_duplicates".into(),
            reason: "Cargo.lock не найден (ни в корне, ни в предках)".into(),
        });
        return;
    };
    let text = std::fs::read_to_string(lock_path).unwrap_or_default();
    let mut by_name: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut packages = 0u64;
    let mut current_name: Option<String> = None;
    let mut in_package = false;
    for line in text.lines() {
        let t = line.trim();
        if t == "[[package]]" {
            in_package = true;
            current_name = None;
            continue;
        }
        if t.starts_with('[') {
            in_package = false;
            continue;
        }
        if !in_package {
            continue;
        }
        if let Some(v) = t.strip_prefix("name = \"") {
            current_name = v.strip_suffix('"').map(str::to_string);
        } else if let Some(v) = t.strip_prefix("version = \"") {
            if let (Some(name), Some(version)) =
                (current_name.as_ref(), v.strip_suffix('"'))
            {
                packages += 1;
                by_name
                    .entry(name.clone())
                    .or_default()
                    .insert(version.to_string());
                current_name = None;
            }
        }
    }
    let mut dups: Vec<(String, Vec<String>)> = by_name
        .into_iter()
        .filter(|(_, vs)| vs.len() > 1)
        .map(|(n, vs)| (n, vs.into_iter().collect()))
        .collect();
    dups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    let detail: Vec<Value> = dups
        .iter()
        .take(60)
        .map(|(n, vs)| json!({ "name": n, "versions": vs }))
        .collect();
    let lock_rel = Path::new(lock_path)
        .strip_prefix(&root.index.root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| lock_path.clone());
    out.metrics.insert("m9.packages".into(), packages);
    out.metrics.insert("m9.dup_names".into(), dups.len() as u64);
    out.details.insert(
        "m9".into(),
        json!({ "lock": lock_rel, "dup_names": detail }),
    );
}

// ---------------------------------------------------------------------------
// M10 — npm-deps без упоминаний (generated исключён)
// ---------------------------------------------------------------------------

pub(crate) fn npm_names(spec: &str) -> Vec<String> {
    if let Some(tail) = spec.strip_prefix("@types/") {
        vec![spec.to_string(), tail.to_string()]
    } else if spec.starts_with('@') && spec.contains('/') {
        vec![
            spec.to_string(),
            spec.split_once('/').map(|(_, t)| t.to_string()).unwrap_or_default(),
        ]
    } else {
        vec![spec.to_string()]
    }
}

/// Текст пакета для проверки npm-зависимостей: first-party TS/JS (Generated
/// исключён) + значения `scripts` из package.json (там живут `tsc`, `biome` и т.п.).
pub(crate) fn npm_hay(root: &RootData, base: &str, manifest_rel: &str) -> String {
    let mut hay = String::new();
    for (rel, summary) in &root.index.files {
        if summary.class == FileClass::Generated || !is_ts_file(summary.kind) {
            continue;
        }
        if !base.is_empty() && !rel.starts_with(&format!("{base}/")) {
            continue;
        }
        hay.push_str(&read_rel(&root.index.root, rel));
        hay.push('\n');
    }
    // Значения scripts (Python включал их в поиск; NpmManifest хранит только ключи).
    let raw = read_rel(&root.index.root, manifest_rel);
    if let Ok(value) = serde_json::from_str::<Value>(&raw) {
        if let Some(scripts) = value.get("scripts").and_then(|s| s.as_object()) {
            for v in scripts.values() {
                if let Some(s) = v.as_str() {
                    hay.push(' ');
                    hay.push_str(s);
                }
            }
        }
    }
    hay
}

fn m10_npm_deps(input: &MetricsInput, out: &mut MetricsResult) {
    let root = input.root;
    let mut total = 0u64;
    let mut missing: Vec<Value> = Vec::new();
    for manifest in &root.index.npm {
        let base = dir_of(&manifest.rel_path);
        let hay = npm_hay(root, &base, &manifest.rel_path);
        for dep in &manifest.deps {
            if !matches!(dep.kind, DepKind::Normal | DepKind::Dev) {
                continue;
            }
            total += 1;
            if npm_names(&dep.name).iter().any(|c| hay.contains(c)) {
                continue;
            }
            missing.push(json!({
                "package_json": manifest.rel_path,
                "dep": dep.name,
                "kind": if dep.kind == DepKind::Normal { "deps" } else { "devDeps" },
            }));
        }
    }
    out.metrics.insert("m10.deps_total".into(), total);
    out.metrics.insert("m10.unused".into(), missing.len() as u64);
    out.details.insert("m10".into(), json!({ "unused": missing }));
}

// ---------------------------------------------------------------------------
// M11 — TS/JS-экспорты без импортёров (generated исключён)
// ---------------------------------------------------------------------------

fn is_barrel(text: &str) -> bool {
    let mut has_export_from = false;
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
            continue;
        }
        if t.starts_with("import ") || t.starts_with("import{") || t.starts_with("import'") {
            continue;
        }
        if (t.starts_with("export ") || t.starts_with("export{"))
            && (t.contains(" from ") || t.contains(" from\"") || t.contains(" from'") || t.starts_with("export *"))
        {
            has_export_from = true;
            continue;
        }
        return false;
    }
    has_export_from
}

fn m11_ts_exports(input: &MetricsInput, out: &mut MetricsResult) {
    let root = input.root;
    let mut ts_files: Vec<String> = Vec::new();
    for (rel, summary) in &root.index.files {
        if summary.class != FileClass::Generated && is_ts_file(summary.kind) {
            ts_files.push(rel.clone());
        }
    }
    // file → исходник (читается один раз)
    let sources: BTreeMap<String, String> = ts_files
        .iter()
        .map(|rel| (rel.clone(), read_rel(&root.index.root, rel)))
        .collect();

    let mut occ: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (rel, text) in &sources {
        for name in tokenize(text, true) {
            occ.entry(name).or_default().insert(rel.clone());
        }
    }
    let barrels: BTreeSet<String> = sources
        .iter()
        .filter(|(_, text)| is_barrel(text))
        .map(|(rel, _)| rel.clone())
        .collect();

    let mut exports_total = 0u64;
    let mut dead: Vec<Value> = Vec::new();
    let mut weak: Vec<Value> = Vec::new();
    for rel in &ts_files {
        let Some(file_facts) = root.facts.get(rel) else { continue };
        let Some(ts) = &file_facts.ts else { continue };
        for name in &ts.exports {
            exports_total += 1;
            let where_: BTreeSet<&String> = occ
                .get(name)
                .map(|set| set.iter().filter(|f| f.as_str() != rel.as_str()).collect())
                .unwrap_or_default();
            if where_.is_empty() {
                dead.push(json!({ "name": name, "file": rel, "why": "импортёров нет" }));
            } else if where_.iter().all(|f| barrels.contains(f.as_str())) {
                weak.push(json!({ "name": name, "file": rel, "why": "только баррель/export *" }));
            }
        }
    }
    dead.sort_by(|a, b| {
        (a["file"].as_str(), a["name"].as_str()).cmp(&(b["file"].as_str(), b["name"].as_str()))
    });
    weak.sort_by(|a, b| {
        (a["file"].as_str(), a["name"].as_str()).cmp(&(b["file"].as_str(), b["name"].as_str()))
    });
    out.metrics.insert("m11.exports".into(), exports_total);
    out.metrics.insert("m11.dead".into(), dead.len() as u64);
    out.metrics.insert("m11.weak".into(), weak.len() as u64);
    out.details.insert(
        "m11".into(),
        json!({
            "files": ts_files.len(),
            "barrels": barrels.len(),
            "dead": dead.iter().take(100).collect::<Vec<_>>(),
            "weak": weak.iter().take(50).collect::<Vec<_>>(),
        }),
    );
}

// ---------------------------------------------------------------------------
// M12 — advisory-чеклист гигиены репозитория
// ---------------------------------------------------------------------------

fn walk_named(root: &Path, names: &[&str], skip_dirs: &BTreeSet<String>, depth: usize, out: &mut Vec<String>) {
    if depth > 6 {
        return;
    }
    let Ok(read) = std::fs::read_dir(root) else { return };
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            if name.starts_with('.') || skip_dirs.contains(&name) {
                continue;
            }
            walk_named(&path, names, skip_dirs, depth + 1, out);
        } else if names.contains(&name.as_str()) {
            out.push(path.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// Рекурсивный сбор файлов с заданными расширениями (без ведущей точки),
/// уважая skip_dirs и лимит глубины. Возвращает пути как есть (абсолютные).
fn walk_ext(root: &Path, exts: &[&str], skip_dirs: &BTreeSet<String>, depth: usize, out: &mut Vec<String>) {
    if depth > 6 {
        return;
    }
    let Ok(read) = std::fs::read_dir(root) else { return };
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            if name.starts_with('.') || skip_dirs.contains(&name) {
                continue;
            }
            walk_ext(&path, exts, skip_dirs, depth + 1, out);
        } else {
            let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
            if ext.is_some_and(|e| exts.contains(&e.as_str())) {
                out.push(path.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

fn m12_hygiene(input: &MetricsInput, out: &mut MetricsResult) {
    let root = input.root;
    let skip: BTreeSet<String> = input.policy.skip_dirs.iter().cloned().collect();
    let mut found: Vec<String> = Vec::new();
    walk_named(
        &root.index.root,
        &[
            "rust-toolchain.toml",
            "rust-toolchain",
            "deny.toml",
            "justfile",
            "Justfile",
            "Makefile",
            "knip.json",
            "knip.jsonc",
            "biome.json",
            "oxlint.json",
            "pubspec.yaml",
            "Cargo.lock",
            "tauri.conf.json",
        ],
        &skip,
        0,
        &mut found,
    );
    let has_named = |n: &str| -> bool {
        found.iter().any(|p| p.rsplit('/').next() == Some(n))
    };

    let cargo_texts: Vec<String> = root
        .index
        .manifests
        .iter()
        .map(|m| read_rel(&root.index.root, &m.rel_path))
        .collect();
    let cargo_all = cargo_texts.join("\n");
    let pkg_texts: Vec<String> = root
        .index
        .npm
        .iter()
        .map(|m| read_rel(&root.index.root, &m.rel_path))
        .collect();
    let pkg_all = pkg_texts.join("\n");
    let tauri_texts: Vec<String> = found
        .iter()
        .filter(|p| p.ends_with("/tauri.conf.json") || p.ends_with("tauri.conf.json"))
        .map(|p| std::fs::read_to_string(p).unwrap_or_default())
        .collect();

    let root_entries: BTreeSet<String> = std::fs::read_dir(&root.index.root)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();

    let checks: Vec<(&str, bool, &str)> = vec![
        (
            "[lints] / unreachable_pub",
            cargo_all.contains("[lints") || cargo_all.contains("[workspace.lints") || cargo_all.contains("unreachable_pub"),
            "видимость сужается линтом, а не только аудитом",
        ),
        (
            "clippy pedantic",
            cargo_all.contains("pedantic"),
            "[workspace.lints.clippy] pedantic",
        ),
        (
            "rust-toolchain.toml",
            has_named("rust-toolchain.toml") || has_named("rust-toolchain"),
            "фиксация тулчейна",
        ),
        (
            "deny.toml (cargo-deny)",
            has_named("deny.toml"),
            "лицензии/версии/advisories",
        ),
        (
            "justfile / CI-гейт",
            has_named("justfile")
                || has_named("Justfile")
                || has_named("Makefile")
                || root_entries.contains(".github")
                || root_entries.contains(".gitlab-ci.yml"),
            "автопрогон гейтов",
        ),
        (
            "tauri removeUnusedCommands",
            tauri_texts.iter().any(|t| t.contains("removeUnusedCommands")),
            "вырезает неиспользуемые команды плагинов из бандла",
        ),
        (
            "knip / oxlint / biome",
            has_named("knip.json")
                || has_named("knip.jsonc")
                || has_named("biome.json")
                || has_named("oxlint.json")
                || pkg_all.contains("\"knip\"")
                || pkg_all.contains("\"oxlint\"")
                || pkg_all.contains("\"eslint\"")
                || pkg_all.contains("\"biome\""),
            "мёртвые файлы/экспорты/npm-пакеты фронта",
        ),
        (
            "Cargo.lock в репо",
            root.index.cargo_lock.is_some() || has_named("Cargo.lock"),
            "база для M9",
        ),
        (
            "pubspec.yaml (Dart)",
            has_named("pubspec.yaml"),
            "раздел спеца про Flutter применим",
        ),
    ];
    let have = checks.iter().filter(|(_, ok, _)| *ok).count() as u64;
    let details: Vec<Value> = checks
        .iter()
        .map(|(label, ok, what)| json!({ "check": label, "present": ok, "what": what }))
        .collect();
    out.metrics.insert("m12.practices_have".into(), have);
    out.metrics
        .insert("m12.practices_total".into(), checks.len() as u64);
    out.details.insert("m12".into(), json!({ "checks": details }));
}
