//! `GithubSearch` — порт `src-tauri/mcp_servers/github_search.ts` 1-в-1.
//!
//! GitHub REST search API (`api.github.com/search/{repositories|issues|commits}`),
//! без API-ключей. Лимит без токена — 10 поисковых запросов/мин
//! (заголовок `X-RateLimit-Remaining`), при превышении — честная ошибка.
//! User-Agent обязателен: без него GitHub отвечает 403.

use serde_json::Value;
use web_tools::http::{js_encode_uri_component, request, RequestOpts};

use crate::{clip, field, ResearchError};

pub const NAME: &str = "GithubSearch";

const API: &str = "https://api.github.com";
/// UA обязателен (без него GitHub отвечает 403). Нейтральный по правилу
/// репозитория плагинов — имя capability, а не продукта (в TS стоял
/// `king-orch-research/1.0`; строка уходит только на провод, на вывод не влияет).
const UA: &str = "research-tools/0.1 (keyless search)";

const PER_PAGE_DEFAULT: i64 = 8;
const PER_PAGE_MAX: i64 = 15;
const TIMEOUT_MS: u64 = 15_000;
const MAX_BYTES: usize = 2 * 1024 * 1024;

const EMPTY: &str =
    "По запросу ничего не найдено. Попробуй другие ключевые слова или сократи запрос.";

