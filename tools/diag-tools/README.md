# diag-tools (L1 — SSOT-ядро, Tauri-free)

**Назначение:** Единственная реализация диагностики Windows: статический аудит
системы (железо/память, настройки ядра HVCI/TDR, файл подкачки, драйверы,
процессы), криминалистика прошлых сбоев (журнал Windows, `LiveKernelReports`,
`Minidump`, краши приложений) и «чёрный ящик» — фоновый мониторинг с
принудительным сбросом каждой строки на носитель (`sync_all`). Чистый Rust (без
Tauri, без C-компиляции), целевая платформа — Windows.

**Кто использует:**
- L3 host: `D:\Projects\king_orch_3\src-tauri\src\infra\tools\diag\mod.rs` —
  3 тула `diag_snapshot / diag_recorder_start / diag_recorder_stop`
  (константа `DIAG_TOOL_NAMES`), тонкий адаптер поверх ядра.
- Диспетчеризация: `src-tauri\src\domain\orchestrator\dispatch.rs:1870`
  (diag-ветка); инъекция схем — `domain\orchestrator\mod.rs:1265`.
- Агент: `agents\diagnostics\backend\diag_specialist.md` (frontmatter `tools: diag_*`);
  граф `agents\diagnostics\transitions\diagnostics-flow.yaml`.

**Публичный API:**
- `Section` (title / status / body), `CheckStatus` (Ok / Findings / Failed), `Section::new_ok`, `Section::new_findings`, `Section::new_failed`, `Section::status_str`, `VERSION`.
- `snapshot::run_snapshot(diag_dir) -> Diagnosis`, `Diagnosis::render()`, `snapshot::recorder_logs_section`.
- `identity::os_section`, `identity::cpu_section`, `identity::memory_section`, `identity::video_section`.
- `kernel::hvci_section`, `kernel::tdr_section`, `kernel::third_party_drivers_section`.
- `dumps::dumps_sections`.
- `eventlog::system_events_section`, `eventlog::app_events_section`.
- `processes::processes_section`.
- `recorder::RecorderConfig`, `RecorderControl`, `StopSummary`, `start_recording`, `stop_recording`, `read_log_tail`, `latest_log`, `FILE_PREFIX`.
- `sys_helpers::run_powershell`, `sys_helpers::is_elevated`, `DEFAULT_POWERSHELL_TIMEOUT`.

**Модули:**

| Файл | Ответственность |
|------|-----------------|
| `lib.rs` | Типы отчёта: `Section`, `CheckStatus`, конструкторы, `status_str`, `VERSION` |
| `snapshot.rs` | Сборка полного снапшота из независимых секций + рендер; секция свежих логов рекордера |
| `identity.rs` | ОС/ЦП/ОЗУ/своп (sysinfo), файл подкачки (реестр), видеокарта (PowerShell `Win32_VideoController`) |
| `kernel.rs` | Реестр: HVCI (целостность памяти), TDR-тайминги, сторонние драйверы |
| `dumps.rs` | `LiveKernelReports` / `Minidump` / `MEMORY.DMP` — свежие дампы ядра |
| `eventlog.rs` | Журнал Windows (System/Application) за 72 ч через `Get-WinEvent` |
| `processes.rs` | Топ-N процессов по ЦП и ОЗУ (sysinfo) |
| `recorder.rs` | «Чёрный ящик»: фоновый поток, `sync_all` каждой строки, детектор спавна, авто-лимиты |
| `sys_helpers.rs` | `run_powershell` (таймаут + UTF-8 форс), детект прав администратора (`net session`) |
| `recorder_tests.rs` | Юнит-инварианты рекордера (подключён через `#[path]`, `recorder.rs:485`) |

