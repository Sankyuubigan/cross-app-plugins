# excel-tools (L1 — SSOT-ядро, Tauri-free)

**Назначение:** Единственная реализация работы с `.xlsx`: декларативный движок
операций над книгой (`op` → изменения `umya-spreadsheet`), статические QA-гейты
формул, чтение структуры/диапазонов, пересчёт и PDF-рендер через LibreOffice,
конвертация CSV/TSV ↔ XLSX. Чистый Rust — без Tauri, без Python и скриптовых
движков; линкуется в хост-приложение и в CLI `agent-tools`.

**Кто использует:**
- L3 host: `D:\Projects\king_orch_3\src-tauri\src\infra\tools\excel\mod.rs` —
  6 тулов `excel_inspect / excel_read / excel_apply / excel_audit / excel_render /
  excel_convert` (константа `EXCEL_TOOL_NAMES`), тонкий адаптер поверх ядра.
- Диспетчеризация в хосте: `src-tauri\src\domain\orchestrator\dispatch.rs:1296`
  (excel-ветка, grant `meta == "excel"`); инъекция схем — `domain\orchestrator\mod.rs:1248`,
  `api\chat.rs:771`.
- Конфиг хоста: `src-tauri\src\infra\config.rs:173` — ключ `libreoffice_path`
  (передаётся в `detect_soffice`).
- Агент: `agents\excel\backend\excel_operator.md` (frontmatter `tools: excel_*`);
  граф `agents\excel\transitions\excel-flow.yaml`.

**Публичный API:**
- `ExcelError` — человекочитаемые ошибки (FileNotFound / UnsupportedFormat / Read / Write / Usage / OpFailed / SofficeNotDetected / Soffice / Convert).
- `check_editable`, `open_workbook`, `save_workbook` — открыть/сохранить книгу с проверкой формата.
- `parse_cell_addr`, `parse_range`, `split_sheet_range`, `column_letter`, `column_number`, `cell_address` — адресация ячеек.
- `EDITABLE_EXTENSIONS`, `VERSION`.
- `ops::apply_ops`, `ops::ensure_new_book_sheets`, `ops::Op`, `ops::CellStyle` — движок операций.
- `pipeline::apply` (`ApplyRequest`), `pipeline::audit`, `pipeline::unique_output_path`, `pipeline::unique_pdf_path`, `pipeline::sanitize_stem`, `pipeline::APPLY_STATUS_DELIVERED`.
- `qa::static_issues`, `qa::scan_error_values`, `qa::forbidden_function_hits`, `qa::external_ref_hits`, `qa::Issue`, `qa::FORBIDDEN_FUNCTIONS`, `qa::EXCEL_ERROR_VALUES`.
- `inspect::structure`, `inspect::read_range`, `inspect::read_range_of_book`, `inspect::MAX_READ_CELLS`.
- `soffice::detect_soffice`, `soffice::ensure_recalc_macro`, `soffice::recalc_and_save`, `soffice::render_pdf`, `soffice::DEFAULT_TIMEOUT`.
- `convert::csv_to_xlsx`, `convert::xlsx_to_csv`, `convert::ConversionSummary`.

**Модули:**

| Файл | Ответственность |
|------|-----------------|
| `lib.rs` | Типы/`ExcelError`, адресация, `check_editable`/`open_workbook`/`save_workbook`, `EDITABLE_EXTENSIONS` |
| `ops.rs` | Движок операций над книгой: `Op` (`add_sheet`/`delete_sheet`/`set_cell`/`set_rows`/`format_range`/`add_table`/`add_chart`/…) → umya |
| `ops_bulk.rs` | Массовые блочные операции (`set_rows`/`format_range`/`add_table`); потолок `MAX_BULK_CELLS = 100_000` |
| `qa.rs` | Статические QA-гейты формул (запрещённые функции, внешние ссылки, `#REF!`) + скан 7 ошибок значений |
| `inspect.rs` | Структура книги и чтение диапазонов; `MAX_READ_CELLS = 2000` |
| `pipeline.rs` | Атомарные `apply`/`audit`: гейты, удаление провального файла, пересчёт |
| `soffice.rs` | Детект LibreOffice, установка recalc-макроса, пересчёт, PDF-рендер |
| `convert.rs` | CSV/TSV ↔ XLSX; кодировки UTF-8 (BOM) / Windows-1251 |

