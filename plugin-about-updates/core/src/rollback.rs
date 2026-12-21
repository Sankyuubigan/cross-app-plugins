//! Бэкап пользовательских данных перед понижением/обновлением версии.
//! Перенос из Tauri-фасада: `data_dir: &Path` параметром (VibeBridge кладёт
//! данные рядом с exe, Tauri-хосты — app_data_dir; ядро не должно знать, где).

use std::fs;
use std::path::{Path, PathBuf};

/// Дефолтный список бэкапа: конфиг приложения и сессии.
pub const DEFAULT_BACKUP_ITEMS: [&str; 2] = ["app_config.json", "sessions"];

/// Сколько последних копий КАЖДОГО элемента хранить. Бэкап перед откатом
/// делается на каждую установку; без чистки `rollback_backup/` растёт без
/// предела (сессии могут занимать гигабайты).
pub const BACKUP_KEEP: usize = 5;

/// Копирует дефолтные данные ([`DEFAULT_BACKUP_ITEMS`]) в `rollback_backup/`
/// рядом с данными приложения. Гарантирует, что при даунгрейде старая версия
/// сможет прочитать данные, либо пользователь сможет вручную вернуть бэкап,
/// если схема данных новее нечитаема.
pub fn backup_before_rollback(data_dir: &Path) -> Result<(), String> {
    backup_items(data_dir, &DEFAULT_BACKUP_ITEMS)
}

/// Бэкап перечисленных элементов (файлы и папки) в `rollback_backup/` с
/// меткой времени: файл — `stem_{ts}.ext`, папка — `name_{ts}`.
///
/// Любая ошибка копирования/создания каталога — `Err`: откат, который
/// «вроде бы сделал бэкап», но потерял часть данных, хуже честного отказа.
/// Отсутствующий элемент пропускается (его нечего копировать).
pub fn backup_items(data_dir: &Path, items: &[&str]) -> Result<(), String> {
    if !data_dir.exists() {
        return Ok(());
    }

    let backup_dir = data_dir.join("rollback_backup");
    fs::create_dir_all(&backup_dir).map_err(|e| {
        format!(
            "Не удалось создать каталог бэкапа {}: {}",
            backup_dir.display(),
            e
        )
    })?;
    let ts = chrono::Local::now().format("%Y%m%d_%H%M%S").to_string();

    for item in items {
        let src = data_dir.join(item);
        if !src.exists() {
            continue;
        }
        let dst = backup_target(&backup_dir, &src, &ts);
        let result = if src.is_dir() {
            copy_dir(&src, &dst)
        } else {
            fs::copy(&src, &dst).map(|_| ())
        };
        result.map_err(|e| {
            format!(
                "Не удалось скопировать {} в {}: {}",
                src.display(),
                dst.display(),
                e
            )
        })?;
    }

    // Чистка — после успешного копирования. Её сбой не отменяет бэкап
    // (данные уже на месте), но обязан быть виден в логе.
    if let Err(e) = prune_backups(&backup_dir, BACKUP_KEEP) {
        log::warn!(
            "[about-updates] не удалось почистить старые бэкапы {}: {}",
            backup_dir.display(),
            e
        );
    }

    Ok(())
}

/// Оставить `keep` последних копий для каждого элемента. Имена бэкапов
/// содержат метку `_YYYYMMDD_HHMMSS`; всё, что не разбирается, не трогаем.
fn prune_backups(backup_dir: &Path, keep: usize) -> std::io::Result<()> {
    let mut groups: std::collections::HashMap<String, Vec<(String, PathBuf)>> =
        std::collections::HashMap::new();

    for entry in fs::read_dir(backup_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(base) = backup_base_name(&name) {
            groups
                .entry(base)
                .or_default()
                .push((name, entry.path()));
        }
    }

    for (_, mut copies) in groups {
        if copies.len() <= keep {
            continue;
        }
        // Имя содержит метку времени в фиксированном формате — лексикографический
        // порядок совпадает с хронологическим.
        copies.sort_by(|a, b| a.0.cmp(&b.0));
        let remove_count = copies.len() - keep;
        for (_, path) in copies.into_iter().take(remove_count) {
            if path.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
    }
    Ok(())
}

/// База имени бэкапа без метки времени: `app_config_20261221_234000.json` →
/// `app_config`. `None` — имя не похоже на бэкап (не трогаем).
fn backup_base_name(name: &str) -> Option<String> {
    let (core, _ext) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], Some(&name[dot + 1..])),
        _ => (name, None),
    };
    // `_YYYYMMDD_HHMMSS` — 16 символов в конце.
    if core.len() < 17 {
        return None;
    }
    let ts = &core[core.len() - 16..];
    let bytes = ts.as_bytes();
    if bytes[0] != b'_'
        || !bytes[1..9].iter().all(u8::is_ascii_digit)
        || bytes[9] != b'_'
        || !bytes[10..16].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    Some(core[..core.len() - 16].to_string())
}

