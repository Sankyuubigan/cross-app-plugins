//! Парсер и исполнитель `agent-tools tokens`.
//!
//! Сценарий: агент собрал контекст-пак (`agent-tools pack`) или просто md-файл
//! и хочет знать, сколько токенов уйдёт модели:
//!   agent-tools tokens pack.md
//!   agent-tools tokens --json pack.md other.md
//!   cat pack.md | agent-tools tokens -
//!
//! Считается весь текст целиком (`add_special_tokens = false`) — токенизатором
//! gemma-4-262k, тем же словарём, что у семейства Gemini. Офлайн, без сети.
//! По умолчанию переводы строк нормализуются (`\r\n` → `\n`) — так текст видит
//! сайт/чат; `--raw` считает файл байт в байт (для отладки и «что реально в файле»).

use std::io::Read;
use std::path::{Path, PathBuf};

use token_count_tools::{count_text, count_text_normalized, TokenCount, TOKENIZER_NAME};

use crate::exit::Exit;

const USAGE: &str = "\
Использование:
  agent-tools tokens FILE.md [FILE2.md ...]
  agent-tools tokens -                  # текст из stdin
  agent-tools tokens --json pack.md

Опции:
  --json       машинный вывод: токенизатор, по файлам, итог
  --raw        считать файл байт в байт (без нормализации CRLF; по умолчанию — как сайт)
  -h, --help   эта справка

Аргументы:
  FILE         любой файл UTF-8 (обычно контекст-пак от `agent-tools pack`)
  -            stdin вместо файла

Контракт:
  - считаем весь текст целиком, add_special_tokens=false (без служебных токенов);
  - по умолчанию переводы строк нормализуются как в браузере/чате (`\\r\\n` и `\\r` → `\\n`):
    Windows-файл с CRLF иначе завышает счёт на ~5%;
  - `--raw` — счёт исходных байтов (без нормализации); если в файле были CRLF,
    human-вывод покажет оба числа;
  - токенизатор gemma-4-262k — 262k BPE семьи Gemini (Gemma 2/3/4), офлайн,
    встроен в бинарник; всему остальному контексту модели прибавляются свои
    служебные токены, у Gemini это ~десятки — на фоне пака ими пренебрегают;
  - 0 успех / 2 ввод (нет аргументов, файла, не UTF-8) / 4 сбой токенизатора.";
const STDIN_NAME: &str = "<stdin>";

/// Разобранные аргументы.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Options {
    pub paths: Vec<PathBuf>,
    pub json: bool,
    /// Считать байт в байт (без нормализации переводов строк).
    pub raw: bool,
}

/// Один посчитанный источник.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub path: String,
    pub count: TokenCount,
}

/// Итог по всем источникам.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Report {
    pub entries: Vec<Entry>,
    pub tokens: usize,
    pub chars: usize,
    /// Сумма токенов исходных байтов (для файлов, где нормализация что-то изменила).
    pub raw_tokens: usize,
}

pub(crate) fn parse(args: &[String]) -> Result<Options, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Err(format!("help:{USAGE}"));
    }
    let mut opts = Options::default();
    for arg in args {
        match arg.as_str() {
            "--json" => opts.json = true,
            "--raw" => opts.raw = true,
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("неизвестная опция: {other}"))
            }
            other => opts.paths.push(PathBuf::from(other)),
        }
    }
    if opts.paths.is_empty() {
        return Err(
            "нет файлов: укажите путь или `-` для stdin (справка: tokens --help)".to_string(),
        );
    }
    Ok(opts)
}

pub(crate) fn run_to_exit(args: &[String]) -> Exit {
    let opts = match parse(args) {
        Ok(opts) => opts,
        Err(text) => {
            if let Some(usage) = text.strip_prefix("help:") {
                println!("{usage}");
                return Exit::Ok;
            }
            eprintln!("{text}");
            return Exit::Input;
        }
    };
    match execute(&opts) {
        Ok(report) => {
            emit(&report, opts.json);
            Exit::Ok
        }
        Err((exit, message)) => {
            eprintln!("{message}");
            exit
        }
    }
}

