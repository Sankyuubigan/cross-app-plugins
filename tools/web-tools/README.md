# web-tools (L1 — SSOT-ядро, Tauri-free)

**Назначение:** SSOT-ядро мульти-движкового веб-поиска: 11 универсальных keyless-движков и 6 адресных, последовательная цепочка фолбэков и параллельный режим, multi-query с дедупом, диск-кеш результатов, статистика сбоев движков, а также мета-поиск через публичные инстансы SearXNG (discovery, пул, кулдауны, HTML+JSON). Содержит собственный HTTP-слой (ручные редиректы, слияние Set-Cookie, gzip/deflate/brotli, лимит тела, классификация фаз ошибок) и рантайм tokio. Это порт `web_search.ts` / `searxng_search.ts` хост-приложения 1:1 по контракту и алгоритму (`src/lib.rs:1-5`). Карта слоёв L0–L5 — `D:\Projects\king_orch_3\docs\TOOL_ARCHITECTURE.md`.

**Кто использует:**
- L0 CLI/MCP `agent-tools`: зависимость `tools/agent-tools/Cargo.toml:32`; поиск — `tools/agent-tools/src/tools/websearch/{cli.rs,mcp.rs,mod.rs}` (`search_blocking`, `SearchOpts`, `SearchError`, `ENGINE_NAMES`, `stats_summary`); `webfetch` использует HTTP-слой ядра (`tools/agent-tools/src/tools/webfetch/cli.rs:89`, `:103`, `:117`).
- L3-хост `D:\Projects\king_orch_3\src-tauri\src\infra\tools\websearch.rs`: нативные тулы `WebSearch` (`websearch.rs:51-54`) и `SearxngSearch` (`websearch.rs:62-95`), схемы `web_tool_schemas` (`:99-116`), маппинг `SearchError` в `ToolError` (`:120-125`).
- Диспетчеризация хоста: `src-tauri/src/domain/orchestrator/dispatch.rs:1431-1457` (`is_web_tool` → `execute_web_tool`); инъекция схем `web_tool_schemas` — `src-tauri/src/domain/orchestrator/mod.rs:320`, `:1271`, `:3742-3794` и `src-tauri/src/api/chat.rs:775`; реэкспорт двери — `src-tauri/src/infra/mod.rs:109`.
- Агенты: `agents/research/backend/web_researcher.md`, `agents/research/backend/quick_finder.md`, `agents/research/backend/docs_researcher.md`, граф `agents/research/transitions/search-specialist.yaml` (rg по `WebSearch|SearxngSearch`).

