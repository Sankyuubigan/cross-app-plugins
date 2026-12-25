//! Инструмент `consult` — эскалация отчёта рабочего агента к умной модели.
//!
//! Концепция: дешёвый рабочий агент заходит в тупик, пишет отчёт и (с согласия
//! пользователя) вызывает этот инструмент. Тот отправляет отчёт умной модели
//! через локальный OpenAI-совместимый шлюз cloud-routers (gateway,
//! `127.0.0.1:20131`, combo `consult`), печатает её ответ и выходит.
//! Ограничений на число вызовов нет.
//!
//! Поток выполнения (`agent-tools consult report.md`):
//!
//! ```text
//! 1. чтение отчёта (файл / `-` / stdin) → пусто или слишком велик: код 2
//! 2. POST /v1/chat/completions → ошибка сети/API: код 3
//! 3. успех → чистый ответ модели в stdout, код 0
//! ```
//!
//! Правила работы агента с инструментом (обязательны):
//! - до составления отчёта всегда проводить поиск в интернете по задаче,
//!   чтобы в отчёт попали актуальные данные;
//! - после получения ответа от Спеца сообщать пользователю в чате простыми
//!   словами, какие корректировки от Спеца были получены.

pub mod cli;
pub mod client;

use std::io::Read;

use clap::Parser;

use crate::exit::Exit;

use self::client::RouterConfig;

/// Системный промпт умной модели (ТЗ).
pub const SYSTEM_PROMPT: &str = "Ты — ведущий эксперт-архитектор. Рабочий агент прислал тебе отчет. Проанализируй проблему и дай четкое, исчерпывающее решение или готовый код без лишней воды.";

/// Дефолтный промт-задание к отчёту (21.12.26, требование владельца): всегда
/// отправляется вместе с отчётом — сначала суть простыми словами, затем
/// детальный ТЗ/план для кодера.
pub const DEFAULT_PROMPT: &str = "Проверь этот отчет. Проверь код нашего проекта и план. Делаем архитектурно чисто и по ССОТ. Сначала напиши суть простыми словами своего ТЗ и плана. Затем напиши детальный ТЗ план для кодера.";

/// Предохранитель на размер отчёта (байт). 250k токенов — это единицы мегабайт;
/// ограничение защищает от бесконечного stdin и от файла-ошибки на десятки гигабайт.
pub const MAX_REPORT_BYTES: u64 = 64 * 1024 * 1024;

/// Разобрать `argv` и выполнить инструмент. Единая точка входа для
/// [`crate::tools::Tool`] — отсюда возвращается и код процесса.
pub fn run(argv: Vec<String>) -> Exit {
    match cli::ConsultParser::try_parse_from(argv) {
        Ok(parsed) => match parsed.command {
            cli::ConsultSub::Consult(args) => execute(&args),
        },
        Err(err) => {
            // clap сам печатает справку/ошибку в нужный поток (--help → stdout).
            let _ = err.print();
            if err.exit_code() == 0 {
                Exit::Ok
            } else {
                Exit::Input
            }
        }
    }
}

/// Сам инструмент: чтение отчёта и запрос к умной модели.
fn execute(args: &cli::ConsultArgs) -> Exit {
    match args.intent() {
        cli::Intent::Ask { report } => {
            let report = match read_report(report.as_deref()) {
                Ok(text) => text,
                Err(err) => {
                    log::error!("consult: отчёт не принят: {}", err);
                    eprintln!("[ОШИБКА ВВОДА] {}", err);
                    return Exit::Input;
                }
            };
            let config =
                RouterConfig::resolve(args.base_url.as_deref(), args.model.as_deref(), None);
            ask(&config, &report)
        }
    }
}

/// Запрос к умной модели (без ограничений на число вызовов).
fn ask(config: &RouterConfig, report: &str) -> Exit {
    log::info!("consult: модель {}, шлюз {}", config.model, config.chat_url());

    let user_message = format!("{DEFAULT_PROMPT}

{report}");
    let answer = match client::ask(config, SYSTEM_PROMPT, &user_message) {
        Ok(answer) => answer,
        Err(err) => {
            log::error!("consult: запрос к эксперту не удался: {}", err);
            eprintln!("[ОШИБКА СЕТИ/API] {}", err);
            return Exit::Network;
        }
    };

    println!("[ОТВЕТ ЭКСПЕРТА]");
    println!();
    println!("{}", answer);
    Exit::Ok
}

/// Ошибка чтения отчёта — всегда ввод (exit 2).
#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    #[error("файл отчёта не найден: {0}")]
    MissingFile(String),
    #[error("не удалось прочитать {what}: {reason}")]
    Read { what: String, reason: String },
    #[error("отчёт ({what}) не является текстом UTF-8")]
    NotUtf8 { what: String },
    #[error("отчёт пуст ({what}) — нечего отправлять эксперту")]
    Empty { what: String },
    #[error("отчёт ({what}) больше {max} байт ({size} байт) — уменьшите его")]
    TooLarge { what: String, max: u64, size: u64 },
}