/// Имя бэкап-копии одного элемента (сохраняет расширение файла).
fn backup_target(backup_dir: &Path, src: &Path, ts: &str) -> PathBuf {
    match (src.file_stem(), src.extension()) {
        (Some(stem), Some(ext)) => backup_dir.join(format!(
            "{}_{}.{}",
            stem.to_string_lossy(),
            ts,
            ext.to_string_lossy()
        )),
        (Some(stem), None) => backup_dir.join(format!("{}_{}", stem.to_string_lossy(), ts)),
        _ => backup_dir.join(format!(
            "{}_{}",
            src.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            ts
        )),
    }
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let path = entry.path();
        let target = to.join(entry.file_name());
        if path.is_dir() {
            copy_dir(&path, &target)?;
        } else {
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_copies_default_items_with_timestamps() {
        let root = std::env::temp_dir().join(format!(
            "about_updates_core_rollback_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        std::fs::create_dir_all(data.join("sessions")).unwrap();
        std::fs::write(data.join("app_config.json"), "{\"ok\":1}").unwrap();
        std::fs::write(data.join("sessions").join("one.txt"), "s").unwrap();

        backup_before_rollback(&data).unwrap();

        let backup = data.join("rollback_backup");
        let names: Vec<String> = fs::read_dir(&backup)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .any(|n| n.starts_with("app_config_") && n.ends_with(".json")),
            "конфиг скопирован с меткой: {}",
            names.join(",")
        );
        assert!(
            names.iter().any(|n| n.starts_with("sessions_")),
            "папка сессий скопирована с меткой: {}",
            names.join(",")
        );

        // Пустой каталог данных — не ошибка; несуществующий элемент пропускается.
        assert!(backup_before_rollback(&root.join("empty")).is_ok());
        backup_items(&data, &["app_config.json", "нет_такого"]).unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Ошибка копирования обязана быть ошибкой: «бэкап сделан» при потерянных
    /// данных — ложь, из-за которой откат уничтожит сессии без возможности
    /// восстановления.
    #[test]
    fn backup_error_is_not_swallowed() {
        let root = std::env::temp_dir().join(format!(
            "about_updates_core_rollback_err_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // data_dir — файл, а не каталог: create_dir_all(rollback_backup) обязан упасть.
        let not_dir = root.join("not_a_dir");
        std::fs::write(&not_dir, "x").unwrap();
        assert!(backup_items(&not_dir, &["app_config.json"]).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Хранятся последние 5 копий КАЖДОГО элемента; старые удаляются.
    #[test]
    fn pruning_keeps_last_five_per_item() {
        let root = std::env::temp_dir().join(format!(
            "about_updates_core_rollback_prune_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let backup = root.join("rollback_backup");
        std::fs::create_dir_all(&backup).unwrap();

        for i in 1..=7 {
            let ts = format!("20260101_00000{}", i);
            std::fs::write(backup.join(format!("app_config_{}.json", ts)), "x").unwrap();
            std::fs::create_dir_all(backup.join(format!("sessions_{}", ts))).unwrap();
        }
        // Чужой файл без метки времени не трогаем.
        std::fs::write(backup.join("readme.txt"), "keep").unwrap();

        prune_backups(&backup, 5).unwrap();

        let names: Vec<String> = fs::read_dir(&backup)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names.iter().filter(|n| n.starts_with("app_config_")).count(),
            5
        );
        assert_eq!(
            names.iter().filter(|n| n.starts_with("sessions_")).count(),
            5
        );
        assert!(names.contains(&"readme.txt".to_string()));
        // Самые старые удалены, самые новые остались.
        assert!(!names.contains(&"app_config_20260101_000001.json".to_string()));
        assert!(names.contains(&"app_config_20260101_000007.json".to_string()));

        let _ = std::fs::remove_dir_all(&root);
    }
}
