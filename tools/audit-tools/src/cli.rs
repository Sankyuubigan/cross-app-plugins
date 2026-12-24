//! CLI-ядро L1 (`audit-tools`): парсинг флагов без внешних крейтов, сборка отчёта
//! (`audit`) и гейт (`gate` — этап 6). L0-обёртка `agent-tools audit` вызывает те же
//! функции; коды возврата: 0 — ок, 1 — гейт/находки, 2 — ошибка конфига/аргументов.

use crate::discovery::{discover, DiscoveryInput, RootData};
use crate::index::{FileClass, Index, IndexOptions};
use crate::metrics::{compute_metrics, MetricsInput};
use crate::model::{AuditReport, CandidateKind, Unchecked};
use crate::pipeline::{analyze, load_facts};
use crate::policy::{load_policy, load_scope, Policy, Scope};
use crate::ranking::rank_candidates;
use crate::render::{render_json, render_text};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct AuditOptions {
    pub root: PathBuf,
    pub src: String,
    pub related_roots: Vec<PathBuf>,
    pub policy_path: Option<PathBuf>,
    pub scope_path: Option<PathBuf>,
    pub no_cache: bool,
    pub respect_gitignore: bool,
    pub top: usize,
    pub json: bool,
    pub timing: bool,
}

impl Default for AuditOptions {
    fn default() -> Self {
        Self {
            root: PathBuf::from("."),
            src: ".".into(),
            related_roots: Vec::new(),
            policy_path: None,
            scope_path: None,
            no_cache: false,
            respect_gitignore: false,
            top: 20,
            json: false,
            timing: false,
        }
    }
}

pub fn build_root(
    path: &Path,
    policy: &Policy,
    no_cache: bool,
    respect_gitignore: bool,
    src_dirs: &[String],
) -> RootData {
    let mut opts = IndexOptions::new(path.to_path_buf());
    opts.policy = policy.clone();
    opts.no_cache = no_cache;
    opts.respect_gitignore = respect_gitignore;
    if !src_dirs.is_empty() {
        opts.src_dirs = src_dirs.to_vec();
    }
    let index = Index::build(opts);
    let facts = load_facts(&index);
    let graph = analyze(&index, &facts);
    RootData { index, facts, graph }
}

pub fn resolve_policy_path(opts: &AuditOptions) -> PathBuf {
    if let Some(p) = &opts.policy_path {
        return p.clone();
    }
    let cwd_default = PathBuf::from("scripts/code-audit/policy.toml");
    if cwd_default.exists() {
        return cwd_default;
    }
    PathBuf::from("policy.toml")
}

pub fn root_basename(root: &Path) -> String {
    // `--root .` (и `..`) не имеют file_name: без канонизации имя репозитория
    // становилось «repo», ломая авто-scope `scopes/<repo>.toml` и поиск нормы
    // в baseline.json. Канонизируем только в этом случае — явный путь не трогаем.
    let direct = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|n| !n.is_empty() && n != "." && n != "..");
    if let Some(name) = direct {
        return name;
    }
    std::fs::canonicalize(root)
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| "repo".to_string())
}