/// Прочитать отчёт: из файла, из `-` или из stdin. Пустой отчёт — ошибка ввода.
fn read_report(source: Option<&str>) -> Result<String, ReportError> {
    let report = match source.map(str::trim).filter(|s| !s.is_empty()) {
        None => read_stdin()?,
        Some("-") => read_stdin()?,
        Some(path) => read_file(path)?,
    };

    if report.trim().is_empty() {
        return Err(ReportError::Empty {
            what: source.unwrap_or("<stdin>").to_string(),
        });
    }
    Ok(report.trim().to_string())
}

fn read_file(path: &str) -> Result<String, ReportError> {
    let display = path.to_string();
    let metadata = std::fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ReportError::MissingFile(display.clone()),
        _ => ReportError::Read {
            what: display.clone(),
            reason: e.to_string(),
        },
    })?;

    if metadata.is_dir() {
        return Err(ReportError::Read {
            what: display,
            reason: "это каталог, а не файл".to_string(),
        });
    }
    if metadata.len() > MAX_REPORT_BYTES {
        return Err(ReportError::TooLarge {
            what: display,
            max: MAX_REPORT_BYTES,
            size: metadata.len(),
        });
    }

    // Размер известен заранее — выделяем буфер целиком, без роста с перевыделением.
    let mut text = String::with_capacity(metadata.len() as usize);
    let read = std::fs::File::open(path).and_then(|mut file| file.read_to_string(&mut text));
    read.map_err(|e| ReportError::Read {
        what: display,
        reason: e.to_string(),
    })?;
    Ok(text)
}

fn read_stdin() -> Result<String, ReportError> {
    let what = "<stdin>";
    // take(MAX+1): лишний байт отличает «ровно лимит» от «больше лимита» и не
    // даёт втянуть в память бесконечный поток.
    let mut buffer = Vec::new();
    std::io::stdin()
        .lock()
        .take(MAX_REPORT_BYTES + 1)
        .read_to_end(&mut buffer)
        .map_err(|e| ReportError::Read {
            what: what.to_string(),
            reason: e.to_string(),
        })?;

    if buffer.len() as u64 > MAX_REPORT_BYTES {
        return Err(ReportError::TooLarge {
            what: what.to_string(),
            max: MAX_REPORT_BYTES,
            size: buffer.len() as u64,
        });
    }
    String::from_utf8(buffer).map_err(|_| ReportError::NotUtf8 {
        what: what.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_limit_fits_large_prompts() {
        // 250k токенов — единицы мегабайт; предохранитель обязан быть заметно выше.
        const _: () = assert!(MAX_REPORT_BYTES > 8 * 1024 * 1024);
    }

    #[test]
    fn system_prompt_is_the_specified_one() {
        assert!(SYSTEM_PROMPT.starts_with("Ты — ведущий эксперт-архитектор."));
        assert!(SYSTEM_PROMPT.contains("без лишней воды"));
    }

    #[test]
    fn default_prompt_is_the_owners_standing_query() {
        assert!(DEFAULT_PROMPT.contains("Проверь этот отчет"));
        assert!(DEFAULT_PROMPT.contains("суть простыми словами"));
        assert!(DEFAULT_PROMPT.contains("детальный ТЗ план для кодера"));
    }

    #[test]
    fn missing_file_is_an_input_error() {
        let err = read_report(Some("definitely-missing-report.md")).expect_err("файла нет");
        assert!(matches!(err, ReportError::MissingFile(_)));
    }

    #[test]
    fn directory_is_not_a_report() {
        let dir = std::env::temp_dir();
        let err = read_report(Some(&dir.display().to_string())).expect_err("каталог — не отчёт");
        assert!(matches!(err, ReportError::Read { .. }));
    }

    #[test]
    fn read_file_roundtrip() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "agent_tools_report_{}_{nanos}.md",
            std::process::id()
        ));
        std::fs::write(&path, "  отчёт агента  ").expect("записать временный отчёт");

        let text = read_report(Some(&path.display().to_string())).expect("прочитать отчёт");

        assert_eq!(text, "отчёт агента", "крайние пробелы срезаются");
        let _ = std::fs::remove_file(&path);
    }
}
