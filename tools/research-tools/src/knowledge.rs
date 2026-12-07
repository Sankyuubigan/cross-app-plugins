//! `WikipediaSearch` и `Weather` — порт `src-tauri/mcp_servers/knowledge_api.ts`.
//!
//! Без API-ключей: MediaWiki API (поиск + интро-выжимки) и wttr.in (погода).
//!
//! Объявленное отличие от TS: `httpsGetJson` в TS отклонял ЛЮБОЙ редирект,
//! здесь HTTP-слой (`web-tools::http`, порт `web_http.ts`) следует за
//! редиректами (до 5) — для этих двух сервисов разницы в поведении нет,
//! а слой один на репозиторий (правило «одна возможность — одна реализация»).

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;
use web_tools::http::{js_encode_uri_component, request, RequestOpts};

use crate::{clip, field, ResearchError};

pub const NAME_WIKIPEDIA: &str = "WikipediaSearch";
pub const NAME_WEATHER: &str = "Weather";

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const TIMEOUT_MS: u64 = 20_000;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const SNIPPET_MAX: usize = 600;

fn lang_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z]{2,3}$").expect("статическая регулярка валидна"))
}

fn strip_tags_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]+>").expect("статическая регулярка валидна"))
}

fn get_json(url: &str) -> Result<Value, String> {
    let opts = RequestOpts {
        headers: vec![
            ("User-Agent".to_string(), UA.to_string()),
            ("Accept".to_string(), "application/json".to_string()),
        ],
        timeout_ms: Some(TIMEOUT_MS),
        max_bytes: Some(MAX_BYTES),
        ..Default::default()
    };
    let res = web_tools::search::runtime()
        .block_on(request(url, &opts))
        .map_err(|e| format!("{e}"))?;
    if res.status != 200 {
        return Err(format!("HTTP {} от {url}", res.status));
    }
    serde_json::from_str(&res.text).map_err(|e| format!("Невалидный JSON от {url}: {e}"))
}

fn wiki_api(lang: &str) -> String {
    format!("https://{lang}.wikipedia.org/w/api.php")
}

/// Порт `wikipediaSearch`.
pub fn wikipedia_search(args: &Value) -> Result<String, ResearchError> {
    let query = field(args, "query").trim().to_string();
    if query.is_empty() {
        return Err(ResearchError::Input(
            "WikipediaSearch: укажи 'query'.".into(),
        ));
    }
    let raw_lang = field(args, "lang");
    let lang = if lang_regex().is_match(&raw_lang) {
        raw_lang
    } else {
        "ru".to_string()
    };

    let api = wiki_api(&lang);
    let search_url = format!(
        "{api}?action=query&list=search&srsearch={}&srlimit=5&format=json&utf8=1&origin=*",
        js_encode_uri_component(&query)
    );
    let data = get_json(&search_url)
        .map_err(|e| ResearchError::Network(format!("WikipediaSearch: {e}")))?;
    let hits: Vec<&Value> = data
        .get("query")
        .and_then(|q| q.get("search"))
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().collect())
        .unwrap_or_default();
    if hits.is_empty() {
        return Ok(format!(
            "Ничего не найдено в Википедии по запросу \"{query}\"."
        ));
    }

    let titles = hits
        .iter()
        .map(|h| field(h, "title"))
        .collect::<Vec<_>>()
        .join("|");
    let extracts_url = format!(
        "{api}?action=query&prop=extracts&exintro&explaintext&redirects=1&format=json&utf8=1&origin=*&titles={}",
        js_encode_uri_component(&titles)
    );
    let ext_data = get_json(&extracts_url)
        .map_err(|e| ResearchError::Network(format!("WikipediaSearch: {e}")))?;
    let empty = serde_json::Map::new();
    let pages = ext_data
        .get("query")
        .and_then(|q| q.get("pages"))
        .and_then(|p| p.as_object())
        .unwrap_or(&empty);

    let mut result: Vec<String> = Vec::new();
    for hit in &hits {
        let title = field(hit, "title");
        let page = pages.values().find(|p| field(p, "title") == title);
        let extract = page
            .map(|p| field(p, "extract").trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                strip_tags_regex()
                    .replace_all(&field(hit, "snippet"), "")
                    .to_string()
            });
        let page_url = format!(
            "https://{lang}.wikipedia.org/wiki/{}",
            js_encode_uri_component(&title.replace(' ', "_"))
        );
        let snippet = if extract.chars().count() > SNIPPET_MAX {
            format!("{}…", clip(&extract, SNIPPET_MAX))
        } else {
            extract
        };
        result.push(format!("[{title}]\nИсточник: {page_url}\n{snippet}"));
    }
    Ok(result.join("\n\n"))
}

