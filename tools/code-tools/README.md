# code-tools (L1 — SSOT-ядро, Tauri-free)

**Назначение:** Единственная реализация кодо-тулов (файлы, поиск, shell):
`read_file`/`read_many_files`/`write_file`/`edit_file`, `grep`/`glob`/
`list_directory`, `bash`/`run_tests`. Хост-приложения и CLI `agent-tools`
используют один и тот же код; специфика хоста (плашки разрешений, UI, сессии)
в ядро не просачивается — политика записи и проверка качества решаются хуками.
Лёгкое ядро: без AST-парсеров и без C-компиляции.

**Кто использует:**
- L3 host: `D:\Projects\king_orch_3\src-tauri\src\infra\tools\mod.rs` — тонкие
  `adapter_tool!`-обёртки (`ReadFile`/`ReadManyFiles`/`WriteFile`/`EditFile`/
  `Grep`/`Glob`/`ListDirectory`/`Bash`/`RunTests`, строки 314-324), `CoreAuthorizer`
  реализует `code_tools::WriteAuthorizer` (строка 273), `ToolCtx::new(ctx.workspace_root, &ko_auth)`
  (строка 306). Гейт «каталог адаптеров = каталог ядра» — `adapter_core_pairs` / `all_code_tools` (строки 500-539).
- CLI `agent-tools`: `tools\code\cli.rs`, `tools\code\mcp.rs`, `tools\code\gate.rs`
  (`SyntaxGate` — синтаксический гейт rs/ts/js/tsx/jsx/py поверх `LintGate`).
- Агенты: `agents\coder\primary_coder.md`, `bug_analyst.md`, `qa_diagnost.md`,
  `code_explainer.md`, `task_planner.md`; граф `agents\coder\transitions\coding-team.yaml`.

**Публичный API:**
- `CodeTool` — трейт тула (`name` / `description` / `parameters` / `is_readonly` / `execute`).
- `ToolCtx` — контекст (`workspace_root`, хук записи, опциональный lint-гейт); `ToolCtx::new`, `with_lint_gate`, `lint_gate`, `authorize_write`.
- `ToolError` — Usage / NotFound / Forbidden / Io / Timeout / Lint.
- `WriteAuthorizer` — хук авторизации записи; `AllowWithinRoot` — дефолт для CLI/тестов.
- `LintGate`, `LintProblem` — хук проверки качества (baseline + check после записи).
- `all_code_tools()` — SSOT-реестр (порядок совпадает с реестром хоста); `schema_entries(include_write, explicit)`.
- `resolve_path`, `is_within_root`, `truncate`, `take_utf8_start`.
- `fs::ReadFile`, `fs::ReadManyFiles`, `fs::WriteFile`, `fs::EditFile`, `fs::LINT_CONTEXT_LINES`.
- `search::Grep`, `search::Glob`, `search::ListDirectory`.
- `shell::Bash`, `shell::RunTests`.

**Модули:**

| Файл | Ответственность |
|------|-----------------|
| `contract.rs` | Контракт: `CodeTool`, `ToolCtx`, `ToolError`, `WriteAuthorizer`, `LintGate`, реестр `all_code_tools`, утилиты путей/обрезки |
| `fs.rs` | Фасад файловых тулов + общие `arg_str`/`arg_int` |
| `fs/fs_read.rs` | `read_file` / `read_many_files`; гарды: устройства Windows, бинарные расширения, NUL-снифф |
| `fs/fs_write.rs` | `write_file` (создать/перезаписать) + diff-сводка |
| `fs/fs_edit.rs` | `edit_file`: три попытки поиска фрагмента (exact → снятие номеров строк → нечёткая), байтовые сплайсы |
| `fs/fs_edit/parse.rs` | Разбор `edits[]`, снятие префиксов номеров строк |
| `fs/fs_edit/apply.rs` | Последовательное/нечёткое применение правок, `split_byte_range` |
| `fs/fs_lint.rs` | Хук качества: baseline до записи, проверка после, откат при новой ошибке |
| `search.rs` | `grep` (regex; режимы content/files_with_matches/count, постранично) + общий обходчик `.gitignore` |
| `search/listing.rs` | `glob`, `list_directory` |
| `shell.rs` | `bash` (таймаут, запреты) и `run_tests` (белый список команд) |
| `fuzzy.rs` | Нечёткое сопоставление по нормализованным отступам/пробелам (третья попытка `edit_file`) |
| `pruner.rs` | Чистка вывода тестов: PASS-шум, имена упавших, серединная обрезка блоков |
| `textio.rs` | EOL-политика (CRLF/LF/mixed), EOL-независимый exact-match, атомарная запись |

