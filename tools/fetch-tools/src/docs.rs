//! Тулы чтения веб-страниц — порт обработчиков `docs_fetcher.ts`.
//!
//! `WebFetch` (общий + метаданные как фолбэк), `WebFetchBatch` (до 5 URL),
//! `FetchArticle` (CSDN / Juejin / linux.do), `FetchGithubReadme`.

use std::sync::Arc;

use serde_json::Value;
use url::Url;
use web_tools::http::{
    extract_tag_content, find_balanced_block, find_tags_by_attr, normalize_text, request,
    strip_tags, RequestOpts,
};

use crate::html::{
    block_to_text, extract_main_text, has_html_tag, inner_block, looks_like_html, match_title,
    strip_noise_tags,
};
use crate::ssrf::assert_public_url;
use crate::{clip_chars, FetchError, MAX_BYTES, MAX_REDIRECTS, TIMEOUT_MS, UA_DESKTOP, UA_MOBILE};

pub const NAME_WEB_FETCH: &str = "WebFetch";
pub const NAME_WEB_FETCH_BATCH: &str = "WebFetchBatch";
pub const NAME_FETCH_ARTICLE: &str = "FetchArticle";
pub const NAME_FETCH_GITHUB_README: &str = "FetchGithubReadme";

/// HTTP с SSRF-проверкой КАЖДОГО хопа — порт `fetchUrlSafe`.
fn fetch_url_safe(
    url: &str,
    user_agent: Option<&str>,
    timeout_ms: Option<u64>,
) -> Result<web_tools::http::HttpResponse, String> {
    let opts = RequestOpts {
        user_agent: Some(user_agent.unwrap_or(UA_DESKTOP).to_string()),
        timeout_ms: Some(timeout_ms.unwrap_or(TIMEOUT_MS)),
        max_bytes: Some(MAX_BYTES),
        max_redirects: Some(MAX_REDIRECTS),
        check_url: Some(Arc::new(|u: &str, hop: usize| {
            assert_public_url(u, &format!("URL (хоп {hop})")).map(|_| ())
        })),
        ..Default::default()
    };
    web_tools::search::runtime()
        .block_on(request(url, &opts))
        .map_err(|e| e.message)
}

/// Общий обработчик одного URL — порт `fetchSingleUrl` (внутренний).
/// `Err` — текст причины для батча и для `WebFetch`.
pub fn fetch_single_url(url: &str) -> Result<String, String> {
    let res = fetch_url_safe(url, None, None)?;
    let text = res.text;
    if text.is_empty() || (!looks_like_html(&text) && !has_html_tag(&text)) {
        // Не-HTML ответ (JSON API и т.п.) — легитимный контент.
        if !text.trim().is_empty() {
            return Ok(format!(
                "Источник: {}\n\n{}",
                res.url,
                clip_chars(&text, 12_000)
            ));
        }
        return Err(format!("HTTP {}: пустой ответ", res.status));
    }
    let extraction = extract_main_text(&text);
    Ok(format_result(&extraction, &res.url))
}

/// Порт `formatResult`.
pub fn format_result(extraction: &crate::html::Extraction, final_url: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    if !extraction.title.is_empty() {
        lines.push(format!("# {}", extraction.title));
    }
    lines.push(format!("Источник: {final_url}"));
    if let Some(canonical) = extraction.canonical.as_ref() {
        if canonical != final_url {
            lines.push(format!("Канонический URL: {canonical}"));
        }
    }
    lines.push(String::new());
    if extraction.mode == "metadata" {
        // Metadata-fallback: полный текст не извлечён — выдаём метаданные
        // как зацепку, НЕ выдавая их за контент.
        lines.push(
            "⚠️ Полный текст страницы не извлечён (JS-рендер/защита) — доступны только метаданные."
                .to_string(),
        );
        lines.push(if extraction.text.is_empty() {
            "—".to_string()
        } else {
            extraction.text.clone()
        });
    } else {
        lines.push(extraction.text.clone());
    }
    lines.join("\n")
}