/// Разбор аргументов → (query, kind, per_page, sort).
/// Повторяет семантику TS: `parseInt(...) || 8`, затем clamp 1..15;
/// неизвестный `type`/`sort` → дефолт (`репозитории`/`best_match`).
fn parse_args(args: &Value) -> Result<(String, &'static str, i64, &'static str), ResearchError> {
    let query = field(args, "query").trim().to_string();
    if query.is_empty() {
        return Err(ResearchError::Input("GithubSearch: укажи 'query'.".into()));
    }
    let kind = match args.get("type").and_then(|v| v.as_str()) {
        Some("issues") => "issues",
        Some("commits") => "commits",
        _ => "repositories",
    };
    let raw = args.get("per_page").and_then(|v| v.as_i64()).unwrap_or(0);
    let raw = if raw == 0 { PER_PAGE_DEFAULT } else { raw };
    let per_page = raw.clamp(1, PER_PAGE_MAX);
    let sort = match args.get("sort").and_then(|v| v.as_str()) {
        Some("stars") => "stars",
        Some("updated") => "updated",
        _ => "best_match",
    };
    Ok((query, kind, per_page, sort))
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// Поиск по GitHub. Исполнение — из процесса хоста, без Deno.
pub fn github_search(args: &Value) -> Result<String, ResearchError> {
    let (query, kind, per_page, sort) = parse_args(args)?;
    let url = format!(
        "{API}/search/{kind}?q={}&per_page={per_page}&sort={sort}",
        js_encode_uri_component(&query)
    );
    let opts = RequestOpts {
        headers: vec![
            ("User-Agent".to_string(), UA.to_string()),
            (
                "Accept".to_string(),
                "application/vnd.github+json".to_string(),
            ),
        ],
        timeout_ms: Some(TIMEOUT_MS),
        max_bytes: Some(MAX_BYTES),
        ..Default::default()
    };
    let res = web_tools::search::runtime()
        .block_on(request(&url, &opts))
        .map_err(|e| ResearchError::Network(format!("GithubSearch: ошибка сети: {e}")))?;

    if res.status == 403 {
        if header(&res.headers, "x-ratelimit-remaining") == Some("0") {
            return Err(ResearchError::Network(
                "GithubSearch: превышен keyless-лимит GitHub (10 поисковых запросов/мин без токена) — подожди ~1 минуту и повтори.".to_string(),
            ));
        }
        return Err(ResearchError::Network(format!(
            "GithubSearch: GitHub вернул HTTP 403 ({})",
            clip(&res.text, 200)
        )));
    }
    if res.status != 200 {
        return Err(ResearchError::Network(format!(
            "GithubSearch: GitHub вернул HTTP {}: {}",
            res.status,
            clip(&res.text, 200)
        )));
    }
    let json: Value = serde_json::from_str(&res.text)
        .map_err(|_| ResearchError::Network("GithubSearch: GitHub вернул не JSON.".to_string()))?;
    Ok(format_results(kind, &json))
}

/// TS `x || fallback`: пустая строка — тоже «нет значения».
fn non_empty_or(value: &str, fallback: &str) -> String {
    if value.is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

/// Форматирование результатов — чистая функция (юнит-тесты без сети).
pub fn format_results(kind: &str, json: &Value) -> String {
    let Some(items) = json.get("items").and_then(|v| v.as_array()) else {
        return EMPTY.to_string();
    };
    if items.is_empty() {
        return EMPTY.to_string();
    }
    let blocks: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(i, r)| match kind {
            "issues" => format_issue(i, r),
            "commits" => format_commit(i, r),
            _ => format_repo(i, r),
        })
        .collect();
    blocks.join("\n\n")
}

fn format_repo(i: usize, r: &Value) -> String {
    let stars = r
        .get("stargazers_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let language = non_empty_or(&field(r, "language"), "—");
    let license = r
        .get("license")
        .and_then(|l| l.get("spdx_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "—".to_string());
    let pushed = clip(&field(r, "pushed_at"), 10);
    let desc = clip(&non_empty_or(&field(r, "description"), "—"), 300);
    format!(
        "[{}] {} ⭐{}\nЯзык: {} | Лицензия: {} | Обновлён: {}\nОписание: {}\nURL: {}",
        i + 1,
        field(r, "full_name"),
        stars,
        language,
        license,
        pushed,
        desc,
        field(r, "html_url")
    )
}

fn format_issue(i: usize, r: &Value) -> String {
    let repo = field(r, "repository_url").replace("https://api.github.com/repos/", "");
    let number = r.get("number").and_then(|v| v.as_i64()).unwrap_or(0);
    let comments = r.get("comments").and_then(|v| v.as_i64()).unwrap_or(0);
    let updated = clip(&field(r, "updated_at"), 10);
    let labels: Vec<String> = r
        .get("labels")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|l| field(l, "name"))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let labels = if labels.is_empty() {
        "—".to_string()
    } else {
        labels.join(", ")
    };
    format!(
        "[{}] [{}] {}\nРепозиторий: {} #{}\nКомментариев: {} | Обновлён: {} | Метки: {}\nURL: {}",
        i + 1,
        field(r, "state"),
        field(r, "title"),
        repo,
        number,
        comments,
        updated,
        labels,
        field(r, "html_url")
    )
}

fn format_commit(i: usize, r: &Value) -> String {
    let c = r.get("commit").cloned().unwrap_or(Value::Null);
    let message = field(&c, "message");
    let first_line = message.split('\n').next().unwrap_or("");
    let msg = if first_line.is_empty() {
        "—".to_string()
    } else {
        clip(first_line, 120)
    };
    let author = c.get("author").cloned().unwrap_or(Value::Null);
    let author_name = non_empty_or(&field(&author, "name"), "—");
    let date = clip(&field(&author, "date"), 10);
    let sha = clip(&field(r, "sha"), 8);
    format!(
        "[{}] {}\nАвтор: {} | Дата: {} | SHA: {}\nURL: {}",
        i + 1,
        msg,
        author_name,
        date,
        sha,
        field(r, "html_url")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_is_input_error() {
        let err = github_search(&serde_json::json!({"query": "  "})).unwrap_err();
        assert!(matches!(err, ResearchError::Input(_)));
        assert!(err.to_string().contains("укажи 'query'"));
    }

    #[test]
    fn args_defaults_match_ts() {
        let (q, kind, per_page, sort) = parse_args(&serde_json::json!({"query": "x"})).unwrap();
        assert_eq!(
            (q.as_str(), kind, per_page, sort),
            ("x", "repositories", 8, "best_match")
        );

        let (_, kind, per_page, sort) = parse_args(
            &serde_json::json!({"query": "x", "type": "issues", "per_page": 3, "sort": "stars"}),
        )
        .unwrap();
        assert_eq!((kind, per_page, sort), ("issues", 3, "stars"));

        // per_page=0 → дефолт 8; отрицательный → clamp 1; >15 → clamp 15.
        let (_, _, p0, _) = parse_args(&serde_json::json!({"query": "x", "per_page": 0})).unwrap();
        assert_eq!(p0, 8);
        let (_, _, pneg, _) =
            parse_args(&serde_json::json!({"query": "x", "per_page": -5})).unwrap();
        assert_eq!(pneg, 1);
        let (_, _, pbig, _) =
            parse_args(&serde_json::json!({"query": "x", "per_page": 99})).unwrap();
        assert_eq!(pbig, 15);
        // Неизвестный type/sort → дефолты.
        let (_, kind, _, sort) =
            parse_args(&serde_json::json!({"query": "x", "type": "users", "sort": "forks"}))
                .unwrap();
        assert_eq!((kind, sort), ("repositories", "best_match"));
    }

    #[test]
    fn format_repositories_block() {
        let json = serde_json::json!({"items": [{
            "full_name": "tauri-apps/tauri",
            "stargazers_count": 80000,
            "language": "Rust",
            "license": {"spdx_id": "MIT"},
            "pushed_at": "2026-11-01T10:00:00Z",
            "description": "Build smaller, faster, more secure apps",
            "html_url": "https://github.com/tauri-apps/tauri"
        }]});
        let out = format_results("repositories", &json);
        assert!(out.contains("[1] tauri-apps/tauri ⭐80000"));
        assert!(out.contains("Язык: Rust | Лицензия: MIT | Обновлён: 2026-11-01"));
        assert!(out.contains("URL: https://github.com/tauri-apps/tauri"));
    }

    #[test]
    fn format_issues_block() {
        let json = serde_json::json!({"items": [{
            "state": "open",
            "title": "Crash on start",
            "repository_url": "https://api.github.com/repos/acme/app",
            "number": 42,
            "comments": 7,
            "updated_at": "2026-10-05T00:00:00Z",
            "labels": [{"name": "bug"}, {"name": "P1"}],
            "html_url": "https://github.com/acme/app/issues/42"
        }]});
        let out = format_results("issues", &json);
        assert!(out.contains("[1] [open] Crash on start"));
        assert!(out.contains("Репозиторий: acme/app #42"));
        assert!(out.contains("Метки: bug, P1"));
    }

    #[test]
    fn format_commits_block_and_first_line_only() {
        let json = serde_json::json!({"items": [{
            "sha": "abcdef1234567890",
            "commit": {
                "message": "fix: header\n\nlong body",
                "author": {"name": "Ivan", "date": "2026-09-09T12:00:00Z"}
            },
            "html_url": "https://github.com/acme/app/commit/abcdef1"
        }]});
        let out = format_results("commits", &json);
        assert!(out.contains("[1] fix: header\n"));
        assert!(
            !out.contains("long body"),
            "в вывод идёт только первая строка"
        );
        assert!(out.contains("Автор: Ivan | Дата: 2026-09-09 | SHA: abcdef12"));
    }

    #[test]
    fn empty_and_missing_items_give_honest_text() {
        assert_eq!(
            format_results("repositories", &serde_json::json!({"items": []})),
            EMPTY
        );
        assert_eq!(
            format_results("repositories", &serde_json::json!({})),
            EMPTY
        );
        assert_eq!(format_results("repositories", &Value::Null), EMPTY);
    }

    /// Живой прогон (нужна сеть). Запуск:
    /// `test-plugin.bat research-tools --lib -- --ignored --test-threads=1`
    #[test]
    #[ignore]
    fn live_github_search_returns_blocks() {
        let out = github_search(&serde_json::json!({"query": "rust tauri", "per_page": 3}))
            .expect("GitHub API обязан ответить");
        assert!(
            out.contains("URL: https://github.com/"),
            "вывод без ссылок на репозитории: {out}"
        );
        assert!(out.contains('⭐'), "вывод без звёзд: {out}");
    }
}
