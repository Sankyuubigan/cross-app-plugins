//! HTML → markdown: порт `htmlToMarkdown` + `elementToText` из `browser.ts`.
//!
//! Вместо jsdom + `@mozilla/readability` — разбор через `scraper` и выбор
//! контейнера (`article` → `main` → `[role=main]` → `body`). Ссылки, картинки,
//! заголовки и `pre` конвертируются по тем же правилам, что в TS.

use regex::Regex;
use scraper::{ElementRef, Html, Node, Selector};

const BLOCK_TAGS: [&str; 19] = [
    "p",
    "div",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "li",
    "blockquote",
    "section",
    "article",
    "ul",
    "ol",
    "table",
    "tr",
    "td",
    "th",
    "figure",
];

/// Порт `htmlToMarkdown`.
pub fn html_to_markdown(html: &str, url: &str) -> String {
    let doc = Html::parse_document(html);
    let title = extract_title(&doc).unwrap_or_else(|| url.to_string());

    let container = ["article", "main", "[role=main]", "body"]
        .iter()
        .filter_map(|sel| Selector::parse(sel).ok())
        .find_map(|sel| doc.select(&sel).next())
        .unwrap_or_else(|| doc.root_element());

    let mut out = String::new();
    walk(container, &mut out);
    let text = normalize(&out);

    let header = format!("# {title}\n\n");
    format!("{header}{text}").trim().to_string()
}

fn extract_title(doc: &Html) -> Option<String> {
    let selector = Selector::parse("title").ok()?;
    let text = doc
        .select(&selector)
        .next()
        .map(|el| el.text().collect::<String>())
        .unwrap_or_default()
        .trim()
        .to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn normalize(text: &str) -> String {
    let triple = Regex::new(r"\n{3,}").expect("константная регулярка");
    let trailing = Regex::new(r"[ \t]+\n").expect("константная регулярка");
    trailing
        .replace_all(&triple.replace_all(text, "\n\n"), "\n")
        .trim()
        .to_string()
}

fn is_heading(tag: &str) -> bool {
    tag.len() == 2
        && tag.starts_with('h')
        && tag.as_bytes().get(1).is_some_and(|b| b.is_ascii_digit())
}

fn walk(el: ElementRef, out: &mut String) {
    let tag = el.value().name().to_lowercase();
    if matches!(tag.as_str(), "script" | "style" | "noscript" | "svg") {
        return;
    }
    if tag == "br" {
        out.push('\n');
        return;
    }
    if tag == "a" {
        let href = el.value().attr("href").unwrap_or("");
        let text = el.text().collect::<String>().trim().to_string();
        if !text.is_empty() {
            if href.starts_with("http") {
                out.push_str(&format!("[{text}]({href})"));
            } else {
                out.push_str(&text);
            }
        }
        return;
    }
    if tag == "img" {
        let alt = el
            .value()
            .attr("alt")
            .or_else(|| el.value().attr("title"))
            .unwrap_or("");
        if !alt.is_empty() {
            out.push_str(&format!("[изображение: {alt}]"));
        }
        return;
    }
    if tag == "pre" {
        let text = el.text().collect::<String>();
        out.push_str(&format!("```\n{text}\n```\n"));
        return;
    }

    let is_block = BLOCK_TAGS.contains(&tag.as_str());
    let heading = is_heading(&tag);
    if is_block && !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if heading {
        if let Ok(level) = tag[1..].parse::<usize>() {
            out.push_str(&"#".repeat(level));
            out.push(' ');
        }
    }

    for child in el.children() {
        match child.value() {
            Node::Text(text) => out.push_str(text),
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    walk(child_el, out);
                }
            }
            _ => {}
        }
    }

    if heading && !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    } else if is_block && !out.is_empty() && !out.ends_with('\n') && !out.ends_with(' ') {
        out.push('\n');
    }
}

/// Текст «как в браузере» без markdown-разметки — для PDF-ответа.
pub fn html_to_text(html: &str) -> String {
    normalize(
        &html_to_markdown(html, "")
            .lines()
            .filter(|l| !l.starts_with("# "))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_and_headings() {
        let html = "<html><head><title>Заголовок страницы</title></head><body><h1>Раздел</h1><p>Текст статьи.</p></body></html>";
        let md = html_to_markdown(html, "https://a.test/x");
        assert!(md.starts_with("# Заголовок страницы"));
        assert!(md.contains("# Раздел"));
        assert!(md.contains("Текст статьи."));
    }

    #[test]
    fn links_become_markdown() {
        let html = "<body><p>См. <a href=\"https://ext.test/a\">внешнюю</a> и <a href=\"/local\">локальную</a>.</p></body>";
        let md = html_to_markdown(html, "https://a.test");
        assert!(md.contains("[внешнюю](https://ext.test/a)"));
        assert!(md.contains("локальную"));
        assert!(
            !md.contains("](/local)"),
            "относительные ссылки не становятся markdown"
        );
    }

    #[test]
    fn images_and_pre() {
        let html = "<body><img alt=\"схема\" src=\"x.png\"><pre>let a = 1;</pre></body>";
        let md = html_to_markdown(html, "https://a.test");
        assert!(md.contains("[изображение: схема]"));
        assert!(md.contains("```\nlet a = 1;\n```"));
    }

    #[test]
    fn script_and_style_are_dropped() {
        let html = "<body><script>evil()</script><style>.a{}</style><p>текст</p></body>";
        let md = html_to_markdown(html, "https://a.test");
        assert!(!md.contains("evil()"));
        assert!(!md.contains(".a{}"));
        assert!(md.contains("текст"));
    }

    #[test]
    fn article_container_preferred_over_body() {
        let html =
            "<body><nav>меню</nav><article><p>статья</p></article><footer>подвал</footer></body>";
        let md = html_to_markdown(html, "https://a.test");
        assert!(md.contains("статья"));
        assert!(!md.contains("меню"));
        assert!(!md.contains("подвал"));
    }

    #[test]
    fn no_three_consecutive_newlines() {
        let html = "<body><div><div><p>a</p></div></div><p>b</p></body>";
        let md = html_to_markdown(html, "https://a.test");
        assert!(!md.contains("\n\n\n"));
    }
}
