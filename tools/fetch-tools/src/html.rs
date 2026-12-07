//! Лёгкое извлечение читаемого текста из HTML — порт парсерной части
//! `docs_fetcher.ts` (без jsdom/cheerio).
//!
//! Объявленное отличие от TS (исправление мёртвой ветки, не свободная
//! интерпретация): в TS-контейнеры вида `.markdown-body` объявлены с
//! `type: 'class'` БЕЗ поля `attr`, а вызов идёт как
//! `findTagsByAttr(cleaned, c.attr as string, c.value)` — то есть поиск
//! атрибута с именем буквально `"undefined"`, и class-селекторы не срабатывали
//! никогда (жили только `article`, `main`, `[role=main]` и фолбэк на `body`).
//! Здесь class-контейнеры ищутся по атрибуту `class` — как и подразумевалось.

use regex::Regex;
use web_tools::http::{
    extract_tag_content, find_balanced_block, find_tags_by_attr, normalize_text, unescape_html,
};

/// Контейнеры основного контента (порядок важен — от точного к общему).
const CONTAINERS: [(&str, ContainerKind); 8] = [
    ("article", ContainerKind::Tag),
    ("main", ContainerKind::Tag),
    ("main", ContainerKind::Attr("role")),
    ("markdown-body", ContainerKind::Class),
    ("article-content", ContainerKind::Class),
    ("post-content", ContainerKind::Class),
    ("entry-content", ContainerKind::Class),
    ("content", ContainerKind::Class),
];

#[derive(Debug, Clone, Copy)]
enum ContainerKind {
    Tag,
    Attr(&'static str),
    Class,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Extraction {
    pub title: String,
    pub text: String,
    /// Селектор контейнера, из которого взяли текст (`article`, `body`, `metadata`).
    pub mode: String,
    pub canonical: Option<String>,
}

fn tags_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]+>").expect("константная регулярка"))
}

fn spaces_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").expect("константная регулярка"))
}

/// Порт `matchTitle`.
pub fn match_title(html: &str) -> String {
    let Ok(re) = Regex::new(r"(?is)<title[^>]*>([\s\S]*?)</title>") else {
        return String::new();
    };
    match re.captures(html) {
        Some(caps) => {
            let inner = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let without_tags = tags_re().replace_all(inner, " ");
            spaces_re()
                .replace_all(&unescape_html(&without_tags), " ")
                .trim()
                .to_string()
        }
        None => String::new(),
    }
}

/// Порт `matchMetaDescription` (name/property = description | og:description).
pub fn match_meta_description(html: &str) -> String {
    let patterns = [
        r#"(?is)<meta[^>]+(?:name|property)=["']description["'][^>]*>"#,
        r#"(?is)<meta[^>]+(?:name|property)=["']og:description["'][^>]*>"#,
    ];
    for pattern in patterns {
        let Ok(re) = Regex::new(pattern) else {
            continue;
        };
        let Some(m) = re.find(html) else { continue };
        if let Ok(content_re) = Regex::new(r#"(?is)content=["']([^"']*)["']"#) {
            if let Some(caps) = content_re.captures(m.as_str()) {
                let value = caps.get(1).map(|c| c.as_str()).unwrap_or("");
                return unescape_html(value).trim().to_string();
            }
        }
    }
    String::new()
}

/// Порт `matchCanonicalUrl`: реальный адрес страницы (canonical/og:url).
pub fn match_canonical_url(html: &str) -> Option<String> {
    let patterns = [
        r#"(?is)<link[^>]+rel=["']canonical["'][^>]*>"#,
        r#"(?is)<meta[^>]+property=["']og:url["'][^>]*>"#,
    ];
    for pattern in patterns {
        let Ok(re) = Regex::new(pattern) else {
            continue;
        };
        let Some(m) = re.find(html) else { continue };
        for value_re in [
            r#"(?is)href=["']([^"']*)["']"#,
            r#"(?is)content=["']([^"']*)["']"#,
        ] {
            let Ok(vre) = Regex::new(value_re) else {
                continue;
            };
            if let Some(caps) = vre.captures(m.as_str()) {
                let value = caps.get(1).map(|c| c.as_str()).unwrap_or("");
                let cleaned = unescape_html(value).trim().to_string();
                if !cleaned.is_empty() {
                    return Some(cleaned);
                }
            }
        }
    }
    None
}

