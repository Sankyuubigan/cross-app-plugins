//! 🎨 plugin-app-icon — тонкий Tauri-фасад к `app-icon-core`.
//!
//! Хост передаёт каталог пресетов (`AppIconConfig`) в Rust-коде — плагин
//! полностью нейтрален (никаких продуктовых имён/путей). Что делает:
//!
//! - **Windows**: `WM_SETICON` (окно + кнопка панели задач) байтами `.ico`
//!   пресета через `app-icon-core`; патч ярлыков `.lnk` (Пуск / Рабочий стол /
//!   Startup, пользовательские и perMachine-каталоги) через `IShellLinkW`;
//!   закреплённую панель задач не трогает — честный `PinnedTaskbarManual`.
//! - **Android**: переключение `<activity-alias>` через JNI
//!   (`org.appicon.AppIconHelper`, включаем новый alias → выключаем старые);
//!   источник правды — состояние `PackageManager`.
//! - **Хранение**: `<app_data_dir>/<state_file_name>` (по умолчанию
//!   `app_icon.json`) через `json-store`, одна точка на обе платформы.
//! - **API**: команды `app_icon_list` / `app_icon_get` / `app_icon_set` +
//!   событие `app-icon:changed`; vanilla-канал `window.__appIcon` (`api-iife.js`).
//!
//! Совместимость: [`init_window_icon_only`] — прежнее поведение
//! `plugin-tauri-window-icon` (только фикс пробела tao `ICON_BIG` из ресурсов
//! exe, без команд), через него живёт deprecated-шим старого плагина.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use app_icon_core::{
    ApplyReport, IconPresetMeta, IconReasonCode, SurfaceStatus, SurfaceStatusKind,
    SURFACE_PINNED_TASKBAR, SURFACE_SHORTCUTS, SURFACE_WINDOW,
};
use tauri::{
    plugin::{Builder, TauriPlugin},
    AppHandle, Manager, Runtime,
};

#[cfg(target_os = "android")]
mod android;
mod commands;
mod store;

pub use commands::AppIconListResponse;

/// Один пресет иконки, задаваемый хостом.
#[derive(Clone)]
pub struct AppIconPreset {
    /// Стабильный ASCII slug `^[a-z][a-z0-9_]{0,31}$` (имя файла `<id>.ico`,
    /// `ic_launcher_<id>`, `activity-alias`).
    pub id: String,
    /// Отображаемое имя в UI.
    pub label: String,
    /// Ровно ОДИН пресет каталога с `true`.
    pub is_default: bool,
    /// Windows: байты `.ico` (обычно `include_bytes!`) для `WM_SETICON`.
    pub ico_bytes: &'static [u8],
    /// Windows: путь к `.ico` ОТНОСИТЕЛЬНО `resource_dir` хоста для ярлыков
    /// `.lnk` (файл едет в ресурсах установщика, читается всеми юзерами).
    pub shortcut_ico_rel: Option<String>,
    /// Превью для UI (data-URL или путь ассета хоста).
    pub preview_src: String,
    /// Android: суффикс `activity-alias` относительно packageName
    /// (например `.AppIconDefault`). После релиза имена замораживаются.
    pub android_alias: Option<String>,
}

impl AppIconPreset {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            is_default: false,
            ico_bytes: &[],
            shortcut_ico_rel: None,
            preview_src: String::new(),
            android_alias: None,
        }
    }

    pub fn default_preset(mut self) -> Self {
        self.is_default = true;
        self
    }

    pub fn ico_bytes(mut self, bytes: &'static [u8]) -> Self {
        self.ico_bytes = bytes;
        self
    }

    pub fn shortcut_ico_rel(mut self, rel: impl Into<String>) -> Self {
        self.shortcut_ico_rel = Some(rel.into());
        self
    }

    pub fn preview(mut self, src: impl Into<String>) -> Self {
        self.preview_src = src.into();
        self
    }

    pub fn android_alias(mut self, alias: impl Into<String>) -> Self {
        self.android_alias = Some(alias.into());
        self
    }
}

/// Конфигурация плагина от хоста.
#[derive(Clone)]
pub struct AppIconConfig {
    pub presets: Vec<AppIconPreset>,
    /// Имя файла состояния в `app_data_dir` (по умолчанию `app_icon.json`).
    pub state_file_name: String,
    /// Оверрайд каталога состояния (иначе `app.path().app_data_dir()`).
    pub state_dir_override: Option<PathBuf>,
    /// Windows: сканировать каталоги ярлыков (по умолчанию true).
    pub scan_shortcut_dirs: bool,
    /// Честные заметки UI для платформы (None → дефолтные от плагина).
    pub platform_notes: Option<Vec<String>>,
}

