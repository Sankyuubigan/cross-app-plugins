//! `YoutubeSearch` — порт `src-tauri/mcp_servers/youtube_search.ts` 1-в-1.
//!
//! Парсинг страницы результатов `youtube.com/results`: JSON `ytInitialData`
//! внутри HTML → название, канал, просмотры, длительность, дата, ссылка.
//! При consent-блокировке/антибот-защите — честная ошибка с причиной.
//!
//! Отличие от TS, объявленное честно: рекурсивный обход JSON идёт по ключам
//! объекта в порядке `serde_json` (`BTreeMap`, сортировка), а не в порядке
//! вставки, как `Object.keys` в JS. Порядок видео задаётся массивами
//! (`contents[]`), поэтому выдача совпадает; порядок внутри веток объектов
//! может отличаться — на состав результата не влияет.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;
use web_tools::http::{js_encode_uri_component, request, RequestOpts};

use crate::{field, ResearchError};

pub const NAME: &str = "YoutubeSearch";

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const TIMEOUT_MS: u64 = 20_000;
const MAX_BYTES: usize = 6 * 1024 * 1024;

/// Найти `var ytInitialData = {...};` и распарсить как JSON (порт `extractInitialData`).
pub fn extract_initial_data(html: &str) -> Option<Value> {
    const MARKER: &str = "var ytInitialData = ";
    let start = html.find(MARKER)?;
    let json_start = start + MARKER.len();
    let end = html[json_start..].find(";</script>")? + json_start;
    serde_json::from_str(&html[json_start..end]).ok()
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub views: String,
    pub length: String,
    pub published: String,
}

