//! Разбор конфигов как ДАННЫХ (ТЗ v2.1 §4.3.1): Cargo.toml (cargo_toml), package.json,
//! tsconfig.json, tauri.conf.json, build.rs COMMANDS. Никакого запуска node/cargo.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DepKind {
    Normal,
    Dev,
    Build,
    Peer,
    Optional,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CargoDep {
    /// Ключ таблицы `[dependencies]` (может быть алиасом).
    pub name: String,
    /// Имя, под которым крейт виден в коде (`package = "..."` → оно; `-` → `_`).
    pub use_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    pub kind: DepKind,
    pub optional: bool,
    /// `cfg(...)` target-секции, если зависимость платформенная.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    /// Путь относительно каталога манифеста, прямые слэши.
    pub path: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct CargoManifest {
    pub rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crate_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lib: Option<Target>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bins: Vec<Target>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tests: Vec<Target>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deps: Vec<CargoDep>,
}

/// `Cargo.toml` -> строгая структура. `[workspace]`-манифест даёт `package = None`.
pub fn parse_cargo_manifest(rel_path: &str, abs_path: &Path) -> Result<CargoManifest, String> {
    let manifest =
        cargo_toml::Manifest::from_path(abs_path).map_err(|e| format!("{rel_path}: {e}"))?;
    let package = manifest.package.as_ref().map(|p| p.name.clone());
    let crate_name = package.as_ref().map(|n| n.replace('-', "_"));

    let lib = manifest.lib.as_ref().map(|p| Target {
        name: p
            .name
            .clone()
            .or_else(|| crate_name.clone())
            .unwrap_or_default(),
        path: p.path.clone().unwrap_or_else(|| "src/lib.rs".into()),
    });
    let bins = manifest.bin.iter().map(product_target).collect();
    let tests = manifest.test.iter().map(product_target).collect();

    let mut deps = Vec::new();
    push_deps(&mut deps, &manifest.dependencies, DepKind::Normal, None);
    push_deps(&mut deps, &manifest.dev_dependencies, DepKind::Dev, None);
    push_deps(&mut deps, &manifest.build_dependencies, DepKind::Build, None);
    for (cfg, target) in &manifest.target {
        push_deps(&mut deps, &target.dependencies, DepKind::Normal, Some(cfg.clone()));
        push_deps(&mut deps, &target.dev_dependencies, DepKind::Dev, Some(cfg.clone()));
        push_deps(&mut deps, &target.build_dependencies, DepKind::Build, Some(cfg.clone()));
    }
    deps.sort_by(|a, b| (&a.name, a.kind as u8, &a.target).cmp(&(&b.name, b.kind as u8, &b.target)));

    Ok(CargoManifest {
        rel_path: rel_path.to_string(),
        package,
        crate_name,
        lib,
        bins,
        tests,
        deps,
    })
}

fn product_target(p: &cargo_toml::Product) -> Target {
    Target {
        name: p.name.clone().unwrap_or_default(),
        path: p.path.clone().unwrap_or_default().replace('\\', "/"),
    }
}

fn push_deps(
    out: &mut Vec<CargoDep>,
    set: &BTreeMap<String, cargo_toml::Dependency>,
    kind: DepKind,
    target: Option<String>,
) {
    for (key, dep) in set {
        let detail = dep.detail();
        let package = detail.and_then(|d| d.package.clone());
        let use_name = package.clone().unwrap_or_else(|| key.clone()).replace('-', "_");
        let optional = detail.map(|d| d.optional).unwrap_or(false);
        out.push(CargoDep {
            name: key.clone(),
            use_name,
            package,
            kind,
            optional,
            target: target.clone(),
        });
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct NpmDep {
    pub name: String,
    pub kind: DepKind,
    /// Версия/спецификация как в package.json (для отчёта, не для резолва).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct NpmManifest {
    pub rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deps: Vec<NpmDep>,
    /// `exports`/`main`/`module`/`bin` — реальные точки входа пакета.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entry_points: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scripts: Vec<String>,
}

pub fn parse_package_json(rel_path: &str, source: &str) -> Result<NpmManifest, String> {
    let value: serde_json::Value =
        serde_json::from_str(source).map_err(|e| format!("{rel_path}: {e}"))?;
    let name = value.get("name").and_then(|v| v.as_str()).map(str::to_string);
    let mut deps = Vec::new();
    for (field, kind) in [
        ("dependencies", DepKind::Normal),
        ("devDependencies", DepKind::Dev),
        ("peerDependencies", DepKind::Peer),
        ("optionalDependencies", DepKind::Optional),
    ] {
        if let Some(map) = value.get(field).and_then(|v| v.as_object()) {
            for (dep, spec) in map {
                deps.push(NpmDep {
                    name: dep.clone(),
                    kind,
                    spec: spec.as_str().map(str::to_string),
                });
            }
        }
    }
    deps.sort_by(|a, b| (&a.name, a.kind as u8).cmp(&(&b.name, b.kind as u8)));

    let mut entry_points = Vec::new();
    for field in ["main", "module", "types"] {
        if let Some(p) = value.get(field).and_then(|v| v.as_str()) {
            entry_points.push(p.to_string());
        }
    }
    for field in ["exports", "bin"] {
        collect_strings(value.get(field), &mut entry_points);
    }
    entry_points.sort();
    entry_points.dedup();

    let scripts = value
        .get("scripts")
        .and_then(|v| v.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();

    Ok(NpmManifest {
        rel_path: rel_path.to_string(),
        name,
        deps,
        entry_points,
        scripts,
    })
}

fn collect_strings(value: Option<&serde_json::Value>, out: &mut Vec<String>) {
    match value {
        Some(serde_json::Value::String(s)) => out.push(s.clone()),
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                collect_strings(Some(item), out);
            }
        }
        Some(serde_json::Value::Object(map)) => {
            for item in map.values() {
                collect_strings(Some(item), out);
            }
        }
        _ => {}
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct TsConfig {
    pub rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// `compilerOptions.paths`: "@core/*" -> ["src/*"].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub paths: BTreeMap<String, Vec<String>>,
}

pub fn parse_tsconfig(rel_path: &str, source: &str) -> Result<TsConfig, String> {
    // tsconfig допускает комментарии; для чтения как данных достаточно serde_json
    // (в наших репозиториях JSON чистый; JSONC-поддержка — отдельная задача).
    let value: serde_json::Value =
        serde_json::from_str(source).map_err(|e| format!("{rel_path}: {e}"))?;
    let opts = value.get("compilerOptions");
    let base_url = opts
        .and_then(|o| o.get("baseUrl"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let mut paths = BTreeMap::new();
    if let Some(map) = opts.and_then(|o| o.get("paths")).and_then(|v| v.as_object()) {
        for (key, value) in map {
            let mut targets = Vec::new();
            collect_strings(Some(value), &mut targets);
            paths.insert(key.clone(), targets);
        }
    }
    Ok(TsConfig {
        rel_path: rel_path.to_string(),
        base_url,
        paths,
    })
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct TauriConfig {
    pub rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontend_dist: Option<String>,
}

pub fn parse_tauri_conf(rel_path: &str, source: &str) -> Result<TauriConfig, String> {
    let value: serde_json::Value =
        serde_json::from_str(source).map_err(|e| format!("{rel_path}: {e}"))?;
    Ok(TauriConfig {
        rel_path: rel_path.to_string(),
        identifier: value.get("identifier").and_then(|v| v.as_str()).map(str::to_string),
        frontend_dist: value
            .get("build")
            .and_then(|b| b.get("frontendDist"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
    })
}

/// `build.rs` -> `const COMMANDS: &[&str] = &[...]` (как в plugin-cloud-routers).
/// `syn::visit` не нужен: разбираем ровно один const, `&[...]` раскрываем.
pub fn parse_build_commands(source: &str) -> Vec<String> {
    let Ok(file) = syn::parse_file(source) else {
        return Vec::new();
    };
    for item in &file.items {
        if let syn::Item::Const(c) = item {
            if c.ident == "COMMANDS" {
                return string_array(&c.expr);
            }
        }
    }
    Vec::new()
}

fn string_array(expr: &syn::Expr) -> Vec<String> {
    match expr {
        syn::Expr::Array(array) => array
            .elems
            .iter()
            .filter_map(|elem| match elem {
                syn::Expr::Lit(lit) => match &lit.lit {
                    syn::Lit::Str(s) => Some(s.value()),
                    _ => None,
                },
                syn::Expr::Reference(r) => string_array(&r.expr).into_iter().next(),
                _ => None,
            })
            .collect(),
        syn::Expr::Reference(r) => string_array(&r.expr),
        syn::Expr::Paren(p) => string_array(&p.expr),
        _ => Vec::new(),
    }
}