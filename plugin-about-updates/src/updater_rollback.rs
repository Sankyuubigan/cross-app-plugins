//! Мост бэкапа: прежняя сигнатура с AppHandle → ядро с `data_dir`.
//! Ядро: `about_updates_core::rollback` (дефолт — `app_config.json`, `sessions/`).

use about_updates_core::rollback as core;
use tauri::{AppHandle, Manager, Runtime};

/// Копирует дефолтные данные (`app_config.json`, `sessions/`) в
/// `rollback_backup/` рядом с данными приложения. Гарантирует, что при
/// даунгрейде старая версия сможет прочитать данные, либо пользователь сможет
/// вручную вернуть бэкап, если схема данных новее нечитаема.
pub fn backup_before_rollback<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    backup_before_rollback_with_items(app, None)
}

/// То же, но со списком данных из конфига плагина (`backup_items`).
/// `None` — дефолт ядра. Пустой список — валидный выбор хоста: бэкапить нечего.
pub fn backup_before_rollback_with_items<R: Runtime>(
    app: &AppHandle<R>,
    items: Option<&[String]>,
) -> Result<(), String> {
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    match items {
        Some(items) => {
            let refs: Vec<&str> = items.iter().map(String::as_str).collect();
            core::backup_items(&data_dir, &refs)
        }
        None => core::backup_before_rollback(&data_dir),
    }
}
