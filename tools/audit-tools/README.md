# audit-tools — L1-ядро статического код-аудита (tooling-only)

**Назначение.** Чистый Rust-аудит мёртвого и дублирующегося кода: индекс файлов →
факты из AST (`syn` для Rust, `oxc` для TS/TSX) → граф ссылок и достижимости →
кандидаты на удаление с тирами достоверности → метрики M1–M13 → `AuditReport`
(JSON schema=1) и `gate` по общему `baseline.json`. Финальное ТЗ спеца v2.1
(21.12.2026), замена Python-эталону `scripts/code-audit/code_audit*.py`.

**Кто использует.** L0-CLI `agent-tools audit` (`tools/agent-tools/src/tools/audit/`),
диагностические примеры (`tools/audit-tools/examples/*`), тесты. **В хост-приложения
НЕ линкуется** — тяжёлые `syn`/`oxc` в приложении не нужны.

## Публичный API (библиотека и бинарь)

- `cli::{AuditOptions, run_audit, build_root, parse_and_run, parse_args}` — отчёт.
- `gate::{GateOptions, GateReport, run_gate_collect, render_gate_json, parse_and_run_gate}`
  — сверка с нормой и `--update`.
- `model::{AuditReport, Candidate, Confidence, SCHEMA_VERSION}` — схема отчёта.
- Бинарь `audit-tools` — тот же CLI: `audit-tools audit …` / `audit-tools gate …`.

Коды возврата: `0` — успех/регрессий нет, `1` — регрессия (или первый прогон без нормы),
`2` — ошибка аргументов/конфига/повреждённый baseline.

## Модули

| Модуль | Роль |
|---|---|
| `index.rs` | обход ФС (`ignore`-каскад), классификация файлов, строки/хеши, кэш, конфиги |
| `config_parse.rs` | строгие `Cargo.toml`/`package.json`/`tsconfig`/`tauri.conf`, `build.rs`-команды |
| `rust_extract.rs` / `ts_extract.rs` | факты AST: fn/struct/enum/trait/const, use, refs, hazards |
| `ts_resolve.rs` | резолв TS-импортов (файлы, workspace-пакеты, `dist`→источник) |
| `graph.rs` | граф узлов/рёбер, roots (commands/bin/lib/test/main/entry points), BFS, Tarjan SCC |
| `discovery.rs` | кандидаты П/Р/С/Т/К: orphan_file, dead_island, test_only, retired, policy_disabled |
| `metrics.rs` | M1–M12 + `m13.*` (candidates, keep_count, candidates_by_kind) |
| `ranking.rs` / `render.rs` | сортировка кандидатов, text/JSON-рендеры |
| `gate.rs` | baseline.json, сравнение, tiers, `--update` без wipeout, адаптеры deny/knip/jscpd |
| `policy.rs` / `dominator.rs` / `lines.rs` / `cache.rs` | валидация конфигов, доминанты, SLOC, атомарный кэш |

## Контракты и инварианты

- **Read-only к аудируемым репозиториям**: пишется только `<repo>/.audit-cache/`
  (и только без `--no-cache`); логи внешних тулов — только по `--logs DIR`.
- **Детерминизм**: два прогона без `--timing` дают побайтово одинаковый JSON;
  `timing_ms` в отчёт не пишется.
- **Baseline общий с Python-гейтом**: новые ключи только с префиксом `audit.`
  (`audit.tier1/2/3`, `audit.M8.unused`, `audit.keep_count`); старые имена M1–M11
  совместимы. `--update` перезаписывает только ключи измеренных выбранных владельцев.
- **SKIP — не успех**: непроверяемый показатель уходит в `unchecked[]` с причиной
  и не считается регрессией, но и не выглядит проверенным.
- **Строгая схема конфигов**: неизвестное поле/опечатка в `policy.toml`/`scopes/*.toml` = exit 2.
- **Никаких внешних процессов в отчёте**: `deny`/`knip`/`jscpd` запускаются только
  по явному `--only` и только из `gate`.

## Зависимости

`syn`, `proc-macro2`, `oxc_*`, `ignore`, `globset`, `petgraph`, `sha2`, `toml`,
`cargo_toml`, `serde`, `serde_json`, `thiserror`, `log`, `json-store` (path).
**0** build-зависимостей на `cc`/`cmake`/`bindgen`/`pkg-config`/`nasm` во всём
рекурсивном графе — проверяется этапом 0 DoD. Зависимости от `agent-tools` нет
(иначе цикл Cargo `agent-tools → audit-tools → agent-tools`).

## Тесты

`cargo test -p audit-tools` — **62** теста, 13 suite'ов:

- `index_stage1`, `rust_extract_stage2`, `ts_extract_stage2`, `graph_stage3`,
  `discovery_stage4`, `metrics_stage5`, `gate_stage6` — гейты этапов;
- `graph_recursion_stage6` — регрессия: циклический `use glob::glob;` не должен
  уводить `find_module_deep ⇄ resolve_use_module` в бесконечную рекурсию;
- `crate_root_stage6` — регрессия: `[lib] src/lib.rs` не «файл-сирота»;
- `model_schema`, `policy_files`, `fixture_present` — SSOT схемы/конфигов/фикстуры.

Фикстура `tests/fixtures/mini` держит по одной ловушке на каждую метрику.

## Границы

- Статика без компилятора: динамические ссылки (строковые имена, рефлексия) видны
  только как «упоминание» и капают тир до Т/К, а не доказывают живость.
- `M4` (AST-клоны тел) — этап 7 (token winnowing); сейчас `SKIP`.
- `M9` требует `Cargo.lock` в корне или предке; иначе `SKIP`.
- Сгенерированное/вендоренное (`dist`, `vendor`, `*.d.ts`) не доказывает живость.
- `--respect-gitignore` обязателен для репо с нетронутыми вендоренными каталогами
  (`king_orch_3/temp/…`), иначе метрики раздуваются чужим кодом.

## Места для ревьюера

- `src/graph.rs:1041` `find_module_deep` — взаимная рекурсия с `resolve_use_module_depth`;
  бюджет глубины обязан течь сквозь обе функции (иначе stack overflow, см. регресс-тест).
- `src/gate.rs` — `--update` merge по владельцам (`key_owner`) и SKIP-сохранение норм.
- `src/discovery.rs` — тиры достоверности: любое ослабление «П» обязано иметь evidence.