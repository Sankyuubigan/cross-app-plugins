//! `audit` — L0-обёртка над L1-крейтом `audit-tools` (ТЗ спеца v2.1, этап 6).
//!
//! Тонкая по построению: здесь нет ни измерений, ни гейт-логики — только разбор
//! подкоманды (`agent-tools audit ...` — отчёт, `agent-tools audit gate ...` —
//! гейт) и проброс флагов в `audit_tools::cli`. L1 при этом НЕ зависит от
//! agent-tools (нет цикла Cargo) и не линкуется в хост-приложения.
//!
//! Коды возврата: 0 — ок; 1 — регрессия гейта (числовой контракт agent-tools
//! «агент обязан остановиться»); 2 — ошибка ввода/конфига/baseline.

pub(crate) mod cli;

use crate::exit::Exit;

/// Точка входа реестра: argv[0] — бинарь, argv[1] — `audit`.
pub(crate) fn run(args: Vec<String>) -> Exit {
    cli::run_to_exit(args.get(2..).unwrap_or(&[]))
}