/// `WebFetch`.
pub fn web_fetch(args: &Value) -> Result<String, FetchError> {
    let url = args
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if url.is_empty() {
        return Err(FetchError::Input("WebFetch: укажи 'url'.".to_string()));
    }
    fetch_single_url(&url).map_err(classify)
}

/// `WebFetchBatch`: до 5 уникальных URL, каждый — как `WebFetch`.
pub fn web_fetch_batch(args: &Value) -> Result<String, FetchError> {
    let raw: Vec<String> = args
        .get("urls")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|u| u.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if raw.is_empty() {
        return Err(FetchError::Input(
            "WebFetchBatch: укажи 'urls' (массив 1-5 URL).".to_string(),
        ));
    }
    // Уникальность с сохранением порядка (порт Array.from(new Set(...))).
    let mut unique: Vec<String> = Vec::new();
    for url in raw {
        if !unique.contains(&url) {
            unique.push(url);
        }
    }
    unique.truncate(5);

    let blocks: Vec<String> = unique
        .iter()
        .map(|url| match fetch_single_url(url) {
            Ok(content) => format!("--- [OK] {url} ---\n{content}"),
            Err(error) => format!("--- [ОШИБКА] {url} ---\n{error}"),
        })
        .collect();
    Ok(blocks.join("\n\n"))
}

fn validate_csdn_url(url: &Url) -> bool {
    url.host_str() == Some("blog.csdn.net") && url.path().contains("/article/details/")
}

fn validate_juejin_url(url: &Url) -> bool {
    url.host_str() == Some("juejin.cn") && url.path().contains("/post/")
}

fn validate_linuxdo_url(url: &Url) -> bool {
    if url.host_str() != Some("linux.do") {
        return false;
    }
    let re = regex::Regex::new(r"^/t/(?:[^/]+/)?\d+$").expect("константная регулярка");
    re.is_match(url.path())
}

fn anti_bot_status(status: u16) -> bool {
    matches!(status, 521 | 403 | 503)
}

/// Порт `fetchCsdnArticle`.
pub fn fetch_csdn_article(url_str: &str) -> Result<String, String> {
    let res = fetch_url_safe(url_str, None, None)?;
    if anti_bot_status(res.status) {
        return Err(format!(
            "CSDN вернул HTTP {} (антибот-защита) — попробуй WebFetch на зеркало статьи",
            res.status
        ));
    }
    if !res.text.is_empty() && !has_html_tag(&res.text) {
        return Ok(format!(
            "Страница {} (HTTP {}): нет HTML-контента.",
            res.url, res.status
        ));
    }
    let html = res.text;
    let cleaned = strip_noise_tags(&html);

    let mut content: Option<String> = None;
    for (tag, index) in find_tags_by_attr(&cleaned, "class", "content_views") {
        if let Some((start, end)) = find_balanced_block(&cleaned, &tag, index) {
            content = inner_block(&cleaned, &tag, start, end);
            if content.is_some() {
                break;
            }
        }
    }
    let Some(content) = content else {
        return Err(format!("Не найден контент статьи (HTTP {})", res.status));
    };
    let title = match_title(&html);
    Ok(format!(
        "# {title}\nИсточник: {}\n\n{}",
        res.url,
        normalize_text(&block_to_text(&content))
    ))
}

/// Порт `fetchJuejinArticle` (мобильный UA).
pub fn fetch_juejin_article(url_str: &str) -> Result<String, String> {
    let res = fetch_url_safe(url_str, Some(UA_MOBILE), None)?;
    if anti_bot_status(res.status) {
        return Err(format!(
            "Juejin вернул HTTP {} (антибот-защита)",
            res.status
        ));
    }
    if !res.text.is_empty() && !has_html_tag(&res.text) {
        return Ok(format!(
            "Страница {} (HTTP {}): нет HTML-контента.",
            res.url, res.status
        ));
    }
    let html = res.text;
    let cleaned = strip_noise_tags(&html);

    let mut content: Option<String> = None;
    for class in [
        "markdown-body",
        "article-content",
        "content",
        "bytemd-preview",
    ] {
        for (tag, index) in find_tags_by_attr(&cleaned, "class", class) {
            let Some((start, end)) = find_balanced_block(&cleaned, &tag, index) else {
                continue;
            };
            let Some(inner) = inner_block(&cleaned, &tag, start, end) else {
                continue;
            };
            if normalize_text(&block_to_text(&inner)).chars().count() >= 120 {
                content = Some(inner);
                break;
            }
        }
        if content.is_some() {
            break;
        }
    }

    match content {
        Some(inner) => Ok(format!(
            "# {}\nИсточник: {}\n\n{}",
            match_title(&html),
            res.url,
            normalize_text(&block_to_text(&inner))
        )),
        None => {
            let body = extract_tag_content(&cleaned, "body").unwrap_or_else(|| cleaned.clone());
            let body_text = normalize_text(&block_to_text(&body));
            if body_text.chars().count() < 120 {
                return Err("Не удалось извлечь текст статьи (нужен рендер JS)".to_string());
            }
            Ok(format!(
                "# {}\nИсточник: {}\n\n{body_text}",
                match_title(&html),
                res.url
            ))
        }
    }
}

