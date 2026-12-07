//! Обработчики браузерных тулов — порт `browser.ts` 1-в-1 по контракту.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use web_tools::http::{request, RequestOpts};

use crate::cdp::{self, Cdp, ChromeProcess};
use crate::markdown::html_to_markdown;
use crate::{assert_public_url, is_challenge_page, truncate, BrowserConfig, BrowserError};

pub const NAME_FETCH: &str = "BrowserFetch";
pub const NAME_SEARCH: &str = "BrowserSearch";
pub const NAME_SESSION: &str = "BrowserSession";
pub const NAME_DOWNLOAD: &str = "BrowserDownload";

fn arg_str<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

fn arg_num(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_f64().map(|f| f as i64))
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })
}

fn clamp(value: i64, min: i64, max: i64) -> i64 {
    value.max(min).min(max)
}

// ─────────────────────────── быстрый путь (без браузера) ───────────────────────────

fn html_kind(content_type: &str, text: &str) -> bool {
    content_type.to_lowercase().contains("html") || {
        let head: String = text.chars().take(200).collect::<String>().to_lowercase();
        head.trim_start().starts_with("<!doctype") || head.contains("<html")
    }
}

fn try_fast_fetch(url: &str, timeout_ms: u64, max_chars: usize) -> Result<String, String> {
    let opts = RequestOpts {
        timeout_ms: Some(timeout_ms),
        user_agent: Some(cdp::UA.to_string()),
        headers: vec![
            (
                "Accept".to_string(),
                "text/html,application/xhtml+xml,application/json;q=0.9,*/*;q=0.8".to_string(),
            ),
            ("Accept-Language".to_string(), "ru,en;q=0.8".to_string()),
        ],
        ..Default::default()
    };
    let res = web_tools::search::runtime()
        .block_on(request(url, &opts))
        .map_err(|e| format!("сетевая ошибка: {}", e.message))?;
    if !(200..300).contains(&res.status) {
        return Err(format!("HTTP {}", res.status));
    }
    let content_type = res
        .headers
        .iter()
        .find(|(k, _)| k == "content-type")
        .map(|(_, v)| v.to_lowercase())
        .unwrap_or_default();
    let body_len = res.text.len();
    if html_kind(&content_type, &res.text) {
        if is_challenge_page(&res.text) {
            return Err("Страница за Cloudflare/Anubis-защитой — нужен режим render".to_string());
        }
        return Ok(truncate(&html_to_markdown(&res.text, url), max_chars));
    }
    let label = content_type
        .split(';')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    Ok(truncate(
        &format!("[{label}, {} КБ]\n{}", body_len / 1024, res.text),
        max_chars,
    ))
}

// ─────────────────────────── рендер в Chrome ───────────────────────────

fn launch_for(cfg: &BrowserConfig, session: &str) -> Result<ChromeProcess, BrowserError> {
    let profile = cfg.profiles_dir.join(session);
    ChromeProcess::launch(&cfg.chrome_exe, &profile, &[]).map_err(BrowserError::Runtime)
}

fn render_html(cfg: &BrowserConfig, url: &str, timeout: Duration) -> Result<String, BrowserError> {
    let chrome = launch_for(cfg, "default")?;
    let mut cdp = Cdp::connect(chrome.port, &chrome.ws_path).map_err(BrowserError::Runtime)?;
    let (target, session) = cdp::new_page(&mut cdp).map_err(BrowserError::Runtime)?;
    let result = cdp::navigate_and_wait(&mut cdp, &session, url, timeout)
        .and_then(|_| cdp::page_html(&mut cdp, &session));
    cdp::close_target(&mut cdp, &target);
    drop(chrome);
    result.map_err(BrowserError::Runtime)
}

fn render_to_markdown(
    cfg: &BrowserConfig,
    url: &str,
    timeout: Duration,
    max_chars: usize,
) -> Result<String, BrowserError> {
    let html = render_html(cfg, url, timeout)?;
    if is_challenge_page(&html) {
        return Err(BrowserError::Runtime(
            "Страница за Cloudflare/Anubis-защитой даже после рендера".to_string(),
        ));
    }
    let md = html_to_markdown(&html, url);
    if md.trim().is_empty() {
        return Err(BrowserError::Runtime(
            "На странице нет текста после рендера".to_string(),
        ));
    }
    Ok(truncate(&md, max_chars))
}

