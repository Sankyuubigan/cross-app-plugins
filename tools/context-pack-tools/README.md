# context-pack-tools — упаковка выбранных файлов проекта в markdown (L1)

> SSOT: одна реализация упаковки для VibeBridge UI и CLI `agent-tools pack`.
> Формат `<<<FILE>>>` — контракт; менять только отдельным решением (см. инварианты).

## Назначение

Собрать выбранные файлы проекта в один текстовый markdown-фрагмент и записать его
в файл. Главный сценарий: агент пишет отчёт и **дописывает к нему код важных файлов** —
заказчик/другой агент получает «отчёт + код» одним `.md`.

Крейт содержит только чистую логику:

- скан дерева проекта (`ignore`-каскад, фильтры, размер, бинарность);
- генерацию `<file_map>`;
- сборку `<<<FILE: путь>>> … <<<END_FILE: путь>>>`;
- безопасную запись markdown (create/overwrite/append, temp+rename).

Буфер обмена, диалоги, чтение `doc/*.md` рядом с exe — специфика хоста, её здесь нет.

## Кто использует

| Потребитель | Как |
|---|---|
| VibeBridge (`D:/Projects/project_agent_2`) | `crates/agent-core` path-зависит от крейта; `tree::{scanner,structure,prompt}` — тонкие реэкспорты. Кнопка «Собрать и скопировать» в egui и GPUI вызывает `pack(PackRequest)` |
| CLI `agent-tools pack` (L0) | Тонкая обёртка: разбор аргументов → `pack` → `write_markdown`. Вызов: `agent-tools.exe pack --root . --files ... --out report.md --append` |
| Будущие хосты (King Orch и др.) | Подключить path-зависимостью; весь контракт — публичный API ниже |

## Публичный API

```rust
// Сборка
pub fn build_prompt(selected: &[FileEntry], structure: Option<&str>,
                    instructions: &[String]) -> PromptResult
pub fn pack(req: &PackRequest<'_>) -> PackResult

pub struct PackRequest<'a> {
    pub root: &'a Path,                       // корень проекта (для структуры All)
    pub selected: &'a [FileEntry],            // уже отфильтрованные записи
    pub structure: StructureMode,             // None | Selected | All
    pub structure_paths: Option<&'a [String]>,// Selected: пути для карты, если != selected
    pub instructions: &'a [String],           // тексты инструкций (хост читает сам)
}

pub struct PackResult { pub text: String, pub file_count: usize, pub warnings: Vec<String> }

// Скан
pub fn scan(root: &Path) -> ScanOutput;       // FileEntry/DirEntry/FileStatus
pub fn file_status(path: &Path) -> FileStatus; // Ok | Binary | TooLarge | ExcludedByDefault

// Структура
pub fn generate_selected(root: &Path, paths: &[String]) -> String;
pub fn generate_all(root: &Path, entries: &[FileEntry]) -> String;

// Запись
pub fn write_markdown(path: &Path, text: &str, mode: WriteMode)
    -> Result<WriteOutcome, String>;

// Пути
pub fn normalize_rel(rel: &str) -> Result<String, String>;
pub fn resolve_under_root(root: &Path, rel: &str) -> Result<PathBuf, String>;
```

Семантика `structure_paths`: в VibeBridge мастер-чекбокс «содержимое» может быть снят,
но карта структуры всё равно строится по отмеченным файлам. Поэтому `StructureMode::Selected`
берёт `structure_paths` (если `Some`) — иначе `selected`. CLI всегда передаёт `None`.

## Модули