impl Default for AppIconConfig {
    fn default() -> Self {
        Self {
            presets: Vec::new(),
            state_file_name: "app_icon.json".to_string(),
            state_dir_override: None,
            scan_shortcut_dirs: true,
            platform_notes: None,
        }
    }
}

/// Управляемое состояние плагина.
pub(crate) struct Inner {
    pub(crate) config: AppIconConfig,
    pub(crate) state_path: Option<PathBuf>,
    pub(crate) last_window: Mutex<Option<SurfaceStatus>>,
}

pub(crate) fn platform_name() -> &'static str {
    #[cfg(windows)]
    {
        "windows"
    }
    #[cfg(target_os = "android")]
    {
        "android"
    }
    #[cfg(not(any(windows, target_os = "android")))]
    {
        "other"
    }
}

pub(crate) fn platform_notes(cfg: &AppIconConfig) -> Vec<String> {
    if let Some(notes) = &cfg.platform_notes {
        return notes.clone();
    }
    #[cfg(windows)]
    {
        let _ = cfg;
        vec![
            "Иконка самого exe в Проводнике остаётся прежней — меняются окно, панель задач и ярлыки."
                .to_string(),
            "Закреплённую на панели задач иконку нужно перекрепить вручную.".to_string(),
        ]
    }
    #[cfg(target_os = "android")]
    {
        let _ = cfg;
        vec![
            "Лаунчер обновляет иконку не мгновенно — подождите или перезапустите лаунчер."
                .to_string(),
        ]
    }
    #[cfg(not(any(windows, target_os = "android")))]
    {
        let _ = cfg;
        vec!["На этой платформе выбор иконки не поддерживается.".to_string()]
    }
}

pub(crate) fn preset_meta(p: &AppIconPreset) -> IconPresetMeta {
    IconPresetMeta {
        id: p.id.clone(),
        label: p.label.clone(),
        is_default: p.is_default,
        preview_src: p.preview_src.clone(),
    }
}

/// Валидация конфига хоста: непустой каталог, уникальные slug'и, ровно один
/// default, на Windows — структурно валидный `.ico` у каждого пресета.
pub(crate) fn validate_config(cfg: &AppIconConfig) -> Result<(), String> {
    if cfg.presets.is_empty() {
        return Err("каталог пресетов пуст".into());
    }
    let mut seen = std::collections::HashSet::new();
    let mut defaults = 0usize;
    for p in &cfg.presets {
        app_icon_core::validate_preset_id(&p.id)
            .map_err(|e| format!("пресет «{}»: {e}", p.id))?;
        if !seen.insert(p.id.as_str()) {
            return Err(format!("дубль id пресета «{}»", p.id));
        }
        #[cfg(windows)]
        if !p.ico_bytes.is_empty() {
            app_icon_core::validate_ico_header(p.ico_bytes)
                .map_err(|e| format!("пресет «{}»: {e}", p.id))?;
        }
        if p.is_default {
            defaults += 1;
        }
    }
    if defaults != 1 {
        return Err(format!(
            "ровно один пресет должен быть default, сейчас {defaults}"
        ));
    }
    Ok(())
}

pub(crate) fn find_preset<'a>(cfg: &'a AppIconConfig, id: &str) -> Option<&'a AppIconPreset> {
    cfg.presets.iter().find(|p| p.id == id)
}

pub(crate) fn default_preset(cfg: &AppIconConfig) -> Option<&AppIconPreset> {
    cfg.presets.iter().find(|p| p.is_default)
}

pub(crate) fn stored_active_id(state_path: Option<&Path>) -> Option<String> {
    let path = state_path?;
    match store::read(path) {
        Ok(file) => file.active_id,
        Err(e) => {
            log::warn!("[APP_ICON] состояние не прочитано (берётся дефолт): {e}");
            None
        }
    }
}

/// Активный id: на Android источник правды — PackageManager (какой alias
/// включён), затем сохранённый выбор, иначе default-пресет.
pub(crate) fn resolve_active(cfg: &AppIconConfig, state_path: Option<&Path>) -> String {
    #[cfg(target_os = "android")]
    {
        let csv = aliases_csv(cfg);
        if !csv.is_empty() {
            if let Ok(Some(alias)) = android::get_enabled_alias(&csv) {
                if let Some(p) = cfg
                    .presets
                    .iter()
                    .find(|p| p.android_alias.as_deref() == Some(alias.as_str()))
                {
                    return p.id.clone();
                }
            }
        }
    }
    if let Some(id) = stored_active_id(state_path) {
        if find_preset(cfg, &id).is_some() {
            return id;
        }
    }
    default_preset(cfg).map(|p| p.id.clone()).unwrap_or_default()
}

