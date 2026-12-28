//! HTTP-клиент к OpenAI-совместимому шлюзу cloud-routers — gateway
//! (`POST /v1/chat/completions`), loopback `127.0.0.1:20131` без авторизации.
//!
//! Настройки берутся из аргументов, затем из окружения, затем из дефолтов:
//! `ROUTER_BASE_URL` → `http://127.0.0.1:20131/v1`, `ROUTER_API_KEY` → пусто
//! (gateway не требует ключа; пустой ключ = без заголовка Authorization),
//! `SMART_MODEL_NAME` → combo `consult`.
//!
//! Клиент блокирующий (`reqwest::blocking`): инструмент работает как процесс
//! «спросил — получил ответ — вышел», асинхронный рантайм здесь не нужен.
//! Таймаут 360 с — запас сверх бюджета связки `consult` (300 с), чтобы клиент
//! получал честный структурированный 504 от гейтвея, а не обрыв соединения на
//! своей стороне (F29, спец B23 WP4); ТЗ требует не менее 180 с.

use std::io::{BufRead, BufReader};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Таймаут HTTP-запроса, секунды (ТЗ требует не меньше 180; F29, спец B23
/// WP4: 360 с — запас сверх 300-секундного бюджета связки `consult`).
pub const TIMEOUT_SECS: u64 = 360;

/// Порог предупреждения о размере контекста (символов), не блокирующий запрос.
pub const CONTEXT_WARN_CHARS: usize = 400_000;

/// Дефолтный адрес шлюза (OpenAI-совместимый префикс `/v1`).
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:20131/v1";

/// Дефолтный ключ шлюза. Gateway (cloud-routers) слушает loopback без
/// авторизации — пустая строка = заголовок Authorization не отправляется.
pub const DEFAULT_API_KEY: &str = "";

/// Дефолтное имя умной модели (combo `consult` в gateway).
pub const DEFAULT_MODEL: &str = "consult";

/// Ошибка обращения к шлюзу — сетевая/-API (exit 3).
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("не удалось обратиться к шлюзу {url}: {reason}")]
    Transport { url: String, reason: String },
    #[error("шлюз {url} ответил HTTP {status}: {body}")]
    Status {
        url: String,
        status: u16,
        body: String,
    },
    #[error("не удалось разобрать ответ шлюза: {0}")]
    Decode(String),
    #[error("в ответе шлюза нет choices[0].message.content: {0}")]
    NoContent(String),
}

/// Настройки обращения к шлюзу.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterConfig {
    /// Базовый адрес: может быть с `/v1` и без — [`RouterConfig::chat_url`] нормализует.
    pub base_url: String,
    /// Ключ (пустая строка — не отправлять заголовок Authorization).
    pub api_key: String,
    /// Имя модели/combo.
    pub model: String,
    /// Таймаут запроса.
    pub timeout: Duration,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            api_key: DEFAULT_API_KEY.to_string(),
            model: DEFAULT_MODEL.to_string(),
            timeout: Duration::from_secs(TIMEOUT_SECS),
        }
    }
}

impl RouterConfig {
    /// Собрать конфиг: явные значения > окружение > дефолты.
    ///
    /// Пустая строка из окружения считается незаданной — `ROUTER_API_KEY=""`
    /// должен означать «без ключа», а не «ключ из воздуха».
    pub fn resolve(base_url: Option<&str>, model: Option<&str>, api_key: Option<&str>) -> Self {
        let defaults = Self::default();
        Self {
            base_url: pick(base_url, "ROUTER_BASE_URL", defaults.base_url),
            model: pick(model, "SMART_MODEL_NAME", defaults.model),
            api_key: pick(api_key, "ROUTER_API_KEY", defaults.api_key),
            timeout: defaults.timeout,
        }
    }

    /// Полный URL чата. База с `/v1` и без него дают один и тот же адрес —
    /// сборка пути живёт в SSOT [`crate::openai_url`].
    pub fn chat_url(&self) -> String {
        let base = self.base_url.trim();
        if base.is_empty() {
            return crate::openai_url::chat_completions_url(DEFAULT_BASE_URL);
        }
        crate::openai_url::chat_completions_url(base)
    }
}

fn pick(explicit: Option<&str>, env_key: &str, default: String) -> String {
    if let Some(value) = explicit.map(str::trim).filter(|v| !v.is_empty()) {
        return value.to_string();
    }
    std::env::var(env_key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or(default)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageAttachment {
    pub path: String,
    pub mime: String,
    pub data_base64: String,
}

impl ImageAttachment {
    /// Data-URL для мультимодальной части `image_url`.
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.data_base64)
    }
}

#[derive(Debug, Serialize)]
struct ChatMessage {
    role: &'static str,
    content: serde_json::Value,
}