fn slug_for(url: &str) -> String {
    let parsed = url::Url::parse(url).ok();
    let raw = match parsed {
        Some(u) => format!("{}{}", u.host_str().unwrap_or("page"), u.path()),
        None => "page".to_string(),
    };
    let slug: String = raw
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let slug = slug.trim_matches('_').chars().take(60).collect::<String>();
    if slug.is_empty() {
        "page".to_string()
    } else {
        slug
    }
}

fn render_to_pdf(
    cfg: &BrowserConfig,
    url: &str,
    timeout: Duration,
    max_chars: usize,
) -> Result<String, BrowserError> {
    let chrome = launch_for(cfg, "default")?;
    let mut cdp = Cdp::connect(chrome.port, &chrome.ws_path).map_err(BrowserError::Runtime)?;
    let (target, session) = cdp::new_page(&mut cdp).map_err(BrowserError::Runtime)?;
    let outcome = cdp::navigate_and_wait(&mut cdp, &session, url, timeout).and_then(|_| {
        let html = cdp::page_html(&mut cdp, &session)?;
        let pdf = cdp::print_pdf(&mut cdp, &session)?;
        Ok((html, pdf))
    });
    cdp::close_target(&mut cdp, &target);
    drop(chrome);

    let (html, pdf) = outcome.map_err(BrowserError::Runtime)?;
    std::fs::create_dir_all(&cfg.pdf_dir).map_err(|e| {
        BrowserError::Runtime(format!("Не удалось создать {}: {e}", cfg.pdf_dir.display()))
    })?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let file = cfg.pdf_dir.join(format!("{}-{stamp}.pdf", slug_for(url)));
    std::fs::write(&file, &pdf).map_err(|e| {
        BrowserError::Runtime(format!("Не удалось записать PDF {}: {e}", file.display()))
    })?;
    let text = html_to_markdown(&html, url);
    Ok(format!(
        "PDF сохранён: {} ({} КБ)\n\nТекст со страницы (если DOM-парсинг помог):\n{}",
        file.display(),
        pdf.len() / 1024,
        truncate(&text, max_chars)
    ))
}

/// `BrowserFetch`: auto / fast / render / pdf.
pub fn browser_fetch(args: &Value, cfg: &BrowserConfig) -> Result<String, BrowserError> {
    let raw_url = arg_str(args, "url");
    let allow_private = args
        .get("allowPrivate")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let url = assert_public_url(raw_url, allow_private)?;
    let mode = {
        let value = arg_str(args, "mode");
        if value.is_empty() {
            "auto".to_string()
        } else {
            value.to_string()
        }
    };
    let max_chars = clamp(arg_num(args, "maxLength").unwrap_or(20_000), 1_000, 100_000) as usize;
    let timeout_ms = clamp(arg_num(args, "timeout").unwrap_or(30_000), 5_000, 120_000) as u64;
    let timeout = Duration::from_millis(timeout_ms);

    match mode.as_str() {
        "fast" => try_fast_fetch(&url, timeout_ms, max_chars)
            .map_err(|reason| BrowserError::Runtime(format!("Быстрый fetch не удался: {reason}"))),
        "render" => render_to_markdown(cfg, &url, timeout, max_chars),
        "pdf" => render_to_pdf(cfg, &url, timeout, max_chars),
        _ => match try_fast_fetch(&url, timeout_ms, max_chars) {
            Ok(text) => Ok(text),
            Err(reason) => render_to_markdown(cfg, &url, timeout, max_chars).map_err(|e| {
                BrowserError::Runtime(format!("Fast-fetch: {reason}; рендер тоже не удался: {e}"))
            }),
        },
    }
}

// ─────────────────────────── поиск через поисковики ───────────────────────────

fn engine_url(engine: &str, query: &str) -> Option<(String, String)> {
    let encoded = web_tools::http::js_encode_uri_component(query);
    match engine {
        "startpage" => Some((
            format!("https://www.startpage.com/sp/search?query={encoded}"),
            ".w-gl__result, .result".to_string(),
        )),
        "google" => Some((
            format!("https://www.google.com/search?q={encoded}&num=20&hl=ru"),
            "div.g, div[data-sokoban-container]".to_string(),
        )),
        "bing" => Some((
            format!("https://www.bing.com/search?q={encoded}&count=20&setlang=ru"),
            "li.b_algo".to_string(),
        )),
        "duckduckgo" => Some((
            format!("https://duckduckgo.com/?q={encoded}&ia=web&kl=ru-ru"),
            "article[data-testid='result'], .react-results article".to_string(),
        )),
        _ => None,
    }
}