#[cfg(target_os = "android")]
pub(crate) fn aliases_csv(cfg: &AppIconConfig) -> String {
    cfg.presets
        .iter()
        .filter_map(|p| p.android_alias.as_deref())
        .collect::<Vec<_>>()
        .join(",")
}

/// Применить пресет к окнам (Windows: WM_SETICON SMALL+BIG).
pub(crate) fn apply_window<R: Runtime>(app: &AppHandle<R>, preset: &AppIconPreset) -> SurfaceStatus {
    #[cfg(windows)]
    {
        let mut applied = 0usize;
        let mut failed: Vec<String> = Vec::new();
        for window in app.webview_windows().values() {
            match window.hwnd() {
                Ok(hwnd) => {
                    match app_icon_core::apply_window_icon_from_ico(
                        hwnd.0 as isize,
                        preset.ico_bytes,
                    ) {
                        Ok(()) => applied += 1,
                        Err(e) => failed.push(e),
                    }
                }
                Err(e) => failed.push(format!("hwnd: {e}")),
            }
        }
        if applied > 0 && failed.is_empty() {
            SurfaceStatus::new(SURFACE_WINDOW, SurfaceStatusKind::Applied)
        } else if applied > 0 {
            SurfaceStatus::new(SURFACE_WINDOW, SurfaceStatusKind::Applied)
                .with_detail(format!("окон {applied}, ошибок {}", failed.len()))
        } else if failed.is_empty() {
            SurfaceStatus::new(SURFACE_WINDOW, SurfaceStatusKind::Skipped)
                .with_reason(IconReasonCode::WindowUnavailable)
        } else {
            SurfaceStatus::new(SURFACE_WINDOW, SurfaceStatusKind::Failed)
                .with_detail(failed.join("; "))
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (app, preset);
        SurfaceStatus::new(SURFACE_WINDOW, SurfaceStatusKind::Skipped)
            .with_reason(IconReasonCode::NotSupportedOnPlatform)
    }
}

/// Синхронно обновить ярлыки `.lnk` (Windows). На прочих платформах — Skipped.
pub(crate) fn apply_shortcuts<R: Runtime>(
    app: &AppHandle<R>,
    cfg: &AppIconConfig,
    preset: &AppIconPreset,
) -> SurfaceStatus {
    #[cfg(windows)]
    {
        if !cfg.scan_shortcut_dirs {
            return SurfaceStatus::new(SURFACE_SHORTCUTS, SurfaceStatusKind::Skipped)
                .with_detail("сканирование ярлыков отключено конфигом");
        }
        let Some(rel) = preset.shortcut_ico_rel.as_deref() else {
            return SurfaceStatus::new(SURFACE_SHORTCUTS, SurfaceStatusKind::Skipped)
                .with_reason(IconReasonCode::ShortcutIcoMissing)
                .with_detail("у пресета не задан shortcut_ico_rel");
        };
        let base = match app.path().resource_dir() {
            Ok(dir) => dir,
            Err(e) => {
                return SurfaceStatus::new(SURFACE_SHORTCUTS, SurfaceStatusKind::Failed)
                    .with_detail(format!("resource_dir: {e}"));
            }
        };
        let ico_path = base.join(rel);
        if !ico_path.is_file() {
            return SurfaceStatus::new(SURFACE_SHORTCUTS, SurfaceStatusKind::Unavailable)
                .with_reason(IconReasonCode::ShortcutIcoMissing)
                .with_detail(format!("нет файла {}", ico_path.display()));
        }
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(e) => {
                return SurfaceStatus::new(SURFACE_SHORTCUTS, SurfaceStatusKind::Failed)
                    .with_detail(format!("current_exe: {e}"));
            }
        };
        let dirs = app_icon_core::shortcut_dirs_from_env(|k| std::env::var(k).ok());
        let rep = app_icon_core::patch_shortcuts(&exe, &ico_path, &dirs, 3);
        let detail = format!(
            "updated={} skipped={} access_denied={} failed={}",
            rep.updated, rep.skipped, rep.access_denied, rep.failed
        );
        if rep.matched == 0 {
            return SurfaceStatus::new(SURFACE_SHORTCUTS, SurfaceStatusKind::Skipped)
                .with_reason(IconReasonCode::NoMatchingShortcuts)
                .with_detail(detail);
        }
        if rep.failed > 0 && rep.updated == 0 {
            return SurfaceStatus::new(SURFACE_SHORTCUTS, SurfaceStatusKind::Failed)
                .with_detail(detail);
        }
        let mut st = SurfaceStatus::new(SURFACE_SHORTCUTS, SurfaceStatusKind::Applied)
            .with_detail(detail);
        if rep.access_denied > 0 {
            st = st.with_reason(IconReasonCode::AccessDenied);
        }
        st
    }
    #[cfg(not(windows))]
    {
        let _ = (app, cfg, preset);
        SurfaceStatus::new(SURFACE_SHORTCUTS, SurfaceStatusKind::Skipped)
            .with_reason(IconReasonCode::NotSupportedOnPlatform)
    }
}

