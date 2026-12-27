//! Атомарное чтение/запись JSON и текста в `data_dir` фасада.
//!
//! Контракт совпадает с крейтом `json-store` (tmp-файл в том же каталоге →
//! `sync_all` → `rename` поверх цели): читатель никогда не видит половину
//! файла, а падение процесса посреди записи не портит данные.
//!
//! Почему локально, а не `json-store`: крейт не подключён к
//! `plugin-proxy-channels/Cargo.toml`, а манифест пакета лежит вне
//! закреплённых путей задачи (`owned_paths`). Публичный API модуля повторяет
//! контракт `json-store`, поэтому переход на крейт — замена тел `write_*` на
//! вызовы `json_store::*` без правок вызывающего кода.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Прочитать текстовый файл. `Ok(None)` — файла нет (это не ошибка).
pub fn read_text(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("не удалось прочитать {}: {}", path.display(), e)),
    }
}

/// Прочитать JSON. `Ok(None)` — файла нет. Битый JSON — честная ошибка.
pub fn read_json(path: &Path) -> Result<Option<Value>, String> {
    let Some(text) = read_text(path)? else {
        return Ok(None);
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str::<Value>(&text)
        .map(Some)
        .map_err(|e| format!("{}: некорректный JSON ({})", path.display(), e))
}

/// Атомарно записать текст (UTF-8 без BOM).
pub fn write_text(path: &Path, text: &str) -> Result<(), String> {
    write_atomic(path, text.as_bytes())
}

/// Атомарно записать JSON (pretty, UTF-8 без BOM).
pub fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| format!("{}: не удалось сериализовать JSON ({})", path.display(), e))?;
    write_atomic(path, text.as_bytes())
}

fn tmp_path(path: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let tmp_name = format!("{}.{}.{}.tmp", name, std::process::id(), seq);
    match path.parent() {
        Some(dir) => dir.join(tmp_name),
        None => PathBuf::from(tmp_name),
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| format!("у {} нет родительского каталога", path.display()))?;
    fs::create_dir_all(dir)
        .map_err(|e| format!("не удалось создать каталог {}: {}", dir.display(), e))?;

    let tmp = tmp_path(path);
    {
        let mut file = fs::File::create(&tmp)
            .map_err(|e| format!("не удалось создать {}: {}", tmp.display(), e))?;
        file.write_all(bytes)
            .map_err(|e| format!("не удалось записать {}: {}", tmp.display(), e))?;
        file.sync_all()
            .map_err(|e| format!("не удалось сбросить на диск {}: {}", tmp.display(), e))?;
    }

    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(first) => {
            // На части ФС rename поверх существующего файла невозможен —
            // убираем цель и пробуем ещё раз, ошибки не глотаем.
            if path.exists() {
                fs::remove_file(path).map_err(|e| {
                    cleanup_tmp(&tmp);
                    format!(
                        "не удалось заменить {} (rename: {}; удаление цели: {})",
                        path.display(),
                        first,
                        e
                    )
                })?;
                fs::rename(&tmp, path).map_err(|e| {
                    cleanup_tmp(&tmp);
                    format!("не удалось переименовать {}: {}", tmp.display(), e)
                })
            } else {
                cleanup_tmp(&tmp);
                Err(format!(
                    "не удалось переименовать {} в {}: {}",
                    tmp.display(),
                    path.display(),
                    first
                ))
            }
        }
    }
}

fn cleanup_tmp(tmp: &Path) {
    if let Err(e) = fs::remove_file(tmp) {
        if e.kind() != std::io::ErrorKind::NotFound {
            log::warn!("не удалось удалить временный файл {}: {}", tmp.display(), e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "proxy-channels-store-{}-{}-{}",
            tag,
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn write_json_then_read_json_roundtrip() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("nested").join("channels.json");
        let value = serde_json::json!({"version": 2, "instances": {"paid": {"kind": "paid"}}});
        write_json(&path, &value).expect("write");
        let back = read_json(&path).expect("read").expect("some");
        assert_eq!(back, value);
        // временных файлов рядом не осталось
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "tmp-файлы не подчищены");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_json_missing_file_is_none() {
        let dir = temp_dir("missing");
        let path = dir.join("nope.json");
        assert!(read_json(&path).expect("read").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_json_broken_file_is_error() {
        let dir = temp_dir("broken");
        let path = dir.join("channels.json");
        fs::write(&path, "{ not json").unwrap();
        let err = read_json(&path).expect_err("должна быть ошибка");
        assert!(err.contains("некорректный JSON"), "{}", err);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_text_overwrites_existing_file() {
        let dir = temp_dir("overwrite");
        let path = dir.join("active.yaml");
        write_text(&path, "proxies: []\n").expect("write 1");
        write_text(&path, "proxies:\n  - name: a\n").expect("write 2");
        assert_eq!(
            read_text(&path).unwrap().unwrap(),
            "proxies:\n  - name: a\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
