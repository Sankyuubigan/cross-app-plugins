//! Tauri-команды плагина: список пресетов, текущее состояние, переключение.

use app_icon_core::{ApplyReport, IconPresetMeta};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Runtime, State};

use crate::{
    apply_window, build_report, default_preset, find_preset, platform_name, platform_notes,
    preset_meta, resolve_active, store, AppIconPreset, Inner, SurfaceStatus, SurfaceStatusKind,
};
#[cfg(target_os = "android")]
use crate::apply_launcher;

/// Ответ `app_icon_list` (JSON-контракт для desktop и vanilla mobile).
#[derive(Debug, Clone, Serialize)]
pub struct AppIconListResponse {
    pub presets: Vec<IconPresetMeta>,
    pub platform: String,
    pub supported: bool,
    pub notes: Vec<String>,
}

#[tauri::command]
pub fn app_icon_list<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, Inner>,
) -> AppIconListResponse {
    let cfg = &state.config;
    AppIconListResponse {
        presets: cfg.presets.iter().map(preset_meta).collect(),
        platform: platform_name().to_string(),
        supported: !cfg.presets.is_empty(),
        notes: platform_notes(cfg),
    }
}

#[tauri::command]
pub fn app_icon_get<R: Runtime>(app: AppHandle<R>, state: State<'_, Inner>) -> ApplyReport {
    let cfg = state.config.clone();
    if cfg.presets.is_empty() {
        return ApplyReport {
            active_id: String::new(),
            changed: false,
            surfaces: Vec::new(),
        };
    }
    let active = resolve_active(&cfg, state.state_path.as_deref());
    let window_status = state.last_window.lock().ok().and_then(|g| g.clone());
    build_report(&app, &state, &active, false, window_status)
}

#[tauri::command]
pub fn app_icon_set<R: Runtime>(
    id: String,
    app: AppHandle<R>,
    state: State<'_, Inner>,
) -> Result<ApplyReport, String> {
    let cfg = state.config.clone();
    if cfg.presets.is_empty() {
        return Err("выбор иконки не сконфигурирован (каталог пресетов пуст)".into());
    }
    let preset: &AppIconPreset = find_preset(&cfg, &id)
        .ok_or_else(|| format!("неизвестный пресет иконки «{id}»"))?;
    let previous = resolve_active(&cfg, state.state_path.as_deref());
    // mut нужен только в Android-ветке (switch_to может дополнить changed).
    #[cfg_attr(not(target_os = "android"), allow(unused_mut))]
    let mut changed = previous != id;

    if let Some(path) = state.state_path.as_deref() {
        if let Err(e) = store::write(path, &id) {
            log::warn!("[APP_ICON] выбор не сохранён (применение продолжено): {e}");
        }
    }

    let window_status: Option<SurfaceStatus> = Some(apply_window(&app, preset));
    if let Ok(mut guard) = state.last_window.lock() {
        *guard = window_status.clone();
    }

    #[cfg(target_os = "android")]
    {
        let (_, switched) = apply_launcher(&cfg, preset);
        if switched {
            changed = true;
        }
    }

    let report = build_report(&app, &state, &id, changed, window_status);
    if changed {
        if let Err(e) = app.emit("app-icon:changed", &report) {
            log::warn!("[APP_ICON] событие app-icon:changed не отправлено: {e}");
        }
    }
    log::info!(
        "[APP_ICON] пресет «{id}» применён (changed={changed}, surface'ы: {:?})",
        report
            .surfaces
            .iter()
            .map(|s| (s.surface.as_str(), s.status))
            .collect::<Vec<_>>()
    );
    // default_preset/SurfaceStatusKind используются в cfg-ветках build_report;
    // глушим неиспользуемые импорты на не-Windows/не-Android без cfg-шума.
    let _ = (default_preset, SurfaceStatusKind::Applied);
    Ok(report)
}
