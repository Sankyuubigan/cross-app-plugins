//! Build-time часть контракта иконок: встраивание иконки в exe как
//! ресурс `1 ICON`. Это ЕДИНСТВЕННЫЙ слой, который отвечает за иконку в
//! проводнике, ярлыках и на панели задач у GPUI-хостов.
//!
//! НЕ путать с [`crate::apply_window_icons`] (runtime WM_SETICON) и с
//! [`crate::tray::TrayIconHandle`] (Shell_NotifyIcon) — это разные вещи.
//!
//! Вызов из `build.rs` хоста (одна строка, без локального duplicating):
//!
//! ```no_run
//! fn main() {
//!     if let Err(e) = window_icon_core::embed::embed_exe_icon("assets/icon.ico") {
//!         panic!("не удалось вшить иконку exe: {e}");
//!     }
//! }
//! ```
//!
//! Функция сама проверяет target OS: на Linux/macOS это no-op. `rc.exe` из
//! Windows SDK нужен только при реальной кросс-компиляции под Windows.

/// Вшить `.ico` в текущий exe как ресурс `1 ICON` (иконка панели задач/проводника).
///
/// `icon_path` — путь к `.ico` ОТНОСИТЕЛЬНО `CARGO_MANIFEST_DIR` хоста (там же,
/// где лежит build.rs). Для GPUI достаточно одного ресурса ID 1: движок грузит
/// его через `MAKEINTRESOURCE(1)`.
///
/// Возвращает `Err` с указанием `rc.exe`, если встраивание не удалось.
/// На не-Windows target — `Ok(())` без вызова外部 утилит.
pub fn embed_exe_icon(icon_path: &str) -> Result<(), String> {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        log::info!(
            "[WINDOW_ICON] target OS={target_os:?} — build-time иконка не встраивается"
        );
        return Ok(());
    }

    #[cfg(not(feature = "embed"))]
    {
        // Это ветка для хостов, которые случайно вызвали функцию без фичи.
        let _ = icon_path;
        Err("window-icon-core: фича `embed` не включена — добавьте `features = [\"embed\"]` в build-dependencies".into())
    }

    #[cfg(feature = "embed")]
    {
        use std::path::Path;
        if !Path::new(icon_path).is_file() {
            return Err(format!(
                "window-icon-core: файл иконки не найден: {icon_path} (путь относительно CARGO_MANIFEST_DIR)"
            ));
        }
        let mut res = winresource::WindowsResource::new();
        res.set_icon(icon_path);
        res.compile().map_err(|e| {
            format!(
                "window-icon-core: не удалось вшить {icon_path} как ресурс 1 ICON (нужен rc.exe из Windows SDK): {e}"
            )
        })?;
        log::info!("[WINDOW_ICON] ресурс 1 ICON вшит из {icon_path}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::embed_exe_icon;

    // Проверяем ТОЛЬКО чистую логику; реальный rc.exe в юнит-тестах не зовём.
    #[test]
    fn non_windows_target_is_noop() {
        // CARGO_CFG_TARGET_OS в тестах обычно не задан — функция вернёт Ok(()).
        // Если тест гоняют на Windows под cargo, переменная тоже не установлена.
        if std::env::var_os("CARGO_CFG_TARGET_OS").is_none() {
            assert!(embed_exe_icon("assets/icon.ico").is_ok());
        }
    }
}
