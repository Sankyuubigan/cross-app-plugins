//! Запись markdown-результата: создание / перезапись / дописывание.
//!
//! Запись только UTF-8 без BOM. Перезапись — через temp-файл в том же
//! каталоге + rename (атомарная замена; на Windows `fs::rename` использует
//! MOVEFILE_REPLACE_EXISTING). `Append` отделяет новый блок от старого
//! отчёта горизонтальной линией `---`.

use std::fs;
use std::path::{Path, PathBuf};

/// Режим записи.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    /// Создать новый файл; существующий — ошибка.
    Create,
    /// Перезаписать существующий (или создать).
    Overwrite,
    /// Дописать к существующему (или создать), отделив блок линией.
    Append,
}

/// Что записано.
#[derive(Debug, Clone)]
pub struct WriteOutcome {
    pub path: PathBuf,
    pub bytes: usize,
}

/// Записать текст в markdown-файл. Пустой текст — ошибка (не создаём пустые файлы).
pub fn write_markdown(path: &Path, text: &str, mode: WriteMode) -> Result<WriteOutcome, String> {
    if text.trim().is_empty() {
        return Err("нечего записывать: текст пуст".to_string());
    }
    if path.is_dir() {
        return Err(format!("{}: это каталог, а не файл", path.display()));
    }

    let merged = match mode {
        WriteMode::Create => {
            if path.exists() {
                return Err(format!(
                    "{}: файл уже существует (нужен --append или --overwrite)",
                    path.display()
                ));
            }
            text.to_string()
        }
        WriteMode::Overwrite => text.to_string(),
        WriteMode::Append => {
            let mut existing = if path.exists() {
                fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?
            } else {
                String::new()
            };
            append_separated(&mut existing, text);
            existing
        }
    };

    atomic_write(path, &merged)?;
    Ok(WriteOutcome {
        path: path.to_path_buf(),
        bytes: merged.len(),
    })
}

/// Дописать `text` к `existing`, гарантировав пустую строку и `---` между ними.
fn append_separated(existing: &mut String, text: &str) {
    if existing.trim().is_empty() {
        existing.clear();
        existing.push_str(text);
        return;
    }
    if !existing.ends_with('\n') {
        existing.push('\n');
    }
    if !existing.ends_with("\n\n") {
        existing.push('\n');
    }
    existing.push_str("---\n\n");
    existing.push_str(text);
}

/// Атомарная запись: temp-файл рядом + rename.
fn atomic_write(path: &Path, text: &str) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("{}: нет имени файла", path.display()))?;
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        file_name.to_string_lossy(),
        std::process::id()
    ));
    fs::write(&tmp, text).map_err(|e| format!("{}: {e}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(())
}