/// Посчитать все источники из разобранных аргументов.
pub(crate) fn execute(opts: &Options) -> Result<Report, (Exit, String)> {
    let mut entries: Vec<Entry> = Vec::with_capacity(opts.paths.len());
    // stdin читаем один раз: повторный `-` в аргументах даёт тот же текст.
    let mut stdin_count: Option<TokenCount> = None;
    for path in &opts.paths {
        let entry = if path.as_os_str() == "-" {
            let count = match stdin_count {
                Some(count) => count,
                None => {
                    let count = count_stdin(opts.raw).map_err(internal)?;
                    stdin_count = Some(count);
                    count
                }
            };
            Entry {
                path: STDIN_NAME.to_string(),
                count,
            }
        } else {
            Entry {
                path: path.display().to_string(),
                count: count_path(path, opts.raw)?,
            }
        };
        entries.push(entry);
    }
    let tokens = entries.iter().map(|e| e.count.tokens).sum();
    let chars = entries.iter().map(|e| e.count.chars).sum();
    let raw_tokens = entries
        .iter()
        .map(|e| e.count.raw_tokens.unwrap_or(e.count.tokens))
        .sum();
    Ok(Report {
        entries,
        tokens,
        chars,
        raw_tokens,
    })
}

/// Файл: чтение UTF-8 — ошибка ввода, токенизация — внутренняя.
fn count_path(path: &Path, raw: bool) -> Result<TokenCount, (Exit, String)> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| (Exit::Input, format!("{}: {e}", path.display())))?;
    if raw {
        count_text(&text).map_err(internal)
    } else {
        count_text_normalized(&text).map_err(internal)
    }
}

fn count_stdin(raw: bool) -> Result<TokenCount, String> {
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|e| format!("stdin: {e} (ожидается UTF-8)"))?;
    if raw {
        count_text(&text)
    } else {
        count_text_normalized(&text)
    }
}

fn internal(message: String) -> (Exit, String) {
    (Exit::Internal, message)
}

/// Символов на токен (`0.0` для пустого текста).
fn chars_per_token(count: TokenCount) -> f64 {
    if count.tokens == 0 {
        return 0.0;
    }
    count.chars as f64 / count.tokens as f64
}

