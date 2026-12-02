//! Проверка доступности конкретных моделей провайдера для ЧАТА.
//!
//! ## Зачем отдельный модуль
//!
//! «Обновить модели» подтверждает только то, что провайдер отдал каталог.
//! Модель в каталоге может быть embedding/tts/whisper/image/rerank — для чата
//! она непригодна, и пользователь узнаёт об этом уже в момент запроса, когда
//! шлюз честно отдаёт 400/404. Проверка шлёт минимальный настоящий
//! chat-запрос и возвращает вердикт по каждой модели: «ок», «не чат-модель»,
//! «не ответила».
//!
//! ## Почему `max_tokens: 16`, а не 1
//!
//! Reasoning-модели (и совместимые с ними прокси) на `max_tokens: 1` обязаны
//! обрезать ответ в `finish_reason=length` и часть апстримов отвечает на это
//! `400`; вердикт «модель сломана» был бы ложью. 16 токенов достаточно, чтобы
//! пройти валидацию бюджета и получить честный статус, но мало для заметного
//! расхода лимита.
//!
//! ## Почему проверка по имени до сети
//!
//! `text-embedding-3-large`, `whisper-1`, `dall-e-3`, `rerank-2` структурно не
//! принимают chat-запрос: проба на них — гарантированный отказ, который мы
//! знаем заранее. Такие модели помечаются [`ModelVerdict::NotChatModel`] без
//! сетевого вызова (ноль токенов, ноль ожидания). Имя — не догадка: это
//! объявление семейства модели, и ложных срабатываний список токенов не даёт
//! (токены сравниваются целиком, а не подстрокой).

use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use serde::Serialize;

use cloud_routers_core::config::{GatewayConfig, ProviderConfig};

use crate::app::AppState;

/// Потолок одной пробы. Дольше держать пользователя у кнопки нельзя: проверка
/// идёт последовательно, и каждая зависшая модель съедала бы весь бюджет
/// ожидания следующей.
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);

/// Сколько символов тела ответа показывать в вердикте.
const DETAIL_CHARS: usize = 300;

/// Вердикт проверки одной модели.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelVerdict {
    /// Модель приняла минимальный chat-запрос.
    Ok,
    /// Отказ: модель не ответила или ответила ошибкой, не связанной с типом.
    Failed,
    /// Модель не предназначена для чата (embedding/tts/whisper/image/rerank).
    NotChatModel,
}

/// Результат проверки одной модели.
#[derive(Debug, Clone, Serialize)]
pub struct ModelCheckResult {
    pub model: String,
    pub verdict: ModelVerdict,
    /// HTTP-статус, если ответ был получен.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub latency_ms: u64,
    /// Причина/деталь для тултипа в UI (без тел промптов — только текст ошибки).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Причина, по которой модель не является чат-моделью, — по токенам id.
///
/// Токены, а не подстроки: `contains("tts")` нашёл бы «tts» внутри чужого
/// слова, а `text-embedding-3` и `voyage-3-embed` дают ровно токен `embedding`
/// / `embed`. Семейства — по вердикту эксперта: embedding, tts/whisper/speech,
/// image, rerank.
pub fn non_chat_reason(model: &str) -> Option<&'static str> {
    let low = model.to_ascii_lowercase();
    let tokens: Vec<&str> = low
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let has = |list: &[&str]| tokens.iter().any(|t| list.contains(t));

    if has(&["embedding", "embeddings", "embed"]) {
        return Some("embedding-модель");
    }
    if has(&["whisper", "transcribe", "transcription", "stt"]) {
        return Some("модель распознавания речи");
    }
    // `audio`/`voice` сюда НЕ входят: gpt-4o-audio-preview и подобные модели
    // принимают chat-запрос (звук — часть контента), и пометить их «не чат» —
    // ложный вердикт. Синтез/распознавание ловятся токенами tts/speech/whisper.
    if has(&["tts", "speech", "speechgen"]) {
        return Some("модель озвучки");
    }
    if has(&[
        "image",
        "images",
        "imagen",
        "dall",
        "dalle",
        "flux",
        "diffusion",
        "midjourney",
        "seedream",
        "recraft",
        "kolors",
    ]) {
        return Some("модель генерации изображений");
    }
    if has(&["rerank", "reranker", "reranking"]) {
        return Some("rerank-модель");
    }
    None
}

/// Тело ответа говорит, что модель не чатовая?
///
/// Узкий список формулировок: помечать `not_chat_model` по слову «unsupported»
/// нельзя — так апстрим сообщает и о временной поломке, и вердикт врал бы.
pub fn body_says_not_chat(body: &str) -> bool {
    let low = body.to_ascii_lowercase();
    [
        "not a chat model",
        "is not a chat",
        "does not support chat",
        "doesn't support chat",
        "not supported for chat",
        "not a text model",
        "is not a text generation",
        "unsupported model type",
    ]
    .iter()
    .any(|m| low.contains(m))
}

