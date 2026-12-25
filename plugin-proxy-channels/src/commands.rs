//! Tauri-команды плагина (тонкий слой над демоном).

#[cfg(desktop)]
use std::time::Duration;

use tauri::{AppHandle, Runtime};

#[cfg(desktop)]
use crate::{data_dir, ensure_daemon, make_client, probe_running, status_desktop};
#[cfg(mobile)]
use crate::{start_mobile, status_mobile, stop_mobile};

#[tauri::command]
pub fn get_status<R: Runtime>(app: AppHandle<R>) -> crate::ChannelsStatus {
    #[cfg(mobile)]
    {
        status_mobile(&app)
    }
    #[cfg(desktop)]
    {
        status_desktop(&app)
    }
}

#[tauri::command]
pub fn start<R: Runtime>(app: AppHandle<R>) -> Result<crate::ChannelsStatus, String> {
    #[cfg(mobile)]
    {
        start_mobile(&app)
    }
    #[cfg(desktop)]
    {
        let (port, _, _) = ensure_daemon(&app, Duration::from_secs(5))?;
        let dir = data_dir(&app);
        let client = make_client(&dir, port)?;
        let state = client.state()?;
        let combo_id = state
            .get("instances")
            .and_then(|i| i.as_object())
            .and_then(|m| {
                m.iter()
                    .find(|(_, v)| v.get("kind").and_then(|k| k.as_str()) == Some("combo"))
                    .map(|(k, _)| k.clone())
            });
        if let Some(id) = combo_id {
            client.start_channel(&id)?;
        }
        Ok(status_desktop(&app))
    }
}

#[tauri::command]
pub fn stop<R: Runtime>(app: AppHandle<R>) -> Result<crate::ChannelsStatus, String> {
    #[cfg(mobile)]
    {
        stop_mobile(&app)
    }
    #[cfg(desktop)]
    {
        let dir = data_dir(&app);
        if let Some((port, _, _)) = probe_running(&dir) {
            let client = make_client(&dir, port)?;
            client.shutdown()?;
            std::thread::sleep(Duration::from_millis(250));
        }
        Ok(status_desktop(&app))
    }
}

#[tauri::command]
pub fn open_dashboard<R: Runtime>(app: AppHandle<R>) -> Result<String, String> {
    #[cfg(mobile)]
    {
        let _ = app;
        Err("dashboard доступен только на desktop-демоне".to_string())
    }
    #[cfg(desktop)]
    {
        let (port, _, _) = ensure_daemon(&app, Duration::from_secs(5))?;
        Ok(format!("http://127.0.0.1:{}/dashboard", port))
    }
}

