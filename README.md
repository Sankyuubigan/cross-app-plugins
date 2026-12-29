# cross-app-plugins

Репозиторий переиспользуемых **плагинов и модулей** для хост-приложений (Tauri, GPUI и др.): Rust-крейт с ядром без привязки к фронтенду + UI-носители хостов (Web Component для Tauri-хостов, карточка `gpui-kit` для GPUI).
Один плагин = один workspace-member = один модуль «улучшил раз — обновилось везде».

## ⚖️ Нейтральность репозитория (главное правило)

Этот репозиторий — набор компонентов для **любых** хост-проектов. Ни один компонент
здесь не принадлежит продукту-потребителю и не знает о его существовании.

- **Запрещено** в названиях крейтов/плагинов, коде, комментариях и доках: имена
  продуктов-потребителей, их пути, env-переменные, конфиги и бизнес-привязки.
- **Имена — по capability, не по потребителю**: что делает (`web-tools`, `downloader`),
  а не кто использует.
- **Привязку к продукту делает сам продукт** — в СВОЁМ репозитории, тонким адаптером
  над generic-ядром (path-зависимость + обёртка).
- **Исторические нарушения кода/имён — исправлены 09.11.26** (верифицировано компилятором
  обоих репозиториев): крейты `ko-{code,excel,diag}-tools`/`ko-json-store` →
  `code-tools`/`excel-tools`/`diag-tools`/`json-store`; env `KING_ORCH_DATA_ROOT` →
  `JSON_STORE_DATA_ROOT` (json-store); env websearch `KING_ORCH_BINS_DIR` → цепочка
  `AGENT_TOOLS_DATA_DIR` → `%APPDATA%\agent-tools` → tmpdir; temp-префиксы
  `king_orch_dl_`/`king_orch_chrome_dl_` → `dl_`/`chrome_dl_` (downloader); env
  `KING_ORCH_SYSTEM1_THREADS`/`KING_ORCH_DATA_DIR` → `SYSTEM1_THREADS`/`SYSTEM1_DATA_DIR`
  (system1); док-упоминания в тронутых файлах нейтрализованы. **Новые имена — только
  нейтральные.** Остаток — функциональные привязки (константы API типа `com.example`
  идентификаторов/каталогов данных хоста, bench-пути тестов) — это дизайн API, не проза;
  вынос в параметры — отдельное решение.

## Плагины и модули

| Плагин / модуль | Идентификатор | Назначение | Web Component |
|-----------------|---------------|------------|---------------|
| `plugin-log-collector` | `logs` | Единый `log::Log`: файл лога + `test/last_logs.txt` + UI-вкладка + опц. аналитика | `<logs-panel>` |
| `plugin-about-updates` | `about-updates` | Версия, проверка обновлений, история релизов GitHub, откат | `<about-updates-panel>` |
| `plugin-app-icon` | `app-icon` | Выбор иконки приложения из пресетов хоста: Windows — `WM_SETICON` (окно/панель задач) байтами `.ico` + патч ярлыков `.lnk` (`IShellLinkW`), Android — переключение `activity-alias` через JNI (`org.appicon.AppIconHelper`). Ядро `app-icon-core` (без Tauri), команды `app_icon_list/get/set` + событие `app-icon:changed`. Таури-фасад (GPUI-ядро `app-icon-core` переиспользуемо) | — |
| `plugin-tauri-window-icon` | `window-icon` | **DEPRECATED (28.12.26)** — поглощён `plugin-app-icon`: `init()` = `plugin_app_icon::init_window_icon_only()` (прежний фикс `ICON_BIG` из ресурсов exe), `window-icon-core` = реэкспорт `app-icon-core`; шимы для потребителей (king_orch_3, gpui-kit, fleet-ui, quant-bot) до миграции | — |
| `plugin-speech-gen-engine` | `speech` | TTS/STT на движке CrispASR (CosyVoice3 + Parakeet): prebuilt `crispasr.exe`, модели, клонирование голосов, синтез и распознавание | да |
| `plugin-llama-engine` | `llama-engine` | Движок llama.cpp: установка/обновление `llama-server.exe`, каталог GGUF, выбор модели, параметры сэмплинга, предупреждения о VRAM | да |
| `plugin-media-gen-engine` | `image-engine` | Движок stable-diffusion.cpp: установка/обновление `sd-server.exe`, наборы моделей изображений, VRAM-preflight, генерация/редактирование по HTTP | да |
| `plugin-audio-gen-engine` | `audio-gen` | Локальная генерация SFX и музыки через audio.cpp (SA3 / MOSS / ACE-Step) | да |
| `plugin-mesh-engine` | `mesh-engine` | Локальная 3D-генерация «изображение → текстурированная GLB-модель» через trellis.cpp (TRELLIS.2 / Pixal3D) | да |
| `plugin-anim-engine` | `anim-engine` | Ядро генерации анимаций (kimodo.cpp, SOMA30): конфиг, preflight, staging в рабочей папке, пул процессов. Стадия core-only (§0.1 п.7): фасад появится с первым GUI-хостом; тонкий CLI — `agent-tools anim` | — |
| `plugin-downloader` | `downloader` | Единый движок скачивания файлов (reqwest multi-chunk + curl + process-fallback) с событиями прогресса/скорости/ETA | да |
| `plugin-ytdlp-wrapper` | `ytdlp` | Движок yt-dlp: установка/обновление бинарника, скачивание видео YouTube с прогрессом | да |
| `plugin-ffmpeg-wrapper` | `ffmpeg` | Движок FFmpeg: автоскачивание официальной сборки, запуск `ffmpeg`/`ffprobe` подпроцессом (без shell) | — |
| `plugin-cloud-routers` | `cloud-routers` | Локальный OpenAI-совместимый LLM-шлюз: portable `node.exe` + npm-tgz, ленивый старт фонового процесса, комбо-модели, веб-дашборд | да |
| `tauri-plugin-system1` | `system1` | Рантайм быстрых решений System-1: жизненный цикл ONNX-сессии, провижининг моделей, типизированный инференс с permutation averaging | да |
| `json-store` | — | Атомарные записи JSON (tmp → sync → rename) + `update_json` под sidecar-блокировкой | — |
| `platform-contract` | — | L1-контракт платформенного слоя: `Capability` / `ReasonCode` / `MemoryBudget` / `PathLayout`, без тяжёлых зависимостей | — |
| `process-guard` | — | Общий жизненный цикл дочерних процессов движков: PID-реестр, kill-tree, Windows kill-job | — |
| `profile-transfer-core` | — | L1-ядро переноса профиля ПК↔Android: Argon2id + ChaCha20Poly1305, одноразовая выдача по QR/LAN | — |
| `updater-cli` | — | Тонкий CLI-сайдкар обновлений (`--check` / `--apply`) поверх about-updates-core для не-Tauri хостов | — |
| `gpui-kit` | — | SSOT GPUI-UI владельца: 4-слойная тема, `AppShell`, `AppCard`, доменные панели. Отдельный workspace (свой `Cargo.lock`), не член корневого | — |
| `tools/agent-tools` | — | Rust CLI/MCP-набор для ИИ-агентов кодеров: `codemap`, `code`, `consult`, `websearch`, `vision`, `anim`, `pack`, `tokens` | — |
| `tools/code-tools` | — | SSOT-ядро кодо-тулов: чтение/запись/правка файлов, `grep`/`glob`, `bash`/`run_tests` | — |