/// Проверить список моделей провайдера последовательно.
///
/// Последовательность, а не параллель: провайдеры считают RPM, и залповый
/// веер проб мог бы сам спровоцировать 429 у соседних запросов пользователя.
/// Проверка диагностическая — кулдауны/деактивации ключей она не трогает.
pub async fn check_models(
    state: &AppState,
    provider: &ProviderConfig,
    config: &GatewayConfig,
    models: &[String],
) -> Result<Vec<ModelCheckResult>, String> {
    let adapter = crate::protocol::adapter_for(provider.protocol)?;
    // Секрет нужен только моделям, которые реально пойдут в сеть: если
    // пользователь отметил одни embedding-модели, требовать живой ключ —
    // лишний отказ.
    let credential = if models
        .iter()
        .any(|m| non_chat_reason(m.trim()).is_none())
    {
        crate::proxy::credential_for(state, provider).await?
    } else {
        String::new()
    };

    let mut out = Vec::with_capacity(models.len());
    for raw in models {
        let model = raw.trim();
        if model.is_empty() {
            continue;
        }
        if let Some(reason) = non_chat_reason(model) {
            let result = ModelCheckResult {
                model: model.to_string(),
                verdict: ModelVerdict::NotChatModel,
                status: None,
                latency_ms: 0,
                detail: Some(format!("{reason} — пробный чат не отправлялся")),
            };
            log_verdict(state, provider, &result);
            out.push(result);
            continue;
        }
        let result =
            probe_model(state, adapter.as_ref(), provider, config, &credential, model).await;
        log_verdict(state, provider, &result);
        out.push(result);
    }
    Ok(out)
}

/// Записать вердикт проверки в журнал шлюза.
///
/// Успех — `info` (виден на вкладке событий, в файл не идёт), отказ — `warn`
/// (попадает в `gateway.log` через [`crate::logbuf::EventLog`]). Без этого
/// проверка моделей отвечала `HTTP 200` с `verdict: failed`, и причину
/// (`invalid_request_error`, `error code: 502`) нельзя было найти в логах
/// вообще: middleware журналирует только HTTP-ошибки admin-API, а вердикт
/// «модель не ответила» — штатный результат проверки, не ошибка запроса.
fn log_verdict(state: &AppState, provider: &ProviderConfig, result: &ModelCheckResult) {
    let status = result
        .status
        .map(|s| format!(", HTTP {s}"))
        .unwrap_or_default();
    let detail = result.detail.as_deref().unwrap_or("без подробностей");
    match result.verdict {
        ModelVerdict::Ok => state.events().info(format!(
            "проверка модели «{}» у провайдера «{}»: отвечает ({} мс)",
            result.model, provider.id, result.latency_ms
        )),
        ModelVerdict::NotChatModel => state.events().info(format!(
            "проверка модели «{}» у провайдера «{}»: не чат-модель — {}",
            result.model, provider.id, detail
        )),
        ModelVerdict::Failed => state.events().warn(format!(
            "проверка модели «{}» у провайдера «{}»: ОТКАЗ{}, {} мс — {}",
            result.model, provider.id, status, result.latency_ms, detail
        )),
    };
}

/// Один пробный chat-запрос.
async fn probe_model(
    state: &AppState,
    adapter: &dyn crate::protocol::VendorProtocol,
    provider: &ProviderConfig,
    config: &GatewayConfig,
    credential: &str,
    model: &str,
) -> ModelCheckResult {
    let payload = serde_json::json!({
        "model": model,
        "messages": [{ "role": "user", "content": "hi" }],
        "max_tokens": 16,
        "stream": false,
    });
    // Заголовки клиента пустые: проверка не должна наследовать чужие SDK-флаги.
    let headers = HeaderMap::new();
    let up = match adapter.chat_request(provider, config, credential, &headers, &payload, model) {
        Ok(up) => up,
        Err(e) => return failed(model, None, 0, e),
    };
    let req = match crate::proxy::build_reqwest(state, &up) {
        Ok(req) => req,
        Err(e) => return failed(model, None, 0, e),
    };

    let started = Instant::now();
    let outcome = tokio::time::timeout(CHECK_TIMEOUT, async {
        let client = state.http_for(up.route.proxy())?;
        let response = client
            .execute(req)
            .await
            .map_err(|e| format!("сеть: {}", crate::neterr::describe(&e)))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        Ok::<_, String>((status, text))
    })
    .await;
    let latency_ms = started.elapsed().as_millis() as u64;

    match outcome {
        Err(_) => failed(
            model,
            None,
            latency_ms,
            format!("не ответила за {} с", CHECK_TIMEOUT.as_secs()),
        ),
        Ok(Err(e)) => failed(model, None, latency_ms, e),
        Ok(Ok((status, text))) => {
            if status.is_success() {
                return ModelCheckResult {
                    model: model.to_string(),
                    verdict: ModelVerdict::Ok,
                    status: Some(status.as_u16()),
                    latency_ms,
                    detail: None,
                };
            }
            // «Модель не для чата» апстрим присылает 400/404/422 и явным
            // текстом; без явного текста это Failed — честная поломка.
            if matches!(status.as_u16(), 400 | 404 | 422) && body_says_not_chat(&text) {
                return ModelCheckResult {
                    model: model.to_string(),
                    verdict: ModelVerdict::NotChatModel,
                    status: Some(status.as_u16()),
                    latency_ms,
                    detail: Some(truncate_detail(&text)),
                };
            }
            failed(
                model,
                Some(status.as_u16()),
                latency_ms,
                truncate_detail(&text),
            )
        }
    }
}

