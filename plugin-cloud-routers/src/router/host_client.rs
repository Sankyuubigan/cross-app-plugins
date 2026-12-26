//! Автоматическая подпись запросов приложения-хоста (King Orch).
//!
//! King Orch ходит в шлюз через этот плагин и уже читает `RouterConfig.api_key`
//! (`api/chat.rs::build_cloud_endpoint`) и шлёт его как `Authorization: Bearer`.
//! Чтобы владельцу не вводить ключ руками, плагин перед стартом шлюза
//! идемпотентно заводит в `gateway.json` источник с именем [`HOST_CLIENT_NAME`]
//! и кладёт его ключ в конфиг плагина. После этого статистика шлюза показывает
//! запросы King Orch отдельной строкой.
//!
//! Существующий клиент с тем же именем не дублируется и его ключ не меняется:
//! повторный вызов возвращает уже сохранённый ключ. Файл `gateway.json`
//! переписывается только когда клиент создан (или у него пустой ключ).

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use tauri::AppHandle;

use cloud_routers_core::config::{new_client_key, new_client_uid, ClientConfig};
use cloud_routers_core::store as core_store;

use crate::commands::RouterId;
use crate::router::config;

/// Имя источника, под которым запросы King Orch видны в статистике шлюза.
pub const HOST_CLIENT_NAME: &str = "King Orch";

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Найти или создать клиента `name` в `gateway.json` каталога `data_dir` и
/// вернуть его ключ. Идемпотентно.
pub fn ensure_host_client(data_dir: &Path, name: &str) -> Result<String, String> {
    let mut cfg = core_store::load(data_dir);
    let mut changed = false;
    let key = if let Some(idx) = cfg.clients.iter().position(|c| c.name == name) {
        if cfg.clients[idx].key.trim().is_empty() {
            let mut key = new_client_key();
            while cfg.clients.iter().any(|c| c.key == key) {
                key = new_client_key();
            }
            cfg.clients[idx].key = key.clone();
            changed = true;
        }
        cfg.clients[idx].key.clone()
    } else {
        let mut uid = new_client_uid();
        while cfg.clients.iter().any(|c| c.uid == uid) {
            uid = new_client_uid();
        }
        let mut key = new_client_key();
        while cfg.clients.iter().any(|c| c.key == key) {
            key = new_client_key();
        }
        cfg.clients.push(ClientConfig {
            uid,
            name: name.to_string(),
            key: key.clone(),
            created_at_unix: now_unix(),
        });
        changed = true;
        key
    };
    if changed {
        core_store::save(data_dir, &cfg)
            .map_err(|e| format!("не удалось сохранить источник «{name}» в gateway.json: {e}"))?;
        log::info!(
            "cloud-routers: в gateway.json добавлен источник запросов «{}» ({})",
            name,
            cloud_routers_core::config::mask_secret(&key)
        );
    }
    Ok(key)
}

/// Подготовить источник хоста и синхронизировать его ключ с `RouterConfig.api_key`.
///
/// Возвращает ключ источника. Ошибки — наружу, вызывающий решает, ронять ли
/// старт шлюза (не роняет: подпись — атрибуция, а не авторизация).
pub fn provision_host_client(app: &AppHandle, router_id: RouterId) -> Result<String, String> {
    let data_dir = config::router_data_dir(app, router_id);
    let key = ensure_host_client(&data_dir, HOST_CLIENT_NAME)?;
    let mut cfg = config::load_config(app, router_id);
    if cfg.api_key.as_deref() != Some(key.as_str()) {
        cfg.api_key = Some(key.clone());
        config::save_config(app, router_id, &cfg)?;
        log::info!(
            "cloud-routers: ключ источника «{}» ({}) записан в конфиг плагина",
            HOST_CLIENT_NAME,
            cloud_routers_core::config::mask_secret(&key)
        );
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        crate::router::test_scratch::scratch_dir(tag)
    }

    #[test]
    fn creates_host_client_once_and_keeps_key() {
        let dir = scratch("host-client-create");
        let first = ensure_host_client(&dir, HOST_CLIENT_NAME).expect("создан");
        assert!(first.starts_with("crk_"), "ключ: {first}");
        let cfg = core_store::load(&dir);
        let c = cfg
            .clients
            .iter()
            .find(|c| c.name == HOST_CLIENT_NAME)
            .expect("клиент в gateway.json");
        assert_eq!(c.key, first);
        assert!(c.uid.starts_with("cli_"));
        assert!(c.created_at_unix > 0);

        let second = ensure_host_client(&dir, HOST_CLIENT_NAME).expect("повторно");
        assert_eq!(second, first, "повторный вызов не меняет ключ");
        let cfg2 = core_store::load(&dir);
        assert_eq!(
            cfg2.clients
                .iter()
                .filter(|c| c.name == HOST_CLIENT_NAME)
                .count(),
            1,
            "дубль клиента не создаётся"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_existing_key_and_regenerates_only_empty() {
        let dir = scratch("host-client-existing");
        let mut cfg = cloud_routers_core::GatewayConfig::default();
        cfg.clients.push(ClientConfig {
            uid: "cli_keep".to_string(),
            name: HOST_CLIENT_NAME.to_string(),
            key: "crk_existing_key_1234567890".to_string(),
            created_at_unix: 1,
        });
        core_store::save(&dir, &cfg).expect("сохранён");
        assert_eq!(
            ensure_host_client(&dir, HOST_CLIENT_NAME).expect("ключ"),
            "crk_existing_key_1234567890"
        );

        let dir2 = scratch("host-client-empty");
        let mut cfg2 = cloud_routers_core::GatewayConfig::default();
        cfg2.clients.push(ClientConfig {
            uid: "cli_empty".to_string(),
            name: HOST_CLIENT_NAME.to_string(),
            key: String::new(),
            created_at_unix: 1,
        });
        // save() отклоняет пустой ключ — кладём файл напрямую, как битый конфиг.
        std::fs::create_dir_all(&dir2).expect("dir");
        std::fs::write(
            core_store::config_path(&dir2),
            serde_json::to_string(&cfg2).expect("json"),
        )
        .expect("запись");
        let key = ensure_host_client(&dir2, HOST_CLIENT_NAME).expect("перегенерирован");
        assert!(key.starts_with("crk_"));
        assert_ne!(key, "");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }
}
