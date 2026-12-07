//! `AcademicSearch` — порт `src-tauri/mcp_servers/academic_search.ts` 1-в-1.
//!
//! Поиск научных статей без API-ключей: OpenAlex (primary) → Crossref (fallback).
//! OpenAlex отдаёт абстракт инвертированным индексом — собираем текст по позициям.

use serde_json::Value;
use web_tools::http::{js_encode_uri_component, request, RequestOpts};

use crate::{clip, field, ResearchError};

pub const NAME: &str = "AcademicSearch";

const OPENALEX: &str = "https://api.openalex.org/works";
const CROSSREF: &str = "https://api.crossref.org/works";
/// UA с контактом — требование «вежливого пула» OpenAlex/Crossref.
/// Нейтральный по правилу репозитория плагинов (в TS стоял king-orch-префикс).
const UA: &str = "research-tools/0.1 (mailto: research@example.invalid)";

const PER_PAGE_DEFAULT: i64 = 8;
const PER_PAGE_MAX: i64 = 15;
const TIMEOUT_MS: u64 = 15_000;
const MAX_BYTES: usize = 3 * 1024 * 1024;
const ABSTRACT_MAX: usize = 600;

/// Инвертированный индекс абстракта OpenAlex: `{"word": [0, 5], ...}` → текст
/// по позициям. Порт `rebuildAbstract`.
pub fn rebuild_abstract(inverted: Option<&Value>) -> String {
    let Some(Value::Object(map)) = inverted else {
        return String::new();
    };
    let mut words: Vec<(i64, String)> = Vec::new();
    for (word, positions) in map {
        if let Some(arr) = positions.as_array() {
            for p in arr {
                if let Some(pos) = p.as_i64() {
                    words.push((pos, word.clone()));
                }
            }
        }
    }
    words.sort_by_key(|(pos, _)| *pos);
    let joined = words
        .into_iter()
        .map(|(_, w)| w)
        .collect::<Vec<_>>()
        .join(" ");
    clip(&joined, ABSTRACT_MAX)
}

/// Формат блока из OpenAlex — чистая функция (тесты без сети).
pub fn format_openalex(json: &Value) -> String {
    let items: Vec<&Value> = json
        .get("results")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|w| !field(w, "display_name").is_empty())
                .collect()
        })
        .unwrap_or_default();
    if items.is_empty() {
        return String::new();
    }
    let blocks: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let authors: Vec<String> = w
                .get("authorships")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .take(5)
                        .map(|a| {
                            a.get("author")
                                .map(|au| field(au, "display_name"))
                                .unwrap_or_default()
                        })
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let journal = w
                .get("primary_location")
                .and_then(|pl| pl.get("source"))
                .map(|s| field(s, "display_name"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "—".to_string());
            let year = field(w, "publication_year");
            let year = if year.is_empty() {
                "—".to_string()
            } else {
                year
            };
            let cited = w
                .get("cited_by_count")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let abstract_text = rebuild_abstract(w.get("abstract_inverted_index"));

            let mut lines = vec![
                format!("[{}] {} ({})", i + 1, field(w, "display_name"), year),
                format!(
                    "Авторы: {}",
                    if authors.is_empty() {
                        "—".to_string()
                    } else {
                        authors.join(", ")
                    }
                ),
                format!("Журнал: {journal} | Цитирований: {cited}"),
            ];
            let doi = field(w, "doi");
            if !doi.is_empty() {
                let clean = strip_doi_prefix(&doi);
                lines.push(format!("DOI: {clean} | URL: https://doi.org/{clean}"));
            }
            if !abstract_text.is_empty() {
                // Порт `abstract.length >= 600 ? '…' : ''` — обрезанный абстракт помечается.
                let tail = if abstract_text.chars().count() >= ABSTRACT_MAX {
                    "…"
                } else {
                    ""
                };
                lines.push(format!("Абстракт: {abstract_text}{tail}"));
            }
            lines.join("\n")
        })
        .collect();
    blocks.join("\n\n")
}