/// Порт `fetchLinuxdoArticle` (Discourse JSON API).
pub fn fetch_linuxdo_article(url_str: &str) -> Result<String, String> {
    let parsed = Url::parse(url_str).map_err(|_| "FetchArticle: невалидный URL".to_string())?;
    let re = regex::Regex::new(r"/t/(?:[^/]+/)?(\d+)$").expect("константная регулярка");
    let topic_id = re
        .captures(parsed.path())
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .ok_or_else(|| "Ожидался URL вида https://linux.do/t/yyy".to_string())?;

    let json_url = format!("https://linux.do/t/{topic_id}.json");
    let res = fetch_url_safe(&json_url, None, Some(15_000))?;
    let json: Value = serde_json::from_str(&res.text)
        .map_err(|_| "linux.do вернул не JSON (вероятно Cloudflare-блок)".to_string())?;
    let cooked = json
        .get("post_stream")
        .and_then(|ps| ps.get("posts"))
        .and_then(|p| p.as_array())
        .and_then(|a| a.first())
        .and_then(|post| post.get("cooked"))
        .and_then(|c| c.as_str())
        .ok_or_else(|| "В теме нет постов".to_string())?;
    let title = json
        .get("title")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())
        .unwrap_or("Тема linux.do");
    Ok(format!(
        "# {title}\nИсточник: https://linux.do/t/{topic_id}\n\n{}",
        normalize_text(&strip_tags(cooked))
    ))
}

/// `FetchArticle`: валидация URL по домену + извлечение полного текста.
pub fn fetch_article(args: &Value) -> Result<String, FetchError> {
    let url = args
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let kind = args
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if url.is_empty() || kind.is_empty() {
        return Err(FetchError::Input(
            "FetchArticle: укажи 'url' и 'type' (csdn | juejin | linuxdo).".to_string(),
        ));
    }
    let parsed =
        Url::parse(&url).map_err(|_| FetchError::Input("FetchArticle: невалидный URL".into()))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(FetchError::Input("FetchArticle: невалидный URL".into()));
    }

    match kind.as_str() {
        "csdn" => {
            if !validate_csdn_url(&parsed) {
                return Err(FetchError::Input(
                    "Ожидался URL вида https://blog.csdn.net/xxx/article/details/yyy".to_string(),
                ));
            }
            fetch_csdn_article(&url).map_err(classify)
        }
        "juejin" => {
            if !validate_juejin_url(&parsed) {
                return Err(FetchError::Input(
                    "Ожидался URL вида https://juejin.cn/post/yyy".to_string(),
                ));
            }
            fetch_juejin_article(&url).map_err(classify)
        }
        "linuxdo" => {
            if !validate_linuxdo_url(&parsed) {
                return Err(FetchError::Input(
                    "Ожидался URL вида https://linux.do/t/yyy".to_string(),
                ));
            }
            fetch_linuxdo_article(&url).map_err(classify)
        }
        other => Err(FetchError::Input(format!(
            "Неизвестный тип сайта: {other} (доступны: csdn, juejin, linuxdo)"
        ))),
    }
}