**Публичный API:**
- `search(&Value, &SearchOpts) -> Result<String, SearchError>` — единый SSOT-обработчик для CLI, MCP и нативных тулов (`src/search.rs:170`).
- `search_blocking(&Value, &SearchOpts) -> Result<String, SearchError>` — синхронная дверь через глобальный рантайм (`src/search.rs:65`).
- `SearchOpts { data_dir: PathBuf }` — каталог кеша и статистики; env в ядре нет (`src/search.rs:47-50`).
- `SearchError::{Input, Network}` + `message()` — честные классы ошибок для маппинга потребителем (`src/search.rs:20-42`).
- `runtime() -> &'static tokio::runtime::Runtime` — один мульти-поточный рантайм на процесс (`src/search.rs:54-62`).
- `parse_limit(Option<&Value>) -> usize` и `resolve_engines(&Value, &Path) -> Result<(Vec<String>, bool), SearchError>` — чистые функции валидации, вынесенные для тестов без сети (`src/search.rs:73-166`).
- `search_searxng(&Value, &Path) -> Result<String, crate::SearchError>` — мета-поиск через инстансы SearXNG (`src/searxng.rs:1214`); реэкспорт из `lib.rs`.
- `engines::{default_chain, default_chain_for_queries, engine_search, run_chain, run_parallel, relevant_score, dedupe, dedupe_by_domain, clean_tracking_url, extract_domain, http_status_error, engine_log}` (`src/engines/mod.rs:109-406`).
- `engines::{ENGINE_NAMES (17), DEFAULT_ORDER (11), MAX_RESULTS, CHAIN_PAUSE_MS, ENGINE_DEADLINE, SearchResult, Failure}` (`src/engines/mod.rs:36-105`).
- `engines::api_search::{detect_prefix, apply_prefixes, fetch_json, push_nonempty}` — маршрутизация адресных движков (`src/engines/api_search.rs:35-148`).
- `engines::engine_ranking::{current_default_chain, default_chain_from, has_cjk, demote_cjk_engines, CJK_PLATFORM_ENGINES}` — фильтр и языковой гейт (`src/engines/engine_ranking.rs:37-114`).
- `engines::format::{format_results, format_multi_results}` — вывод байт-в-байт с TS (`src/engines/format.rs:8-120`).
- `cache::{cache_key, cache_get, cache_put}` — диск-кеш (`src/cache.rs:60-86`).
- `stats::{record_engine_call, stats_summary, raw_entries, categorize_reason}` — статистика движков (`src/stats.rs:35-181`).
- `http::{request, RequestOpts, HttpResponse, HttpError, Phase, normalize_http_url, strip_tags, unescape_html, parse_blocks_by_class, find_tags_by_attr, ...}` — HTTP-слой и HTML-утилиты порта (`src/http.rs:38-713`).
- `searxng::{score_instance, parse_instances_yaml, discover_candidates, parse_html_results, classify_http_failure, SxResult}` — разборчивые части SearXNG (`src/searxng.rs:136-1214`).

**Модули:**

| Файл | Ответственность |
|---|---|
| `src/lib.rs` | Объявление модулей и реэкспорт публичной двери (`search`, `search_blocking`, `search_searxng`, `SearchError`, `SearchOpts`, `runtime`). |
| `src/search.rs` | Единый обработчик: limit/engines, префикс-маршрутизация, CJK-гейт, кеш, цепочка/parallel, multi-query, финальный формат. |
| `src/cache.rs` | `search_cache.json`: ключ scope+конфиг+query, TTL 30 мин, prune до 300 записей, атомарная запись через `json-store`. |
| `src/stats.rs` | `search_stats.json`: calls/ok/fails, `lastOkTs`/`lastFailTs`/`lastFailReason`, категоризация причин, сводка с топ-2 причин. |
| `src/http.rs` | HTTP-клиент: Policy::none + ручные редиректы, cookie jar, gzip/deflate/br, лимит тела, TLS-ретрай, фазовые ошибки, HTML-парсерные утилиты. |
| `src/searxng.rs` | Мета-поиск: discovery (searx.space → instances.yml → NoPlagiarism → seed), ленивый пул, кулдауны, JSON/HTML поиск, классификация отказов, кеш рабочих инстансов. |
| `src/engines/mod.rs` | Реестр движков, диспатч, `run_chain`/`run_parallel`, дедуп, `relevant_score` (порог 0.5), чистка tracking-URL, лог в stderr. |
| `src/engines/engine_ranking.rs` | Порядок — `DEFAULT_ORDER`; статистика только фильтрует мёртвые (0 OK при ≥8 вызовах) и cooldown (10/30 мин); CJK-гейт уводит китайские платформы в хвост. |
| `src/engines/format.rs` | `formatResults` / `formatMultiResults`: сквозная нумерация, пер-запросный дедуп по домену, честные пометки пустых секций. |
| `src/engines/text_util.rs` | `clip_chars` — JS-подобный `slice(0, n)` по символам, а не байтам. |
| `src/engines/api_search.rs` | Строгая маршрутизация адресных движков: префиксы `crates:`, `mdn:`, `npm:`, `hf:`, `so:` и явные операторы Commons. |
| `src/engines/duckduckgo.rs`, `wiby.rs`, `marginalia.rs`, `brave.rs`, `startpage.rs`, `sogou.rs`, `baidu.rs`, `bing.rs`, `juejin.rs`, `csdn.rs`, `exa.rs` | 11 универсальных движков (`async fn search(query, limit)`), входят в `DEFAULT_ORDER`. |
| `src/engines/wikimedia.rs` (commons), `stackexchange.rs`, `npm.rs`, `mdn.rs`, `huggingface.rs`, `crates.rs` | 6 адресных движков: только по префиксу в запросе или явному `engines=[...]`, в `DEFAULT_ORDER` не входят. |