/// Формат блока из Crossref — чистая функция (тесты без сети).
pub fn format_crossref(json: &Value) -> String {
    let items: Vec<&Value> = json
        .get("message")
        .and_then(|m| m.get("items"))
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().collect())
        .unwrap_or_default();
    if items.is_empty() {
        return String::new();
    }
    let blocks: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let title = w
                .get("title")
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .map(|t| clip(&crate::as_text(Some(t)), 250))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "—".to_string());
            let authors: Vec<String> = w
                .get("author")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .take(5)
                        .map(|a| {
                            [field(a, "given"), field(a, "family")]
                                .into_iter()
                                .filter(|s| !s.is_empty())
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .collect()
                })
                .unwrap_or_default();
            let journal = w
                .get("container-title")
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .map(|t| crate::as_text(Some(t)))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "—".to_string());
            let year = date_part_year(w.get("published-print"))
                .or_else(|| date_part_year(w.get("published-online")))
                .map(|y| y.to_string())
                .unwrap_or_else(|| "—".to_string());
            let cited = w
                .get("is-referenced-by-count")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);

            let mut lines = vec![
                format!("[{}] {} ({})", i + 1, title, year),
                format!(
                    "Авторы: {}",
                    if authors.is_empty() {
                        "—".to_string()
                    } else {
                        authors.join(", ")
                    }
                ),
                format!("Журнал: {journal} | Цитирований: {cited}"),
            ];
            let doi = field(w, "DOI");
            if !doi.is_empty() {
                lines.push(format!("DOI: {doi} | URL: https://doi.org/{doi}"));
            }
            lines.join("\n")
        })
        .collect();
    blocks.join("\n\n")
}

fn date_part_year(node: Option<&Value>) -> Option<i64> {
    node?
        .get("date-parts")?
        .as_array()?
        .first()?
        .as_array()?
        .first()?
        .as_i64()
}

fn strip_doi_prefix(doi: &str) -> String {
    if let Some(rest) = doi.strip_prefix("https://doi.org/") {
        return rest.to_string();
    }
    if let Some(rest) = doi.strip_prefix("http://doi.org/") {
        return rest.to_string();
    }
    doi.to_string()
}

fn search_openalex(query: &str, per_page: i64, sort: &str) -> Result<String, String> {
    let sort_param = if sort == "newest" {
        "publication_year:desc"
    } else {
        "relevance_score:desc"
    };
    let url = format!(
        "{OPENALEX}?search={}&per-page={per_page}&sort={sort_param}",
        js_encode_uri_component(query)
    );
    let opts = RequestOpts {
        headers: vec![("User-Agent".to_string(), UA.to_string())],
        timeout_ms: Some(TIMEOUT_MS),
        max_bytes: Some(MAX_BYTES),
        ..Default::default()
    };
    let res = web_tools::search::runtime()
        .block_on(request(&url, &opts))
        .map_err(|e| format!("ошибка сети: {e}"))?;
    if res.status != 200 {
        return Err(format!("OpenAlex HTTP {}", res.status));
    }
    let json: Value =
        serde_json::from_str(&res.text).map_err(|e| format!("невалидный JSON: {e}"))?;
    Ok(format_openalex(&json))
}

fn search_crossref(query: &str, per_page: i64, sort: &str) -> Result<String, String> {
    let url = format!(
        "{CROSSREF}?query={}&rows={per_page}&sort={}",
        js_encode_uri_component(query),
        if sort == "newest" {
            "published"
        } else {
            "relevance"
        }
    );
    let opts = RequestOpts {
        headers: vec![("User-Agent".to_string(), UA.to_string())],
        timeout_ms: Some(TIMEOUT_MS),
        max_bytes: Some(MAX_BYTES),
        ..Default::default()
    };
    let res = web_tools::search::runtime()
        .block_on(request(&url, &opts))
        .map_err(|e| format!("ошибка сети: {e}"))?;
    if res.status != 200 {
        return Err(format!("Crossref HTTP {}", res.status));
    }
    let json: Value =
        serde_json::from_str(&res.text).map_err(|e| format!("невалидный JSON: {e}"))?;
    Ok(format_crossref(&json))
}