/// Полный прогон аудита (Index→facts→graph→discovery→metrics→ranking→report).
pub fn run_audit(opts: &AuditOptions) -> Result<AuditReport, String> {
    let started = Instant::now();
    let policy_path = resolve_policy_path(opts);
    let policy = load_policy(&policy_path).map_err(|e| format!("policy: {e}"))?;
    let policy_display = policy_path.to_string_lossy().replace('\\', "/");

    // Scope: явный файл, либо auto scopes/<basename>.toml рядом с policy, либо пустой.
    let mut scope_file: Option<String> = None;
    let mut scope = if let Some(p) = &opts.scope_path {
        scope_file = Some(p.to_string_lossy().replace('\\', "/"));
        load_scope(p).map_err(|e| format!("scope: {e}"))?
    } else {
        let auto = policy_path
            .parent()
            .map(|d| d.join("scopes").join(format!("{}.toml", root_basename(&opts.root))));
        if let Some(path) = auto.filter(|p| p.exists()) {
            scope_file = Some(path.to_string_lossy().replace('\\', "/"));
            load_scope(&path).map_err(|e| format!("scope: {e}"))?
        } else {
            Scope {
                schema: crate::model::SCHEMA_VERSION,
                project: root_basename(&opts.root),
                related_roots: Vec::new(),
                public_api: false,
                dep_ignored: Vec::new(),
                keep: Vec::new(),
                retired: Vec::new(),
            }
        }
    };
    if !opts.related_roots.is_empty() {
        scope.related_roots = opts
            .related_roots
            .iter()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .collect();
    }
    scope.validate("scope").map_err(|e| format!("scope: {e}"))?;

    let src_dirs: Vec<String> = opts
        .src
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let root_data = build_root(
        &opts.root,
        &policy,
        opts.no_cache,
        opts.respect_gitignore,
        &src_dirs,
    );

    // Related roots: явные CLI-флаги, иначе scope.related_roots (если каталоги существуют).
    let related_paths: Vec<PathBuf> = if !opts.related_roots.is_empty() {
        opts.related_roots.clone()
    } else {
        scope
            .related_roots
            .iter()
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .collect()
    };
    let mut related: Vec<RootData> = Vec::new();
    for path in &related_paths {
        related.push(build_root(path, &policy, opts.no_cache, opts.respect_gitignore, &[".".to_string()]));
    }

    let disc = discover(&DiscoveryInput {
        root: &root_data,
        related: &related,
        policy: &policy,
        scope: &scope,
    });
    let metrics = compute_metrics(&MetricsInput {
        root: &root_data,
        related: &related,
        policy: &policy,
        scope: &scope,
    });

    let base = root_data.index.base_lines();
    let mut report = AuditReport::new(
        root_data.index.root.to_string_lossy().replace('\\', "/"),
        opts.src.clone(),
    );
    report.related_roots = related_paths
        .iter()
        .map(|p| {
            std::fs::canonicalize(p)
                .unwrap_or_else(|_| p.clone())
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    report.policy_file = Some(policy_display);
    report.scope_file = scope_file;
    report.cargo_lock = root_data.index.cargo_lock.clone();
    report.base_lines = base;

    // Счётчики кандидатов M13 по видам + общий.
    let mut by_kind: BTreeMap<String, u64> = BTreeMap::new();
    for c in &disc.candidates {
        let key = serde_json::to_value(c.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "unknown".to_string());
        *by_kind.entry(key).or_default() += 1;
    }
    report
        .metrics
        .insert("m13.candidates".into(), disc.candidates.len() as u64);
    // Число keep-якорей (рост — регрессия в gate, ТЗ §3.2-3).
    report
        .metrics
        .insert("m13.keep_count".into(), scope.keep.len() as u64);
    for (kind, count) in by_kind {
        report.metrics.insert(format!("m13.kind.{kind}"), count);
    }
    report.metrics.extend(metrics.metrics.clone());
    report.details = metrics.details.clone();

    // Top-N по рейтингу; `--top 0` → все кандидаты.
    let mut candidates = disc.candidates;
    let top = if opts.top == 0 { None } else { Some(opts.top) };
    report.candidates = rank_candidates(&mut candidates, base.prod, top);

    report.cycles = root_data.graph.cycles.clone();
    report.unresolved_targets = root_data.graph.unresolved_targets.clone();
    report.unresolved_targets.extend(disc.unresolved_targets.clone());

    report.unchecked.extend(root_data.index.unchecked.clone());
    report.unchecked.extend(metrics.unchecked.clone());
    report.unchecked.extend(disc.unchecked.clone());
    for (i, rel_root) in related.iter().enumerate() {
        let label = related_paths
            .get(i)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        for u in &rel_root.index.unchecked {
            report.unchecked.push(Unchecked {
                check: format!("related:{label}:{}", u.check),
                reason: u.reason.clone(),
            });
        }
    }

    report.warnings.extend(root_data.index.warnings.clone());
    report.warnings.extend(root_data.graph.warnings.clone());
    for (i, rel_root) in related.iter().enumerate() {
        let label = related_paths
            .get(i)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        for w in &rel_root.index.warnings {
            report.warnings.push(format!("related:{label}: {w}"));
        }
        for w in &rel_root.graph.warnings {
            report.warnings.push(format!("related:{label}: {w}"));
        }
    }

    if opts.timing {
        report.timing_ms = Some(started.elapsed().as_millis() as u64);
    }
    Ok(report)
}

/// Парсинг аргументов подкоманды `audit`. Возвращает Ok(None) на `--help`.
pub fn parse_audit_args(args: &[String]) -> Result<Option<AuditOptions>, String> {
    let mut opts = AuditOptions::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let mut next = |name: &str| -> Result<String, String> {
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("флаг {name} требует значения"))
        };
        match arg {
            "-h" | "--help" => return Ok(None),
            "--root" => opts.root = PathBuf::from(next("--root")?),
            "--src" => opts.src = next("--src")?,
            "--related-root" => opts
                .related_roots
                .push(PathBuf::from(next("--related-root")?)),
            "--policy" => opts.policy_path = Some(PathBuf::from(next("--policy")?)),
            "--scope" => opts.scope_path = Some(PathBuf::from(next("--scope")?)),
            "--no-cache" => opts.no_cache = true,
            "--respect-gitignore" => opts.respect_gitignore = true,
            "--json" => opts.json = true,
            "--timing" => opts.timing = true,
            "--top" => {
                let v = next("--top")?;
                opts.top = v
                    .parse::<usize>()
                    .map_err(|_| format!("--top: не число: {v:?}"))?;
            }
            other => return Err(format!("неизвестный аргумент: {other}")),
        }
        i += 1;
    }
    Ok(Some(opts))
}