/// Варианты README, которые пробуются по очереди (порт `README_CANDIDATES`).
const README_CANDIDATES: [&str; 11] = [
    "README.md",
    "README.mdx",
    "README.markdown",
    "README.txt",
    "README",
    "readme.md",
    "readme.mdx",
    "readme.markdown",
    "readme.txt",
    "readme",
    "Readme.md",
];

/// Порт `parseGithubRepo`: `https://github.com/owner/repo` и `git@github.com:owner/repo.git`.
pub fn parse_github_repo(url_str: &str) -> Option<(String, String)> {
    let trimmed = url_str.trim();
    let ssh_re = regex::Regex::new(r"^git@github\.com:([^/]+)/([^/]+?)(?:\.git)?$").ok()?;
    if let Some(caps) = ssh_re.captures(trimmed) {
        return Some((caps[1].to_string(), caps[2].to_string()));
    }
    let parsed = Url::parse(trimmed).ok()?;
    let host = parsed.host_str()?;
    if host != "github.com" && host != "www.github.com" {
        return None;
    }
    let parts: Vec<&str> = parsed.path().split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    let repo = parts[1].trim_end_matches(".git").to_string();
    Some((parts[0].to_string(), repo))
}

/// `FetchGithubReadme`: raw.githubusercontent без API-ключей.
pub fn fetch_github_readme(args: &Value) -> Result<String, FetchError> {
    let url = args
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if url.is_empty() {
        return Err(FetchError::Input(
            "FetchGithubReadme: укажи 'url'.".to_string(),
        ));
    }
    let (owner, repo) = parse_github_repo(&url).ok_or_else(|| {
        FetchError::Input(
            "Не похоже на GitHub-репозиторий (ожидался https://github.com/owner/repo или git@github.com:owner/repo.git)"
                .to_string(),
        )
    })?;

    let mut last_error: Option<String> = None;
    for candidate in README_CANDIDATES {
        let raw_url = format!("https://raw.githubusercontent.com/{owner}/{repo}/HEAD/{candidate}");
        let opts = RequestOpts {
            user_agent: Some("GitHub-README-Fetcher/1.0".to_string()),
            timeout_ms: Some(10_000),
            check_url: Some(Arc::new(|u: &str, hop: usize| {
                assert_public_url(u, &format!("URL (хоп {hop})")).map(|_| ())
            })),
            ..Default::default()
        };
        let res = match web_tools::search::runtime().block_on(request(&raw_url, &opts)) {
            Ok(res) => res,
            Err(e) => {
                last_error = Some(e.message);
                break; // сетевая ошибка — дальше пробовать бессмысленно
            }
        };
        if res.status == 200 {
            return Ok(format!(
                "# {owner}/{repo}\nИсточник: https://github.com/{owner}/{repo}\n\n{}",
                res.text.trim()
            ));
        }
        if res.status != 404 {
            last_error = Some(format!("HTTP {}", res.status));
            break;
        }
    }
    let suffix = last_error.map(|e| format!(" ({e})")).unwrap_or_default();
    Err(FetchError::Network(format!(
        "README не найден в {owner}/{repo}{suffix}"
    )))
}