**Контракты и инварианты:**
- **Preserve-first**: исходник только читается; результат — новый файл.
- Формат: редактируется только `.xlsx`; `.xls`/`.xlsm`/`.ods` — честный отказ с причиной (`lib.rs:69`).
- Провал QA-гейта → файл удаляется, агенту возвращается список проблем: `pipeline.rs:140-149` (статика), `pipeline.rs:171-181` (ошибки после пересчёта).
- Доставка только в статусах `ok_recalced` / `ok_without_recalc` / `ok_with_issues` (`pipeline.rs:22`).
- Запрещённые динамические функции Excel 365 (`qa.rs:24`), внешние ссылки (`qa.rs:145`), `#REF!` в формуле (`qa.rs:103`).
- Кэш значений осмыслен только после пересчёта: у свежезаписанных формул его нет (`qa.rs:154-156`).
- Строки с ведущим нулём и телефоны (`+7…`) остаются текстом (`convert.rs:143-148`).

**Зависимости:** `umya-spreadsheet 3.1`, `serde`/`serde_json`, `thiserror`, `log`, `csv 1`, `encoding_rs 0.8` — все pure Rust. Внешние инструменты (не зависимости): LibreOffice `soffice.exe` (детект + честный отказ, `soffice.rs:26`); `taskkill` для остановки зависшего soffice по конкретному PID (`soffice.rs:247`).

**Тесты:** 53 теста (`#[test]`). Юнит — адресация (`lib.rs`), `ops`/`ops_bulk`/`qa`/`convert` на синтетических книгах, пайплайн `apply`/`audit` (`pipeline.rs`); soffice-тесты честно пропускаются, если LibreOffice не установлен (`soffice.rs:278`). Команда: `cargo test -p excel-tools`.

**Границы (что крейт НЕ делает):**
- Не решает, какие файлы читать/писать — гейт источников и каталог результатов задаёт хост (§00.2); ядро знает только аргументы.
- Не правит исходник in-place и не открывает FFI/скриптовых движков.
- Не устанавливает и не бандлит LibreOffice; не знает exe-путей и структуры конфига хоста.

**Места для ревьюера:**
- `soffice.rs:148`, `soffice.rs:173` — `Command::new(soffice)` спавн внешней программы (путь от хоста); `soffice.rs:213` `spawn()`; `soffice.rs:211` `creation_flags(0x08000000)`.
- `soffice.rs:247` — `taskkill /F /T /PID <pid>`: убивается конкретный PID собственного ребёнка (правило 0.3 про запрет `/IM` соблюдено — по имени не убивает).
- `soffice.rs:117`, `soffice.rs:128`, `soffice.rs:136` — запись recalc-макроса в профиль пользователя `%APPDATA%\LibreOffice\4\user\basic\Standard` (вне каталога результатов; идемпотентно, `soffice.rs:113`).
- `lib.rs:118` — `create_dir_all(parent)` в `save_workbook`: ядро пишет туда, куда укажет хост (произвольный путь — на совести вызывающего).
- `pipeline.rs:229` — `fs::copy(source, copy_path)` в `audit`; `pipeline.rs:142`, `:173`, `:262` — best-effort `remove_file`.
- `inspect.rs:150` — `expect("объект создан выше")` и `convert.rs:109` — `expect("new_file содержит лист")`: инварианты локального построения, не ввод пользователя.
- Глобального стейта и `unsafe` в крейте нет (проверено поиском по `src`).