pub const AUDIT_HELP: &str = "\
audit-tools — статический аудит мёртвого кода (read-only, schema=1)

Использование:
  audit-tools audit [--root DIR] [--src DIRS] [--related-root DIR]...
                    [--policy FILE] [--scope FILE] [--no-cache] [--respect-gitignore]
                    [--top N] [--json] [--timing]
  audit-tools gate  [--root DIR] ... [--baseline FILE] [--update] [--only CHECK]...
                    [--gate-tiers 1,2] [--json]

Коды возврата: 0 — ок, 1 — гейт/находки, 2 — ошибка конфига/аргументов.
";

pub fn parse_and_run(args: &[String]) -> i32 {
    let Some((sub, rest)) = args.split_first() else {
        eprintln!("{AUDIT_HELP}");
        return 2;
    };
    match sub.as_str() {
        "-h" | "--help" => {
            println!("{AUDIT_HELP}");
            0
        }
        "audit" | "code-audit" => match parse_audit_args(rest) {
            Ok(None) => {
                println!("{AUDIT_HELP}");
                0
            }
            Ok(Some(opts)) => match run_audit(&opts) {
                Ok(report) => {
                    if opts.json {
                        match render_json(&report) {
                            Ok(json) => print!("{json}"),
                            Err(e) => {
                                eprintln!("json: {e}");
                                return 2;
                            }
                        }
                    } else {
                        print!("{}", render_text(&report));
                    }
                    0
                }
                Err(e) => {
                    eprintln!("ошибка: {e}");
                    2
                }
            },
            Err(e) => {
                eprintln!("аргументы: {e}\n\n{AUDIT_HELP}");
                2
            }
        },
        "gate" => crate::gate::parse_and_run_gate(rest),
        other => {
            eprintln!("неизвестная подкоманда: {other}\n\n{AUDIT_HELP}");
            2
        }
    }
}

/// Человекочитаемое имя вида кандидата для рендеров/гейта.
pub fn candidate_kind_name(kind: CandidateKind) -> &'static str {
    match kind {
        CandidateKind::OrphanFile => "OrphanFile",
        CandidateKind::DeadIsland => "DeadIsland",
        CandidateKind::UnregisteredTauriCmd => "UnregisteredTauriCmd",
        CandidateKind::UninvokedTauriCmd => "UninvokedTauriCmd",
        CandidateKind::ErrorOnlyStub => "ErrorOnlyStub",
        CandidateKind::EmptyNoopPub => "EmptyNoopPub",
        CandidateKind::ShadowedConstParam => "ShadowedConstParam",
        CandidateKind::DeadPubCluster => "DeadPubCluster",
        CandidateKind::AllowDeadCodeCluster => "AllowDeadCodeCluster",
        CandidateKind::UnusedDep => "UnusedDep",
        CandidateKind::RegistryLiveness => "RegistryLiveness",
        CandidateKind::DeadFlag => "DeadFlag",
        CandidateKind::RetiredConfigField => "RetiredConfigField",
        CandidateKind::OwnerRetired => "OwnerRetired",
        CandidateKind::TestOnlyCluster => "TestOnlyCluster",
        CandidateKind::AdvisoryName => "AdvisoryName",
    }
}

/// Вспомогательное: prod-база (для гейта/отчётов).
pub fn prod_lines(index: &Index) -> u64 {
    index
        .files
        .values()
        .filter(|f| f.class == FileClass::Prod)
        .map(|f| f.lines.physical)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_basename_resolves_dot_and_explicit_path() {
        // `--root .` раньше давал «repo» (file_name у "." = None) и ломал
        // авто-scope/baseline; теперь имя берётся из канонизированного пути.
        let cwd = std::env::current_dir().expect("cwd");
        let want = cwd
            .file_name()
            .expect("у cwd есть имя")
            .to_string_lossy()
            .to_string();
        assert_eq!(root_basename(Path::new(".")), want);
        assert_eq!(
            root_basename(Path::new("D:/Projects/king_orch_3")),
            "king_orch_3"
        );
    }
}