**Контракты и инварианты:**
- Один обработчик для всех потребителей: CLI, MCP и нативный тул зовут `search`/`search_searxng` (`src/search.rs:170`, `src/searxng.rs:1214`; потребители — `tools/agent-tools/src/tools/websearch/cli.rs:203`, `mcp.rs:134`, `src-tauri/src/infra/tools/websearch.rs:54`, `:94`).
- Ядро не знает о потребителе: `data_dir` — параметр API, env в ядре нет, лог — stderr (`src/lib.rs:4-7`, `src/search.rs:44-50`).
- Явный список `engines=[...]` даёт параллельный режим и не фильтруется ранкингом/cooldown (`src/search.rs:117-166`, `:206-226`; `src/engines/engine_ranking.rs:18-19`).
- Префикс-маршрутизация только в начале запроса, после префикса обязателен пробел/конец; смешивание разных префиксов или адресного с обычным — честная ошибка ввода (`src/engines/api_search.rs:35-105`).
- Без CJK в запросах китайские платформы (`juejin`, `csdn`, `baidu`, `sogou`) уходят в хвост цепочки (`src/engines/engine_ranking.rs:81-114`).
- Порядок цепочки — `DEFAULT_ORDER`, статистика только фильтрует мёртвые (0 OK при ≥8 вызовах) и cooldown (rate-limit 10 мин, капча/антибот 30 мин), пересортировки по success rate нет (`src/engines/engine_ranking.rs:26-79`).
- Релевантность: результат цепочки принимается при `score >= 0.5`, иначе складывается как запасной вариант (`src/engines/mod.rs:341-377`); формула — доля результатов с ≥2 разными словами запроса длиной ≥4 (`src/engines/mod.rs:233-257`).
- Дедлайн движка 15 с и пауза 800 мс между движками цепочки (`src/engines/mod.rs:37-38`, `:307`, `:386`).
- Кеш: TTL 30 мин, максимум 300 записей (`src/cache.rs:15-16`); ключ — scope + режим + список движков + query (`src/cache.rs:60-62`).
- Статистика — формат TS 1:1, camelCase `lastOkTs`/`lastFailTs`/`lastFailReason` (`src/stats.rs:1-5`).
- HTTP: редиректы вручную (`Policy::none`, `src/http.rs:109-117`), максимум 5 хопов (`:269`), тело ≤5 МБ (`:44`), `check_url` на каждом хопе ДО соединения (`:275-285`), TLS-ретрай до 3 попыток (`:330-355`), слияние `Set-Cookie` (`:366-387`), ошибка декодера → сырые байты (`:469-497`).
- SearXNG: кеш рабочих инстансов версии 2 (`src/searxng.rs:41-42`, `:356-361`), каскад discovery с seed-листом (`:306-348`), кулдауны 5/30 мин (`:51-52`), классификация отказов по статусу/заголовкам/телу (`:601-698`); пустой результат всех попыток — честная `Network`-ошибка с причинами (`:1319-1328`).
- `unsafe`: 0 (rg по `src`).

