# research-tools (L1 — SSOT-ядро, Tauri-free)

**Назначение:** Вертикальные исследовательские тулы без API-ключей: поиск репозиториев/issues/коммитов на GitHub, научных статей (OpenAlex → Crossref), видео на YouTube (парсинг страницы результатов), фактов в Википедии и погоды (wttr.in). Порт Deno MCP-серверов хост-приложения (`archive/mcp_servers/*.ts`) 1-в-1 по контракту модели (имя тула, описание, inputSchema, формат вывода) — меняется только исполнение: из процесса потребителя, без Deno-рантайма и без дочерних процессов, поэтому работает и на Android.

**Кто использует:**
- L3 host-адаптер `D:\Projects\king_orch_3\src-tauri\src\infra\tools\research.rs` — 5 тонких `impl Tool` над ядром (`research.rs:32-185`), диспетчер `execute_research_tool` (`research.rs:226`), схемы `research_tool_schemas` (`research.rs:201`), маппинг ошибок `map_research_error` (`research.rs:218`).
- Дверь слоя `D:\Projects\king_orch_3\src-tauri\src\infra\mod.rs:112` (реэкспорт `execute_research_tool`/`is_research_tool`/`research_tool_schemas`).
- L3-диспетчер графа `D:\Projects\king_orch_3\src-tauri\src\domain\orchestrator\dispatch.rs:1635` (ветка `is_research_tool`, гейт grant `meta == "research"` — `dispatch.rs:1641`); инъекция схем — `domain/orchestrator/mod.rs:321` и `:1277`.
- Агенты `agents/research/backend/*.md`: `github_researcher`, `academic_researcher`, `youtube_researcher`, `web_researcher`, `quick_finder`, `llm_api_researcher` + факты `agents/research/transitions/facts.yaml`.
- L4 `domain/agent_tools/` крейт НЕ использует (нативной математики агента на этом ядре нет).

**Публичный API:**
- `ResearchError { Input(String), Network(String) }` + `message()` — единый класс ошибки (`lib.rs:25`); `clip`, `as_text`, `field` — crate-private утилиты (`lib.rs:51,56,66`).
- `github::github_search(&Value) -> Result<String, ResearchError>` / `github::format_results(kind, &Value) -> String` / `NAME = "GithubSearch"` (`github.rs:60,112,13`).
- `academic::academic_search(&Value)` / `rebuild_abstract(Option<&Value>)` / `format_openalex` / `format_crossref` / `NAME = "AcademicSearch"` (`academic.rs:250,27,51,119,11`).
- `youtube::youtube_search(&Value)` / `extract_initial_data(&str)` / `VideoInfo` / `collect_videos` / `format_videos` / `NAME = "YoutubeSearch"` (`youtube.rs:160,28,37,82,119,21`).
- `knowledge::wikipedia_search(&Value)` / `weather(&Value)` / `NAME_WIKIPEDIA` / `NAME_WEATHER` (`knowledge.rs:60,129,18,19`).

**Модули:**

| Файл | Ответственность |
|------|-----------------|
| `src/lib.rs` | `ResearchError`, символьная обрезка `clip`, `as_text`/`field` (`serde_json::Value` → строка) |
| `src/github.rs` | GitHub REST search API без ключей; keyless-лимит 10/мин; форматы repositories/issues/commits |
| `src/academic.rs` | OpenAlex (инвертированный индекс абстракта → текст по позициям) + fallback Crossref |
| `src/youtube.rs` | `ytInitialData` из HTML страницы результатов; рекурсивный сбор `videoRenderer`; детект consent-страницы |
| `src/knowledge.rs` | MediaWiki API (поиск + intro-выжимки) и wttr.in (погода) |

