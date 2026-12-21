//! Разбор аргументов `agent-tools audit` (L0, clap).
//!
//! Подкоманды: `gate` (сверка с baseline.json) и режим по умолчанию — полный
//! отчёт аудита. Все флаги пробрасываются в `audit_tools::cli` без изменений:
//! единственное место разбора — L1, у обёртки своих флагов нет (SSOT).

use clap::Parser;

use crate::exit::Exit;

/// Сырой захват хвоста аргументов: флаги L1 (`--root`, `--json`, …) clap
/// не разбирает и не должен — иначе справка и валидация разъедутся с L1.
#[derive(Debug, Parser)]
#[command(
    name = "audit",
    bin_name = "agent-tools audit",
    about = "Статический аудит мёртвого кода: отчёт (schema=1) и гейт по baseline.json",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct AuditParser {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
}

pub(crate) fn run_to_exit(rest: &[String]) -> Exit {
    let parsed =
        AuditParser::parse_from(std::iter::once("audit".to_string()).chain(rest.iter().cloned()));
    let args = parsed.args;

    // Пустой вызов — справка, а не молчаливый аудит текущего каталога.
    let forwarded: Vec<String> = match args.first().map(String::as_str) {
        None => vec!["--help".to_string()],
        // Подкоманды L1 пробрасываем как есть; всё остальное — флаги отчёта.
        Some("gate") | Some("audit") | Some("code-audit") => args,
        _ => {
            let mut v = vec!["audit".to_string()];
            v.extend(args);
            v
        }
    };

    // L1 сам печатает отчёт/JSON/справку и возвращает контракт 0/1/2.
    let code = audit_tools::cli::parse_and_run(&forwarded);
    match code {
        0 => Exit::Ok,
        1 => Exit::LimitExceeded, // гейт: регрессия — агент обязан остановиться
        _ => Exit::Input,          // 2: ошибка аргументов/конфига/baseline
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_without_subcommand_are_forwarded_as_report() {
        // clap захватывает хвост целиком (trailing_var_arg + hyphen values).
        let parsed = AuditParser::parse_from([
            "audit",
            "--root",
            "D:/x",
            "--json",
        ]);
        assert_eq!(parsed.args, vec!["--root", "D:/x", "--json"]);
    }
}
