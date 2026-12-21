//! Резолв TS-импортов без запуска JS (ТЗ v2.1 §4.3.2): relative, `index.*`,
//! tsconfig `paths`, package.json. Свои ~150 строк вместо `oxc_resolver`
//! (тащит cxx/бытовые зависимости и весь node_modules-резолв нам не нужен).

use crate::config_parse::{NpmManifest, TsConfig};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// Файл внутри корня (rel_path с прямыми слэшами).
    File(String),
    /// Имя workspace/локального пакета (резолвится по entry_points манифеста).
    WorkspacePackage(String),
    /// Внешний npm-пакет (граф живости внутрь не идёт).
    External(String),
    /// Не нашли — честный `unresolved_targets[]`, не молчим.
    Unresolved(String),
}

/// Контекст резолва: собирается один раз из `Index` на весь прогон.
#[derive(Debug, Default)]
pub struct ResolveCtx {
    pub files: BTreeSet<String>,
    pub tsconfigs: BTreeMap<String, TsConfig>,
    /// package name → rel_path манифеста.
    pub packages: BTreeMap<String, String>,
}

impl ResolveCtx {
    pub fn new(files: BTreeSet<String>, tsconfigs: Vec<TsConfig>, manifests: &[NpmManifest]) -> Self {
        let tsconfigs = tsconfigs
            .into_iter()
            .map(|ts| (ts.rel_path.clone(), ts))
            .collect();
        let mut packages = BTreeMap::new();
        for manifest in manifests {
            if let Some(name) = &manifest.name {
                packages.insert(name.clone(), manifest.rel_path.clone());
            }
        }
        Self {
            files,
            tsconfigs,
            packages,
        }
    }

    /// Ближайший tsconfig.json: его каталог — префикс каталога файла.
    fn nearest_tsconfig(&self, from_rel: &str) -> Option<&TsConfig> {
        let dir = dir_of(from_rel);
        self.tsconfigs
            .iter()
            .filter(|(rel, _)| dir.starts_with(&dir_of(rel)))
            .max_by_key(|(rel, _)| rel.len())
            .map(|(_, ts)| ts)
    }
}

/// Резолв одного import-спецификатора из файла `from_rel`.
pub fn resolve(ctx: &ResolveCtx, from_rel: &str, spec: &str) -> Resolution {
    if spec.starts_with("./") || spec.starts_with("../") {
        let joined = normalize(&format!("{}/{spec}", dir_of(from_rel)));
        return try_candidates(ctx, &joined).unwrap_or_else(|| Resolution::Unresolved(spec.to_string()));
    }

    // tsconfig paths («@core/*»). Отображение подставляется относительно
    // baseUrl (по умолчанию — каталог tsconfig.json).
    if let Some(tsconfig) = ctx.nearest_tsconfig(from_rel) {
        if let Some(mapped) = map_tsconfig_paths(tsconfig, spec) {
            let base_dir = match &tsconfig.base_url {
                Some(url) => normalize(&format!("{}/{url}", dir_of(&tsconfig.rel_path))),
                None => dir_of(&tsconfig.rel_path),
            };
            let joined = normalize(&format!("{base_dir}/{mapped}"));
            if let Some(file) = try_candidates(ctx, &joined) {
                return file;
            }
        }
    }

    // bare: имя пакета или подпуть пакета (`pkg/sub`, `@scope/pkg/sub`).
    let root = if spec.starts_with('@') {
        spec.splitn(3, '/').take(2).collect::<Vec<_>>().join("/")
    } else {
        spec.split('/').next().unwrap_or(spec).to_string()
    };
    if ctx.packages.contains_key(spec) {
        return Resolution::WorkspacePackage(spec.to_string());
    }
    if ctx.packages.contains_key(root.as_str()) {
        return Resolution::WorkspacePackage(root);
    }
    if root.is_empty() || root == "." {
        return Resolution::Unresolved(spec.to_string());
    }
    Resolution::External(root)
}

fn map_tsconfig_paths(tsconfig: &TsConfig, spec: &str) -> Option<String> {
    for (pattern, targets) in &tsconfig.paths {
        if let Some((prefix, _)) = pattern.split_once('*') {
            if spec.starts_with(prefix) && spec.len() >= prefix.len() {
                let suffix = &spec[prefix.len()..];
                let target = targets.first()?;
                if let Some((target_prefix, target_suffix)) = target.split_once('*') {
                    return Some(format!("{target_prefix}{suffix}{target_suffix}"));
                }
                if suffix.is_empty() {
                    return Some(target.clone());
                }
                continue;
            }
        } else if pattern == spec {
            return targets.first().cloned();
        }
    }
    None
}

fn try_candidates(ctx: &ResolveCtx, joined: &str) -> Option<Resolution> {
    let mut candidates = vec![joined.to_string()];
    for ext in [".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs"] {
        candidates.push(format!("{joined}{ext}"));
    }
    // Импорт с JS-расширением (`./core.js`) в ESM/bundler-проектах указывает на
    // TS-исходник `core.ts` — иначе файл ложно считается сиротой (M1).
    for js_ext in [".js", ".jsx", ".mjs", ".cjs"] {
        if let Some(stem) = joined.strip_suffix(js_ext) {
            for ts_ext in [".ts", ".tsx"] {
                candidates.push(format!("{stem}{ts_ext}"));
            }
        }
    }
    for index in ["/index.ts", "/index.tsx", "/index.js", "/index.jsx"] {
        candidates.push(format!("{joined}{index}"));
    }
    candidates
        .into_iter()
        .find(|c| ctx.files.contains(c))
        .map(Resolution::File)
}

/// Каталог rel_path (`a/b/c.ts` → `a/b`, `x` → "").
fn dir_of(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
}

/// Нормализация `a/./b/../c` → `a/c` без обращения к ФС.
fn normalize(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if !out.is_empty() {
                    out.pop();
                }
            }
            other => out.push(other),
        }
    }
    out.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> ResolveCtx {
        let files: BTreeSet<String> = [
            "web/src/main.ts",
            "web/src/util.ts",
            "web/src/registry.ts",
            "web/src/core/index.ts",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let tsconfigs = vec![TsConfig {
            rel_path: "web/tsconfig.json".to_string(),
            base_url: Some(".".to_string()),
            paths: BTreeMap::from([("@core/*".to_string(), vec!["src/*".to_string()])]),
        }];
        ResolveCtx::new(files, tsconfigs, &[])
    }

    #[test]
    fn relative_with_extensions_and_index() {
        let ctx = ctx();
        assert_eq!(
            resolve(&ctx, "web/src/main.ts", "./util"),
            Resolution::File("web/src/util.ts".to_string())
        );
        assert_eq!(
            resolve(&ctx, "web/src/main.ts", "../src/core"),
            Resolution::File("web/src/core/index.ts".to_string())
        );
    }

    #[test]
    fn tsconfig_paths_and_external() {
        let ctx = ctx();
        assert_eq!(
            resolve(&ctx, "web/src/main.ts", "@core/registry"),
            Resolution::File("web/src/registry.ts".to_string())
        );
        assert_eq!(
            resolve(&ctx, "web/src/main.ts", "@tauri-apps/api/core"),
            Resolution::External("@tauri-apps/api".to_string())
        );
        assert_eq!(
            resolve(&ctx, "web/src/main.ts", "./nope"),
            Resolution::Unresolved("./nope".to_string())
        );
    }

    #[test]
    fn normalize_paths() {
        assert_eq!(normalize("a/./b/../c"), "a/c");
        assert_eq!(normalize("../x"), "x");
    }
}