/// Android: переключить activity-alias на пресет. Возвращает (статус, был ли
/// реальный переход).
#[allow(dead_code)]
pub(crate) fn apply_launcher(
    cfg: &AppIconConfig,
    preset: &AppIconPreset,
) -> (SurfaceStatus, bool) {
    #[cfg(target_os = "android")]
    {
        use app_icon_core::SURFACE_LAUNCHER;
        let Some(target) = preset.android_alias.as_deref() else {
            return (
                SurfaceStatus::new(SURFACE_LAUNCHER, SurfaceStatusKind::Unavailable)
                    .with_reason(IconReasonCode::AliasNotConfigured),
                false,
            );
        };
        let csv = aliases_csv(cfg);
        match android::switch_to(target, &csv) {
            Ok(true) => (
                SurfaceStatus::new(SURFACE_LAUNCHER, SurfaceStatusKind::Applied)
                    .with_reason(IconReasonCode::LauncherRefreshDelayed)
                    .with_detail("лаунчер обновит иконку не мгновенно"),
                true,
            ),
            Ok(false) => (
                SurfaceStatus::new(SURFACE_LAUNCHER, SurfaceStatusKind::Skipped)
                    .with_detail("aliases уже в нужном состоянии"),
                false,
            ),
            Err(e) => (
                SurfaceStatus::new(SURFACE_LAUNCHER, SurfaceStatusKind::Failed).with_detail(e),
                false,
            ),
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (cfg, preset);
        (
            SurfaceStatus::new(app_icon_core::SURFACE_LAUNCHER, SurfaceStatusKind::Skipped)
                .with_reason(IconReasonCode::NotSupportedOnPlatform),
            false,
        )
    }
}

/// Собрать отчёт по всем поверхностям платформы.
pub(crate) fn build_report<R: Runtime>(
    app: &AppHandle<R>,
    inner: &Inner,
    active_id: &str,
    changed: bool,
    window_status: Option<SurfaceStatus>,
) -> ApplyReport {
    let cfg = &inner.config;
    let Some(preset) = find_preset(cfg, active_id).or_else(|| default_preset(cfg)) else {
        return ApplyReport {
            active_id: active_id.to_string(),
            changed: false,
            surfaces: Vec::new(),
        };
    };
    #[cfg(windows)]
    let surfaces = vec![
        window_status.unwrap_or_else(|| {
            SurfaceStatus::new(SURFACE_WINDOW, SurfaceStatusKind::Skipped)
                .with_reason(IconReasonCode::WindowUnavailable)
        }),
        apply_shortcuts(app, cfg, preset),
        SurfaceStatus::new(SURFACE_PINNED_TASKBAR, SurfaceStatusKind::Unavailable)
            .with_reason(IconReasonCode::PinnedTaskbarManual),
    ];
    #[cfg(target_os = "android")]
    let surfaces = {
        let _ = window_status;
        let (launcher, _) = apply_launcher(cfg, preset);
        vec![launcher]
    };
    #[cfg(not(any(windows, target_os = "android")))]
    let surfaces = {
        let _ = (app, cfg, preset, window_status);
        vec![SurfaceStatus::new(SURFACE_WINDOW, SurfaceStatusKind::Skipped)
            .with_reason(IconReasonCode::NotSupportedOnPlatform)]
    };
    ApplyReport {
        active_id: preset.id.clone(),
        changed,
        surfaces,
    }
}

fn resolve_state_path<R: Runtime>(app: &AppHandle<R>, cfg: &AppIconConfig) -> Option<PathBuf> {
    let dir = if let Some(dir) = &cfg.state_dir_override {
        dir.clone()
    } else {
        match app.path().app_data_dir() {
            Ok(dir) => dir,
            Err(e) => {
                log::warn!("[APP_ICON] app_data_dir недоступен: {e}");
                return None;
            }
        }
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        log::warn!(
            "[APP_ICON] каталог состояния не создан ({}): {e}",
            dir.display()
        );
        return None;
    }
    Some(dir.join(&cfg.state_file_name))
}

/// Инициализация плагина с каталогом пресетов хоста.
pub fn init<R: Runtime>(config: AppIconConfig) -> TauriPlugin<R> {
    Builder::new("app-icon")
        .setup(move |app, _| {
            let cfg = config.clone();
            if let Err(e) = validate_config(&cfg) {
                log::error!("[APP_ICON] конфиг отклонён — выбор иконки выключен: {e}");
                app.manage(Inner {
                    config: AppIconConfig::default(),
                    state_path: None,
                    last_window: Mutex::new(None),
                });
                return Ok(());
            }
            let state_path = resolve_state_path(app, &cfg);
            let active = resolve_active(&cfg, state_path.as_deref());

            // Стартовая фоновая сверка ярлыков (Windows): чинит ярлыки,
            // пересозданные NSIS-апдейтером, не блокируя показ окна.
            #[cfg(windows)]
            {
                let app_bg = app.clone();
                let cfg_bg = cfg.clone();
                let sp_bg = state_path.clone();
                std::thread::spawn(move || {
                    let id = resolve_active(&cfg_bg, sp_bg.as_deref());
                    if let Some(p) = find_preset(&cfg_bg, &id) {
                        let st = apply_shortcuts(&app_bg, &cfg_bg, p);
                        log::info!("[APP_ICON] стартовая сверка ярлыков «{}»: {st:?}", p.id);
                    }
                });
            }
            // Стартовая сверка activity-alias (Android): реальный SSOT —
            // PackageManager, синхронизируем с выбором при каждом старте.
            #[cfg(target_os = "android")]
            {
                if let Some(p) = find_preset(&cfg, &active) {
                    let (st, _) = apply_launcher(&cfg, p);
                    log::info!("[APP_ICON] стартовая сверка лаунчера «{}»: {st:?}", p.id);
                }
            }
            log::info!("[APP_ICON] активный пресет на старте: {active}");
            app.manage(Inner {
                config: cfg,
                state_path,
                last_window: Mutex::new(None),
            });
            Ok(())
        })
        .on_window_ready(|window| {
            let app = window.app_handle();
            let Some(inner) = app.try_state::<Inner>() else {
                return;
            };
            if inner.config.presets.is_empty() {
                return;
            }
            let active = resolve_active(&inner.config, inner.state_path.as_deref());
            let Some(preset) = find_preset(&inner.config, &active).cloned() else {
                return;
            };
            #[cfg(windows)]
            {
                let st = apply_window(app, &preset);
                log::info!("[APP_ICON] окну применён пресет «{}»: {st:?}", preset.id);
                // Именованный биндинг: временный MutexLockResult не должен
                // переживать `inner` (E0597 в хвостовом выражении замыкания).
                let lock_result = inner.last_window.lock();
                if let Ok(mut guard) = lock_result {
                    *guard = Some(st);
                }
            }
            #[cfg(not(windows))]
            {
                let _ = (app, preset);
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_icon_list,
            commands::app_icon_get,
            commands::app_icon_set
        ])
        .build()
}

/// Прежнее поведение `plugin-tauri-window-icon`: только фикс пробела tao
/// (`ICON_BIG` из ресурсов exe через `WM_SETICON`), без команд и состояния.
/// Используется deprecated-шимом старого плагина и его потребителями.
pub fn init_window_icon_only<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("window-icon")
        .on_window_ready(|window| {
            #[cfg(windows)]
            {
                let icon_result = window
                    .hwnd()
                    .map(|hwnd| hwnd.0 as isize)
                    .map_err(|e| format!("hwnd не получен: {e}"))
                    .and_then(app_icon_core::apply_window_icons);
                if let Err(e) = icon_result {
                    log::warn!(
                        "[APP_ICON] window-icon-only: иконки не выставлены (окно показывается как раньше): {e}"
                    );
                }
            }
            #[cfg(not(windows))]
            {
                let _ = window;
            }
        })
        .build()
}
