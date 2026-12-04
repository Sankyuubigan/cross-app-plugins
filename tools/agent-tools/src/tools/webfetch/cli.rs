//! Парсер аргументов `agent-tools webfetch` (вручную, как у `websearch`).
//!   webfetch <URL> [--max-chars N] [--raw] [--timeout SECS]

use crate::exit::Exit;

const USAGE: &str = "\
Использование:
  agent-tools webfetch <URL> [--max-chars N] [--raw] [--timeout SECS]

Опции:
  --max-chars N   лимит символов вывода (3..200000, дефолт 20000)
  --raw           вернуть исходное тело, без HTML→текст
  --timeout SECS  таймаут запроса (дефолт 30)
Тестовый крюк: env AGENT_TOOLS_WEBSEARCH_BASE_URL подменяет origin запроса.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Options {
    pub url: String,
    pub max_chars: usize,
    pub raw: bool,
    pub timeout_ms: u64,
}

pub(crate) fn parse(args: &[String]) -> Result<Options, String> {
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        return Err(format!("help:{USAGE}"));
    }
    let mut url: Option<String> = None;
    let mut max_chars = 20_000usize;
    let mut raw = false;
    let mut timeout_secs = 30u64;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--raw" => raw = true,
            "--max-chars" | "--timeout" => {
                let Some(value) = args.get(i + 1) else {
                    return Err(format!("нет значения для {}", args[i]));
                };
                let n: u64 = value.parse().map_err(|_| format!("не число: {value}"))?;
                if args[i] == "--max-chars" {
                    if !(3..=200_000).contains(&n) {
                        return Err("--max-chars: диапазон 3..200000".into());
                    }
                    max_chars = n as usize;
                } else {
                    if !(1..=300).contains(&n) {
                        return Err("--timeout: диапазон 1..300".into());
                    }
                    timeout_secs = n;
                }
                i += 1;
            }
            other if other.starts_with('-') => return Err(format!("неизвестная опция: {other}")),
            other => {
                if url.is_some() {
                    return Err(format!("лишний аргумент: {other}"));
                }
                url = Some(other.to_string());
            }
        }
        i += 1;
    }
    let url = url.filter(|s| !s.trim().is_empty()).ok_or("нет URL")?;
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("URL должен начинаться с http:// или https://".into());
    }
    Ok(Options {
        url,
        max_chars,
        raw,
        timeout_ms: timeout_secs * 1000,
    })
}

pub(crate) fn run_to_exit(args: &[String]) -> Exit {
    let opts = match parse(args) {
        Ok(o) => o,
        Err(text) => {
            if let Some(usage) = text.strip_prefix("help:") {
                println!("{usage}");
                return Exit::Ok;
            }
            eprintln!("{text}");
            return Exit::Input;
        }
    };

    let request_opts = web_tools::http::RequestOpts {
        method: None,
        headers: Vec::new(),
        body: None,
        timeout_ms: Some(opts.timeout_ms),
        max_bytes: Some(
            opts.max_chars
                .saturating_mul(4)
                .clamp(64 * 1024, 8 * 1024 * 1024),
        ),
        max_redirects: Some(5),
        user_agent: None,
        // webfetch не выполняет SSRF-гард (как и раньше); поле добавлено в
        // RequestOpts позже — без него agent-tools не собирался.
        check_url: None,
    };
    let response =
        match web_tools::runtime().block_on(web_tools::http::request(&opts.url, &request_opts)) {
            Ok(r) => r,
            Err(err) => {
                eprintln!("{}", err.message);
                return Exit::Network;
            }
        };
    if !(200..300).contains(&response.status) {
        eprintln!("HTTP {}: {}", response.status, opts.url);
        return Exit::Network;
    }
    let mut text = if opts.raw {
        response.text
    } else {
        web_tools::http::strip_tags(&response.text)
    };
    if text.chars().count() > opts.max_chars {
        text = text.chars().take(opts.max_chars).collect();
        text.push_str("\n… [обрезано по --max-chars]");
    }
    println!("{text}");
    Exit::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_defaults() {
        let o = parse(&argv(&["https://example.com"])).unwrap();
        assert_eq!(o.url, "https://example.com");
        assert_eq!(o.max_chars, 20_000);
        assert!(!o.raw);
        assert_eq!(o.timeout_ms, 30_000);
    }

    #[test]
    fn rejects_bad_url_and_bad_number() {
        assert!(parse(&argv(&["ftp://example.com"])).is_err());
        assert!(parse(&argv(&["https://example.com", "--timeout", "abc"])).is_err());
    }
}
