//! GPUI-фасад иконок: одна строка в колбэке `open_window`.
//!
//! ⚠️ Читайте `window-icon-core/README.md`: это НЕ иконка трея. Здесь ставится
//! иконка кнопки панели задач/заголовка окна через `WM_SETICON SMALL+BIG`.
//! Ресурс `1 ICON` в exe (иконка проводника/ярлыков) вшивается отдельно —
//! `window_icon_core::embed::embed_exe_icon` в build.rs хоста.
//!
//! Вызов в хосте (в колбэке `open_window`, ДО создания View):
//!
//! ```ignore
//! gpui_kit::open_window(options, cx, |window, cx| {
//!     my_gpui_kit::window_icon::install_window_icon(window);
//!     cx.new(|cx| AppView::new(window, cx))
//! });
//! ```

use crate::Window;

#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
#[cfg(windows)]
use windows::Win32::Foundation::HWND;

/// Переиспользуемый HICON для трея (владеемый, DestroyIcon в Drop).
/// Для панели задач НЕ нужен — используйте `install_window_icon`.
pub use window_icon_core::tray::TrayIconHandle;

/// Поставить иконки окна SMALL+BIG из ресурсов exe. Ошибки — только в лог,
/// приложение не падает (деградация = прежнее поведение окна).
///
/// На не-Windows — no-op (иконку окна задаёт среда).
pub fn install_window_icon(window: &Window) {
    #[cfg(windows)]
    {
        // UFCS: инхерентный `window_handle()` gpui::Window затеняет трейт.
        let handle = match HasWindowHandle::window_handle(window) {
            Ok(handle) => handle,
            Err(e) => {
                log::warn!("[WINDOW_ICON] GPUI: дескриптор окна недоступен: {e}");
                return;
            }
        };
        let RawWindowHandle::Win32(w32) = handle.as_raw() else {
            log::warn!("[WINDOW_ICON] GPUI: окно не Win32 — иконка не выставлена");
            return;
        };
        let hwnd = HWND(w32.hwnd.get() as *mut std::ffi::c_void);
        if let Err(e) = window_icon_core::apply_window_icons(hwnd.0 as isize) {
            log::warn!("[WINDOW_ICON] GPUI: WM_SETICON не доставлен: {e}");
        }
    }
    #[cfg(not(windows))]
    let _ = window;
}