/// Класс ошибки: SSRF/URL-отказы и антибот-тексты — это причина для модели,
/// но разделять «ввод» и «сеть» честнее по источнику.
fn classify(message: String) -> FetchError {
    if message.contains("SSRF")
        || message.contains("невалидный URL")
        || message.contains("разрешён только http/https")
        || message.contains("логином/паролем")
    {
        FetchError::Input(message)
    } else {
        FetchError::Network(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_fetch_requires_url_without_network() {
        let err = web_fetch(&serde_json::json!({"url": "  "})).unwrap_err();
        assert!(matches!(err, FetchError::Input(_)));
        assert!(err.to_string().contains("укажи 'url'"));
    }

    #[test]
    fn batch_requires_urls_without_network() {
        assert!(matches!(
            web_fetch_batch(&serde_json::json!({"urls": []})).unwrap_err(),
            FetchError::Input(_)
        ));
        assert!(matches!(
            web_fetch_batch(&serde_json::json!({"urls": ["  ", 42]})).unwrap_err(),
            FetchError::Input(_)
        ));
    }

    #[test]
    fn article_requires_url_and_type() {
        assert!(matches!(
            fetch_article(&serde_json::json!({"url": "https://a.test", "type": ""})).unwrap_err(),
            FetchError::Input(_)
        ));
    }

    #[test]
    fn article_rejects_wrong_domain_for_type() {
        let err = fetch_article(&serde_json::json!({
            "url": "https://example.com/post/1", "type": "juejin"
        }))
        .unwrap_err();
        assert!(err.to_string().contains("juejin.cn/post"));
    }

    #[test]
    fn article_rejects_unknown_type() {
        let err = fetch_article(&serde_json::json!({
            "url": "https://linux.do/t/1", "type": "habr"
        }))
        .unwrap_err();
        assert!(err.to_string().contains("Неизвестный тип сайта: habr"));
    }

    #[test]
    fn github_repo_parser_handles_https_and_ssh() {
        assert_eq!(
            parse_github_repo("https://github.com/tauri-apps/tauri"),
            Some(("tauri-apps".into(), "tauri".into()))
        );
        assert_eq!(
            parse_github_repo("https://github.com/tauri-apps/tauri.git"),
            Some(("tauri-apps".into(), "tauri".into()))
        );
        assert_eq!(
            parse_github_repo("git@github.com:tauri-apps/tauri.git"),
            Some(("tauri-apps".into(), "tauri".into()))
        );
        assert_eq!(parse_github_repo("https://gitlab.com/a/b"), None);
        assert_eq!(parse_github_repo("https://github.com/onlyowner"), None);
    }

    #[test]
    fn github_readme_requires_url_without_network() {
        assert!(matches!(
            fetch_github_readme(&serde_json::json!({})).unwrap_err(),
            FetchError::Input(_)
        ));
        let err = fetch_github_readme(&serde_json::json!({"url": "https://example.com/a/b"}))
            .unwrap_err();
        assert!(err.to_string().contains("Не похоже на GitHub-репозиторий"));
    }

    #[test]
    fn ssrf_rejection_is_classified_as_input() {
        // Локальный адрес отсекается SSRF-гардом ДО сети → класс Input.
        let err = web_fetch(&serde_json::json!({"url": "http://127.0.0.1/secret"})).unwrap_err();
        assert!(matches!(err, FetchError::Input(_)), "получено: {err:?}");
        assert!(err.to_string().contains("SSRF"));
    }

    #[test]
    fn formatting_metadata_mode_is_honest() {
        let ex = crate::html::Extraction {
            title: "T".into(),
            text: "meta".into(),
            mode: "metadata".into(),
            canonical: Some("https://canon.test/x".into()),
        };
        let out = format_result(&ex, "https://final.test/y");
        assert!(out.contains("# T"));
        assert!(out.contains("Источник: https://final.test/y"));
        assert!(out.contains("Канонический URL: https://canon.test/x"));
        assert!(out.contains("Полный текст страницы не извлечён"));
    }

    #[test]
    fn formatting_hides_canonical_when_equal_to_final() {
        let ex = crate::html::Extraction {
            title: String::new(),
            text: "текст".into(),
            mode: "body".into(),
            canonical: Some("https://same.test/x".into()),
        };
        let out = format_result(&ex, "https://same.test/x");
        assert!(!out.contains("Канонический URL"));
        assert!(!out.contains("# "));
    }

    /// Живой прогон (нужна сеть). Запуск:
    /// `test-plugin.bat fetch-tools --lib -- --ignored --test-threads=1`
    #[test]
    #[ignore]
    fn live_webfetch_reads_example_com() {
        let out = web_fetch(&serde_json::json!({"url": "https://example.com"}))
            .expect("example.com обязан читаться");
        assert!(
            out.to_lowercase().contains("example domain"),
            "нет текста страницы: {out}"
        );
    }

    /// Живой прогон SSRF-гарда: приватный адрес обязан отсечься ДО сети.
    #[test]
    #[ignore]
    fn live_ssrf_blocks_private_address() {
        let err = web_fetch(&serde_json::json!({"url": "http://192.168.1.1/admin"})).unwrap_err();
        assert!(matches!(err, FetchError::Input(_)));
    }
}
