# tools/ — инструменты агентов King Orch (L1-ядра + L0-CLI)

> Ориентация для ревьюера. Карта слоёв и правило нейтральности — SSOT:
> `D:\Projects\king_orch_3\docs\TOOL_ARCHITECTURE.md`. Здесь — что лежит в этой папке,
> для чего, кем потребляется и куда смотреть в первую очередь.

## Как устроена папка

- Подкаталог = отдельный Rust-крейт, член workspace `cross-app-plugins/Cargo.toml`
  (строки `51-67`).
- **L1-крейты Tauri-free**: ничего не знают о хосте, продуктовых имён King Orch не
  содержат, тестируются автономно (`cargo test -p <crate>`). Хост подключает их
  path-зависимостями в `src-tauri/Cargo.toml` и оборачивает в тонкие L3-адаптеры
  (`src-tauri/src/infra/tools/*`).
- Исключение — **`agent-tools` (L0)**: CLI-бинарь для самого агента (codemap, vision,
  websearch, consult, pack, tokens, `audit`), а не lib-крейт; в path-зависимостях хоста отсутствует и
  вызывается агентом/скриптами. Это единственный крейт папки, где есть `unsafe` (и
  единственный, кто носит в себе 4.65 МБ вендоренных данных — токенизатор Gemma 4
  для `tokens`, см. `token-count-tools/README.md`). L0 зависит от L1 `audit-tools`
  (path-зависимость `../audit-tools`); обратной зависимости нет — цикла Cargo нет.
- **`audit-tools` (L1, tooling-only)**: в хост не линкуется вообще — это общий
  инструмент аудита для любых репозиториев. Ноль cc/cmake/bindgen/pkg-config/nasm
  в графе зависимостей (чистый Rust: syn/toml/serde/regex), к аудируемым репозиториям
  read-only (пишет только свой `.audit-cache/`, с `--no-cache` — ничего).

## Крейты: что делают и кто потребляет

| Крейт | Слой | Что делает | Потребитель (хост/агенты) | Тесты |
|---|---|---|---|---|
| `astro-tools` | L1 | Ведическая астрология: время/ΔT, прецессия, айанамша, асцендент, эфемериды, D1/D9, Вимшоттари, чаракараки, йоги, парсер `.jhd`, досье из markdown-БД | L4 `domain/agent_tools/astrologist.rs` → граф `agents/astrologist/` (L3-адаптера нет) | 102 |
| `code-tools` | L1 | Файлы, поиск, правки кода (exact/строки/fuzzy), lint-откат, `bash`/`run_tests` с убийством дерева процессов | L3 `infra/tools/mod.rs` (`adapter_tool!`), CLI `agent-tools` (`SyntaxGate`), агенты `agents/coder/*` | 78 |
| `context-pack-tools` | L1 | Упаковка выбранных файлов проекта в markdown: скан `ignore`-каскадом, `<file_map>`, блоки `<<<FILE>>>`, append к отчёту | VibeBridge `agent-core` (`tree::{scanner,structure,prompt}` — реэкспорты), L0 `agent-tools` (`pack`) | 27 |
| `token-count-tools` | L1 | Офлайн-счёт токенов контекста: Gemma 4 (262k, словарь Gemini; дефолт) и o200k (GPT-4o) за фичей, нормализация CRLF «как сайт»; ассет 4.65 МБ в репо, сеть не нужна | L0 `agent-tools` (`tokens`, только Gemma); VibeBridge `agent-core` (фичи `o200k,serde` — выбор счётчика в настройках) | 18 |
| `excel-tools` | L1 | Декларативный движок операций над `.xlsx`, QA-гейты формул, recalc/PDF через LibreOffice, CSV/TSV | L3 `infra/tools/excel/mod.rs` (6 тулов), агент `agents/excel/` | 53 |
| `diag-tools` | L1 | Диагностика Windows: снапшот (sysinfo/реестр/PowerShell), криминалистика дампов и журнала, «чёрный ящик» | L3 `infra/tools/diag/mod.rs` (3 тула), агент `agents/diagnostics/` | 31 |
| `web-tools` | L1 | Мульти-движковый keyless-поиск (11 универсальных + 6 адресных), цепочка/parallel/multi-query, диск-кеш, статистика, SearXNG-метапоиск, собственный HTTP-слой и tokio-рантайм | L3 `infra/tools/websearch.rs`; L0 `agent-tools` (websearch/webfetch) | 108 |
| `research-tools` | L1 | Вертикальный поиск без ключей: GitHub, OpenAlex→Crossref, YouTube, Wikipedia, погода | L3 `infra/tools/research.rs`, агенты `agents/research/backend/*` | 31 |
| `fetch-tools` | L1 | Чтение веб-страниц: WebFetch/батч, статьи (CSDN/Juejin/linux.do), README GitHub; SSRF-гард на каждом хопе | L3 `infra/tools/fetch.rs`, агенты `agents/research/backend/*` | 31 |
| `browser-tools` | L1 | Внешний `chrome.exe` + CDP: рендер с JS, поиск с рендером выдачи, профили, скачивание. **Desktop-only** (на Android — честные заглушки) | L3 `infra/tools/browser.rs`, агент `agents/research/backend/web_researcher.md` | 25 |
| `audit-tools` | **L1** (tooling-only) | Статический аудит мёртвого/дублирующегося кода Rust-first (syn): индекс+граф ссылок, M1–M13, кандидаты П/Р/С/Т/К, `gate` по общему `baseline.json` (deny/knip/jscpd — адаптеры) | L0 `agent-tools audit`; в хост НЕ линкуется (общий инструмент, не продуктовый) | 62 |
| `agent-tools` | **L0** | CLI для агента: codemap, vision, websearch, `consult`, `pack`, `tokens`, `audit`; вспомогательные тулы | Вызывается агентом/скриптами (в Cargo.toml хоста нет) | — |