**Зависимости:**
- `serde`, `serde_json`; `tokio` (multi-thread runtime), `futures-util`; `json-store` (path `../../json-store`) — атомарная запись кеша/статистики (`Cargo.toml:12-18`); `chrono`, `log`, `regex`, `base64`, `percent-encoding`, `url`, `flate2`, `brotli` (`:20-36`).
- `reqwest` — по платформам: desktop через workspace (native-tls), Android/iOS — `rustls-tls-native-roots` (`Cargo.toml:43-49`).
- Сеть: да (поисковики, discovery-списки, произвольные URL инстансов). Диск: да (`search_cache.json`, `search_stats.json`, `searxng_cache.json` в `data_dir`). Процессы: нет. GPU: нет.
- Крейт асинхронный, но публикует синхронную дверь `search_blocking`; ядро само создаёт tokio-рантайм.

**Тесты:** 108 тестов (`rg -c "#\[(tokio::)?test"` по `src`; отдельного `tests/` нет). Покрывают чистые части: парсеры 17 движков, формат вывода (6 тестов в `format.rs`), ранкинг/cooldown/CJK-гейт (12 в `engine_ranking.rs`), префикс-маршрутизацию (10 в `api_search.rs`), SearXNG HTML/JSON-парсеры, классификацию отказов и регресс дедлока self-healing (12 в `searxng.rs`), кеш (3), статистику (3), HTTP/URL-утилиты (14 в `http.rs`), валидацию входа и лимита (7 в `search.rs`), `relevant_score`/дедуп/чистку URL (9 в `engines/mod.rs`). Сетевых тестов нет по гейту Г4 («весь пакет зелёный без сети», `src/search.rs:9-11`); подмена origin для живых движков — env-крюк `AGENT_TOOLS_WEBSEARCH_BASE_URL`. Запуск: из корня `D:\Projects\cross-app-plugins` — `cargo test -p web-tools`; либо в каталоге крейта — `cargo test`.

**Границы (что крейт НЕ делает):**
- Не содержит Tauri/GUI и не знает о приложении-потребителе: каталог данных передаёт вызывающий, имя продукта в коде/путях отсутствует.
- Не вызывает LLM, не классифицирует намерение и не решает, нужен ли поиск; это делает граф/агент.
- Не извлекает содержимое найденных страниц (статьи, PDF, markdown) — только выдача поисковиков; `webfetch` использует лишь HTTP-слой ядра.
- Не работает с платными/ключевыми API: только keyless-движки и публичные инстансы SearXNG.
- Не хранит историю поиска и не является планировщиком: кеш и статистика — служебные файлы, пул SearXNG — процесс-глобальный стейт (на диск сохраняется только список рабочих инстансов).
- Не гарантирует приватность запросов: запросы уходят третьим сторонам (поисковики, публичные инстансы).

