//! Один ignore-aware обход (ТЗ v2.1 §4.3.1). НЕ `codemap::scan`: здесь
//! Cargo.lock/package-lock индексируются, `--respect-gitignore` по умолчанию false,
//! кап файла пишется в `unchecked[]`, кэш — по (len, mtime_nanos, policy_sha256).

use crate::cache::{Cache, CachedFile};
use crate::config_parse::{
    self, CargoManifest, NpmManifest, Target, TauriConfig, TsConfig,
};
use crate::model::{BaseLines, Unchecked};
use crate::policy::Policy;
use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileClass {
    Prod,
    Test,
    Generated,
    Docs,
    Config,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Jsx,
    Json,
    Toml,
    Markdown,
    Text,
    Lock,
}

impl FileKind {
    pub fn from_rel(rel_path: &str) -> Option<Self> {
        let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
        if matches!(
            name,
            "Cargo.lock" | "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml"
        ) {
            return Some(FileKind::Lock);
        }
        let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())?;
        Some(match ext.as_str() {
            "rs" => FileKind::Rust,
            "ts" | "mts" | "cts" => FileKind::TypeScript,
            "tsx" => FileKind::Tsx,
            "js" | "mjs" | "cjs" => FileKind::JavaScript,
            "jsx" => FileKind::Jsx,
            "json" => FileKind::Json,
            "toml" => FileKind::Toml,
            "md" | "mdx" => FileKind::Markdown,
            "txt" | "rst" => FileKind::Text,
            _ => return None,
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LineCounts {
    pub physical: u64,
    pub non_empty: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FileSummary {
    pub rel_path: String,
    pub len: u64,
    pub mtime_nanos: u128,
    pub class: FileClass,
    pub kind: FileKind,
    pub lines: LineCounts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

pub struct IndexOptions {
    pub root: PathBuf,
    pub src_dirs: Vec<String>,
    pub policy: Policy,
    /// По умолчанию FALSE: локальные gitignored-пробы должны быть видны аудиту.
    pub respect_gitignore: bool,
    pub no_cache: bool,
    pub cache_dir: Option<PathBuf>,
}

impl IndexOptions {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            src_dirs: vec![".".to_string()],
            policy: Policy::default(),
            respect_gitignore: false,
            no_cache: false,
            cache_dir: None,
        }
    }
}

#[derive(Default)]
pub struct Index {
    pub root: PathBuf,
    pub files: BTreeMap<String, FileSummary>,
    pub cargo_lock: Option<String>,
    pub manifests: Vec<CargoManifest>,
    pub npm: Vec<NpmManifest>,
    pub tsconfigs: Vec<TsConfig>,
    pub tauri: Vec<TauriConfig>,
    /// rel_path build.rs -> имена из `const COMMANDS`.
    pub build_commands: BTreeMap<String, Vec<String>>,
    pub unchecked: Vec<Unchecked>,
    pub warnings: Vec<String>,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub policy_sha256: String,
}

impl Index {
    pub fn build(opts: IndexOptions) -> Self {
        let root = std::fs::canonicalize(&opts.root).unwrap_or_else(|_| opts.root.clone());
        let policy_sha256 = policy_sha256(&opts.policy);
        let cache_dir = opts
            .cache_dir
            .clone()
            .unwrap_or_else(|| root.join(".audit-cache"));
        let mut cache = Cache::load(&cache_dir, &policy_sha256, !opts.no_cache);

        let generated = build_globset(&opts.policy.generated_globs);
        let tests = build_globset(&opts.policy.test_globs);
        let mut skip: std::collections::HashSet<String> =
            opts.policy.skip_dirs.iter().cloned().collect();
        skip.insert(".audit-cache".into());
        skip.insert(".git".into());

        let mut index = Index {
            root: root.clone(),
            policy_sha256,
            ..Index::default()
        };

        for src in &opts.src_dirs {
            let base = if src == "." { root.clone() } else { root.join(src) };
            if !base.exists() {
                index.unchecked.push(Unchecked {
                    check: "index.src".into(),
                    reason: format!("src-каталог не существует: {}", base.display()),
                });
                continue;
            }
            let mut builder = WalkBuilder::new(&base);
            builder.standard_filters(false);
            builder.git_ignore(opts.respect_gitignore);
            builder.git_global(opts.respect_gitignore);
            builder.git_exclude(opts.respect_gitignore);
            builder.ignore(opts.respect_gitignore);
            builder.parents(opts.respect_gitignore);
            let skip_for_filter = skip.clone();
            builder.filter_entry(move |entry| allow_entry(entry, &skip_for_filter));

            for result in builder.build() {
                let entry = match result {
                    Ok(e) => e,
                    Err(err) => {
                        index.warnings.push(format!("walk: {err}"));
                        continue;
                    }
                };
                if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                let rel_path = rel_path(&root, entry.path());
                let Some(kind) = FileKind::from_rel(&rel_path) else {
                    continue; // ассеты/бинарь не аудируем (не исходники и не конфиг)
                };
                let Ok(meta) = entry.metadata() else {
                    index.warnings.push(format!("metadata: {rel_path}"));
                    continue;
                };
                let len = meta.len();
                let mtime_nanos = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let class = classify(&rel_path, kind, &generated, &tests);

                if let Some(cached) = cache.get(&rel_path, len, mtime_nanos) {
                    let cached = cached.clone();
                    index.files.insert(
                        rel_path.clone(),
                        FileSummary {
                            rel_path,
                            len,
                            mtime_nanos,
                            class: cached.class,
                            kind: cached.kind,
                            lines: cached.lines,
                            sha256: cached.sha256,
                        },
                    );
                    continue;
                }

                if len > opts.policy.max_file_bytes {
                    index.unchecked.push(Unchecked {
                        check: "index.file_cap".into(),
                        reason: format!(
                            "{rel_path}: {len} байт > max_file_bytes {} (не парсился)",
                            opts.policy.max_file_bytes
                        ),
                    });
                    cache.insert(
                        rel_path.clone(),
                        CachedFile {
                            len,
                            mtime_nanos,
                            class,
                            kind,
                            lines: LineCounts::default(),
                            sha256: None,
                        },
                    );
                    index.files.insert(
                        rel_path.clone(),
                        FileSummary {
                            rel_path,
                            len,
                            mtime_nanos,
                            class,
                            kind,
                            lines: LineCounts::default(),
                            sha256: None,
                        },
                    );
                    continue;
                }

                let bytes = match std::fs::read(entry.path()) {
                    Ok(b) => b,
                    Err(e) => {
                        index.warnings.push(format!("read {rel_path}: {e}"));
                        continue;
                    }
                };
                let text = match String::from_utf8(bytes) {
                    Ok(t) => t,
                    Err(_) => {
                        index.unchecked.push(Unchecked {
                            check: "index.non_utf8".into(),
                            reason: format!("{rel_path}: не UTF-8, строки не посчитаны"),
                        });
                        cache.insert(
                            rel_path.clone(),
                            CachedFile {
                                len,
                                mtime_nanos,
                                class,
                                kind,
                                lines: LineCounts::default(),
                                sha256: None,
                            },
                        );
                        index.files.insert(
                            rel_path.clone(),
                            FileSummary {
                                rel_path,
                                len,
                                mtime_nanos,
                                class,
                                kind,
                                lines: LineCounts::default(),
                                sha256: None,
                            },
                        );
                        continue;
                    }
                };
                let lines = LineCounts {
                    physical: text.lines().count() as u64,
                    non_empty: text.lines().filter(|l| !l.trim().is_empty()).count() as u64,
                };
                let sha = Some(hex_sha256(text.as_bytes()));
                cache.insert(
                    rel_path.clone(),
                    CachedFile {
                        len,
                        mtime_nanos,
                        class,
                        kind,
                        lines,
                        sha256: sha.clone(),
                    },
                );
                index.files.insert(
                    rel_path.clone(),
                    FileSummary {
                        rel_path,
                        len,
                        mtime_nanos,
                        class,
                        kind,
                        lines,
                        sha256: sha,
                    },
                );
            }
        }

        let rels: std::collections::BTreeSet<String> = index.files.keys().cloned().collect();
        cache.prune(|rel| rels.contains(rel));
        index.cache_hits = cache.hits;
        index.cache_misses = cache.misses;
        if let Err(e) = cache.save() {
            index.warnings.push(e);
        }

        index.cargo_lock = find_cargo_lock(&root).map(|p| p.display().to_string());
        index.collect_configs();
        index
    }

    /// Сумма строк по классам — обязательная база `% от prod`.
    pub fn base_lines(&self) -> BaseLines {
        let mut base = BaseLines::default();
        for file in self.files.values() {
            let lines = file.lines.physical;
            match file.class {
                FileClass::Prod => base.prod += lines,
                FileClass::Test => base.tests += lines,
                FileClass::Generated => base.generated += lines,
                FileClass::Docs => base.docs += lines,
                FileClass::Config => base.config += lines,
            }
            base.total += lines;
        }
        base
    }

    fn collect_configs(&mut self) {
        let entries: Vec<(String, PathBuf)> = self
            .files
            .values()
            .map(|f| (f.rel_path.clone(), self.root.join(&f.rel_path)))
            .collect();

        for (rel, abs) in entries {
            let name = rel.rsplit('/').next().unwrap_or(&rel);
            if name == "Cargo.toml" {
                match config_parse::parse_cargo_manifest(&rel, &abs) {
                    Ok(mut manifest) => {
                        add_auto_targets(&mut manifest, &self.root);
                        self.manifests.push(manifest);
                    }
                    Err(e) => self.config_parse_error(&rel, e),
                }
            } else if name == "package.json" {
                match std::fs::read_to_string(&abs)
                    .map_err(|e| e.to_string())
                    .and_then(|src| config_parse::parse_package_json(&rel, &src))
                {
                    Ok(npm) => self.npm.push(npm),
                    Err(e) => self.config_parse_error(&rel, e),
                }
            } else if name.starts_with("tsconfig") && name.ends_with(".json") {
                match std::fs::read_to_string(&abs)
                    .map_err(|e| e.to_string())
                    .and_then(|src| config_parse::parse_tsconfig(&rel, &src))
                {
                    Ok(ts) => self.tsconfigs.push(ts),
                    Err(e) => self.config_parse_error(&rel, e),
                }
            } else if name == "tauri.conf.json" {
                match std::fs::read_to_string(&abs)
                    .map_err(|e| e.to_string())
                    .and_then(|src| config_parse::parse_tauri_conf(&rel, &src))
                {
                    Ok(t) => self.tauri.push(t),
                    Err(e) => self.config_parse_error(&rel, e),
                }
            } else if name == "build.rs" {
                match std::fs::read_to_string(&abs) {
                    Ok(src) => {
                        let commands = config_parse::parse_build_commands(&src);
                        if !commands.is_empty() {
                            self.build_commands.insert(rel, commands);
                        }
                    }
                    Err(e) => self.warnings.push(format!("read {rel}: {e}")),
                }
            }
        }
    }

    fn config_parse_error(&mut self, rel: &str, error: String) {
        // ArchLens-правило: не разобрали — честно в unchecked, а не молча.
        self.unchecked.push(Unchecked {
            check: "config.parse".into(),
            reason: error.clone(),
        });
        self.warnings.push(format!("{rel}: {error}"));
    }
}

fn allow_entry(entry: &ignore::DirEntry, skip: &std::collections::HashSet<String>) -> bool {
    let Some(file_type) = entry.file_type() else {
        return true;
    };
    if !file_type.is_dir() {
        return true;
    }
    let name = entry.file_name().to_string_lossy();
    !skip.contains(name.as_ref())
}

fn rel_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// `Cargo.lock`, относящийся именно к анализируемому пакету.
///
/// Сначала ищем в самом `root`. Подниматься выше можно только к настоящему
/// workspace-корню: у предка должен быть `Cargo.toml` с секцией `[workspace]`,
/// в `members` которого входит `root` (и не входит в `exclude`). Голый `find_up`
/// цеплял чужой `Cargo.lock` из `%TEMP%`/домашнего каталога/соседнего проекта,
/// и метрика версий считала зависимости постороннего репозитория.
fn find_cargo_lock(root: &Path) -> Option<PathBuf> {
    let direct = root.join("Cargo.lock");
    if direct.is_file() {
        return Some(direct);
    }
    for ancestor in root.ancestors().skip(1) {
        let lock = ancestor.join("Cargo.lock");
        if !lock.is_file() {
            continue;
        }
        if workspace_includes(ancestor, root) {
            return Some(lock);
        }
        log::debug!(
            "audit: Cargo.lock {} проигнорирован — {} не workspace-корень, включающий {}",
            lock.display(),
            ancestor.display(),
            root.display()
        );
    }
    None
}

/// Является ли `ancestor` workspace-корнем, в `members` которого входит `root`.
fn workspace_includes(ancestor: &Path, root: &Path) -> bool {
    let Ok(manifest) = cargo_toml::Manifest::from_path(ancestor.join("Cargo.toml")) else {
        return false;
    };
    let Some(ws) = manifest.workspace else {
        return false;
    };
    let Ok(rel) = root.strip_prefix(ancestor) else {
        return false;
    };
    let rel = rel.to_string_lossy().replace('\\', "/");
    if rel.is_empty() {
        return false;
    }
    if build_globset(&ws.exclude).is_match(&rel) {
        return false;
    }
    build_globset(&ws.members).is_match(&rel)
}

fn build_globset(patterns: &[String]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        if let Ok(glob) = Glob::new(pattern) {
            builder.add(glob);
        }
    }
    builder.build().unwrap_or_else(|_| GlobSet::empty())
}

fn classify(rel_path: &str, kind: FileKind, generated: &GlobSet, tests: &GlobSet) -> FileClass {
    if generated.is_match(rel_path) {
        return FileClass::Generated;
    }
    if tests.is_match(rel_path) {
        return FileClass::Test;
    }
    match kind {
        FileKind::Markdown | FileKind::Text => FileClass::Docs,
        FileKind::Json | FileKind::Toml | FileKind::Lock => FileClass::Config,
        _ => FileClass::Prod,
    }
}

/// Cargo авто-обнаруживает `src/main.rs`, `src/bin/*.rs`, `tests/*.rs` — без этого
/// `src/bin/*.rs` ложно считается сиротой (регрессия P2-2 Python-версии).
fn add_auto_targets(manifest: &mut CargoManifest, root: &Path) {
    // [workspace]-манифест без [package]: авто-таргеты не выводятся.
    if manifest.package.is_none() {
        return;
    }
    let manifest_rel = Path::new(&manifest.rel_path);
    let dir_rel = manifest_rel
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let dir_abs = if dir_rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(&dir_rel)
    };
    let join_rel =
        |p: &str| -> String { if dir_rel.is_empty() { p.to_string() } else { format!("{dir_rel}/{p}") } };

    if dir_abs.join("src/main.rs").is_file()
        && !manifest.bins.iter().any(|b| b.path == "src/main.rs")
    {
        manifest.bins.push(Target {
            name: manifest
                .crate_name
                .clone()
                .or_else(|| manifest.package.clone())
                .unwrap_or_default(),
            path: join_rel("src/main.rs"),
        });
    }

    let mut bin_names = Vec::new();
    if let Ok(read_dir) = std::fs::read_dir(dir_abs.join("src/bin")) {
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension().is_some_and(|e| e == "rs") {
                bin_names.push(entry.file_name().to_string_lossy().to_string());
            }
        }
    }
    bin_names.sort();
    for file in bin_names {
        let path = join_rel(&format!("src/bin/{file}"));
        if !manifest.bins.iter().any(|b| b.path == path) {
            manifest.bins.push(Target {
                name: file.trim_end_matches(".rs").to_string(),
                path,
            });
        }
    }

