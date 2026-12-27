//! Tauri-команды плагина (тонкий слой над демоном).

#[cfg(desktop)]
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Runtime};

use crate::data_dir;
use crate::logs;
use crate::registry::{self, ImportRequest, RunningSnapshot};
use crate::vpn;

#[cfg(desktop)]
use crate::{ensure_daemon, make_client, probe_running, status_desktop};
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

// ===================== Каналы: реестр, импорт, VPN, логи =====================

/// Ответ `logs_tail`: строки уже с замаскированными секретами.
#[derive(Debug, Clone, Serialize)]
pub struct LogsTail {
    pub supported: bool,
    pub lines: Vec<logs::LogLine>,
    pub capacity: usize,
}

/// Живое состояние каналов: desktop — из демона, Android — из JNI-сессии.
#[cfg(desktop)]
fn running_snapshot<R: Runtime>(app: &AppHandle<R>) -> RunningSnapshot {
    let dir = data_dir(app);
    let mut snap = RunningSnapshot::default();
    let Some((port, _, _)) = probe_running(&dir) else {
        return snap;
    };
    let client = match make_client(&dir, port) {
        Ok(c) => c,
        Err(e) => {
            log::warn!("channels_list: клиент демона недоступен: {e}");
            return snap;
        }
    };
    match client.state() {
        Ok(state) => {
            if let Some(instances) = state.get("instances").and_then(|i| i.as_object()) {
                for (id, inst) in instances {
                    let running = inst
                        .get("running")
                        .and_then(|r| r.as_bool())
                        .unwrap_or(false);
                    if running {
                        snap.ids.push(id.clone());
                        if snap.active.is_none() {
                            snap.active = Some(id.clone());
                        }
                    }
                }
            }
        }
        Err(e) => log::warn!("channels_list: state() демона не получен: {e}"),
    }
    snap
}

#[cfg(mobile)]
fn running_snapshot<R: Runtime>(app: &AppHandle<R>) -> RunningSnapshot {
    let _ = app;
    let mut snap = RunningSnapshot::default();
    #[cfg(target_os = "android")]
    {
        // proxy-only сессия (ChannelsForegroundService)
        match crate::android::active_session_json() {
            Ok(Some(json)) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) {
                    if let Some(id) = v.get("active_channel").and_then(|c| c.as_str()) {
                        snap.active = Some(id.to_string());
                        snap.ids.push(id.to_string());
                    }
                }
            }
            Ok(None) => {}
            Err(e) => log::warn!("channels_list: activeSessionJson: {e}"),
        }
        // VPN-сессия: активный канал из prefs (контракт BootReceiver)
        if snap.active.is_none() && crate::android::is_vpn_active().unwrap_or(false) {
            match crate::android::prefs_get_string(vpn::PREF_ACTIVE_CHANNEL) {
                Ok(Some(id)) if !id.is_empty() => {
                    snap.active = Some(id.clone());
                    snap.ids.push(id);
                }
                Ok(_) => {}
                Err(e) => log::warn!("channels_list: prefs active_channel: {e}"),
            }
        }
    }
    snap
}

/// `channels_list`: реестр каналов без секретов и URL.
#[tauri::command]
pub fn channels_list<R: Runtime>(app: AppHandle<R>) -> Result<registry::ChannelsList, String> {
    let dir = data_dir(&app);
    let snap = running_snapshot(&app);
    registry::channels_list(&dir, &snap)
}

/// `channel_import_profile`: импорт профиля (YAML/URI/base64/ссылка) или DPI-канала.
#[tauri::command(rename_all = "snake_case")]
pub fn channel_import_profile<R: Runtime>(
    app: AppHandle<R>,
    name: String,
    input: Option<String>,
    yaml_text: Option<String>,
    byedpi_args: Option<String>,
    hostlist: Option<String>,
) -> Result<registry::ImportOutcome, String> {
    let dir = data_dir(&app);
    let req = ImportRequest {
        name,
        input,
        yaml_text,
        byedpi_args,
        hostlist,
    };
    let outcome = registry::import_profile(&dir, &req)?;
    #[cfg(target_os = "android")]
    if outcome.enabled {
        let engine = if outcome.kind == "dpi" {
            "byedpi"
        } else {
            "mihomo"
        };
        let args = if outcome.kind == "dpi" {
            Some(crate::read_byedpi_args(&dir, &outcome.id).join("\n"))
        } else {
            None
        };
        if let Err(e) = vpn::remember_active_channel(&outcome.id, engine, args.as_deref()) {
            log::warn!("channel_import_profile: prefs автозапуска не записаны: {e}");
        }
    }
    Ok(outcome)
}

