# browser-tools (L1 — SSOT-ядро, Tauri-free)

**Назначение:** Браузерные тулы поверх Chrome, запущенного как отдельный процесс, с управлением по CDP (WebSocket): получить содержимое страницы с исполнением JavaScript (`BrowserFetch`, режимы auto/fast/render/pdf), поиск через поисковики с рендером выдачи (`BrowserSearch`), управление браузерными профилями (`BrowserSession`), скачивание файла через headless Chrome (`BrowserDownload`). Порт Deno MCP-сервера `archive/mcp_servers/browser.ts` по контракту модели (имена тулов, описания, inputSchema, формат вывода); вместо Deno + puppeteer-core/jsdom (npm в рантайме) — внешний `chrome.exe` и CDP из Rust.

**Кто использует:**
- L3 host-адаптер `D:\Projects\king_orch_3\src-tauri\src\infra\tools\browser.rs` — 4 тонких `impl Tool` (`browser.rs:54-189`), сборка `BrowserConfig` из `ctx.bins_dir` + авто-докачка Chrome через `infra::bin_downloader::ensure_chrome_bin` (`browser.rs:31-45`), `browser_tool_schemas` (`browser.rs:192`), `execute_browser_tool` (`browser.rs:216`), `map_browser_error` (`browser.rs:47`).
- Дверь слоя `D:\Projects\king_orch_3\src-tauri\src\infra\mod.rs:122` — **desktop-only** (`#[cfg(not(mobile))]`); мобильные честные заглушки `mod.rs:171-186` (схем нет, `is_browser_tool → false`, `execute → None`).
- L3-диспетчер графа `D:\Projects\king_orch_3\src-tauri\src\domain\orchestrator\dispatch.rs:1485` (ветка `is_browser_tool`, grant `meta == "browser"` — `dispatch.rs:1493`); инъекция схем — `domain/orchestrator/mod.rs:324`, `:1292`.
- Агент `agents/research/backend/web_researcher.md` (единственный потребитель браузерных тулов).
- Крейт переиспользует SSRF-гард `fetch-tools::ssrf` (`src/lib.rs:103`) и HTTP-слой `web-tools`.

**Публичный API:**
- `BrowserConfig { chrome_exe, profiles_dir, pdf_dir }` (`lib.rs:32`); `BrowserError { Input(String), Runtime(String) }` + `message()` (`lib.rs:41`).
- `truncate(text, max_chars)` с подсказкой об обрезке (`lib.rs:65`); `is_challenge_page(html)` (`lib.rs:80`); `assert_public_url(raw_url, allow_private)` (`lib.rs:92`).
- `cdp::UA` (`cdp.rs:18`); `ChromeProcess::launch(chrome_exe, user_data_dir, extra_args)` + `Drop` (`cdp.rs:32,96`); `Cdp::connect` / `Cdp::call` (`cdp.rs:110,124`).
- `cdp::{new_page, close_target, navigate_and_wait, page_html, evaluate, print_pdf, set_download_behavior, read_lines}` (`cdp.rs:174,194,199,245,263,288,309,323`).
- `tools::{browser_fetch, browser_search, browser_session, browser_download}` (`tools.rs:196,342,453,527`) + `NAME_FETCH/SEARCH/SESSION/DOWNLOAD` (`tools.rs:13-16`).
- `markdown::{html_to_markdown, html_to_text}` (`markdown.rs:33,152`).

**Модули:**

| Файл | Ответственность |
|------|-----------------|
| `src/lib.rs` | `BrowserConfig`, `BrowserError`, `truncate`, детект защитных страниц, `assert_public_url` |
| `src/cdp.rs` | Chrome как процесс (`ChromeProcess`) + минимальный CDP-клиент по WebSocket (`Cdp`) + обёртки команд |
| `src/tools.rs` | Обработчики 4 тулов: быстрый HTTP-путь, рендер, выбор движка/селектора поиска + JS-разбор выдачи, сессии, скачивание |
| `src/markdown.rs` | HTML → markdown через `scraper` (порт `htmlToMarkdown`/`elementToText`) |

**Контракты и инварианты:**
- Ошибки: `BrowserError::Input` → `ToolError::Usage`, `Runtime` → `Io` (`browser.rs:47`).
- Chrome стартует на вызов (`launch_for`, `tools.rs:89`) и гасится в `Drop` (`cdp.rs:96`) — зависших процессов не остаётся; профиль персистентен на диске (`profiles_dir/<session>`).
- `assert_public_url`: только http/https, при `allow_private=false` — через `fetch_tools::ssrf::assert_public_url` (DNS-резолв + приватные диапазоны), `allow_private=true` снимает проверку (`lib.rs:92-110`).
- `is_challenge_page` — детект Cloudflare/Anubis/капчи по маркерам, регистронезависимо, по первым 200 000 символам (`lib.rs:80-89`).
- CDP-клиент последовательный: один WebSocket, ответы сопоставляются по `id`, события пропускаются (`cdp.rs:124-170`); чтение ограничено таймаутом сокета 120 с (`cdp.rs:114`) и дедлайном 180 с на команду (`cdp.rs:140`).
- `BrowserFetch` auto: сначала быстрый HTTP-fetch, при Cloudflare/Anubis/ошибке — рендер в Chrome (`tools.rs:220-227`); режимы fast/render/pdf; неизвестный режим трактуется как auto (`tools.rs:215`, тест `tools.rs:706`).
- Выдача markdown; контейнер `article`→`main`→`[role=main]`→`body` (`markdown.rs:37-41`); заголовок из `<title>`, иначе URL.