    let mut test_files = Vec::new();
    if let Ok(read_dir) = std::fs::read_dir(dir_abs.join("tests")) {
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension().is_some_and(|e| e == "rs") {
                test_files.push(entry.file_name().to_string_lossy().to_string());
            }
        }
    }
    test_files.sort();
    for file in test_files {
        let path = join_rel(&format!("tests/{file}"));
        if !manifest.tests.iter().any(|t| t.path == path) {
            manifest.tests.push(Target {
                name: file.trim_end_matches(".rs").to_string(),
                path,
            });
        }
    }
}

fn policy_sha256(policy: &Policy) -> String {
    let bytes = serde_json::to_vec(policy).unwrap_or_default();
    hex_sha256(&bytes)
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Временное дерево с гарантированной очисткой.
    struct Tree(PathBuf);

    impl Tree {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "audit_index_lock_{tag}_{}_{}",
                std::process::id(),
                nanos
            ));
            std::fs::create_dir_all(&dir).expect("tmp dir");
            Self(dir)
        }

        fn write(&self, rel: &str, text: &str) -> PathBuf {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("parent");
            }
            std::fs::write(&path, text).expect("write");
            path
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn own_cargo_lock_wins() {
        let tree = Tree::new("own");
        let lock = tree.write("pkg/Cargo.lock", "# свой\n");
        tree.write("pkg/Cargo.toml", "[package]\nname = \"pkg\"\n");
        assert_eq!(find_cargo_lock(&tree.0.join("pkg")), Some(lock));
    }

    #[test]
    fn foreign_lock_in_parent_without_workspace_is_ignored() {
        let tree = Tree::new("foreign");
        tree.write("Cargo.lock", "# чужой\n");
        tree.write("pkg/Cargo.toml", "[package]\nname = \"pkg\"\n");
        assert_eq!(find_cargo_lock(&tree.0.join("pkg")), None);
    }

    #[test]
    fn workspace_lock_is_used_only_when_root_is_a_member() {
        let tree = Tree::new("ws");
        let lock = tree.write("Cargo.lock", "# workspace\n");
        tree.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/skip\"]\n",
        );
        tree.write("crates/foo/Cargo.toml", "[package]\nname = \"foo\"\n");
        tree.write("crates/skip/Cargo.toml", "[package]\nname = \"skip\"\n");
        tree.write("other/Cargo.toml", "[package]\nname = \"other\"\n");
        assert_eq!(find_cargo_lock(&tree.0.join("crates/foo")), Some(lock));
        assert_eq!(find_cargo_lock(&tree.0.join("crates/skip")), None);
        assert_eq!(find_cargo_lock(&tree.0.join("other")), None);
    }
}