`rust-build-toolkit/` — отдельный Node-CLI пакет для сборки/препа/релиза хост-проектов
(не плагин; дока — `rust-build-toolkit/docs/README.md`).

Тул-семейство (не плагины) живёт в папке **`tools/`**:

- `tools/agent-tools/` — отдельный **Rust-CLI** набор тулов для ИИ-агентов кодеров
  (не плагин, без GUI): агент вызывает инструмент сам, чтобы эскалировать задачу к
  более сильной модели через локальный шлюз 9Router, с жёстким лимитом вызовов и
  принудительной остановкой агента кодом возврата. Инструменты добавляются как
  новые модули `src/tools/*`. Дока — [`tools/agent-tools/README.md`](tools/agent-tools/README.md).
- `tools/code-tools/` — **ядро кодо-тулов агента (SSOT)**: файловые, поисковые и
  shell-тулы (плюс нечёткое сопоставление при правке и чистка вывода тестов).
  Реализация существует ровно один раз — здесь; Хост-приложение оборачивает её в
  тонкие адаптеры, а `agent-tools` отдаёт её как CLI/MCP-инструмент `code`.
  Тяжёлые AST-парсеры в ядро НЕ входят — они живут только в `tools/agent-tools`.
  Дока — [`tools/code-tools/README.md`](tools/code-tools/README.md).

## Стандарт

Полный инженерный референс (структура плагина, permissions, оба JS-канала, интеграция,
чек-лист, подводные камни) — **см. [`PLUGIN_STANDARD.md`](PLUGIN_STANDARD.md)**.

## Ключевые правила (SSOT)

1. **Один источник JS-кода плагина — `guest-js/`.** Правки руками — только там.
2. **Два производных артефакта** (коммитятся, руками НЕ правятся, генерируются сборкой):
   - `dist-js/` — npm-канал для хостов с бандлером (`npm run build`, tsc);
   - `api-iife.js` — vanilla-канал для хостов без npm/бандлера (`npm run build:global`, esbuild),
     вшивается в бинарник хоста через `global_api_script_path` в `build.rs` + `withGlobalTauri`.
3. **Изменил плагин → пересобрал артефакты → пересобрал хост.** Анти-дрейф: никогда не править
   артефакты руками и не копировать их в хост.
4. Код плагинов **можно менять при жёсткой необходимости** (баг, новая фича, адаптация под хост) —
   но только **внутри плагина**, не форк-копией в хосте.
5. Команды: `COMMANDS` (build.rs) = имя функции = `allow-*` = работы в `[default]` — одно место
   правки на 3 места.
6. **Нейтральность репо: ни имени, ни путей, ни env продуктов-потребителей** (раздел
   «⚖️ Нейтральность репозитория» выше). Имя крейта — по capability.

## Сборка артефактов плагина

В папке конкретного плагина (пример `plugin-log-collector`):

```bash
npm install              # один раз (devDeps: typescript, esbuild)
npm run build            # → dist-js/  (npm-канал)
npm run build:global     # → api-iife.js (vanilla-канал)
```

Затем закоммитить оба артефакта. Cargo-сборка хоста не требует node — она берёт уже закоммиченный
JS из корня плагина.

## Быстрый старт подключения плагина к хосту

```toml
# src-tauri/Cargo.toml
[dependencies]
plugin-log-collector = { path = "../../cross-app-plugins/plugin-log-collector" }
```

```json
// src-tauri/tauri.conf.json
{ "app": { "withGlobalTauri": true }, "plugins": { "logs": { "log_file_name": "app.log", "last_logs": true } } }
```

```json
// src-tauri/capabilities/default.json
{ "permissions": ["core:default", "logs:default"] }
```

```html
<!-- vanilla-хост: ui/index.html -->
<logs-panel></logs-panel>
```

или npm-хост: `import "@my-tauri-plugins/plugin-logs";`

Подробно: [PLUGIN_STANDARD.md](PLUGIN_STANDARD.md).