Числа тестов — из README соответствующих крейтов (там же команда запуска и разбивка).

## Как читать README каждой папки

Единый шаблон: **Назначение · Кто использует · Публичный API · Модули ·
Контракты и инварианты · Зависимости · Тесты · Границы · Места для ревьюера**.
Последний раздел — главный для проверки: в нём перечислены конкретные точки риска
с `файл:строка`.

## Точки риска (сводно)

**Проверено мной по исходникам:**

- `unsafe` — только `agent-tools/src/tools/ui/tauri_cdp.rs` (6 вхождений). В восьми
  L1-крейтах `unsafe` нет.
- Вендоренные данные — ровно один файл на всю папку:
  `token-count-tools/assets/gemma4-tokenizer.json.gz` (4.65 МБ, Apache 2.0, источник и
  sha256 — в `assets/NOTICE.txt`). Осознанный размен: офлайн-подсчёт токенов без сети и
  ключей; exe `agent-tools` из-за него 23.65 МБ вместо 17.1 МБ. o200k-таблицы (+8.3 МБ)
  в `agent-tools` не попадают — только у хоста с фичей `o200k`.
- Глобальный стейт — исключительно `OnceLock` (кэш regex, HTTP-клиент, tokio-рантайм,
  пул состояния SearXNG). `static mut` / `lazy_static` не используются.
- `browser-tools/src/tools.rs:555` — спавн Chrome с `--no-sandbox`; в `tools.rs`
  отсутствуют `check_url`/SSRF-проверка → `BrowserDownload` качает по любому URL.
- `diag-tools/src/recorder.rs:229,348,459` — `lock().unwrap()` (отравление мьютекса
  при панике потока).
- `code-tools/src/contract.rs:248` — `canonicalize().unwrap_or_else(|_| p.to_path_buf())`
  (при сбое канонизации путь берётся неканонизированным).

**Заявлено в README папок** (детали и строки — в самих README):

- `web-tools` — SearXNG self-healing: дедлок «лок под I/O» **исправлен 04.12.2026** (guard
  локализован в хелпере `refresh_candidates_and_build_retry`, `ensure_pool` выведен из-под
  лока, регресс-проба `self_healing_retry_releases_state_lock_before_reuse`); остаются
  ключ кеша без `limit`; URL инстанса принимается из аргументов модели; паника на испорченном
  `search_stats.json`; тестовые крюки в прод-бинаре.
- `astro-tools` — `expect()` в прод-пути; дублированная формула `degnorm`; тихая
  деградация `"Invalid Date"`; допуск 36″ маскирует мелкие ошибки порта.
- `fetch-tools` — SSRF TOCTOU: DNS резолвится отдельно от `reqwest`; классификация
  ошибок по подстрокам.
- `browser-tools` — редиректы вне проверки в `try_fast_fetch`; `percent_decode`
  искажает не-ASCII.
- `code-tools` — запреты `bash` эвристикой подстроки.
- `excel-tools` — запись recalc-макроса в `%APPDATA%\LibreOffice`.
- `diag-tools` — `powershell -ExecutionPolicy Bypass`.

## Границы папки

- Ни один крейт не запускает LLM и не знает про сессии/графы хоста — только
  предоставляет операции.
- Нет обращений к UI: результат возвращается значением/ошибкой, доставку до
  пользователя делает хост.
- Читаются только разрешённые источники: файлы пользователя — через гейты L3
  (вложения/каталог сессии), произвольные пути диска L1-крейтам не отдаются.
