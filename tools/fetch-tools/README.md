# fetch-tools (L1 — SSOT-ядро, Tauri-free)

**Назначение:** Чтение веб-страниц: скачивание страницы по URL с извлечением читаемого текста (`WebFetch`), батч до 5 URL (`WebFetchBatch`), полный текст статей с конкретных сайтов — CSDN / Juejin / linux.do (`FetchArticle`), README GitHub-репозитория через `raw.githubusercontent` (`FetchGithubReadme`). Порт Deno MCP-сервера `archive/mcp_servers/docs_fetcher.ts` 1-в-1 по контракту модели; меняется только исполнение — из процесса потребителя, без Deno-рантайма и дочерних процессов (работает и на Android). Содержит SSRF-гард (порт `urlSafety`), проверяющий КАЖДЫЙ хоп редиректа.

**Кто использует:**
- L3 host-адаптер `D:\Projects\king_orch_3\src-tauri\src\infra\tools\fetch.rs` — 4 тонких `impl Tool` (`fetch.rs:27-146`), `fetch_tool_schemas` (`fetch.rs:156`), `execute_fetch_tool` (`fetch.rs:180`), `map_fetch_error` (`fetch.rs:148`).
- Дверь слоя `D:\Projects\king_orch_3\src-tauri\src\infra\mod.rs:118` (реэкспорт, кросс-платформенный — комментарий `mod.rs:116-117`).
- L3-диспетчер графа `D:\Projects\king_orch_3\src-tauri\src\domain\orchestrator\dispatch.rs:1535` (ветка `is_fetch_tool`, grant `meta == "fetch"` — `dispatch.rs:1541`); инъекция схем — `domain/orchestrator/mod.rs:323`, `:1287`, `:3732,3771,3793`.
- Агенты `agents/research/backend/*.md`: `docs_researcher` (`WebFetch`/`WebFetchBatch`/`FetchArticle`), `github_researcher` (`FetchGithubReadme`), `llm_api_researcher`, `quick_finder`, `web_researcher`.
- Крейт `browser-tools` переиспользует его модуль `ssrf` (SSRF-гард без дублирования — `browser-tools/src/lib.rs:103`).
- L4 `domain/agent_tools/` крейт НЕ использует.

**Публичный API:**
- `FetchError { Input(String), Network(String) }` + `message()` (`lib.rs:20`); `clip_chars` (символьная обрезка, `lib.rs:45`); константы `UA_DESKTOP`/`UA_MOBILE`/`TIMEOUT_MS=20000`/`MAX_REDIRECTS=5`/`MAX_BYTES=2MiB` (`lib.rs:49-54`).
- `docs::web_fetch` / `web_fetch_batch` / `fetch_article` / `fetch_github_readme` (`docs.rs:100,114,292,386`) + `NAME_WEB_FETCH/…BATCH/…ARTICLE/…GITHUB_README` (`docs.rs:22-25`).
- `docs::fetch_single_url` / `format_result` / `fetch_csdn_article` / `fetch_juejin_article` / `fetch_linuxdo_article` / `parse_github_repo` (`docs.rs:50,69,171,206,259,362`).
- `html::Extraction { title, text, mode, canonical }` / `extract_main_text` / `block_to_text` / `match_title` / `match_meta_description` / `match_canonical_url` / `strip_noise_tags` / `inner_block` / `looks_like_html` / `has_html_tag` (`html.rs:37,214,144,56,74,93,119,182,266,273`).
- `ssrf::assert_public_url(&str, label)` / `is_private_ipv4` / `is_private_ipv6` / `ipv4_in_cidr` (`ssrf.rs:71,22,39,12`).

**Модули:**

| Файл | Ответственность |
|------|-----------------|
| `src/lib.rs` | `FetchError`, `clip_chars`, UA/лимиты (таймаут, редиректы, байты) |
| `src/docs.rs` | Обработчики 4 тулов; HTTP с `check_url` (SSRF на каждом хопе); доменные парсеры статей; `parse_github_repo` |
| `src/html.rs` | Лёгкая (regex) экстракция текста из HTML: заголовок, meta/canonical, вырезание шумовых тегов, контейнеры/фолбэк |
| `src/ssrf.rs` | SSRF-гард: только публичные http/https, без логина, DNS-резолв, приватные диапазоны IPv4/IPv6 |