**Контракты и инварианты:**
- Секции независимы: отказ одной не роняет отчёт и не глотается молча — свой статус `Failed` с причиной в теле (`lib.rs:81`, `snapshot.rs:1-6`).
- «Программа не врёт»: пустой журнал/нет прав/недоступный `net.exe` — честный статус, а не «проблем нет» (`eventlog.rs:10-14`, `dumps.rs:4-7`).
- Рекордер: каждая строка проходит `sync_all` на носитель (`recorder.rs:133`); авто-остановка по времени (`recorder.rs:453`) и по размеру файла (`recorder.rs:463`).
- `PowerShell` форсируется в UTF-8 префиксом `[Console]::OutputEncoding` (`sys_helpers.rs:27`); таймаут убивает процесс (`sys_helpers.rs:78-80`).
- Имя файла рекордера — SSOT по содержимому каталога, без скрытых счётчиков (`recorder.rs:140-158`).
- Интервал рекордера ниже `sysinfo::MINIMUM_CPU_UPDATE_INTERVAL` — простой отказ (`recorder.rs:168`).

**Зависимости:** `sysinfo`, `chrono`, `thiserror`, `log`, `winreg 0.52` — все pure Rust. Внешние инструменты (не зависимости): `powershell.exe` (запуск с `-ExecutionPolicy Bypass`, `sys_helpers.rs:52`); `net.exe session` для пробы прав администратора (`sys_helpers.rs:129`).

**Тесты:** 31 тест (`#[test]`). Покрывают честность секций (`lib.rs`, `snapshot.rs`), троттлинг/лимиты рекордера (`recorder_tests.rs`), реестровые проверки (`kernel.rs`, `identity.rs`), PowerShell (`sys_helpers.rs`), журнал (`eventlog.rs`), дампы/процессы. Часть живых тестов (`snapshot_has_all_sections…`, `powershell_runs_simple_command`) обращаются к реальной системе. Команда: `cargo test -p diag-tools`.

**Границы (что крейт НЕ делает):**
- Не читает произвольные файлы диска и не решает, куда писать — каталог «чёрного ящика» задаёт хост.
- Не ведёт реестр живущих рекордеров (host-side state; хост хранит `RecorderControl` и останавливает поток перед повторным запуском — `recorder.rs:160-164`).
- Не собирает runtime-логи самого приложения-потребителя (маркеры оркестратора живут в логах хоста).
- Не паникует на не-Windows: реестр/журнал → статус `Failed` с причиной.

**Места для ревьюера:**
- `sys_helpers.rs:52` — `Command::new("powershell")` c `-ExecutionPolicy Bypass -Command <скрипт>`: скрипт собирается строкой (скрипты — константы модулей, не ввод пользователя, но это точка инъекции, если вход когда-либо станет динамическим).
- `sys_helpers.rs:129` — `Command::new("net")` для пробы прав; `sys_helpers.rs:68-69` — `expect("… piped выше")` на `stdout/stderr` (инвариант `Stdio::piped()`, паники нет).
- `recorder.rs:229`, `:230`, `:348`, `:355`, `:459`, `:470` — `Mutex::lock().unwrap()`: при панике потока рекордера с зажатым мьютексом последующий `stop_recording` упадёт на poisoned-lock (риск отравления мьютекса).
- `recorder.rs:190` — `thread::spawn` фонового потока; владение `JoinHandle` — в `RecorderControl` (join в `stop_recording`, `recorder.rs:222-227`).
- `dumps.rs:98`, `dumps.rs:102` — `read_dir` по `C:\Windows\LiveKernelReports` / `C:\Windows\Minidump` (системные пути зашиты; без прав — честный Failed).
- `kernel.rs:23`, `identity.rs:125` — чтение `HKEY_LOCAL_MACHINE` через `winreg` (реестр, системные подключи).
- `snapshot.rs:26` — `System::new_all()` в `run_snapshot` (блокирующая сборка sysinfo на весь снапшот).
- Глобального стейта и `unsafe` в крейте нет (проверено поиском по `src`); рекордера-реестр — на стороне хоста, не здесь.