#[derive(Debug, Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage>,
    stream: bool,
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: Option<AssistantMessage>,
}

#[derive(Debug, Deserialize)]
struct AssistantMessage {
    /// `content` может быть строкой или массивом частей (часть шлюзов так отдаёт).
    #[serde(default)]
    content: Option<serde_json::Value>,
}

impl AssistantMessage {
    /// Текст ответа: строка напрямую либо склейка частей `[{type,text}]`.
    fn text(&self) -> Option<String> {
        match &self.content {
            Some(serde_json::Value::String(text)) => Some(text.clone()),
            Some(serde_json::Value::Array(parts)) => {
                let joined: String = parts
                    .iter()
                    .filter_map(|part| {
                        part.get("text")
                            .and_then(serde_json::Value::as_str)
                            .or_else(|| part.as_str())
                    })
                    .collect();
                (!joined.is_empty()).then_some(joined)
            }
            _ => None,
        }
    }
}

fn warn_if_large_context(system_prompt: &str, report: &str) {
    let chars = system_prompt.chars().count() + report.chars().count();
    if chars > CONTEXT_WARN_CHARS {
        eprintln!(
            "[consult] предупреждение: контекст {chars} символов > {CONTEXT_WARN_CHARS}; запрос отправлен, но возможен 429 по минутному лимиту токенов"
        );
    }
}

/// Содержимое user-сообщения: строка без картинок (как раньше) или массив
/// частей `text` + `image_url` (data URL base64) в формате OpenAI multimodal.
fn user_content(report: &str, images: &[ImageAttachment]) -> serde_json::Value {
    if images.is_empty() {
        return serde_json::Value::String(report.to_string());
    }
    let mut parts = Vec::with_capacity(images.len() + 1);
    parts.push(serde_json::json!({ "type": "text", "text": report }));
    for image in images {
        parts.push(serde_json::json!({
            "type": "image_url",
            "image_url": { "url": image.data_url() }
        }));
    }
    serde_json::Value::Array(parts)
}

fn build_request<'a>(
    model: &'a str,
    system_prompt: &str,
    report: &str,
    images: &[ImageAttachment],
) -> ChatRequest<'a> {
    ChatRequest {
        model,
        messages: vec![
            ChatMessage {
                role: "system",
                content: serde_json::Value::String(system_prompt.to_string()),
            },
            ChatMessage {
                role: "user",
                content: user_content(report, images),
            },
        ],
        // Всегда stream:true: шлюз снимает attempt_deadline после заголовков
        // и первого кадра, и долгий prefill/thinking не режется таймаутом.
        stream: true,
    }
}

/// Спросить умную модель и вернуть текст ответа.
pub fn ask(
    config: &RouterConfig,
    system_prompt: &str,
    report: &str,
    images: &[ImageAttachment],
) -> Result<String, ApiError> {
    warn_if_large_context(system_prompt, report);
    let url = config.chat_url();
    let body = build_request(&config.model, system_prompt, report, images);

    let client = reqwest::blocking::Client::builder()
        .timeout(config.timeout)
        .build()
        .map_err(|e| ApiError::Transport {
            url: url.clone(),
            reason: e.to_string(),
        })?;

    let mut request = client.post(&url).json(&body);
    if !config.api_key.trim().is_empty() {
        request = request.bearer_auth(config.api_key.trim());
    }

    let response = request.send().map_err(|e| ApiError::Transport {
        url: url.clone(),
        reason: e.to_string(),
    })?;

    let status = response.status();
    if !status.is_success() {
        // Тело ошибки часто объясняет причину (нет комбо, неверный ключ) —
        // режем, чтобы не залить агенту мегабайты HTML.
        let body = response.text().unwrap_or_default();
        let body: String = body.chars().take(600).collect();
        return Err(ApiError::Status {
            url,
            status: status.as_u16(),
            body,
        });
    }

    let is_sse = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
    if is_sse {
        return parse_sse_response(BufReader::new(response), &url);
    }

    // Не-SSE (обычный JSON): прежний разбор ChatResponse как fallback.
    let raw = response
        .text()
        .map_err(|e| ApiError::Decode(e.to_string()))?;
    parse_json_response(&raw)
}

fn parse_json_response(raw: &str) -> Result<String, ApiError> {
    let parsed: ChatResponse = serde_json::from_str(raw)
        .map_err(|e| ApiError::Decode(format!("{}: {}", e, first_chars(raw))))?;
    parsed
        .choices
        .into_iter()
        .next()
        .and_then(|choice| choice.message)
        .and_then(|message| message.text())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ApiError::NoContent(first_chars(raw)))
}