/// JS, который выполняется ВНУТРИ страницы: разбор выдачи по селектору.
/// Порт `page.evaluate` из TS; селектор подставляется JSON-литералом.
fn search_extract_js(selector: &str) -> String {
    let selector_literal = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r##"
(() => {{
  const sel = {selector_literal};
  const out = [];
  document.querySelectorAll(sel).forEach((el) => {{
    let a = el.querySelector("a[data-testid='result-title-a']");
    if (!a) {{
      for (const cand of Array.from(el.querySelectorAll("a[href]"))) {{
        const h = cand.getAttribute("href") || "";
        if (cand.getAttribute("data-testid") === "result-extras-site-search-link") continue;
        if (h.startsWith("http") || h.startsWith("//") || h.startsWith("/")) {{ a = cand; break; }}
      }}
    }}
    if (!a) return;
    const url = a.getAttribute("href") || "";
    if (url.startsWith("#") || url.startsWith("javascript:")) return;
    const title = (a.textContent || a.getAttribute("title") || "")
      .replace(/<style[\s\S]*?<\/style>/gi, "")
      .replace(/<[^>]*>/g, "")
      .replace(/\.[\w-]+\{{[^}}]*\}}/g, "")
      .replace(/\s+/g, " ")
      .trim();
    if (!title) return;
    const snippetEl = el.querySelector("[data-testid='result-snippet'], .result__snippet")
      || Array.from(el.querySelectorAll("p")).find((p) => {{
        const t = (p.textContent || "").replace(/\s+/g, " ").trim();
        return t.length > 60 && !/^https?:\/\/|^www\./i.test(t);
      }});
    let snippet = (snippetEl ? snippetEl.textContent : "").replace(/\s+/g, " ").trim().slice(0, 300);
    if (!snippet) snippet = (el.textContent || "").replace(/\s+/g, " ").trim().slice(0, 300);
    snippet = snippet
      .replace(/Включать только результаты с этого сайта|Повторить поиск без этого сайта|Заблокируй этот сайт во всех результатах|Отправить отзыв о сайте|Block this site|Перевести эту страницу|Перевод этой страницы/g, " ")
      .replace(/\s+/g, " ")
      .trim();
    out.push({{ title, url, snippet }});
  }});
  return out;
}})()
"##
    )
}

fn clean_search_url(raw: &str, base_url: &str) -> String {
    if raw.starts_with("/url?q=") {
        if let Some(caps) = regex::Regex::new(r"[?&]q=([^&]+)")
            .ok()
            .and_then(|re| re.captures(raw))
        {
            if let Some(m) = caps.get(1) {
                return percent_decode(m.as_str());
            }
        }
    }
    url::Url::parse(base_url)
        .ok()
        .and_then(|base| base.join(raw).ok())
        .map(|u| u.to_string())
        .unwrap_or_else(|| raw.to_string())
}

fn percent_decode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&value[i + 1..i + 3], 16) {
                out.push(byte as char);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    // Восстановление UTF-8 после побайтовой сборки.
    String::from_utf8_lossy(out.as_bytes()).into_owned()
}