**Контракты и инварианты:**
- SSRF на каждом хопе: `fetch_url_safe` ставит `check_url = assert_public_url(u, "URL (хоп N)")` (`docs.rs:38-40`, `:413-415`); хук вызывается до соединения на каждом редиректе (`web-tools/src/http.rs:278-288`).
- `assert_public_url`: только схема `http`/`https`, запрет логина/пароля в URL, запрет `localhost`/`.localhost`, DNS-резолв домена с блокировкой приватных адресов, включая IPv4-mapped/link-local/multicast IPv6 (`ssrf.rs:71-127`).
- Лимиты: таймаут 20 с, до 5 редиректов, ≤2 МиБ ответа (`lib.rs:52-54`); не-HTML ответ отдаётся как есть с обрезкой до 12 000 символов (`docs.rs:55-60`).
- Приоритет контейнеров основного текста: `article` → `main` → `[role=main]` → `.markdown-body`/`.article-content`/… → `body` → metadata-фолбэк (`html.rs:18-27`, `:214-263`); порог 120 символов; metadata-фолбэк честно помечается предупреждением (`docs.rs:81-92`).
- `FetchArticle` валидирует URL по домену для типа: `blog.csdn.net/…/article/details/`, `juejin.cn/post/`, `linux.do/t/…` (`docs.rs:150-164`, `:315-343`).
- `FetchGithubReadme`: 11 вариантов имени README по очереди, `HEAD`-ветка, ретрай только на 404 (`docs.rs:347-435`).
- Класс ошибки разводится по тексту сообщения (`classify`, `docs.rs:444-454`): SSRF/URL-отказы → `Input`, остальное → `Network`.

**Зависимости:** `serde`, `serde_json` (workspace); `web-tools` (path `../web-tools`) — HTTP-слой SSOT с хуком `check_url`; `regex = "1"`; `url = "2"`. Есть **сеть** (HTTP через reqwest в `web-tools`, DNS-резолв в `ssrf.rs`); **нет** диска и процессов. Асинхронности нет — `web_tools::search::runtime().block_on(...)` (`docs.rs:44,418`).

**Тесты:** 31 unit-тест (2 `#[ignore]` — живой WebFetch и живой SSRF-блок). Покрывают: разбор аргументов, доменную валидацию, парсер GitHub-URL (https/ssh), SSRF-диапазоны IPv4/IPv6 (границы `172.16/12`, mapped-адреса), извлечение контейнеров и metadata-фолбэк, честность форматов. Запуск:
```bash
test-plugin.bat fetch-tools                                     # unit-тесты
test-plugin.bat fetch-tools --lib -- --ignored --test-threads=1 # живые (нужна сеть)
```

**Границы (что крейт НЕ делает):**
- Не рендерит JS и не запускает браузер — только HTTP-ответ + regex-экстракция (для JS-страниц есть `browser-tools`).
- Не держит своего HTTP-клиента/кэша/куки-джара — всё через `web-tools`.
- Не пишет на диск и не запускает процессы.
- Не знает про Tauri/графы/агентов — чистые функции `&Value → Result<String, _>`.

**Места для ревьюера:**
- **SSRF TOCTOU (check-then-fetch).** `assert_public_url` резолвит DNS сам (`ssrf.rs:91-93`), а фактический запрос делает reqwest со своим независимым DNS-резолвом (`web-tools/src/http.rs:297`). Между проверкой и соединением домен может перерезолвиться в приватный адрес (DNS rebinding). Схема «проверил — потом запросил» эту щель в принципе не закрывает.
- **Неполный список непубличных IPv4-диапазонов.** `is_private_ipv4` (`ssrf.rs:22-34`) не покрывает `192.0.0.0/24`, `192.0.2.0/24` (TEST-NET-1), `198.51.100.0/24`, `203.0.113.0/24`, `192.88.99.0/24` — они не «private», но и не публичные для запроса.
- **Класс ошибки по тексту.** `classify` (`docs.rs:444-454`) сравнивает подстроки сообщения (`"SSRF"`, `"невалидный URL"`, …); изменение формулировки в `ssrf.rs`/`docs.rs` молча переклассифицирует ошибку из `Input` в `Network` (тест `docs.rs:535` держит один кейс).
- **Regex компилируется на каждый вызов.** `html.rs` строит регулярки внутри функций: `match_title:57`, `match_meta_description:80,82`, `match_canonical_url:99,105`, `strip_noise_tags:126,137`, `block_to_text:145,149,161,173`, `looks_like_html:267`, `has_html_tag:274`; `docs.rs:162,261` — в `validate_linuxdo_url`/`fetch_linuxdo_article`. Не корректность, но лишняя работа на каждый разбор (в `html.rs:45-53` часть уже кэширована через `OnceLock`).
- **`expect` в прод-пути — только на константных регулярках.** `html.rs:47,52,149,162,173`, `docs.rs:162,261` — образцы неизменны; паник от ввода не найдено.
- **Дублирование HTML→текст.** `html.rs` (regex-конвертер `block_to_text`) и `browser-tools/src/markdown.rs` (DOM-конвертер через `scraper`) — две независимые реализации извлечения текста; отличие объявлено в док-комментах (`html.rs:1-10`).