fn append_sse_content(value: &serde_json::Value, out: &mut String) -> bool {
    match value {
        serde_json::Value::String(text) => {
            out.push_str(text);
            true
        }
        serde_json::Value::Array(parts) => {
            let mut appended = false;
            for part in parts {
                if let Some(text) = part
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| part.as_str())
                {
                    out.push_str(text);
                    appended = true;
                }
            }
            appended
        }
        _ => false,
    }
}

fn parse_sse_response<R: BufRead>(reader: R, url: &str) -> Result<String, ApiError> {
    let mut text = String::new();
    let mut raw_preview = String::new();
    let mut saw_done = false;
    for line in reader.lines() {
        let line = line.map_err(|e| ApiError::Decode(format!("ошибка чтения SSE: {e}")))?;
        let trimmed = line.trim();
        // Пустые строки и SSE-комментарии (`: gateway retry N/M waiting Xs`).
        if trimmed.is_empty() || trimmed.starts_with(':') {
            continue;
        }
        let Some(data) = trimmed.strip_prefix("data:") else {
            // event:/id:/retry: и прочие поля SSE не несут текста ответа.
            continue;
        };
        let data = data.trim_start();
        if data == "[DONE]" {
            saw_done = true;
            break;
        }
        if raw_preview.len() < 600 {
            raw_preview.push_str(data);
            raw_preview.push('\n');
        }
        let value: serde_json::Value = match serde_json::from_str(data) {
            Ok(value) => value,
            // Битый/неполный кадр не должен превращать живой поток в ошибку:
            // ждём следующий data-кадр.
            Err(_) => continue,
        };
        if value
            .get("error")
            .is_some_and(|error| !error.is_null())
        {
            return Err(ApiError::Status {
                url: url.to_string(),
                status: 200,
                body: data.chars().take(600).collect(),
            });
        }
        if let Some(content) = value.pointer("/choices/0/delta/content") {
            append_sse_content(content, &mut text);
        }
        // reasoning_content и прочие поля дельты сознательно игнорируем:
        // клиенту нужен только итоговый текст ответа.
    }
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err(ApiError::NoContent(first_chars(&raw_preview)));
    }
    if !saw_done {
        // Поток оборвался по EOF без [DONE]: текст может быть неполным, но он
        // есть — отдаём лучшее, что пришло, с честным предупреждением в stderr
        // (F29, спец B23 WP4).
        eprintln!("[consult] предупреждение: поток завершился без [DONE] — ответ мог быть обрезан");
    }
    Ok(text)
}

