//! Безопасные относительные пути: только внутри корня проекта.
//!
//! Нужно и UI, и CLI: отметка `..`, абсолютный путь или symlink наружу не
//! должны дать прочитать файл вне выбранного корня.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// Нормализовать относительный путь: `/`-разделители, без `.`/`..`,
/// без абсолютных и drive-prefix компонентов.
pub fn normalize_rel(rel: &str) -> Result<String, String> {
    let rel = rel.trim().replace('\\', "/");
    if rel.is_empty() {
        return Err("пустой путь".to_string());
    }
    let path = Path::new(&rel);
    if path.is_absolute() {
        return Err(format!("{rel}: абсолютный путь запрещён"));
    }
    let mut parts: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!("{rel}: выход за корень через `..` запрещён"))
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("{rel}: абсолютный путь запрещён"))
            }
        }
    }
    if parts.is_empty() {
        return Err(format!("{rel}: путь не указывает на файл"));
    }
    Ok(parts.join("/"))
}

/// Проверить, что `rel` существует, остаётся внутри канонизированного `root`,
/// и вернуть канонизированный путь файла.
pub fn resolve_under_root(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = normalize_rel(rel)?;
    let root_canon = fs::canonicalize(root)
        .map_err(|e| format!("корень {}: {e}", root.display()))?;
    let joined = root_canon.join(Path::new(&rel));
    let canon = fs::canonicalize(&joined)
        .map_err(|e| format!("{}: {e}", joined.display()))?;
    if !canon.starts_with(&root_canon) {
        return Err(format!("{}: путь вне корня проекта", canon.display()));
    }
    if !canon.is_file() {
        return Err(format!("{}: не файл", canon.display()));
    }
    Ok(canon)
}