/// Порт `weather`.
pub fn weather(args: &Value) -> Result<String, ResearchError> {
    let city = field(args, "city").trim().to_string();
    if city.is_empty() {
        return Err(ResearchError::Input("Weather: укажи 'city'.".into()));
    }
    let url = format!(
        "https://wttr.in/{}?format=j1&lang=ru",
        js_encode_uri_component(&city)
    );
    let data = get_json(&url).map_err(|e| ResearchError::Network(format!("Weather: {e}")))?;

    let current = data
        .get("current_condition")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first());
    let Some(cur) = current else {
        return Err(ResearchError::Network(format!(
            "Не удалось получить погоду для \"{city}\" (нет данных от wttr.in). Проверь название города."
        )));
    };

    let desc = cur
        .get("weatherDesc")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .map(|d| field(d, "value"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "без описания".to_string());

    let mut lines = vec![
        format!("Погода в {city}:"),
        format!(
            "Температура: {}°C (ощущается как {}°C)",
            field(cur, "temp_C"),
            field(cur, "FeelsLikeC")
        ),
        format!("Описание: {desc}"),
        format!("Влажность: {}%", field(cur, "humidity")),
        format!(
            "Ветер: {} км/ч ({})",
            field(cur, "windspeedKmph"),
            field(cur, "winddir16Point")
        ),
        format!("Облачность: {}%", field(cur, "cloudcover")),
    ];
    if let Some(today) = data
        .get("weather")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
    {
        lines.push(format!(
            "Сегодня: мин {}°C, макс {}°C",
            field(today, "mintempC"),
            field(today, "maxtempC")
        ));
    }
    lines.push(format!(
        "Источник: https://wttr.in/{}",
        js_encode_uri_component(&city)
    ));
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_inputs_are_usage_errors() {
        assert!(matches!(
            wikipedia_search(&serde_json::json!({"query": ""})).unwrap_err(),
            ResearchError::Input(_)
        ));
        assert!(matches!(
            weather(&serde_json::json!({"city": "  "})).unwrap_err(),
            ResearchError::Input(_)
        ));
    }

    #[test]
    fn lang_regex_accepts_two_or_three_letters_only() {
        assert!(lang_regex().is_match("ru"));
        assert!(lang_regex().is_match("en"));
        assert!(lang_regex().is_match("deu"));
        assert!(!lang_regex().is_match("russian"));
        assert!(!lang_regex().is_match("r"));
        assert!(!lang_regex().is_match("RU"));
        assert!(!lang_regex().is_match("../etc"));
    }

    #[test]
    fn strip_tags_removes_markup_from_snippet() {
        let raw = "столица <span class=\"searchmatch\">Австралии</span>";
        assert_eq!(strip_tags_regex().replace_all(raw, ""), "столица Австралии");
    }

    #[test]
    fn wiki_url_encodes_spaces_as_underscores() {
        let title = "Canberra city centre".replace(' ', "_");
        assert_eq!(js_encode_uri_component(&title), "Canberra_city_centre");
    }

    #[test]
    fn snippet_clipped_at_600_chars_with_ellipsis() {
        let long = "ж".repeat(700);
        let out = if long.chars().count() > SNIPPET_MAX {
            format!("{}…", clip(&long, SNIPPET_MAX))
        } else {
            long.clone()
        };
        assert_eq!(out.chars().count(), SNIPPET_MAX + 1);
        assert!(out.ends_with('…'));
    }
}