/// `BrowserSearch`: рендер страницы выдачи и разбор результатов.
pub fn browser_search(args: &Value, cfg: &BrowserConfig) -> Result<String, BrowserError> {
    let engine = {
        let value = arg_str(args, "engine");
        if value.is_empty() {
            "startpage".to_string()
        } else {
            value.to_string()
        }
    };
    let query = arg_str(args, "query").trim().to_string();
    if query.is_empty() {
        return Err(BrowserError::Input(
            "BrowserSearch: укажи 'query'.".to_string(),
        ));
    }
    let max_results = clamp(arg_num(args, "maxResults").unwrap_or(8), 1, 20) as usize;
    let timeout_ms = clamp(arg_num(args, "timeout").unwrap_or(30_000), 5_000, 120_000) as u64;

    let Some((search_url, selector)) = engine_url(&engine, &query) else {
        return Err(BrowserError::Input(format!(
            "Неизвестный движок: {engine}. Доступны: startpage, google, bing, duckduckgo"
        )));
    };

    let chrome = launch_for(cfg, "default")?;
    let mut cdp = Cdp::connect(chrome.port, &chrome.ws_path).map_err(BrowserError::Runtime)?;
    let (target, session) = cdp::new_page(&mut cdp).map_err(BrowserError::Runtime)?;

    let outcome = (|| -> Result<(String, Vec<(String, String, String)>), String> {
        cdp::navigate_and_wait(
            &mut cdp,
            &session,
            &search_url,
            Duration::from_millis(timeout_ms),
        )?;
        // waitForSelector: опрос до 8 с (как в TS).
        let probe = format!(
            "document.querySelector({}) !== null",
            serde_json::to_string(&selector).unwrap_or_default()
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if cdp::evaluate(&mut cdp, &session, &probe)
                .map(|v| v.as_bool().unwrap_or(false))
                .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        std::thread::sleep(Duration::from_millis(1_500));
        let html = cdp::page_html(&mut cdp, &session)?;
        let value = cdp::evaluate(&mut cdp, &session, &search_extract_js(&selector))?;

        let mut items: Vec<(String, String, String)> = Vec::new();
        if let Some(array) = value.as_array() {
            for item in array {
                let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let url = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let snippet = item.get("snippet").and_then(|v| v.as_str()).unwrap_or("");
                items.push((title.to_string(), url.to_string(), snippet.to_string()));
            }
        }
        Ok((html, items))
    })();

    cdp::close_target(&mut cdp, &target);
    drop(chrome);

    let (html, items) = outcome.map_err(BrowserError::Runtime)?;

    let mut seen: Vec<String> = Vec::new();
    let mut results: Vec<(String, String, String)> = Vec::new();
    for (title, raw_url, snippet) in items {
        if title.chars().count() > 200 {
            continue;
        }
        if title.contains("Включать")
            || title.contains("Block this site")
            || title.contains("Отправить отзыв")
        {
            continue;
        }
        if !(raw_url.starts_with("http") || raw_url.starts_with('/')) {
            continue;
        }
        let url = clean_search_url(&raw_url, &search_url);
        if seen.contains(&url) {
            continue;
        }
        seen.push(url.clone());
        results.push((title, url, snippet));
        if results.len() >= max_results {
            break;
        }
    }

    if results.is_empty() {
        if is_challenge_page(&html) {
            return Err(BrowserError::Runtime(
                "Поисковик показал защитную страницу (Cloudflare/Anubis)".to_string(),
            ));
        }
        let md = html_to_markdown(&html, &search_url);
        return Ok(format!(
            "Результаты не найдены по селектору. Страница содержит:\n{}",
            truncate(&md, 4_000)
        ));
    }

    Ok(results
        .iter()
        .enumerate()
        .map(|(i, (title, url, snippet))| format!("{}. [{title}]({url})\n   {snippet}", i + 1))
        .collect::<Vec<_>>()
        .join("\n"))
}

// ─────────────────────────── сессии ───────────────────────────

/// `BrowserSession`: list / clear.
pub fn browser_session(args: &Value, cfg: &BrowserConfig) -> Result<String, BrowserError> {
    let action = {
        let value = arg_str(args, "action");
        if value.is_empty() {
            "list".to_string()
        } else {
            value.to_string()
        }
    };
    if action == "clear" {
        let session = {
            let value = arg_str(args, "session");
            if value.is_empty() {
                "default".to_string()
            } else {
                value.to_string()
            }
        };
        let dir = cfg.profiles_dir.join(&session);
        if !dir.exists() {
            return Err(BrowserError::Input(format!(
                "Профиль '{session}' не найден"
            )));
        }
        std::fs::remove_dir_all(&dir).map_err(|e| {
            BrowserError::Runtime(format!(
                "Не удалось удалить профиль '{}': {e}",
                dir.display()
            ))
        })?;
        return Ok(format!("Профиль '{session}' удалён."));
    }

    let mut out: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&cfg.profiles_dir) {
        let mut sessions: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        sessions.sort();
        out.push(format!(
            "Профили-сессии: {}",
            if sessions.is_empty() {
                "(нет)".to_string()
            } else {
                sessions.join(", ")
            }
        ));
    }
    if let Ok(entries) = std::fs::read_dir(&cfg.pdf_dir) {
        let mut files: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".pdf"))
            .collect();
        files.sort();
        let shown: Vec<String> = files.iter().rev().take(5).cloned().collect();
        out.push(format!(
            "Сохранённые PDF ({}): {}",
            files.len(),
            if shown.is_empty() {
                "(нет)".to_string()
            } else {
                shown.join(", ")
            }
        ));
    }
    let text = out.join("\n").trim().to_string();
    Ok(if text.is_empty() {
        "(нет профилей и PDF)".to_string()
    } else {
        text
    })
}

