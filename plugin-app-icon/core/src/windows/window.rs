//! Иконка ОКНА: WM_SETICON ICON_SMALL (заголовок) + ICON_BIG (кнопка панели
//! задач). Два источника:
//! - из ресурсов текущего exe ([`apply_window_icons_from_exe`]) — прежнее
//!   поведение `window-icon-core` (фикс пробела tao `IconType::Small`);
//! - из байтов `.ico` пресета ([`apply_window_icon_from_ico`]) — выбор иконки
//!   в Настройках по картинке `include_bytes!`.

#[cfg(windows)]
use windows_sys::Win32::Foundation::HWND;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, PrivateExtractIconsW, SendMessageTimeoutW, HICON,
    ICON_BIG, ICON_SMALL, LR_DEFAULTCOLOR, SMTO_ABORTIFHUNG, WM_SETICON,
};

use crate::to_wide;

/// Выставить окну иконки из ресурсов текущего exe (первая иконка-ресурс).
#[cfg(windows)]
pub fn apply_window_icons_from_exe(hwnd: isize) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("current_exe не удался: {e}"))?
        .display()
        .to_string();
    log::info!("[APP_ICON] hwnd={hwnd:#x} извлекаю иконки из {exe}");

    let exe_w = to_wide(&exe);
    let small = extract_icon(&exe_w, 32)?;
    let big = extract_icon(&exe_w, 256)?;
    log::info!("[APP_ICON] извлечены HICON: SMALL 32x32 = {small:p}, BIG 256x256 = {big:p}");

    send_set_icon(hwnd, ICON_SMALL, small, "SMALL")?;
    send_set_icon(hwnd, ICON_BIG, big, "BIG")?;
    log::info!("[APP_ICON] WM_SETICON SMALL+BIG доставлены окну {hwnd:#x}");
    Ok(())
}

/// Выставить окну иконки SMALL (32) + BIG (256) из байтов `.ico` пресета.
/// Понимает и DIB-, и PNG-сжатые кадры (Windows Vista+).
#[cfg(windows)]
pub fn apply_window_icon_from_ico(hwnd: isize, ico: &[u8]) -> Result<(), String> {
    let small = create_icon_from_ico(ico, 32)?;
    let big = create_icon_from_ico(ico, 256)?;
    let result = (|| {
        send_set_icon(hwnd, ICON_SMALL, small, "SMALL")?;
        send_set_icon(hwnd, ICON_BIG, big, "BIG")?;
        Ok(())
    })();
    if result.is_err() {
        // При отказе доставки окну мы владельцы — не течём.
        unsafe {
            DestroyIcon(small);
            DestroyIcon(big);
        }
    } else {
        log::info!("[APP_ICON] WM_SETICON SMALL+BIG (пресет) доставлены окну {hwnd:#x}");
    }
    result
}

/// Выбор кадра из `.ico` под нужный размер: минимальный кадр, чья сторона >=
/// желаемой, иначе самый крупный из имеющихся. Возвращает (offset, len) данных
/// кадра.
pub fn select_ico_frame(ico: &[u8], desired: u16) -> Result<(usize, usize), String> {
    let count = crate::validate_ico_header(ico)?;
    let mut best: Option<(u16, usize, usize)> = None; // (side, offset, len)
    for i in 0..count as usize {
        let base = 6 + i * 16;
        let w = if ico[base] == 0 { 256u16 } else { ico[base] as u16 };
        let h = if ico[base + 1] == 0 { 256u16 } else { ico[base + 1] as u16 };
        let side = w.max(h);
        let size = u32::from_le_bytes([ico[base + 8], ico[base + 9], ico[base + 10], ico[base + 11]])
            as usize;
        let offset = u32::from_le_bytes([
            ico[base + 12],
            ico[base + 13],
            ico[base + 14],
            ico[base + 15],
        ]) as usize;
        best = match best {
            None => Some((side, offset, size)),
            Some((cur, co, cl)) => {
                let better = match (cur >= desired, side >= desired) {
                    (false, true) => true,
                    (true, true) => side < cur,
                    (true, false) => false,
                    (false, false) => side > cur,
                };
                if better {
                    Some((side, offset, size))
                } else {
                    Some((cur, co, cl))
                }
            }
        };
    }
    let (_, offset, size) = best.ok_or_else(|| "app-icon-core: .ico без кадров".to_string())?;
    Ok((offset, size))
}

#[cfg(windows)]
fn create_icon_from_ico(ico: &[u8], desired: u16) -> Result<HICON, String> {
    let (offset, size) = select_ico_frame(ico, desired)?;
    // SAFETY: offset+size проверены validate_ico_header и select_ico_frame.
    let hicon = unsafe {
        CreateIconFromResourceEx(
            ico.as_ptr().add(offset),
            size as u32,
            1, // fIcon = TRUE
            0x0003_0000,
            desired as i32,
            desired as i32,
            LR_DEFAULTCOLOR,
        )
    };
    if hicon.is_null() {
        return Err(format!(
            "app-icon-core: CreateIconFromResourceEx {desired}x{desired} вернул NULL (кадр .ico невалиден?)"
        ));
    }
    Ok(hicon)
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
    use super::select_ico_frame;

    fn ico(frames: &[(u8, u8, usize)]) -> Vec<u8> {
        let n = frames.len() as u16;
        let mut v = vec![0, 0, 1, 0];
        v.extend_from_slice(&n.to_le_bytes());
        let mut payload_offset = 6 + 16 * frames.len();
        let mut payload = Vec::new();
        for (w, h, size) in frames {
            v.extend_from_slice(&[*w, *h, 0, 0, 1, 0, 32, 0]);
            v.extend_from_slice(&(*size as u32).to_le_bytes());
            v.extend_from_slice(&(payload_offset as u32).to_le_bytes());
            payload.extend(std::iter::repeat(0xCDu8).take(*size));
            payload_offset += *size;
        }
        v.extend_from_slice(&payload);
        v
    }

    #[test]
    fn picks_exact_and_nearest_frames() {
        // 256×256 в ICONDIRENTRY кодируется байтом 0.
        let bytes = ico(&[(16, 16, 10), (32, 32, 20), (0, 0, 30)]);
        let (off32, len32) = select_ico_frame(&bytes, 32).unwrap();
        assert_eq!(len32, 20);
        let (off256, len256) = select_ico_frame(&bytes, 256).unwrap();
        assert_eq!(len256, 30);
        assert_ne!(off32, off256);
    }

    #[test]
    fn picks_largest_when_no_big_enough() {
        let bytes = ico(&[(16, 16, 10), (48, 48, 20)]);
        let (_, len) = select_ico_frame(&bytes, 256).unwrap();
        assert_eq!(len, 20);
    }

    #[test]
    fn zero_byte_means_256() {
        let bytes = ico(&[(0, 0, 40)]);
        let (_, len) = select_ico_frame(&bytes, 256).unwrap();
        assert_eq!(len, 40);
    }

    #[test]
    fn garbage_ico_is_err() {
        assert!(select_ico_frame(b"junk", 32).is_err());
    }
}