**Зависимости:** `serde`, `serde_json` (workspace); `web-tools` (path `../web-tools`, HTTP «быстрый путь»); `fetch-tools` (path `../fetch-tools`, SSRF-гард + HTML-утилиты); `tungstenite` (workspace, CDP WebSocket без TLS); `base64 = "0.22"` (PDF от CDP — base64); `scraper = "0.24"` (DOM-разбор); `url = "2"`; `regex = "1"`; `log` (workspace). Есть **сеть** (HTTP + CDP WebSocket), **процессы** (спавн `chrome.exe`), **диск** (профили `profiles_dir`, PDF `pdf_dir`, файлы скачивания).

**Тесты:** 25 unit-тестов (1 `#[ignore]` — живой рендер example.com через настоящий Chrome). Покрывают: валидацию аргументов и движков, SSRF-отказ, экранирование JS-селектора, разворот Google-редиректа, DOM→markdown, честность ответов. Запуск:
```bash
test-plugin.bat browser-tools                                     # unit-тесты
set BROWSER_TOOLS_CHROME=<path>\chrome.exe
test-plugin.bat browser-tools --lib -- --ignored --test-threads=1 # живой Chrome
```

**Границы (что крейт НЕ делает):**
- Не бандлит и не скачивает Chrome — путь к `chrome.exe` задаёт потребитель (`BrowserConfig.chrome_exe`); докачка — забота хоста.
- Не знает про Tauri, графы, агентов, права — регистрация/диспетчеризация в host-адаптере L3.
- Не держит браузер между вызовами (в отличие от TS puppeteer) — куки персистентны через профиль на диске, скорость старта не сохраняется.
- Не является универсальным CDP-клиентом — реализован минимум команд под 4 тула.

**Места для ревьюера:**
- **`BrowserDownload` без SSRF- и scheme-проверки.** `browser_download` (`tools.rs:527`) проверяет только непустые `url`/`outputPath` и сразу спавнит Chrome `--no-sandbox` (`tools.rs:555`) с навигацией по `url` — `assert_public_url` здесь не вызывается (в отличие от `browser_fetch`, `tools.rs:202`). Приватный/локальный адрес и не-http схемы не отсекаются.
- **Редиректы вне SSRF-проверки.** Быстрый путь `try_fast_fetch` (`tools.rs:44-59`) строит `RequestOpts` **без** `check_url` — reqwest следует до 5 редиректов (`web-tools/src/http.rs:269`) без повторной проверки; валидируется только исходный URL (`tools.rs:202`). Так же в render/pdf: Chrome сам следует редиректам (`render_html`, `tools.rs:94`). Контраст: `fetch-tools` ставит `check_url` на каждом хопе (`fetch-tools/src/docs.rs:38`).
- **`percent_decode` искажает не-ASCII.** Побайтово собранные байты ≥0x80 пушатся как `byte as char` (`tools.rs:329`) и затем прогоняются через `from_utf8_lossy` (`tools.rs:338`) — каждый байт уже перекодирован в 2-байтовый UTF-8, поэтому не-ASCII percent-последовательности (напр. `%D0%BF`) дают мусор («Ð¿» вместо «п»). Затрагивает разворот Google `/url?q=…` (`clean_search_url`, `tools.rs:304`); тест покрывает только ASCII (`tools.rs:667`).
- **Глобальный рантайм + блокирующие вызовы.** Быстрый HTTP-путь идёт через `web_tools::search::runtime().block_on(...)` (`tools.rs:58`) — процесс-глобальный tokio-рантайм (`web-tools/src/search.rs:54`); синхронный `Tool::execute` хоста предполагает вызов вне worker-потока. Дополнительно синхронные `std::thread::sleep` в путях (`tools.rs:383,385,570,580`, `cdp.rs:83,237,240`) — корректно для sync-API, но занимают поток (опрос скачивания до 300 с по умолчанию, `tools.rs:536,567`).
- **`expect` в прод-пути — только на константных регулярках.** `markdown.rs:68,69` (`normalize`); образцы неизменны. Паник от ввода не найдено.
- **Дублирование поисковых движков.** `engine_url` (`tools.rs:233-254`) хардкодит URL и CSS-селекторы поисковиков (startpage/google/bing/duckduckgo), а `web-tools` имеет собственный SSOT-набор движков (`web-tools/src/engines/*`) — два независимых описания одних сервисов; селекторы в `tools.rs` ломаются при смене разметки выдачи без сигнала из ядра.
- **Потенциальная коллизия имени PDF.** `render_to_pdf` (`tools.rs:178-182`) формирует имя как `slug-<ms>.pdf` по миллисекундам — два PDF за один тик времени теоретически перезапишут друг друга.
