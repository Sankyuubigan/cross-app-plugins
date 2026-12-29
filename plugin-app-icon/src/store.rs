//! Состояние выбора иконки в `<app_data_dir>/<state_file_name>` через
//! `json-store` (атомарная запись, одна точка для Windows и Android).

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoreFile {
    #[serde(default)]
    pub active_id: Option<String>,
}

/// Чтение состояния (отсутствующий файл → default, битый → Err).
pub fn read(path: &Path) -> Result<StoreFile, String> {
    json_store::read_json::<StoreFile>(path)
}

/// Запись выбора атомарно (tmp → sync_all → rename).
pub fn write(path: &Path, active_id: &str) -> Result<(), String> {
    let file = StoreFile {
        active_id: Some(active_id.to_string()),
    };
    let text = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    json_store::write_atomic(path, &text)
        .map_err(|e| format!("json-store: запись {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_default() {
        let dir = std::env::temp_dir().join(format!("plugin-app-icon-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app_icon.json");

        // Отсутствующий файл → default (active_id = None).
        assert_eq!(read(&path).unwrap().active_id, None);

        write(&path, "neon").unwrap();
        assert_eq!(read(&path).unwrap().active_id.as_deref(), Some("neon"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
