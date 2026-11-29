# window-icon-core — SSOT иконок Windows для всех хостов

Три разных слоя. Путаница между ними — причина «иконка только с 7 попытки».

| Слой | API | Что делает | НЕ делает |
|---|---|---|---|
| **Иконка exe / панели задач / проводника** | `embed::embed_exe_icon("assets/icon.ico")` в `build.rs` | вшивает ресурс `1 ICON` в exe (`rc.exe` из Windows SDK) | не трогает окно в рантайме |
| **Иконка окна / кнопки панели задач** | `apply_window_icons(hwnd)` из колбэка создания окна | `WM_SETICON` SMALL+BIG из ресурсов exe | не создаёт ресурс в exe |
| **Иконка трея** | `tray::TrayIconHandle::from_exe(16)` | владеемый HICON для `Shell_NotifyIconW` | **НЕ** иконка панели задач |

## Подключение (одна строка на слой)

**build.rs GPUI/Tauri-хоста:**
```rust
fn main() {
    if let Err(e) = window_icon_core::embed::embed_exe_icon("assets/icon.ico") {
        panic!("не удалось вшить иконку exe: {e}");
    }
}
```
`Cargo.toml`: `window-icon-core = { path = ".../plugin-tauri-window-icon/core", features = ["embed"] }`
в секции `[build-dependencies]`.

**Готовые фасады:**
- GPUI: `my_gpui_kit::window_icon::install(&window)` (фича `window-icon`).
- Tauri: `plugin_tauri_window_icon::init()` — через `on_window_ready`, до показа окна.

**Трей:** `TrayIconHandle::as_raw()` отдать в `NOTIFYICONDATAW.hIcon` вашего
`Shell_NotifyIconW`/`tray-icon`; сам message loop остаётся в хосте.

## Ошибки и деградация
- `embed_exe_icon` на не-Windows — `Ok(())` без вызова `rc.exe`.
- `apply_window_icons` на не-Windows — `Ok(())` (иконку задаёт среда).
- `TrayIconHandle::from_exe` на не-Windows — `Err` (честно).
- Nil/hung hwnd — `Err` из `SendMessageTimeoutW`, хост обязан логировать, не падать.

## Тесты
`cargo test -p window-icon-core --features embed` — 4 unit + 1 doc-test.
живые win32-вызовы требуют реального окна/exe и будут покрыты проверкой GUI хоста.
