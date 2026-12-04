# research-tools

**SSOT-ядро вертикальных исследовательских тулов.** Порт Deno MCP-серверов
хост-приложения (`src-tauri/mcp_servers/*.ts`) 1-в-1 — имя тула, описание,
inputSchema и формат вывода сохраняются, меняется только исполнение:
из процесса потребителя, без Deno-рантайма и без дочерних процессов
(работает и на Android).

| Модуль | Тул | Источник (TS) |
|--------|-----|---------------|
| `github.rs` | `GithubSearch` | `github_search.ts` |
| `academic.rs` | `AcademicSearch` | `academic_search.ts` (OpenAlex → Crossref) |
| `youtube.rs` | `YoutubeSearch` | `youtube_search.ts` (`ytInitialData`) |
| `knowledge.rs` | `WikipediaSearch`, `Weather` | `knowledge_api.ts` (MediaWiki + wttr.in) |

## Что внутри

| Модуль | Что делает |
|--------|------------|
| `lib.rs` | `ResearchError` (`Input` → Usage, `Network` → Io), `clip` (посимвольная обрезка — порт `String.slice`), `field`/`as_text` |
| `github.rs` | GitHub REST search API без ключей; лимит 10 запросов/мин (`X-RateLimit-Remaining`); форматы repositories/issues/commits |
| `academic.rs` | OpenAlex (инвертированный индекс абстракта → текст по позициям) + fallback Crossref |
| `youtube.rs` | `ytInitialData` из HTML страницы результатов; рекурсивный сбор `videoRenderer`; детект consent-страницы |
| `knowledge.rs` | MediaWiki API (поиск + intro-выжимки) и wttr.in |

## Правила, которые ядро держит само

1. **HTTP-слой не дублируется.** Берётся `web-tools::http` — тот же порт
   `web_http.ts`, что используют движки поиска (одна возможность — одна реализация).
2. **Форматирование отделено от сети.** Форматтеры (`format_results`,
   `format_openalex`, `format_crossref`, `format_videos`) — чистые функции,
   покрыты юнит-тестами без живой сети.
3. **Нейтральность репозитория.** UA-строки нейтральные (имя capability, не
   продукта). В TS стояли продуктовые префиксы — на провод и вывод это не влияет.
4. **Честные отказы.** Любой отказ — `ResearchError` с конкретной причиной
   (лимит GitHub, consent YouTube, нет `ytInitialData`, пусто у обоих источников).

## Тесты

```bash
test-plugin.bat research-tools        # unit-тесты крейта
```

Живая сеть в тестах не нужна: проверяются разбор аргументов, форматы вывода,
границы (пустой ввод, клампы, обрезка многобайтовых строк).
