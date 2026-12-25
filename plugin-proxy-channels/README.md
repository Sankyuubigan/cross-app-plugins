# plugin-proxy-channels

Общий владелец каналов для ProxyHydra (admin) и King Orch (medium IL):

- `crates/core` — чистый Rust (без Tauri): реестр каналов v2, порт-карта,
  `combo` SOCKS5 (sync), подписки (XHTTP, `firefox→chrome` для Reality),
  миграция данных из `%LOCALAPPDATA%\DPI_GUI\proxy`, CSPRNG-токен, DTO/клиент.
- `crates/daemon` — `proxy-channels-daemon.exe` (Windows, non-elevated):
  `json-store` в `%LOCALAPPDATA%\proxy-channels\`, `control.token` + проверка
  `Host`/`Origin` на всех `/api/*`, `/api/endpoints` для `channel-exclude.txt`,
  `/dashboard`, запуск combo, mihomo-инстансы, psiphon/aether, AWG, warpscout,
  stability/node_stability/paid_countries, guards, `/api/drain`,
  `/api/settings` (auto-update + `.bak` rollback).
- `src` — тонкий Tauri-фасад (`plugin-proxy-channels`), Config терпит `null`;
  desktop запускает/находит демон (de-elevation через `explorer.exe` при
  elevated хосте); Android — in-process proxy-only ядро (mihomo через JNI,
  `ChannelsForegroundService`) и `mobile_gateway_session` для хоста-шлюза.
- `android` — Kotlin/AIDL/VpnService библиотека (см. `android/README.md`):
  native `.so` (mihomo/hev/byedpi) + JNI собраны для arm64-v8a и упакованы
  в `jniLibs`.
- `api-iife.js` — минимальный Web Component `<proxy-channels-panel>`.

## Подключение
```toml
plugin-proxy-channels = { path = "../../cross-app-plugins/plugin-proxy-channels" }
```
```rust
tauri::Builder::default().plugin(plugin_proxy_channels::init())
```
В `capabilities/default.json` добавить `"proxy-channels:default"`, при
необходимости в `tauri.conf.json`: `plugins.proxy-channels` (`daemonPath`,
`dataDir`, `port`, `startOnLaunch`).

## Безопасность
Токен и личные данные никогда не логируются; `/api/*` без Bearer → 401,
чужой `Host`/`Origin` → 403. Демон слушает только `127.0.0.1`.