/// Печать отчёта: человекочитаемо или JSON.
pub(crate) fn emit(report: &Report, json: bool) {
    if json {
        let files: Vec<serde_json::Value> = report
            .entries
            .iter()
            .map(|e| {
                let mut value = serde_json::json!({
                    "path": e.path,
                    "tokens": e.count.tokens,
                    "chars": e.count.chars,
                });
                if let Some(raw) = e.count.raw_tokens {
                    value["raw_tokens"] = serde_json::json!(raw);
                }
                value
            })
            .collect();
        let payload = serde_json::json!({
            "tokenizer": TOKENIZER_NAME,
            "files": files,
            "tokens": report.tokens,
            "chars": report.chars,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
        return;
    }
    for entry in &report.entries {
        match entry.count.raw_tokens {
            Some(raw) => println!(
                "{}: {} токенов, {} символов ({:.2} симв/токен); без нормализации CRLF — {}",
                entry.path,
                entry.count.tokens,
                entry.count.chars,
                chars_per_token(entry.count),
                raw
            ),
            None => println!(
                "{}: {} токенов, {} символов ({:.2} симв/токен)",
                entry.path,
                entry.count.tokens,
                entry.count.chars,
                chars_per_token(entry.count)
            ),
        }
    }
    if report.entries.len() > 1 {
        let raw_note = if report.raw_tokens != report.tokens {
            format!("; без нормализации CRLF — {}", report.raw_tokens)
        } else {
            String::new()
        };
        println!(
            "итого: {} файлов, {} токенов, {} символов{}",
            report.entries.len(),
            report.tokens,
            report.chars,
            raw_note
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn help_wins_over_paths() {
        let err = parse(&argv(&["--help", "a.md"])).unwrap_err();
        assert!(err.starts_with("help:"), "{err}");
        assert!(err.contains("gemma-4-262k"), "{err}");
    }

    #[test]
    fn no_paths_is_input_error() {
        let err = parse(&argv(&[])).unwrap_err();
        assert!(err.contains("нет файлов"), "{err}");
        assert!(!err.starts_with("help:"), "{err}");
    }

    #[test]
    fn unknown_option_rejected() {
        let err = parse(&argv(&["--tokens", "a.md"])).unwrap_err();
        assert!(err.contains("--tokens"), "{err}");
    }

    #[test]
    fn parses_paths_json_raw_and_stdin() {
        let o = parse(&argv(&["--json", "--raw", "a.md", "-", "b.md"])).unwrap();
        assert!(o.json);
        assert!(o.raw);
        assert_eq!(
            o.paths,
            [
                PathBuf::from("a.md"),
                PathBuf::from("-"),
                PathBuf::from("b.md")
            ]
        );
    }

    #[test]
    fn counts_single_file() {
        let dir = tempdir().unwrap();
        let path = write(dir.path(), "pack.md", "hello world");
        let report = execute(&Options {
            paths: vec![path.clone()],
            json: false,
            raw: false,
        })
        .unwrap();
        assert_eq!(report.tokens, 2);
        assert_eq!(report.chars, 11);
        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].path, path.display().to_string());
    }

    #[test]
    fn sums_several_files() {
        let dir = tempdir().unwrap();
        let a = write(dir.path(), "a.md", "hello world");
        let b = write(dir.path(), "b.md", "Привет, мир!");
        let report = execute(&Options {
            paths: vec![a, b],
            json: true,
            raw: false,
        })
        .unwrap();
        assert_eq!(report.tokens, 6);
        assert_eq!(report.chars, 11 + 12);
    }

    #[test]
    fn crlf_file_is_counted_like_site_by_default() {
        let dir = tempdir().unwrap();
        let path = write(dir.path(), "win.md", "a\r\nb");
        let site = execute(&Options {
            paths: vec![path.clone()],
            json: false,
            raw: false,
        })
        .unwrap();
        assert_eq!(site.tokens, 3);
        assert_eq!(site.entries[0].count.raw_tokens, Some(4));
        assert_eq!(site.raw_tokens, 4);

        let raw = execute(&Options {
            paths: vec![path],
            json: false,
            raw: true,
        })
        .unwrap();
        assert_eq!(raw.tokens, 4);
        assert_eq!(raw.entries[0].count.raw_tokens, None);
    }

    #[test]
    fn missing_file_is_input_error() {
        let dir = tempdir().unwrap();
        let err = execute(&Options {
            paths: vec![dir.path().join("nope.md")],
            json: false,
            raw: false,
        })
        .unwrap_err();
        assert_eq!(err.0, Exit::Input);
        assert!(err.1.contains("nope.md"), "{}", err.1);
    }

    #[test]
    fn non_utf8_file_is_input_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bin.md");
        std::fs::write(&path, [0x80, 0x81, 0xff]).unwrap();
        let err = execute(&Options {
            paths: vec![path],
            json: false,
            raw: false,
        })
        .unwrap_err();
        assert_eq!(err.0, Exit::Input);
    }

    #[test]
    fn chars_per_token_handles_empty() {
        assert_eq!(
            chars_per_token(TokenCount {
                tokens: 0,
                chars: 0,
                raw_tokens: None
            }),
            0.0
        );
        assert!(
            (chars_per_token(TokenCount {
                tokens: 2,
                chars: 11,
                raw_tokens: None
            }) - 5.5)
                .abs()
                < f64::EPSILON
        );
    }
}