**Места для ревьюера:**
- Self-healing SearXNG — инвариант «лок не удерживается во время сети» (исправлен дедлок 04.12.2026): лок берётся только внутри `refresh_candidates_and_build_retry` (`src/searxng.rs:492-497`), наружу уходят owned-данные (`Vec<Attempt>`), поэтому `MutexGuard` структурно не может жить во время `run_chain`/`run_fanout`. Ранее ветка держала guard и внутри звала прогоны, а те при первом результате зовут `mark_working`/`mark_failed` (`:407-428`) → повторный `state().lock()` того же нереентрантного `std::sync::Mutex` (`:128-131`) = вечное зависание при полном провале инстансов. Регресс закрыт локальной пробой `self_healing_retry_releases_state_lock_before_reuse` (ждёт повторный захват с таймаутом).
- Ключ кеша не содержит `limit`: `src/cache.rs:60-62`; используется в `src/search.rs:231` и `src/searxng.rs:1307`, а кешируется уже отформатированный текст, обрезанный по `limit` (`src/search.rs:292`, `src/searxng.rs:1368-1369`). Запрос с `limit=3`, затем `limit=20` в течение 30 минут получит выдачу первого.
- SSRF-гард объявлен, но не взведён: поле `RequestOpts.check_url` (`src/http.rs:91`) только читается (`:278`), ни одна ветка его не устанавливает (rg по `src`: только объявление и чтение); `normalize_http_url` пропускает любой http(s)-хост, включая localhost/приватные адреса (`src/http.rs:611-634`); SearXNG принимает `instance` прямо из аргументов модели (`src/searxng.rs:1281-1321`), а цель редиректа склеивается без проверки хоста (`src/http.rs:396-409`). Итог: LLM-управляемый URL может уйти во внутреннюю сеть (в шапке `http.rs:20-21` отложенный `checkUrl` назван честно).
- Тестовые крюки в прод-бинаре: env `AGENT_TOOLS_WEBSEARCH_BASE_URL` (`src/http.rs:38`, `:120-142`) при наличии переписывает origin ВСЕХ запросов, без `cfg(test)`; статические `TEST_NOW` также компилируются в прод (`src/cache.rs:21`, `src/stats.rs:86`).
- `block_on` из чужого async-контекста: `search_blocking` зовёт `runtime().block_on` (`src/search.rs:65-67`) — вызов из уже работающего tokio-рантайма паникует; та же схема внутри синхронных путей SearXNG (`src/searxng.rs:218`, `:1064`, `:1121`). Хост-тулы синхронные, поэтому сейчас путь рабочий.
- Блокирующее I/O под глобальным мьютексом — **устранено 04.12.2026**: `ensure_pool` (`src/searxng.rs:499-546`) читает диск и делает сетевой discovery ВНЕ `state()`-лока (лок берётся дважды: короткая проверка `poolloaded` + коммит; между ними — I/O, и повторная проверка `poolloaded` гасит гонку двух первых вызовов). Discovery — до 15 с на каждый из трёх источников (`:37`, `:211-227`) — теперь не блокирует другие потоки.
- `expect()` в прод-пути: `src/http.rs:336` (`try_clone` запроса), `src/search.rs:60` (сборка рантайма), `src/searxng.rs:408`, `:423`, `:493`, `:521`, `:1326`, `:1362` (`state lock`; отравленный мьютекс = паника), `src/searxng.rs:885` (регулярка), `src/stats.rs:37-78` (регулярки).
- Хрупкость к порче файла статистики: `record_engine_call` паникует на неожидаемой форме записи — `src/stats.rs:138` (`load_from всегда объект`), `:149` (`запись движка всегда объект`), `:153-167` (`calls`/`ok`/`fails`/`reasons` обязательны). Ручная правка или старый формат `search_stats.json` роняет поиск вместо честной ошибки.
- Мёртвый код: `dedupe_by_domain` помечен `#[allow(dead_code)]` (`src/engines/mod.rs:206-209`).
- Потеря телеметрии: параметр латентности в `record_engine_call` не используется (`_ms`, `src/stats.rs:128`), а fan-out SearXNG всегда пишет 0 мс (`src/searxng.rs:1135`, `:1145`).
- Магические числа/пороги: 0.5 релевантности (`src/engines/mod.rs:355`), слово ≥4 символов (`:239`), «мёртв» = 8 вызовов (`src/engines/engine_ranking.rs:31`), cooldown 10/30 мин (`:27-29`), дедлайн 15 с и пауза 800 мс (`src/engines/mod.rs:37-38`), кеш 30 мин/300 (`src/cache.rs:15-16`), SearXNG: 7 попыток, 15 с, пауза 700 мс, MAX_CANDIDATES 30/100 (`src/searxng.rs:43-52`).
- Пустая цепочка после фильтров ранкинга: если все движки «мертвы» или на cooldown, `run_chain` не вызывает ни один движок и возвращает пусто без failures (`src/engines/engine_ranking.rs:57-79`, `src/engines/mod.rs:294-402`), а обработчик сообщает «Все движки вернули пусто» (`src/search.rs:269-275`) — формулировка не отличает «не вызывали» от «вызвали и не получили».
- Регулярки компилируются на каждый вызов с `expect`: `src/stats.rs:37-78`, `src/engines/mod.rs:234`, `:268`, `src/searxng.rs:713`, `:721`, `:963`, `:1045` — лишние аллокации и паника при опечатке в константе.