**Контракты и инварианты:**
- Любой отказ — `ResearchError` с конкретной причиной; хост разводит `Input` → `ToolError::Usage`, `Network` → `ToolError::Io` (`research.rs:218`).
- Обрезка строк ТОЛЬКО по символам (`clip`, `lib.rs:51`) — байтовый срез на многобайтовой строке структурно невозможен (тест `lib.rs:75`).
- GitHub без токена: при `403` + `x-ratelimit-remaining: 0` — честный текст про лимит 10 запросов/мин (`github.rs:79-84`); `per_page` clamp 1..15, дефолт 8 (`github.rs:41-43`, тест `github.rs:235`).
- Academic: primary OpenAlex, при ошибке/пустоте — fallback Crossref; при пустоте обоих — честный текст либо `Network` (`academic.rs:264-276`).
- YouTube: consent-страница (`consent.youtube.com` или `<form name="consent">`) и отсутствие `ytInitialData` → честная ошибка с причиной (`youtube.rs:196-207`).
- Wikipedia: `lang` валидируется регуляркой `^[a-z]{2,3}$`, иначе дефолт `ru` (`knowledge.rs:28,66`) — выход за пределы языкового кода исключён (тест `knowledge.rs:202`).
- Форматтеры (`format_results`, `format_openalex`, `format_crossref`, `format_videos`) — чистые функции, покрыты тестами без сети.

**Зависимости:** `serde`, `serde_json` (workspace); `web-tools` (path `../web-tools`) — HTTP-слой SSOT (порт `web_http.ts`), своего HTTP-клиента крейт не заводит; `regex = "1"` (детект consent-страницы). Есть **сеть** (HTTP через `web-tools::http`); **нет** диска и процессов. Асинхронности у крейта нет — вызовы идут через `web_tools::search::runtime().block_on(...)` (глобальный рантайм `web-tools/src/search.rs:54`).

**Тесты:** 31 unit-тест (1 `#[ignore]` — живой GitHub). Покрывают: разбор аргументов и дефолты, форматы вывода, границы (пустой ввод, клампы, обрезка многобайтовых строк), сборку абстракта по позициям, рекурсивный сбор видео. Запуск:
```bash
test-plugin.bat research-tools                                     # unit-тесты
test-plugin.bat research-tools --lib -- --ignored --test-threads=1 # живые (нужна сеть)
```

**Границы (что крейт НЕ делает):**
- Не знает про Tauri, графы, агентов, сессии — чистые функции `&Value → Result<String, _>`.
- Не держит своего HTTP-клиента, кэша, ретраев, API-ключей — только сетевые вызовы через `web-tools`.
- Не пишет на диск и не запускает процессы.
- Не рендерит JS-страницы (YouTube парсит готовый HTML; для JS-рендера — `browser-tools`).
- Не реализует регистрацию/диспетчеризацию тулов — это host-адаптер L3.

**Места для ревьюера:**
- **Сеть только через глобальный рантайм.** Все вызовы — `web_tools::search::runtime().block_on(request(...))` (`github.rs:76`, `academic.rs:218,240`, `knowledge.rs:47`, `youtube.rs:186`). `runtime()` — процесс-глобальный multi-thread tokio-рантайм (`web-tools/src/search.rs:54-57`). Синхронный `Tool::execute` хоста предполагает вызов вне worker-потока tokio; реентрантный `block_on` из tokio-воркера паникует — контракт держит хост, не крейт (проверять при смене вызывающего контекста).
- **UA с недействительным контактом.** `academic.rs:17` объявляет `mailto: research@example.invalid` для «вежливого пула» OpenAlex/Crossref — адрес нерабочий (нейтрализация продуктового префикса TS, но контакт фиктивен).
- **Офф-бай-ван пометки обрезки.** `academic.rs:105` ставит `…`, если `abstract_text.chars().count() >= ABSTRACT_MAX` — при ровно 600 символах добавляет маркер без фактической обрезки (порт TS; не тестируется).
- **`expect` в прод-пути — только на статических регулярках.** `knowledge.rs:28,33`, `youtube.rs:156` (внутри `OnceLock`, инициализация один раз). Паник от пользовательского ввода не найдено; `unwrap()` — только в тестах.
- **Неограниченные по длине поля формата.** `github.rs` выводит `full_name`/`html_url`, `academic.rs` — DOI/URL без `clip` (обрезаются только description/abstract/title/commit-message); при аномально длинном поле строку вывода ничто не ограничивает.