/// Порт `stripNoiseTags`: вырезать скрипты/стили/навигацию и комментарии.
pub fn strip_noise_tags(html: &str) -> String {
    const NOISE: [&str; 10] = [
        "script", "style", "noscript", "template", "iframe", "svg", "canvas", "nav", "footer",
        "header",
    ];
    let mut out = html.to_string();
    for tag in NOISE {
        let Ok(re) = Regex::new(&format!("(?i)<{tag}\\b")) else {
            continue;
        };
        for _ in 0..5 {
            let Some(m) = re.find(&out) else { break };
            let Some((start, end)) = find_balanced_block(&out, tag, m.start()) else {
                break;
            };
            out = format!("{}{}", &out[..start], &out[end..]);
        }
    }
    let Ok(comments) = Regex::new(r"(?s)<!--[\s\S]*?-->") else {
        return out;
    };
    comments.replace_all(&out, "").to_string()
}

/// Порт `blockToText`: блок HTML → текст с сохранением структуры абзацев.
pub fn block_to_text(block: &str) -> String {
    let has_paragraphs = Regex::new(r"(?i)<p[\s>]")
        .map(|re| re.is_match(block))
        .unwrap_or(false);

    let headings_re = Regex::new(r"(?is)<h[1-6][^>]*>[\s\S]*?</h[1-6]>").expect("константная");
    let with_headings = headings_re
        .replace_all(block, |caps: &regex::Captures| {
            format!(
                "\n{}\n",
                unescape_html(&tags_re().replace_all(&caps[0], " "))
            )
        })
        .to_string();

    let text = if has_paragraphs {
        let blocks_re = Regex::new(r"(?is)<(p|li|blockquote)[^>]*>([\s\S]*?)</(p|li|blockquote)>")
            .expect("константная");
        blocks_re
            .replace_all(&with_headings, |caps: &regex::Captures| {
                format!(
                    "\n{}\n",
                    unescape_html(&tags_re().replace_all(&caps[2], " "))
                )
            })
            .to_string()
    } else {
        let breaks_re = Regex::new(r"(?i)<(p|div|li|tr|br|blockquote|pre|ul|ol|table)[^>]*>")
            .expect("константная");
        breaks_re.replace_all(&with_headings, "\n").to_string()
    };

    unescape_html(&tags_re().replace_all(&text, " "))
}

/// Содержимое блока без внешнего открывающего и закрывающего тега — порт
/// `html.slice(block.start + openTag.length, block.end - "</tag>".length)`.
pub fn inner_block(html: &str, tag: &str, start: usize, end: usize) -> Option<String> {
    let open_len = tags_re().find(html.get(start..)?)?.as_str().len();
    let close_len = format!("</{tag}>").len();
    let inner_end = end.checked_sub(close_len)?;
    let inner_start = start + open_len;
    if inner_start > inner_end || inner_end > html.len() {
        return None;
    }
    Some(html[inner_start..inner_end].to_string())
}

fn container_content(cleaned: &str, name: &str, kind: ContainerKind) -> Option<String> {
    let attr = match kind {
        ContainerKind::Tag => return extract_tag_content(cleaned, name),
        ContainerKind::Attr(attr) => attr,
        ContainerKind::Class => "class",
    };
    for (tag, index) in find_tags_by_attr(cleaned, attr, name) {
        let Some((start, end)) = find_balanced_block(cleaned, &tag, index) else {
            continue;
        };
        let Some(content) = inner_block(cleaned, &tag, start, end) else {
            continue;
        };
        if !content.is_empty() {
            return Some(content);
        }
    }
    None
}

/// Порт `extractMainText`.
pub fn extract_main_text(html: &str) -> Extraction {
    let title = match_title(html);
    let meta_desc = match_meta_description(html);
    let canonical = match_canonical_url(html);
    let cleaned = strip_noise_tags(html);

    for (name, kind) in CONTAINERS {
        let Some(content) = container_content(&cleaned, name, kind) else {
            continue;
        };
        let text = normalize_text(&block_to_text(&content));
        if text.chars().count() >= 120 {
            return Extraction {
                title,
                text,
                mode: match kind {
                    ContainerKind::Tag => name.to_string(),
                    ContainerKind::Attr(a) => format!("[{a}={name}]"),
                    ContainerKind::Class => format!(".{name}"),
                },
                canonical,
            };
        }
    }

    let body = extract_tag_content(&cleaned, "body").unwrap_or_else(|| cleaned.clone());
    let body_text = normalize_text(&block_to_text(&body));
    if !body_text.is_empty() {
        return Extraction {
            title,
            text: body_text,
            mode: "body".to_string(),
            canonical,
        };
    }

    let fallback = normalize_text(
        &[title.clone(), meta_desc]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
    );
    Extraction {
        title,
        text: fallback,
        mode: "metadata".to_string(),
        canonical,
    }
}