| Файл | Что внутри |
|---|---|
| `src/scan.rs` | `ignore::WalkBuilder` (hidden=false, git_ignore/git_exclude=true, git_global/parents=false, require_git=false), `GLOBAL_IGNORED_DIRS/FILES`, `MAX_FILE_SIZE_BYTES = 1 MB`, бинарные расширения, сортировка |
| `src/structure.rs` | `<file_map>`-дерево: `generate_selected` (только выбранные), `generate_all` (весь скан) |
| `src/pack.rs` | `build_prompt` (точное поведение VibeBridge), `pack`: фильтрация `Binary`/`TooLarge` с warnings, выбор структуры, вызов сборки |
| `src/write.rs` | `WriteMode::{Create,Overwrite,Append}`, атомарная запись temp+rename, `\n\n---\n\n` при append |
| `src/paths.rs` | `normalize_rel` (`\`→`/`, запрет пустого/абсолютного/`..`), `resolve_under_root` (canonicalize + `starts_with` + `is_file`) |
| `src/tests.rs` | 27 тестов: скан, структура, golden промпта, pack, writer, пути |

## CLI-контракт (`agent-tools pack`)

```
agent-tools.exe pack --root DIR (--files A,B | --files-from F | --all)
                     (--out FILE (--append | --overwrite) | --print)
                     [--structure none|selected|all] [--include-excluded]
                     [--json] [--strict]
```

- `--root` — дефолт `.`; все пути только внутри него (`..`, абсолютные — ошибка).
- `--files` — повторяемый и/или через запятую; позиционные аргументы тоже принимаются.
- `--files-from` — по одному пути в строке, `#` — комментарий.
- `--all` — все `Ok` из сканера; `--include-excluded` добавляет `ExcludedByDefault`.
- `--structure` — дефолт `none` (агенту карта обычно не нужна).
- `--out` без `--append`/`--overwrite` при существующем файле — ошибка (не затираем отчёт).
- `--strict` — любой warning (бинарник/слишком большой/ошибка чтения) → exit 2 до записи.
- Exit: `0` успех · `2` ошибка ввода · `4` ошибка записи.

## Инварианты формата

- Блок: `<<<FILE: rel>>>\n<content>\n<<<END_FILE: rel>>>`; путь в закрывающем обязателен.
- Между блоками: `\n\n`; между секциями: `\n\n---\n\n`.
- Структура: `<file_map>…</file_map>` c корнем — именем каталога проекта.
- Заголовок «Содержимое выбранных файлов:» — только при непустых блоках.
- Порядок: инструкции → структура → файлы.
- Ошибка чтения одного файла — warning, остальные пакуются; `--strict` делает warning фатальным.
- `Binary`/`TooLarge` не пакуются, но попадают в warnings.
- Запись только UTF-8 без BOM; append отделяет новый фрагмент `---`.
- Дубли путей убираются, порядок — по `rel_path` без учёта регистра.

## Зависимости

- `ignore = "0.4"` — обход дерева с каскадным `.gitignore`.
- dev: `tempfile = "3"`.

Ни tauri, ни egui, ни сетевых зависимостей.

## Тесты

```
cd D:/Projects/cross-app-plugins
cargo test -p context-pack-tools        # 27
cargo test -p agent-tools --lib pack::  # 8 (CLI-парсер и execute)
```

## Границы

- Крейт **не** читает инструкции (`doc/*.md`) и **не** кладёт результат в буфер обмена —
  это делает хост.
- Крейт **не** ходит в сеть и не знает про LLM/сессии.
- Пути для записи наружу `--root` не ограничены: `--out` — это отчёт, он может лежать
  где угодно; ограничение `..`/абсолютных относится к **входным** файлам.

## Места для ревьюера

- `src/pack.rs` — `pack` фильтрует статусы и строит структуру; проверьте, что
  `StructureMode::Selected` + `structure_paths: None` даёт карту по `selected`
  (поведение VibeBridge до выноса).
- `src/write.rs:68` — `append_separated`: гарантирует ровно пустую строку и `---`,
  не удваивает разделитель при повторном append.
- `src/scan.rs` — `Cargo.lock` в `GLOBAL_IGNORED_FILES` (решение владельца).
- `src/paths.rs` — `normalize_rel` отвергает `..`-сегменты до canonicalize;
  `resolve_under_root` дополнительно проверяет symlink-выход.
