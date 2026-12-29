# plugin-app-icon

🎨 **Выбор иконки приложения из пресетов хоста** — Windows (окно, панель задач,
ярлыки `.lnk`) + Android (переключение `activity-alias` лаунчера).

Ядро без Tauri — `core/` (крейт `app-icon-core`): модель отчётов/статусов,
валидация `.ico` (ICONDIR), build-time встраивание `1 ICON` в exe (`embed`),
`WM_SETICON`-фикс окна/таскбара (`windows/window.rs`), трей-хэндл
(`windows/tray.rs`), патч ярлыков `.lnk` через `IShellLinkW` (`windows/shortcuts.rs`,
фича `shortcuts`): 6 каталогов (Programs/CommonPrograms/Desktop/PublicDesktop/
Startup/CommonStartup), рекурсия ≤3, без symlink/junction, идемпотентно.

Фасад `plugin-app-icon` (Tauri v2):

- `init(AppIconConfig)` — плагин `"app-icon"`: setup (валидация каталога,
  путь `<app_data_dir>/app_icon.json`), `on_window_ready` (иконка окна),
  фоновый патч ярлыков (Windows), реконсиляция alias на старте (Android).
- Команды: `app_icon_list` → `{ presets, platform, supported, notes }`,
  `app_icon_get` → `ApplyReport`, `app_icon_set { id }` → `ApplyReport`
  + событие `app-icon:changed` (при фактическом изменении).
- `init_window_icon_only()` — совместимость с прежним `plugin-tauri-window-icon`
  (Builder `"window-icon"`, только фикс иконки окна из ресурсов exe).
- `api-iife.js` — vanilla-канал (`window.__appIcon.list()/get()/set(id)`),
  встраивается через `global_api_script_path`.
- `android/` — Kotlin-хелпер `org.appicon.AppIconHelper` (`getEnabledAlias`,
  `switchTo`: enable нового alias → disable остальных, `DONT_KILL_APP`),
  пустой манифест библиотеки, `consumer-rules.pro` (keep для R8).

## Что задаёт хост

Каталог пресетов — в хосте (`AppIconConfig`): `id`, `label`, `is_default`,
`ico_bytes` (Windows), `preview_src` (data-URL для UI), `shortcut_ico_rel`
(.ico в ресурсах установки для патча ярлыков), `android_alias` (`.AppIcon<Id>`).
На Android SSOT активного пресета — состояние PackageManager; после релиза
имена alias'ов заморожены. Иконка exe в Проводнике не меняется, pinned taskbar
не трогается (честный статус `PinnedTaskbarManual`).

## Подключение

```toml
# Cargo.toml хоста
plugin-app-icon = { path = "../cross-app-plugins/plugin-app-icon" }
```

```rust
tauri::Builder::default().plugin(plugin_app_icon::init(app_icon::config()))
```

В `capabilities/*.json` добавить `"app-icon:default"`. На Android у
`.MainActivity` не должно быть MAIN/LAUNCHER-фильтра — лаунчер-точки даёт
`<activity-alias>` на каждый пресет (см. `permissions/` + `android/`).

## Зависимости

`tauri`, `serde`, `serde_json`, `log`, `json-store`, `app-icon-core`;
на Android — `jni` + `ndk-context`. `build.rs` — `tauri_plugin::Builder`
с `COMMANDS` + `global_api_script_path` + `android_path`.