/// Порт `looksLikeHtml`.
pub fn looks_like_html(raw: &str) -> bool {
    Regex::new(r"(?i)<!doctype html|<html[\s>]|<body[\s>]")
        .map(|re| re.is_match(raw))
        .unwrap_or(false)
}

/// Порт проверки `text && !/<[a-z][^>]*>/i` — текст без единого HTML-тега.
pub fn has_html_tag(text: &str) -> bool {
    Regex::new(r"(?i)<[a-z][^>]*>")
        .map(|re| re.is_match(text))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_is_extracted_and_unescaped() {
        let html = "<html><head><title> Rust &amp; Tauri </title></head></html>";
        assert_eq!(match_title(html), "Rust & Tauri");
        assert_eq!(match_title("<html></html>"), "");
    }

    #[test]
    fn meta_description_prefers_description_then_og() {
        let html = r#"<meta property="og:description" content="og текст">"#;
        assert_eq!(match_meta_description(html), "og текст");
        let html = r#"<meta name="description" content="обычный">"#;
        assert_eq!(match_meta_description(html), "обычный");
        assert_eq!(match_meta_description("<html></html>"), "");
    }

    #[test]
    fn canonical_from_link_or_og_url() {
        let html = r#"<link rel="canonical" href="https://a.test/article">"#;
        assert_eq!(
            match_canonical_url(html),
            Some("https://a.test/article".to_string())
        );
        let html = r#"<meta property="og:url" content="https://b.test/x">"#;
        assert_eq!(
            match_canonical_url(html),
            Some("https://b.test/x".to_string())
        );
        assert_eq!(match_canonical_url("<html></html>"), None);
    }

    #[test]
    fn noise_tags_and_comments_removed() {
        let html =
            "<body><script>var x=1;</script><style>a{}</style><!-- skip --><p>текст</p></body>";
        let out = strip_noise_tags(html);
        assert!(!out.contains("var x=1"));
        assert!(!out.contains("a{}"));
        assert!(!out.contains("skip"));
        assert!(out.contains("текст"));
    }

    #[test]
    fn article_container_wins_over_body() {
        let inner = "слово ".repeat(40);
        let html = format!("<html><body><article><p>{inner}</p></article><p>шум</p></body></html>");
        let ex = extract_main_text(&html);
        assert_eq!(ex.mode, "article");
        assert!(ex.text.contains("слово"));
        assert!(!ex.text.contains("шум"));
    }

    #[test]
    fn class_container_is_used_when_no_article() {
        let inner = "контент ".repeat(30);
        let html = format!("<html><body><div class=\"content\"><p>{inner}</p></div></body></html>");
        let ex = extract_main_text(&html);
        assert_eq!(ex.mode, ".content");
        assert!(ex.text.contains("контент"));
    }

    #[test]
    fn role_main_is_used() {
        let inner = "main-cont ".repeat(30);
        let html = format!("<html><body><div role=\"main\"><p>{inner}</p></div></body></html>");
        let ex = extract_main_text(&html);
        assert_eq!(ex.mode, "[role=main]");
    }

    #[test]
    fn metadata_fallback_when_no_text() {
        let html = "<html><head><title>Заголовок</title><meta name=\"description\" content=\"Описание\"></head><body></body></html>";
        let ex = extract_main_text(html);
        assert_eq!(ex.mode, "metadata");
        assert!(ex.text.contains("Заголовок"));
        assert!(ex.text.contains("Описание"));
    }

    #[test]
    fn looks_like_html_detects_doctype_html_body() {
        assert!(looks_like_html("<!DOCTYPE html><html></html>"));
        assert!(looks_like_html("<body>x</body>"));
        assert!(!looks_like_html("{\"json\":true}"));
        assert!(!looks_like_html("plain text"));
    }

    #[test]
    fn has_html_tag_detects_any_tag() {
        assert!(has_html_tag("<p>a</p>"));
        assert!(!has_html_tag("просто текст"));
        assert!(!has_html_tag("2 < 3 > 1"));
    }

    #[test]
    fn block_to_text_keeps_paragraph_breaks() {
        let out = block_to_text("<p>Первый</p><p>Второй</p>");
        assert!(out.contains("Первый"));
        assert!(out.contains("Второй"));
        assert!(out.contains('\n'));
    }
}
