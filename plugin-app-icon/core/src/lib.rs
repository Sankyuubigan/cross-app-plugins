//! 🎨 app-icon-core — единый контракт иконок приложения, БЕЗ Tauri и БЕЗ GPUI.
//!
//! Слои иконки (их смешение — источник «иконка с 7 попытки»):
//!
//! | Слой | API | Когда | Что даёт |
//! |---|---|---|---|
//! | exe / проводник / GPUI | [`embed::embed_exe_icon`] | build.rs хоста | ресурс `1 ICON` внутри exe |
//! | окно / кнопка панели задач | [`apply_window_icons`] / [`apply_window_icon_from_ico`] | runtime, до показа окна | WM_SETICON SMALL+BIG |
//! | ярлыки .lnk (Пуск/Рабочий стол/Startup) | [`patch_shortcuts`] | runtime, фоновый поток | IShellLinkW::SetIconLocation |
//! | трей | [`tray::TrayIconHandle`] | runtime, отдельный цикл | HICON для Shell_NotifyIcon |
//!
//! Плюс [`model`] — нейтральная модель пресетов/статусов для фасадов и хостов
//! (каталог, валидация slug и `.ico`, честные `IconReasonCode`).
//!
//! HICON, переданный в WM_SETICON, система НЕ освобождает автоматически при
//! уничтожении окна для иконок, выставленных приложением (документация
//! `WM_SETICON`: вызывающий ответственен за разрушение).
//! [`tray::TrayIconHandle`] освобождает свой HICON в `Drop`.

pub mod embed;
pub mod model;

mod shortcut_dirs;
pub use shortcut_dirs::shortcut_dirs_from_env;

#[cfg(windows)]
pub mod windows;

pub use model::{
    validate_ico_header, validate_preset_id, ApplyReport, IconPresetMeta, IconReasonCode,
    ShortcutPatchReport, SurfaceStatus, SurfaceStatusKind, SURFACE_LAUNCHER, SURFACE_PINNED_TASKBAR,
    SURFACE_SHORTCUTS, SURFACE_WINDOW,
};

/// Совместимость с прежним `window-icon-core`: трей-хэндл жил в корне крейта.
#[cfg(windows)]
pub use windows::tray;

#[cfg(all(windows, feature = "shortcuts"))]
pub use windows::shortcuts::patch_shortcuts;

/// Широкая (UTF-16) строка пути с нуль-терминатором — формат аргументов
/// win32-API. Вынесена отдельно, чтобы покрыть юнит-тестом (сами win32-вызовы
/// без живого окна и exe с иконками не тестируются). Эквивалент
/// `OsStr::encode_wide` для путей `current_exe` (валидный Unicode), но без
/// платформенного импорта — компилируется везде.
pub fn to_wide(s: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    wide
}

/// Выставить окну иконки SMALL (заголовок) и BIG (кнопка панели задач) из
/// ресурсов текущего exe. `hwnd` — дескриптор окна (`win.hwnd().0 as isize`).
/// Вызывается ДО `show()` окна: кнопка панели создаётся при показе, когда
/// ICON_BIG уже стоит. Ошибка не фатальна для старта — вызывающий пишет
/// `log::warn!` и всё равно показывает окно (деградация = прежнее поведение).
pub fn apply_window_icons(hwnd: isize) -> Result<(), String> {
    #[cfg(windows)]
    {
        windows::window::apply_window_icons_from_exe(hwnd)
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd; // не Windows: иконка задаётся средой, делать нечего
        Ok(())
    }
}

/// Выставить окну иконки SMALL (заголовок) и BIG (кнопка панели задач) из
/// байтов `.ico`-файла пресета (включая PNG-сжатые кадры).
/// Ошибка не фатальна: вызывающий логирует и показывает окно как раньше.
pub fn apply_window_icon_from_ico(hwnd: isize, ico: &[u8]) -> Result<(), String> {
    #[cfg(windows)]
    {
        windows::window::apply_window_icon_from_ico(hwnd, ico)
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, ico);
        Ok(())
    }
}

/// Патч ярлыков `.lnk`, указывающих на `exe`, чтобы они рисовали `ico_path`.
/// На не-Windows или без фичи `shortcuts` возвращает пустой отчёт `skipped`.
#[cfg(not(all(windows, feature = "shortcuts")))]
pub fn patch_shortcuts(
    _exe: &std::path::Path,
    _ico_path: &std::path::Path,
    _dirs: &[std::path::PathBuf],
    _max_depth: usize,
) -> ShortcutPatchReport {
    ShortcutPatchReport::default()
}

#[cfg(test)]
mod tests {
    use super::to_wide;

    #[test]
    fn to_wide_adds_terminator() {
        let w = to_wide("C:\\test\\app.exe");
        assert_eq!(w.last(), Some(&0));
        let body: Vec<u16> = "C:\\test\\app.exe".encode_utf16().collect();
        assert_eq!(w, [body.as_slice(), &[0]].concat());
    }

    #[test]
    fn to_wide_cyrillic_path() {
        let w = to_wide("D:\\проект\\ядро.exe");
        assert_eq!(w.last(), Some(&0));
        let body: Vec<u16> = "D:\\проект\\ядро.exe".encode_utf16().collect();
        assert_eq!(w, [body.as_slice(), &[0]].concat());
    }
}
