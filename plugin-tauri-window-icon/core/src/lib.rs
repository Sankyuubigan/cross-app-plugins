//! 🪟 window-icon-core — единый контракт иконок Windows, БЕЗ Tauri и БЕЗ GPUI.
//!
//! Три РАЗНЫХ слоя — их смешение и есть причина «иконка с 7 попытки»:
//!
//! | Слой | API | Когда | Что даёт |
//! |---|---|---|---|
//! | exe / панель задач / проводник | [`embed::embed_exe_icon`] | build.rs хоста | ресурс `1 ICON` внутри exe |
//! | окно / кнопка панели задач | [`apply_window_icons`] | runtime, до показа окна | WM_SETICON SMALL+BIG |
//! | трей | [`tray::TrayIconHandle`] | runtime, отдельный цикл | HICON для Shell_NotifyIcon |
//!
//! Третий слой НЕ ставит иконку панели задач и НЕ заменяет первые два.
//!
//! ## Факты (проверено по исходникам 21.11.26)
//! Кнопка панели задач запрашивает иконки окна один раз — при создании кнопки.
//! В Tauri/tao `set_window_icon` захардкожен на `IconType::Small`
//! (tao-0.34.8 window.rs:882-891), `ICON_BIG` не выставляется нигде. Поэтому
//! выставляем оба типа сами через WM_SETICON до показа окна.
//! GPUI на Windows берёт иконку через `LoadImageW(module, MAKEINTRESOURCE(1),
//! IMAGE_ICON)` (gpui-pre-windows 0.3.12 platform.rs) — без ресурса `1 ICON`
//! панель задач пустая; тут помогает build-time [`embed::embed_exe_icon`].
//!
//! HICON, переданный в WM_SETICON, принадлежит окну (система освободит его при
//! уничтожении). HICON трея освобождается в `Drop` нашего хэндла.

pub mod embed;
pub mod tray;

#[cfg(windows)]
use windows_sys::Win32::Foundation::HWND;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PrivateExtractIconsW, SendMessageTimeoutW, HICON, ICON_BIG, ICON_SMALL, SMTO_ABORTIFHUNG,
    WM_SETICON,
};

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
        let exe = std::env::current_exe()
            .map_err(|e| format!("current_exe не удался: {e}"))?
            .display()
            .to_string();
        log::info!("[WINDOW_ICON] hwnd={hwnd:#x} извлекаю иконки из {}", exe);

        let exe_w = to_wide(&exe);
        let small = extract_icon(&exe_w, 32)?;
        let big = extract_icon(&exe_w, 256)?;
        log::info!("[WINDOW_ICON] извлечены HICON: SMALL 32x32 = {small:p}, BIG 256x256 = {big:p}");

        send_set_icon(hwnd, ICON_SMALL, small, "SMALL")?;
        send_set_icon(hwnd, ICON_BIG, big, "BIG")?;
        log::info!("[WINDOW_ICON] WM_SETICON SMALL+BIG доставлены окну {hwnd:#x}");
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let _ = hwnd; // не Windows: иконка задаётся средой, делать нечего
        Ok(())
    }
}

/// Извлечь из exe один HICON заданного размера (первая иконка-ресурс).
#[cfg(windows)]
pub(crate) fn extract_icon(exe_wide: &[u16], size: i32) -> Result<HICON, String> {
    let mut hicon: HICON = std::ptr::null_mut();
    let mut icon_id: u32 = 0;
    let n = unsafe {
        PrivateExtractIconsW(
            exe_wide.as_ptr(),
            0,
            size,
            size,
            &mut hicon,
            &mut icon_id,
            1,
            0,
        )
    };
    if n < 1 || hicon.is_null() {
        return Err(format!(
            "PrivateExtractIconsW {size}x{size}: не извлекли (n={n})"
        ));
    }
    Ok(hicon)
}

/// Доставить WM_SETICON окну с таймаутом (окно могло зависнуть — не ждём вечно).
#[cfg(windows)]
fn send_set_icon(hwnd: isize, kind: u32, hicon: HICON, label: &str) -> Result<(), String> {
    let mut result: usize = 0;
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd as HWND,
            WM_SETICON,
            kind as usize,
            hicon as isize,
            SMTO_ABORTIFHUNG,
            1000,
            &mut result,
        )
    };
    if sent == 0 {
        return Err(format!(
            "WM_SETICON {label}: SendMessageTimeoutW не доставил"
        ));
    }
    Ok(())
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