fn first_chars(raw: &str) -> String {
    raw.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_with_v1_gets_only_chat_completions() {
        let config = RouterConfig {
            base_url: "http://127.0.0.1:20131/v1".to_string(),
            ..RouterConfig::default()
        };
        assert_eq!(
            config.chat_url(),
            "http://127.0.0.1:20131/v1/chat/completions"
        );
    }

    #[test]
    fn base_without_v1_gets_v1_prefix() {
        let config = RouterConfig {
            base_url: "http://127.0.0.1:20131".to_string(),
            ..RouterConfig::default()
        };
        assert_eq!(
            config.chat_url(),
            "http://127.0.0.1:20131/v1/chat/completions"
        );
    }

    #[test]
    fn base_with_trailing_slash_is_normalized() {
        let config = RouterConfig {
            base_url: "http://127.0.0.1:20131/v1/".to_string(),
            ..RouterConfig::default()
        };
        assert_eq!(
            config.chat_url(),
            "http://127.0.0.1:20131/v1/chat/completions"
        );
    }

    #[test]
    fn empty_base_falls_back_to_default_endpoint() {
        let config = RouterConfig {
            base_url: "   ".to_string(),
            ..RouterConfig::default()
        };
        assert_eq!(
            config.chat_url(),
            "http://127.0.0.1:20131/v1/chat/completions"
        );
    }

    #[test]
    fn explicit_arguments_win_over_defaults() {
        let config = RouterConfig::resolve(
            Some("http://127.0.0.1:9/v1"),
            Some("google-low-tier"),
            Some("secret"),
        );
        assert_eq!(config.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(config.model, "google-low-tier");
        assert_eq!(config.api_key, "secret");
    }

    #[test]
    fn blank_arguments_are_ignored() {
        let blank = RouterConfig::resolve(Some("  "), Some(""), None);
        let from_env = RouterConfig::resolve(None, None, None);
        assert_eq!(
            blank, from_env,
            "пустая строка не должна перекрывать env/дефолт"
        );
    }

    #[test]
    fn timeout_is_not_below_the_required_180s() {
        assert!(RouterConfig::default().timeout >= Duration::from_secs(180));
        // F29 (спец B23 WP4): запас сверх 300-секундного бюджета связки consult.
        assert_eq!(TIMEOUT_SECS, 360);
        assert_eq!(
            RouterConfig::default().timeout,
            Duration::from_secs(360)
        );
    }

    #[test]
    fn sse_without_done_returns_text() {
        // F29 (спец B23 WP4): EOF без [DONE] при непустом тексте — не ошибка:
        // отдаём пришедший текст (предупреждение уходит в stderr).
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"частичный\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" ответ\"}}]}\n\n",
        );
        let text = parse_sse_response(
            std::io::Cursor::new(sse.as_bytes()),
            "http://127.0.0.1:20131/v1/chat/completions",
        )
        .expect("поток без [DONE] возвращает текст");
        assert_eq!(text, "частичный ответ");
    }

    #[test]
    fn sse_joins_content_chunks_and_ignores_comments_and_reasoning() {
        let sse = concat!(
            ": gateway retry 1/20 waiting 5s\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"думаю\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Привет\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":[{\"type\":\"text\",\"text\":\" мир\"}]}}]}\n\n",
            "data: [DONE]\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\" лишнее после DONE\"}}]}\n\n",
        );
        let text = parse_sse_response(
            std::io::Cursor::new(sse.as_bytes()),
            "http://127.0.0.1:20131/v1/chat/completions",
        )
        .expect("sse response");
        assert_eq!(text, "Привет мир");
    }

    #[test]
    fn sse_error_frame_returns_status_error() {
        let sse = concat!(
            "data: {\"error\":{\"message\":\"quota exceeded\",\"type\":\"insufficient_quota\"}}\n\n",
        );
        let err = parse_sse_response(
            std::io::Cursor::new(sse.as_bytes()),
            "http://127.0.0.1:20131/v1/chat/completions",
        )
        .expect_err("error frame");
        match err {
            ApiError::Status { status, body, .. } => {
                assert_eq!(status, 200);
                assert!(body.contains("quota exceeded"), "{body}");
            }
            other => panic!("ожидался Status, получили {other:?}"),
        }
    }

    #[test]
    fn json_fallback_parses_chat_response() {
        let raw = r#"{"choices":[{"message":{"content":"ответ из JSON"}}]}"#;
        assert_eq!(parse_json_response(raw).expect("json"), "ответ из JSON");
    }

    #[test]
    fn empty_sse_is_no_content() {
        let sse = concat!(
            ": ping\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"только размышления\"}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let err = parse_sse_response(
            std::io::Cursor::new(sse.as_bytes()),
            "http://127.0.0.1:20131/v1/chat/completions",
        )
        .expect_err("empty response");
        assert!(matches!(err, ApiError::NoContent(_)), "{err:?}");
    }

    #[test]
    fn serialized_request_without_images_keeps_string_content() {
        let body = build_request("consult", "система", "отчёт", &[]);
        let json = serde_json::to_value(&body).expect("сериализация запроса");
        assert_eq!(json["model"], "consult");
        assert_eq!(json["stream"], true);
        assert_eq!(json["messages"][0]["role"], "system");
        assert_eq!(json["messages"][0]["content"], "система");
        assert_eq!(json["messages"][1]["role"], "user");
        assert_eq!(json["messages"][1]["content"], "отчёт");
    }

    #[test]
    fn serialized_request_with_images_uses_multimodal_parts() {
        let images = vec![
            ImageAttachment {
                path: "shot1.png".into(),
                mime: "image/png".into(),
                data_base64: "iVBORw0KGgo=".into(),
            },
            ImageAttachment {
                path: "shot2.jpg".into(),
                mime: "image/jpeg".into(),
                data_base64: "/9j/4AAQ".into(),
            },
        ];
        let body = build_request("consult", "система", "отчёт", &images);
        let json = serde_json::to_value(&body).expect("сериализация запроса");
        let parts = json["messages"][1]["content"]
            .as_array()
            .expect("content должен быть массивом частей");
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "отчёт");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(
            parts[1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
        assert_eq!(parts[2]["type"], "image_url");
        assert_eq!(
            parts[2]["image_url"]["url"],
            "data:image/jpeg;base64,/9j/4AAQ"
        );
    }

    #[test]
    fn assistant_content_accepts_string_and_parts() {
        let string_form = AssistantMessage {
            content: Some(serde_json::Value::String("ответ".into())),
        };
        assert_eq!(string_form.text().as_deref(), Some("ответ"));

        let parts_form = AssistantMessage {
            content: Some(serde_json::json!([
                { "type": "text", "text": "часть 1. " },
                { "type": "text", "text": "часть 2." },
            ])),
        };
        assert_eq!(parts_form.text().as_deref(), Some("часть 1. часть 2."));

        let empty = AssistantMessage {
            content: Some(serde_json::json!([])),
        };
        assert_eq!(empty.text(), None);
    }
}