// ─────────────────────────── скачивание ───────────────────────────

/// `BrowserDownload`: скачивание файла через headless Chrome (BoringSSL).
pub fn browser_download(args: &Value, cfg: &BrowserConfig) -> Result<String, BrowserError> {
    let url = arg_str(args, "url").trim().to_string();
    let output_path = arg_str(args, "outputPath").trim().to_string();
    if url.is_empty() {
        return Err(BrowserError::Input("url обязателен".to_string()));
    }
    if output_path.is_empty() {
        return Err(BrowserError::Input("outputPath обязателен".to_string()));
    }
    let timeout_ms = clamp(arg_num(args, "timeout").unwrap_or(300_000), 30_000, 600_000) as u64;
    let output = PathBuf::from(&output_path);
    let download_dir = output
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&download_dir).map_err(|e| {
        BrowserError::Runtime(format!(
            "Не удалось создать {}: {e}",
            download_dir.display()
        ))
    })?;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let temp_profile = cfg.profiles_dir.join(format!("_dl_{stamp}"));

    let chrome = ChromeProcess::launch(&cfg.chrome_exe, &temp_profile, &["--no-sandbox"])
        .map_err(BrowserError::Runtime)?;
    let mut cdp = Cdp::connect(chrome.port, &chrome.ws_path).map_err(BrowserError::Runtime)?;
    cdp::set_download_behavior(&mut cdp, &download_dir).map_err(BrowserError::Runtime)?;
    let (target, session) = cdp::new_page(&mut cdp).map_err(BrowserError::Runtime)?;
    // Навигация может «упасть» из-за самого скачивания — это нормально.
    let _ = cdp::navigate_and_wait(&mut cdp, &session, &url, Duration::from_millis(timeout_ms));

    let filename = output
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut downloaded = false;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1_000));
        let Ok(entries) = std::fs::read_dir(&download_dir) else {
            continue;
        };
        let names: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        if names.iter().any(|n| n == &filename) {
            // Файл появился — дать записи завершиться.
            std::thread::sleep(Duration::from_millis(1_000));
            let src = download_dir.join(&filename);
            if src != output {
                std::fs::copy(&src, &output).map_err(|e| {
                    BrowserError::Runtime(format!("Не удалось скопировать файл: {e}"))
                })?;
            }
            downloaded = true;
            break;
        }
    }

    cdp::close_target(&mut cdp, &target);
    drop(chrome);
    let _ = std::fs::remove_dir_all(&temp_profile);

    if !downloaded {
        return Err(BrowserError::Runtime(format!(
            "Таймаут скачивания ({}с)",
            timeout_ms / 1000
        )));
    }
    let bytes = std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
    log::info!("[browser] BrowserDownload: OK {bytes} байт → {output_path}");
    Ok(json!({
        "success": true,
        "bytes": bytes,
        "path": output_path,
        "method": "chrome_cdp",
    })
    .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn cfg() -> BrowserConfig {
        BrowserConfig {
            chrome_exe: Path::new("нет-chrome.exe").to_path_buf(),
            profiles_dir: Path::new("нет-профилей").to_path_buf(),
            pdf_dir: Path::new("нет-pdf").to_path_buf(),
        }
    }

    #[test]
    fn fetch_requires_url() {
        let err = browser_fetch(&json!({"url": ""}), &cfg()).unwrap_err();
        assert!(matches!(err, BrowserError::Input(_)));
    }

    #[test]
    fn fetch_rejects_private_without_allow() {
        let err = browser_fetch(&json!({"url": "http://127.0.0.1/x"}), &cfg()).unwrap_err();
        assert!(matches!(err, BrowserError::Input(_)));
        assert!(err.to_string().contains("allowPrivate"));
    }

    #[test]
    fn search_requires_query_and_known_engine() {
        assert!(matches!(
            browser_search(&json!({"query": ""}), &cfg()).unwrap_err(),
            BrowserError::Input(_)
        ));
        let err = browser_search(&json!({"query": "rust", "engine": "yahoo"}), &cfg()).unwrap_err();
        assert!(err.to_string().contains("Неизвестный движок"));
    }

    #[test]
    fn engine_urls_carry_encoded_query() {
        let (url, selector) = engine_url("bing", "rust tauri").unwrap();
        assert!(url.contains("q=rust%20tauri"));
        assert_eq!(selector, "li.b_algo");
        assert!(engine_url("nope", "x").is_none());
    }

    #[test]
    fn search_extract_js_escapes_selector() {
        let js = search_extract_js(r#"div[data-x="1"]"#);
        assert!(js.contains("[^>]*"));
        assert!(js.contains(r#"const sel = "div[data-x=\"1\"]";"#));
        assert!(js.contains("document.querySelectorAll(sel)"));
    }

    #[test]
    fn clean_search_url_unwraps_google_redirect() {
        let cleaned = clean_search_url(
            "/url?q=https%3A%2F%2Fexample.test%2Fa",
            "https://www.google.com/search?q=x",
        );
        assert_eq!(cleaned, "https://example.test/a");
        let cleaned = clean_search_url("/relative/path", "https://site.test/base");
        assert_eq!(cleaned, "https://site.test/relative/path");
    }

    #[test]
    fn download_requires_url_and_path() {
        assert!(matches!(
            browser_download(&json!({"url": "", "outputPath": "x"}), &cfg()).unwrap_err(),
            BrowserError::Input(_)
        ));
        assert!(matches!(
            browser_download(
                &json!({"url": "https://a.test/f", "outputPath": ""}),
                &cfg()
            )
            .unwrap_err(),
            BrowserError::Input(_)
        ));
    }

    #[test]
    fn session_list_on_missing_dirs_is_honest() {
        let out = browser_session(&json!({"action": "list"}), &cfg()).unwrap();
        assert_eq!(out, "(нет профилей и PDF)");
    }

    #[test]
    fn session_clear_missing_profile_is_input_error() {
        let err =
            browser_session(&json!({"action": "clear", "session": "nope"}), &cfg()).unwrap_err();
        assert!(matches!(err, BrowserError::Input(_)));
    }

    #[test]
    fn slug_is_filesystem_safe() {
        let slug = slug_for("https://example.test/a/b?c=d");
        assert!(!slug.contains('/'));
        assert!(!slug.contains('?'));
        assert!(!slug.is_empty());
    }

    #[test]
    fn fetch_unknown_mode_falls_back_to_auto() {
        // Неизвестный режим не должен падать «неизвестный режим» — TS тоже
        // трактовал всё, кроме fast/render/pdf, как auto.
        let err = browser_fetch(
            &json!({"url": "http://127.0.0.1/x", "mode": "weird"}),
            &cfg(),
        )
        .unwrap_err();
        assert!(
            matches!(err, BrowserError::Input(_)),
            "SSRF отсекается до режима"
        );
    }

    /// Живой прогон через НАСТОЯЩИЙ Chrome (нужен установленный Chrome-for-Testing).
    /// Запуск:
    ///   set BROWSER_TOOLS_CHROME=<path>\chrome.exe
    ///   test-plugin.bat browser-tools --lib -- --ignored --test-threads=1
    #[test]
    #[ignore]
    fn live_browser_fetch_renders_example_com() {
        let exe = std::env::var("BROWSER_TOOLS_CHROME")
            .expect("задайте BROWSER_TOOLS_CHROME=путь к chrome.exe");
        let root = std::env::temp_dir().join("browser_tools_live");
        let live = BrowserConfig {
            chrome_exe: PathBuf::from(exe),
            profiles_dir: root.join("profiles"),
            pdf_dir: root.join("pdf"),
        };
        let out = browser_fetch(
            &json!({"url": "https://example.com", "mode": "render"}),
            &live,
        )
        .expect("рендер example.com обязан пройти");
        assert!(
            out.to_lowercase().contains("example domain"),
            "нет текста страницы после рендера: {out}"
        );
    }
}
