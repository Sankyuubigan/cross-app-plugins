//! DEPRECATED: `plugin-tauri-window-icon` поглощён `plugin-app-icon`
//! (решение владельца 28.12.26 — выбор иконки приложения для desktop+Android).
//!
//! Прежнее поведение — фикс пробела tao (`ICON_BIG` из ресурсов exe через
//! WM_SETICON в `on_window_ready`, без команд и состояния) — переехало как есть
//! в [`plugin_app_icon::init_window_icon_only`] (фасад `Builder::new("window-icon")`,
//! тот же лог-префикс мигрировал в `[APP_ICON]`). Новый код подключает
//! `plugin_app_icon::init(cfg)` с каталогом пресетов.

use tauri::{plugin::TauriPlugin, Runtime};

/// Прежний `init()`: только фикс иконы окна/панели задач из ресурсов exe.
/// Используйте `plugin_app_icon::init_window_icon_only()` — тот же плагин.
#[deprecated(
    since = "0.2.0",
    note = "поглощён plugin-app-icon: используйте plugin_app_icon::init_window_icon_only() или plugin_app_icon::init(cfg)"
)]
pub fn init<R: Runtime>() -> TauriPlugin<R> {
    plugin_app_icon::init_window_icon_only()
}