**Контракты и инварианты:**
- **Право записи — через хук**: ядро не решает, можно ли писать; решает хост (`WriteAuthorizer`, `contract.rs:54`). Дефолт CLI — `AllowWithinRoot` (внутри корня авто, вне — запрет, `contract.rs:159`).
- **Качество — тоже хук**: `LintGate` снимает baseline ДО записи и проверяет ПОСЛЕ; новая синтаксическая ошибка → запись откатывается (`fs_lint.rs:49`, запись старого содержимого `fs_lint.rs:98`). Не подключён → это объявлено в описании тула, а не выдаётся за «ошибок нет» (`contract.rs:125-132`).
- **Никаких молчаливых дефолтов**: любой отказ — `Result` с причиной (`contract.rs:14`).
- **Пороги — константы кода**, не аргументы тула (напр. `fuzzy.rs` `FUZZY_MIN_CONTENT_CHARS`, `pruner.rs` `MAX_SEGMENT_LINES`).
- **Запреты `bash`**: git-мутации (`shell.rs:29`), разрушительные команды (`shell.rs:15`), Zero-Hijack системного ввода (`shell.rs:37`).
- Поиск уважает `.gitignore` через крейт `ignore` (`search.rs:25-31`).

**Зависимости:** `serde_json`, `regex`, `ignore`, `globset`, `log`, `engine-proc-util` (path — JobGuard + `kill_process_tree`). Внешних программ нет по умолчанию: `bash`/`run_tests` запускают команды, которые резолвятся по `PATH` (`shell.rs:319`).

**Тесты:** 78 тестов (`#[test]`) на синтетических фикстурах (sandbox-папки через `contract.rs:292`), без персональных данных. Покрывают чтение/гарды, запись, правки (exact/строки/fuzzy), lint-откат, grep/glob/list, `bash`/`run_tests` и таймаут-убийство дерева процессов, обрезку и EOL. Команда: `cargo test -p code-tools`.

**Границы (что крейт НЕ делает):**
- Не содержит тяжёлых AST-парсеров (`syn`, `oxc`, `rustpython`) — они живут только в CLI-крейте `agent-tools` (запрещено правилом репозитория).
- Не хранит состояние сессий/UI и не решает политику разрешений — всё через хуки.
- Не подключает lint-гейт сам: без `with_lint_gate` проверки качества нет (хост и CLI подключают его по-разному).

**Места для ревьюера:**
- `shell.rs:352` — `Command::new(&resolved)` + `shell.rs:362` `spawn()`; `shell.rs:360` `creation_flags(0x08000000)`; `shell.rs:367` `JobGuard::assign`, `shell.rs:378` `engine_proc_util::kill_process_tree` при таймауте (гасят всё дерево — cmd→npm→node/godot).
- `shell.rs:15/29/37` — запреты реализованы подстрокой/парсингом команды (best-effort эвристика: обход возможен через нестандартные обёртки).
- `contract.rs:240-252` — `is_within_root` через `canonicalize` с фолбэком на исходный путь: если `canonicalize` падает (несуществующий путь/другая буква диска), сравнение идёт по неканонизированному пути — теоретическая щель в проверке «внутри корня» для записи.
- `contract.rs:266-279` — `take_utf8_start` режет по `char_indices` (граница UTF-8 соблюдена — паники нет).
- `fs_lint.rs:98` — запись старого содержимого (откат), `fs_lint.rs:103` — `remove_file` если файла до записи не было (best-effort).
- `textio.rs:181` — `fs::write(&tmp, …)` затем переименование (атомарная запись; путь рядом с целевым — произвольный, задаёт хост).
- `fs/fs_edit/apply.rs:25` `split_byte_range` — байтовые сплайсы по вычисленным диапазонам (совпадение гарантирует границы UTF-8).
- `contract.rs:294` — имена sandbox-папок с `std::process::id()` (тестовая утилита).
- Глобального стейта и `unsafe` в крейте нет (проверено поиском по `src`).
