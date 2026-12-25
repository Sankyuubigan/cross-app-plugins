//! Аргументы сабкоманды `consult`.
//!
//! Отчёт принимается позиционным аргументом (`agent-tools consult report.md`),
//! при его отсутствии читается stdin (`cat report.md | agent-tools consult`).
//! Явное `-` означает «читать stdin» — привычная для Unix-инструментов форма,
//! которой удобно пользоваться агенту.
//!
//! Ограничений на число вызовов нет: `consult` можно вызывать сколько нужно.
//! Флаги `--model/--base-url` перекрывают одноимённые переменные окружения.

use clap::{Args, Parser, Subcommand};

/// Способ разбора одной сабкоманды: имя программы + имя инструмента + аргументы.
///
/// Отдельная обёртка нужна потому, что `Parser` требует собственного `Command`,
/// а `consult` — лишь `Args` (его разбирает `Tool::run` как раз подкоманду).
#[derive(Debug, Parser)]
#[command(name = "agent-tools", bin_name = "agent-tools")]
pub struct ConsultParser {
    #[command(subcommand)]
    pub command: ConsultSub,
}

/// Подкоманды инструмента — пока одна, но список уже открыт для расширения.
#[derive(Debug, Subcommand)]
pub enum ConsultSub {
    /// Отправить отчёт рабочего агента умной модели.
    #[command(
        about = ABOUT,
        long_about = "Отправляет отчёт рабочего агента умной модели через локальный \
OpenAI-совместимый шлюз cloud-routers (gateway, 127.0.0.1:20131, combo consult). \
Ограничений на число вызовов нет.\n\n\
Правила работы с инструментом (обязательны):\n\
1. До составления отчёта всегда проводи поиск в интернете по задаче, чтобы в отчёт \
попали актуальные данные.\n\
2. После получения ответа от Спеца сообщай пользователю в чате простыми словами, \
какие корректировки от Спеца были получены."
    )]
    Consult(ConsultArgs),
}

#[derive(Debug, Args, Clone)]
pub struct ConsultArgs {
    /// Файл с отчётом рабочего агента. `-` или отсутствие аргумента — stdin.
    #[arg(value_name = "REPORT")]
    pub report: Option<String>,

    /// Базовый адрес шлюза cloud-routers/gateway (перекрывает ROUTER_BASE_URL).
    #[arg(long, value_name = "URL")]
    pub base_url: Option<String>,

    /// Имя умной модели/combo (перекрывает SMART_MODEL_NAME; по умолчанию consult).
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
}

/// Что должен сделать вызов: отправить отчёт к модели.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    /// Отправить отчёт умной модели.
    Ask { report: Option<String> },
}

impl ConsultArgs {
    /// Разобрать намерение из аргументов.
    pub fn intent(&self) -> Intent {
        Intent::Ask {
            report: self.report.clone(),
        }
    }
}

/// Справка по инструменту (используется в тексте ошибок ввода).
pub const ABOUT: &str = "Отправить отчёт рабочего агента умной модели через шлюз cloud-routers (gateway)";

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(extra: &[&str]) -> Result<ConsultArgs, clap::Error> {
        let mut argv = vec!["agent-tools", "consult"];
        argv.extend_from_slice(extra);
        ConsultParser::try_parse_from(argv).map(|parsed| match parsed.command {
            ConsultSub::Consult(args) => args,
        })
    }

    #[test]
    fn report_is_positional() {
        let args = parse(&["report.md"]).expect("разбор отчёта");
        assert_eq!(args.report.as_deref(), Some("report.md"));
        assert_eq!(
            args.intent(),
            Intent::Ask {
                report: Some("report.md".into())
            }
        );
    }

    #[test]
    fn without_report_asks_stdin() {
        let args = parse(&[]).expect("разбор без отчёта");
        assert_eq!(args.intent(), Intent::Ask { report: None });
    }

    #[test]
    fn dash_means_stdin() {
        let args = parse(&["-"]).expect("разбор `-`");
        assert_eq!(args.report.as_deref(), Some("-"));
    }

    #[test]
    fn overrides_are_parsed() {
        let args = parse(&[
            "--model",
            "google-low-tier",
            "--base-url",
            "http://127.0.0.1:20131/v1",
        ])
        .expect("разбор перекрытий");

        assert_eq!(args.model.as_deref(), Some("google-low-tier"));
        assert_eq!(args.base_url.as_deref(), Some("http://127.0.0.1:20131/v1"));
    }

    #[test]
    fn removed_limit_flags_are_rejected() {
        assert!(parse(&["--status"]).is_err());
        assert!(parse(&["--reset"]).is_err());
        assert!(parse(&["--set-limit", "10"]).is_err());
        assert!(parse(&["--state-file", "state.json"]).is_err());
    }

    #[test]
    fn about_is_not_empty() {
        assert!(!ABOUT.is_empty());
    }
}