fn failed(
    model: &str,
    status: Option<u16>,
    latency_ms: u64,
    detail: impl Into<String>,
) -> ModelCheckResult {
    let detail = detail.into();
    ModelCheckResult {
        model: model.to_string(),
        verdict: ModelVerdict::Failed,
        status,
        latency_ms,
        detail: if detail.trim().is_empty() {
            None
        } else {
            Some(detail)
        },
    }
}

/// Обрезать тело ответа для тултипа: без переводов строк, не длиннее лимита.
fn truncate_detail(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(DETAIL_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_chat_families_are_recognized_by_tokens() {
        for (model, kind) in [
            ("text-embedding-3-large", "embedding"),
            ("voyage-3-embed", "embedding"),
            ("whisper-1", "распознавания"),
            ("gpt-4o-mini-tts", "озвучки"),
            ("dall-e-3", "изображений"),
            ("imagen-3.0-generate-002", "изображений"),
            ("rerank-2", "rerank"),
        ] {
            let reason = non_chat_reason(model).unwrap_or_else(|| panic!("{model} должен быть не-чат"));
            assert!(
                reason.contains(kind),
                "{model}: причина «{reason}» не содержит «{kind}»"
            );
        }
    }

    #[test]
    fn chat_models_are_not_misclassified() {
        for model in [
            "gpt-4o",
            "gpt-4o-mini",
            "gemini-2.5-flash",
            "deepseek-v4.1-flash",
            "glm-5.3-flash",
            "claude-sonnet-4",
            "qwen3-coder",
            "llama-3.3-70b-instruct",
        ] {
            assert_eq!(non_chat_reason(model), None, "{model} — чат-модель");
        }
    }

    #[test]
    fn body_markers_are_narrow() {
        assert!(body_says_not_chat(
            r#"{"error":{"message":"model is not a chat model"}}"#
        ));
        assert!(body_says_not_chat(
            "This model does not support chat completions"
        ));
        // Обычная поломка не должна превращаться в «не чат-модель».
        assert!(!body_says_not_chat(
            r#"{"error":{"message":"unsupported request: invalid temperature"}}"#
        ));
        assert!(!body_says_not_chat("upstream overloaded"));
    }

    /// Отказ проверки обязан попадать в журнал как `warn` с моделью,
    /// провайдером и текстом апстрима: именно этого не хватало, когда
    /// «invalid request error» видел только пользователь в тосте.
    #[test]
    fn failed_verdict_is_logged_as_warn_with_detail() {
        let dir = std::env::temp_dir().join("cr_gw_model_check_log");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        cloud_routers_core::store::save(&dir, &GatewayConfig::default()).expect("save");
        let state = crate::app::AppState::new(&dir).expect("state");
        let provider = ProviderConfig {
            id: "foglare".into(),
            ..Default::default()
        };
        let result = ModelCheckResult {
            model: "some-model".into(),
            verdict: ModelVerdict::Failed,
            status: Some(400),
            latency_ms: 12,
            detail: Some("invalid_request_error: model request failed".into()),
        };
        log_verdict(&state, &provider, &result);
        let events = state.events().tail(1);
        let ev = events.first().expect("событие обязано появиться");
        assert_eq!(ev.level, "warn", "отказ — warn (только warn/error идут в gateway.log)");
        for needle in ["some-model", "foglare", "HTTP 400", "invalid_request_error"] {
            assert!(ev.message.contains(needle), "в «{}» нет «{needle}»", ev.message);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