fn runs_text(node: Option<&Value>) -> String {
    node.and_then(|n| n.get("runs"))
        .and_then(|r| r.as_array())
        .map(|arr| {
            arr.iter()
                .map(|run| field(run, "text"))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

fn simple_text(node: Option<&Value>) -> String {
    node.and_then(|n| n.get("simpleText"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

fn video_from_renderer(v: &Value) -> Option<VideoInfo> {
    let id = field(v, "videoId");
    let title = runs_text(v.get("title"));
    if id.is_empty() || title.is_empty() {
        return None;
    }
    Some(VideoInfo {
        id,
        title,
        channel: runs_text(v.get("ownerText")),
        views: simple_text(v.get("viewCountText")),
        length: simple_text(v.get("lengthText")),
        published: simple_text(v.get("publishedTimeText")),
    })
}

/// Рекурсивный обход JSON: собрать `videoRenderer` до `limit` штук.
pub fn collect_videos(node: &Value, out: &mut Vec<VideoInfo>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(v) = map.get("videoRenderer") {
                if let Some(info) = video_from_renderer(v) {
                    out.push(info);
                }
                if out.len() >= limit {
                    return;
                }
            }
            for (key, child) in map {
                if key == "videoRenderer" {
                    continue;
                }
                collect_videos(child, out, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_videos(child, out, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

/// Формат выдачи — чистая функция (тесты без сети).
pub fn format_videos(videos: &[VideoInfo]) -> String {
    videos
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let meta = [
                v.channel.clone(),
                if v.views.is_empty() {
                    String::new()
                } else {
                    format!("👁 {}", v.views)
                },
                if v.length.is_empty() {
                    String::new()
                } else {
                    format!("⏱ {}", v.length)
                },
                v.published.clone(),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" | ");
            format!(
                "[{}] {}\n{}\nURL: https://www.youtube.com/watch?v={}",
                i + 1,
                v.title,
                meta,
                v.id
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn consent_form_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)<form[^>]*name=["']consent"#).expect("статическая регулярка валидна")
    })
}

/// Поиск видео на YouTube.
pub fn youtube_search(args: &Value) -> Result<String, ResearchError> {
    let query = field(args, "query").trim().to_string();
    if query.is_empty() {
        return Err(ResearchError::Input("YoutubeSearch: укажи 'query'.".into()));
    }
    let raw = args
        .get("max_results")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let raw = if raw == 0 { 8 } else { raw };
    let max_results = raw.clamp(1, 10) as usize;

    let url = format!(
        "https://www.youtube.com/results?search_query={}",
        js_encode_uri_component(&query)
    );
    let opts = RequestOpts {
        headers: vec![
            ("User-Agent".to_string(), UA.to_string()),
            (
                "Accept-Language".to_string(),
                "ru-RU,ru;q=0.9,en-US;q=0.8,en;q=0.7".to_string(),
            ),
        ],
        timeout_ms: Some(TIMEOUT_MS),
        max_bytes: Some(MAX_BYTES),
        ..Default::default()
    };
    let res = web_tools::search::runtime()
        .block_on(request(&url, &opts))
        .map_err(|e| ResearchError::Network(format!("YoutubeSearch: ошибка сети: {e}")))?;
    if res.status != 200 {
        return Err(ResearchError::Network(format!(
            "YouTube вернул HTTP {}",
            res.status
        )));
    }

    // Consent-перехват (EU): страница выбора региона вместо результатов.
    if res.url.to_lowercase().contains("consent.youtube.com")
        || consent_form_regex().is_match(&res.text)
    {
        return Err(ResearchError::Network(
            "YouTube показал consent-страницу (региональная защита) — попробуй повторить позже или поищи это видео через WebSearch.".to_string(),
        ));
    }

    let Some(data) = extract_initial_data(&res.text) else {
        return Err(ResearchError::Network(
            "Не удалось распарсить результаты YouTube (нет ytInitialData — вероятно, антибот-блок). Попробуй WebSearch.".to_string(),
        ));
    };

    let mut videos = Vec::new();
    collect_videos(&data, &mut videos, max_results);
    if videos.is_empty() {
        return Ok(
            "По запросу ничего не найдено на YouTube. Попробуй другие ключевые слова или WebSearch."
                .to_string(),
        );
    }
    Ok(format_videos(&videos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_is_input_error() {
        let err = youtube_search(&serde_json::json!({"query": "   "})).unwrap_err();
        assert!(matches!(err, ResearchError::Input(_)));
    }

    #[test]
    fn initial_data_extracted_from_html() {
        let html = r#"<html>junk var ytInitialData = {"a":{"videoRenderer":{"videoId":"X","title":{"runs":[{"text":"T"}]}}}};</script>tail"#;
        let data = extract_initial_data(html).expect("данные извлекаются");
        assert_eq!(data["a"]["videoRenderer"]["videoId"], "X");
    }

    #[test]
    fn initial_data_absent_is_none() {
        assert!(extract_initial_data("<html>no data</html>").is_none());
        assert!(extract_initial_data("var ytInitialData = {broken};</script>").is_none());
    }

    #[test]
    fn collect_respects_limit_and_order() {
        let data = serde_json::json!({"contents": [
            {"videoRenderer": {"videoId": "a", "title": {"runs": [{"text": "A"}]}}},
            {"videoRenderer": {"videoId": "b", "title": {"runs": [{"text": "B"}]}}},
            {"videoRenderer": {"videoId": "c", "title": {"runs": [{"text": "C"}]}}}
        ]});
        let mut out = Vec::new();
        collect_videos(&data, &mut out, 2);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].id, "a");
        assert_eq!(out[1].id, "b");
    }

    #[test]
    fn renderer_without_id_or_title_skipped() {
        let data = serde_json::json!({"videoRenderer": {"videoId": "", "title": {"runs": [{"text": "T"}]}}});
        let mut out = Vec::new();
        collect_videos(&data, &mut out, 5);
        assert!(out.is_empty());
    }

    #[test]
    fn format_videos_meta_line() {
        let videos = vec![VideoInfo {
            id: "abc".into(),
            title: "Rust Tauri".into(),
            channel: "DevChan".into(),
            views: "1.2M views".into(),
            length: "12:34".into(),
            published: "2 дня назад".into(),
        }];
        let out = format_videos(&videos);
        assert!(out.contains("[1] Rust Tauri"));
        assert!(out.contains("DevChan | 👁 1.2M views | ⏱ 12:34 | 2 дня назад"));
        assert!(out.contains("URL: https://www.youtube.com/watch?v=abc"));
    }

    #[test]
    fn format_videos_skips_empty_meta_parts() {
        let videos = vec![VideoInfo {
            id: "x".into(),
            title: "T".into(),
            channel: "C".into(),
            views: String::new(),
            length: String::new(),
            published: String::new(),
        }];
        let out = format_videos(&videos);
        assert!(out.contains("C\n") || out.contains("C\nURL") || out.contains("C\n\nURL"));
        assert!(!out.contains("👁"));
        assert!(!out.contains("⏱"));
    }
}
