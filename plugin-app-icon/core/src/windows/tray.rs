//! Иконка ТРЕЯ — отдельный слой, НЕ панель задач.
//!
//! ⚠️ Это НЕ замена `apply_window_icons`/`apply_window_icon_from_ico` и НЕ
//! замена `embed::embed_exe_icon`. Трей — другой Win32-объект: иконка живёт в
//! `NOTIFYICONDATAW` и ставится через `Shell_NotifyIconW`, а не через
//! WM_SETICON окна.
//!
//! Здесь только корректный HICON и его время жизни. Сам цикл трея (меню, клики,
//! message loop, `Shell_NotifyIconW`) остаётся ответственностью хоста.

#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon;

/// Владеемый HICON для трея. Уничтожается в `Drop` (нет утечки).
/// Передавать в `NOTIFYICONDATAW::hIcon` через [`TrayIconHandle::as_raw`].
pub struct TrayIconHandle {
    hicon: isize,
}

impl TrayIconHandle {
    /// Извлечь иконку нужного размера из ресурсов текущего exe.
    /// Рекомендуемые размеры: 16×16 (system tray), 32×32 (Scaling).
    pub fn from_exe(size: i32) -> Result<Self, String> {
        #[cfg(windows)]
        {
            if size <= 0 {
                return Err("app-icon-core: размер иконки трея должен быть > 0".into());
            }
            let exe = std::env::current_exe()
                .map_err(|e| format!("current_exe не удался: {e}"))?
                .display()
                .to_string();
            let exe_w = crate::to_wide(&exe);
            let hicon = crate::windows::window::extract_icon(&exe_w, size)?;
            log::info!("[APP_ICON] HICON для ТРЕЯ {size}x{size} извлечён из exe: {hicon:p}");
            Ok(Self {
                hicon: hicon as isize,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = size;
            Err("app-icon-core: иконка трея доступна только на Windows".into())
        }
    }

    /// Сырой HICON (`isize`) для `NOTIFYICONDATAW.hIcon`.
    pub fn as_raw(&self) -> isize {
        self.hicon
    }
}

impl Drop for TrayIconHandle {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.hicon != 0 {
            // SAFETY: hicon получен через PrivateExtractIconsW и более никуда
            // не передаётся; DestroyIcon владеет им один раз в Drop.
            unsafe { DestroyIcon(self.hicon as _) };
            self.hicon = 0;
        }
    }
}

// HICON — thread-affine дескриптор GDI; Send не реализуем намеренно.

#[cfg(test)]
mod tests {
    use super::TrayIconHandle;

    #[test]
    fn invalid_size_rejected() {
        assert!(TrayIconHandle::from_exe(0).is_err());
    }
}