/// `channel_enable_mobile`: сделать канал активным (или выключить его).
#[tauri::command(rename_all = "snake_case")]
pub fn channel_enable_mobile<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    enabled: Option<bool>,
) -> Result<registry::ToggleOutcome, String> {
    let dir = data_dir(&app);
    let want = enabled.unwrap_or(true);
    let outcome = registry::set_enabled(&dir, &id, want)?;
    #[cfg(target_os = "android")]
    {
        let res = if outcome.enabled {
            let engine = if outcome.kind == "dpi" {
                "byedpi"
            } else {
                "mihomo"
            };
            let args = if outcome.kind == "dpi" {
                Some(crate::read_byedpi_args(&dir, &outcome.id).join("\n"))
            } else {
                None
            };
            vpn::remember_active_channel(&outcome.id, engine, args.as_deref())
        } else {
            vpn::forget_active_channel()
        };
        if let Err(e) = res {
            log::warn!("channel_enable_mobile: prefs автозапуска не обновлены: {e}");
        }
    }
    Ok(outcome)
}

/// `channel_delete_mobile`: удалить канал и его файлы из `data_dir`.
#[tauri::command(rename_all = "snake_case")]
pub fn channel_delete_mobile<R: Runtime>(
    app: AppHandle<R>,
    id: String,
) -> Result<registry::DeleteOutcome, String> {
    let dir = data_dir(&app);
    let outcome = registry::delete_channel(&dir, &id)?;
    #[cfg(target_os = "android")]
    if let Err(e) = vpn::forget_active_channel() {
        log::warn!("channel_delete_mobile: prefs автозапуска не сброшены: {e}");
    }
    Ok(outcome)
}

/// `channel_set_byedpi_profile`: обновить аргументы ciadpi и hostlist DPI-канала.
#[tauri::command(rename_all = "snake_case")]
pub fn channel_set_byedpi_profile<R: Runtime>(
    app: AppHandle<R>,
    id: String,
    byedpi_args: Option<String>,
    hostlist: Option<String>,
) -> Result<registry::ByedpiProfileOutcome, String> {
    let dir = data_dir(&app);
    let args = byedpi_args.unwrap_or_default();
    let hosts = hostlist.unwrap_or_default();
    let outcome = registry::set_byedpi_profile(&dir, &id, &args, &hosts)?;
    #[cfg(target_os = "android")]
    if let Err(e) = vpn::remember_active_channel(
        &outcome.id,
        "byedpi",
        Some(&crate::read_byedpi_args(&dir, &outcome.id).join("\n")),
    ) {
        log::warn!("channel_set_byedpi_profile: prefs автозапуска не обновлены: {e}");
    }
    Ok(outcome)
}

/// `vpn_get_state`: состояние VPN, proxy-only сессии, allowlist и автозапуска.
#[tauri::command]
pub fn vpn_get_state() -> vpn::VpnState {
    vpn::vpn_get_state()
}

/// `vpn_start(allowed_packages)`: VPN только для выбранных приложений.
#[tauri::command(rename_all = "snake_case")]
pub fn vpn_start(allowed_packages: Option<Vec<String>>) -> Result<vpn::VpnStartOutcome, String> {
    vpn::vpn_start(allowed_packages.unwrap_or_default())
}

/// `vpn_stop`: остановить VPN-сервис.
#[tauri::command]
pub fn vpn_stop() -> Result<vpn::VpnStopOutcome, String> {
    vpn::vpn_stop()
}

/// `installed_apps_list`: приложения для allowlist VPN.
#[tauri::command]
pub fn installed_apps_list() -> vpn::InstalledApps {
    vpn::installed_apps_list()
}

/// `request_battery_exemption`: запрос игнорирования оптимизации батареи.
#[tauri::command]
pub fn request_battery_exemption() -> vpn::BatteryExemption {
    vpn::request_battery_exemption()
}

/// `mobile_autostart_set(enabled)`: автозапуск после перезагрузки.
#[tauri::command(rename_all = "snake_case")]
pub fn mobile_autostart_set(enabled: bool) -> Result<vpn::AutostartOutcome, String> {
    vpn::mobile_autostart_set(enabled)
}

/// `logs_tail(limit)`: последние строки кольцевого буфера (секреты замаскированы).
#[tauri::command(rename_all = "snake_case")]
pub fn logs_tail(limit: Option<usize>) -> LogsTail {
    let limit = limit.unwrap_or(logs::DEFAULT_LIMIT);
    LogsTail {
        supported: true,
        lines: logs::tail(limit),
        capacity: logs::RING_CAPACITY,
    }
}

/// `logs_clear`: очистить кольцевой буфер логов.
#[tauri::command]
pub fn logs_clear() -> usize {
    logs::clear()
}

/// `profile_import_uri(uri)`: забрать бандл переноса по QR-ссылке и влить в реестр.
#[tauri::command(rename_all = "snake_case")]
pub fn profile_import_uri<R: Runtime>(
    app: AppHandle<R>,
    uri: String,
) -> Result<serde_json::Value, String> {
    let dir = data_dir(&app);
    crate::profile_import::import_uri(&dir, &uri)
}

/// `profile_import_file_b64(b64, password)`: импорт base64-файла переноса (лимит 64 КБ).
#[tauri::command(rename_all = "snake_case")]
pub fn profile_import_file_b64<R: Runtime>(
    app: AppHandle<R>,
    b64: String,
    password: Option<String>,
) -> Result<serde_json::Value, String> {
    let dir = data_dir(&app);
    crate::profile_import::import_file_b64(&dir, &b64, password.as_deref())
}