/// Поиск статей. Primary OpenAlex → fallback Crossref (при ошибке/пустоте).
pub fn academic_search(args: &Value) -> Result<String, ResearchError> {
    let query = field(args, "query").trim().to_string();
    if query.is_empty() {
        return Err(ResearchError::Input(
            "AcademicSearch: укажи 'query'.".into(),
        ));
    }
    let raw = args.get("per_page").and_then(|v| v.as_i64()).unwrap_or(0);
    let raw = if raw == 0 { PER_PAGE_DEFAULT } else { raw };
    let per_page = raw.clamp(1, PER_PAGE_MAX);
    let sort = if args.get("sort").and_then(|v| v.as_str()) == Some("newest") {
        "newest"
    } else {
        "relevance"
    };

    let last_error;
    match search_openalex(&query, per_page, sort) {
        Ok(out) if !out.is_empty() => return Ok(out),
        Ok(_) => last_error = "OpenAlex вернул пусто".to_string(),
        Err(e) => last_error = format!("OpenAlex: {e}"),
    }
    match search_crossref(&query, per_page, sort) {
        Ok(out) if !out.is_empty() => Ok(out),
        Ok(_) => Ok(format!(
            "Статьи не найдены. ({last_error}; Crossref тоже пусто)"
        )),
        Err(e) => Err(ResearchError::Network(format!(
            "AcademicSearch: оба источника недоступны — {last_error}; Crossref: {e}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_is_input_error() {
        let err = academic_search(&serde_json::json!({"query": ""})).unwrap_err();
        assert!(matches!(err, ResearchError::Input(_)));
    }

    #[test]
    fn abstract_rebuilt_by_positions() {
        let inverted = serde_json::json!({"world": [1], "hello": [0]});
        assert_eq!(rebuild_abstract(Some(&inverted)), "hello world");
        assert_eq!(rebuild_abstract(None), "");
        assert_eq!(rebuild_abstract(Some(&serde_json::json!({}))), "");
    }

    #[test]
    fn abstract_is_clipped_to_600_chars() {
        // 300 позиций одного длинного слова → строка заметно длиннее 600 символов.
        let positions: Vec<Value> = (0..300).map(|i| serde_json::json!(i)).collect();
        let inverted = serde_json::json!({ "длинноеслово": positions });
        let out = rebuild_abstract(Some(&inverted));
        assert_eq!(out.chars().count(), 600);
    }

    #[test]
    fn openalex_block_format() {
        let json = serde_json::json!({"results": [{
            "display_name": "Attention Is All You Need",
            "publication_year": 2017,
            "cited_by_count": 100000,
            "doi": "https://doi.org/10.1000/xyz",
            "authorships": [{"author": {"display_name": "Vaswani"}}, {"author": {"display_name": "Shazeer"}}],
            "primary_location": {"source": {"display_name": "NeurIPS"}},
            "abstract_inverted_index": {"We": [0], "propose": [1]}
        }]});
        let out = format_openalex(&json);
        assert!(out.contains("[1] Attention Is All You Need (2017)"));
        assert!(out.contains("Авторы: Vaswani, Shazeer"));
        assert!(out.contains("Журнал: NeurIPS | Цитирований: 100000"));
        assert!(out.contains("DOI: 10.1000/xyz | URL: https://doi.org/10.1000/xyz"));
        assert!(out.contains("Абстракт: We propose"));
    }

    #[test]
    fn openalex_skips_items_without_display_name() {
        let json = serde_json::json!({"results": [{"display_name": ""}, {"display_name": "Real"}]});
        let out = format_openalex(&json);
        assert!(out.contains("Real"));
        assert!(!out.contains("[]"));
    }

    #[test]
    fn crossref_block_format() {
        let json = serde_json::json!({"message": {"items": [{
            "title": ["Deep Learning"],
            "author": [{"given": "Yann", "family": "LeCun"}],
            "container-title": ["Nature"],
            "published-print": {"date-parts": [[2015, 5, 1]]},
            "is-referenced-by-count": 12345,
            "DOI": "10.1038/nature14539"
        }]}});
        let out = format_crossref(&json);
        assert!(out.contains("[1] Deep Learning (2015)"));
        assert!(out.contains("Авторы: Yann LeCun"));
        assert!(out.contains("Журнал: Nature | Цитирований: 12345"));
        assert!(out.contains("DOI: 10.1038/nature14539"));
    }

    #[test]
    fn crossref_falls_back_to_online_year() {
        let json = serde_json::json!({"message": {"items": [{
            "title": ["T"], "published-online": {"date-parts": [[2020, 1, 1]]}
        }]}});
        assert!(format_crossref(&json).contains("(2020)"));
    }

    #[test]
    fn empty_sources_give_empty_string() {
        assert_eq!(format_openalex(&serde_json::json!({"results": []})), "");
        assert_eq!(
            format_crossref(&serde_json::json!({"message": {"items": []}})),
            ""
        );
    }

    #[test]
    fn doi_prefix_stripped() {
        assert_eq!(strip_doi_prefix("https://doi.org/10.1/x"), "10.1/x");
        assert_eq!(strip_doi_prefix("http://doi.org/10.1/x"), "10.1/x");
        assert_eq!(strip_doi_prefix("10.1/x"), "10.1/x");
    }
}
