//! Проверка доступности моделей провайдера для ЧАТА.
//!
//! ## Два источника правды
//!
//! 1. **Health-каталог провайдера** (если он есть, см.
//!    [`crate::provider_health`]): один бесплатный запрос даёт статус, uptime и
//!    p50 по каждой модели — точнее и дешевле любой синтетики.
//! 2. **Стриминговая проба** (фолбэк): минимальный настоящий chat-запрос
//!    `stream:true` и ожидание первого содержательного кадра. Проверяется то
//!    же, что делает реальный чат, поэтому «модель думала 20 секунд и
//!    ответила» больше не выглядит мёртвой.
//!
//! ## Почему вердиктов много
//!
//! Раньше всё плохое сводилось в «модель не ответила»: таймаут очереди, 404
//! «нет такой модели» и 502 «бэкенд упал» выглядели одинаково, и пользователь
//! не мог решить, что делать с провайдером. Теперь вердикт отвечает на вопрос
//! «это лечится ретраями или модель мертва»:
//!
//! - [`ModelVerdict::Ok`] — работает;
//! - [`ModelVerdict::Degraded`] — работает с перебоями, ретраи помогают;
//! - [`ModelVerdict::Unavailable`] — модели нет / все бэкенды down;
//! - [`ModelVerdict::UpstreamError`] — бэкенд провайдера падает (5xx);
//! - [`ModelVerdict::Timeout`] — не ответила за 60 с (очередь);
//! - [`ModelVerdict::AuthError`] — ключ/доступ;
//! - [`ModelVerdict::RateLimited`] — лимит (ретраи помогают);
//! - [`ModelVerdict::BadRequest`] — провайдер отклонил запрос;
//! - [`ModelVerdict::NotChatModel`] — embedding/tts/whisper/image/rerank;
//! - [`ModelVerdict::Unknown`] — данных нет (нет в каталоге).
//!
//! ## Почему `max_tokens: 16`
//!
//! Reasoning-модели (и совместимые с ними прокси) на `max_tokens: 1` обязаны
//! обрезать ответ в `finish_reason=length` и часть апстримов отвечает на это
//! `400`; вердикт «модель сломана» был бы ложью. 16 токенов достаточно, чтобы
//! пройти валидацию бюджета и получить честный статус, но мало для заметного
//! расхода лимита.

use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use serde::Serialize;

use cloud_routers_core::config::{GatewayConfig, ProviderConfig};

use crate::app::AppState;
use crate::provider_health::{self, ProviderHealth};

/// Потолок одной пробы. Очередь у бесплатных провайдеров легко съедает
/// десятки секунд, и 20 с ложно хоронили живые модели (foglare
/// deepseek-v4.1-flash держит очередь до ~2 минут). Проверка идёт
/// последовательно — пользователь видит прогресс по одной модели за раз.
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);

/// Пауза перед второй попыткой (только для timeout/5xx).
const RETRY_PAUSE: Duration = Duration::from_secs(2);

/// Сколько символов тела ответа показывать в вердикте.
const DETAIL_CHARS: usize = 300;

/// Вердикт проверки одной модели.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelVerdict {
    /// Модель работает.
    Ok,
    /// Работает с перебоями: ретраи помогают (каталог: `degraded`).
    Degraded,
    /// Модели нет у провайдера: 404 `model_unavailable` либо все бэкенды down.
    Unavailable,
    /// Бэкенд провайдера падает: 5xx.
    UpstreamError,
    /// Не ответила за отведённое время — возможна очередь.
    Timeout,
    /// 401/403: ключ/доступ.
    AuthError,
    /// 402/429: лимит запросов или квоты (ретраи помогают).
    RateLimited,
    /// 400: провайдер отклонил запрос.
    BadRequest,
    /// Модель не предназначена для чата (embedding/tts/whisper/image/rerank).
    NotChatModel,
    /// Данных о модели нет.
    Unknown,
}

/// Откуда взят вердикт.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckSource {
    /// Health-каталог провайдера.
    Catalog,
    /// Живая стриминговая проба.
    Probe,
}

/// Результат проверки одной модели.
#[derive(Debug, Clone, Serialize)]
pub struct ModelCheckResult {
    pub model: String,
    pub verdict: ModelVerdict,
    pub source: CheckSource,
    /// HTTP-статус, если ответ был получен (проба).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Латентность пробы (TTFT) либо 0 для каталога.
    pub latency_ms: u64,
    /// Uptime лучшего бэкенда за 24 ч (каталог), доля 0..1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_24h: Option<f64>,
    /// p50 лучшего бэкенда, мс (каталог).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_p50_ms: Option<u64>,
    /// Codename лучшего бэкенда (каталог).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_provider: Option<String>,
    /// Причина/деталь для тултипа в UI (без тел промптов — только текст ошибки).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ModelCheckResult {
    /// Вердикт «ретраи помогут»: модель жива, но нестабильна/медленна.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.verdict,
            ModelVerdict::Degraded | ModelVerdict::Timeout | ModelVerdict::RateLimited
        )
    }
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

/// Тело ответа говорит, что модели нет у провайдера?
fn body_says_model_unavailable(body: &str) -> bool {
    let low = body.to_ascii_lowercase();
    [
        "model_unavailable",
        "model unavailable",
        "model not found",
        "model_not_found",
        "no such model",
        "unknown model",
        "invalid model",
    ]
    .iter()
    .any(|m| low.contains(m))
}

/// Проверить список моделей провайдера последовательно.
///
/// Если у провайдера есть health-каталог, покрытые им модели получают вердикт
/// без сети (и без расхода лимита). Остальные проверяются живой стриминговой
/// пробой. Последовательность, а не параллель: провайдеры считают RPM, и
/// залповый веер проб мог бы сам спровоцировать 429 у соседних запросов.
pub async fn check_models(
    state: &AppState,
    provider: &ProviderConfig,
    config: &GatewayConfig,
    models: &[String],
) -> Result<Vec<ModelCheckResult>, String> {
    let adapter = crate::protocol::adapter_for(provider.protocol)?;
    // Каталог — best-effort: его отсутствие не мешает проверке.
    let catalog = provider_health::catalog(state, provider).await;
    // Секрет нужен только моделям, которые реально пойдут в сеть: если
    // пользователь отметил одни embedding-модели или всё покрыто каталогом,
    // требовать живой ключ — лишний отказ.
    let needs_probe = models.iter().any(|m| {
        let model = m.trim();
        !model.is_empty()
            && non_chat_reason(model).is_none()
            && !catalog.as_ref().is_some_and(|c| c.get(model).is_some())
    });
    let credential = if needs_probe {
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
            let result = result(
                model,
                ModelVerdict::NotChatModel,
                CheckSource::Probe,
                None,
                0,
                Some(format!("{reason} — пробный чат не отправлялся")),
            );
            log_verdict(state, provider, &result);
            out.push(result);
            continue;
        }
        let result = match catalog.as_ref().and_then(|c| c.get(model)) {
            Some(health) => catalog_result(model, health),
            None => {
                probe_with_retry(
                    state,
                    adapter.as_ref(),
                    provider,
                    config,
                    &credential,
                    model,
                )
                .await
            }
        };
        log_verdict(state, provider, &result);
        out.push(result);
    }
    Ok(out)
}

/// Проверить ВСЕ модели провайдера по health-каталогу (без синтетики).
///
/// `Err` — у провайдера нет каталога: тогда осмысленна только проверка
/// выбранных моделей пробой.
pub async fn check_all_catalog(
    state: &AppState,
    provider: &ProviderConfig,
) -> Result<Vec<ModelCheckResult>, String> {
    let Some(catalog) = provider_health::catalog(state, provider).await else {
        return Err(format!(
            "У провайдера «{}» нет health-каталога: проверяйте выбранные модели пробой",
            provider.name
        ));
    };
    let mut out = Vec::with_capacity(provider.models.len());
    for discovered in &provider.models {
        let model = discovered.id.trim();
        if model.is_empty() {
            continue;
        }
        if let Some(reason) = non_chat_reason(model) {
            let result = result(
                model,
                ModelVerdict::NotChatModel,
                CheckSource::Catalog,
                None,
                0,
                Some(format!("{reason} — пробный чат не отправлялся")),
            );
            log_verdict(state, provider, &result);
            out.push(result);
            continue;
        }
        let result = match catalog.get(model) {
            Some(health) => catalog_result(model, health),
            None => result(
                model,
                ModelVerdict::Unknown,
                CheckSource::Catalog,
                None,
                0,
                Some("в health-каталоге провайдера модели нет — статус неизвестен".into()),
            ),
        };
        log_verdict(state, provider, &result);
        out.push(result);
    }
    Ok(out)
}

/// Вердикт по записи health-каталога.
fn catalog_result(model: &str, health: &ProviderHealth) -> ModelCheckResult {
    let verdict = if health.is_dead() {
        ModelVerdict::Unavailable
    } else if health.status == "operational" {
        ModelVerdict::Ok
    } else if health.status == "degraded" || health.ok_24h > 0 {
        ModelVerdict::Degraded
    } else {
        ModelVerdict::Unknown
    };
    let mut parts: Vec<String> = Vec::new();
    match verdict {
        ModelVerdict::Ok => parts.push("каталог: работает".into()),
        ModelVerdict::Degraded => {
            parts.push("каталог: работает с перебоями — ретраи помогают".into());
        }
        ModelVerdict::Unavailable => {
            parts.push(format!(
                "каталог: модель мертва — все бэкенды недоступны (успехов {}, отказов {} за 24 ч)",
                health.ok_24h, health.fail_24h
            ));
        }
        _ => parts.push("каталог: статус неизвестен".into()),
    }
    if let Some(u) = health.uptime_24h {
        parts.push(format!("uptime {:.0}%", u * 100.0));
    }
    if let Some(p50) = health.latency_p50_ms {
        parts.push(format!("p50 {:.1} с", p50 as f64 / 1000.0));
    }
    if let Some(best) = health.best_provider.as_deref() {
        parts.push(format!("лучший бэкенд: {best}"));
    }
    result(
        model,
        verdict,
        CheckSource::Catalog,
        None,
        0,
        Some(parts.join(" · ")),
    )
    .with_catalog_health(health)
}

impl ModelCheckResult {
    fn with_catalog_health(mut self, health: &ProviderHealth) -> Self {
        self.uptime_24h = health.uptime_24h;
        self.latency_p50_ms = health.latency_p50_ms;
        self.best_provider = health.best_provider.clone();
        self
    }
}

/// Записать вердикт проверки в журнал шлюза.
///
/// Успех — `info` (виден на вкладке событий, в файл не идёт), отказ — `warn`
/// (попадает в `gateway.log` через [`crate::logbuf::EventLog`]). Без этого
/// проверка моделей отвечала `HTTP 200` с `verdict: failed`, и причину нельзя
/// было найти в логах вообще.
fn log_verdict(state: &AppState, provider: &ProviderConfig, result: &ModelCheckResult) {
    let status = result
        .status
        .map(|s| format!(", HTTP {s}"))
        .unwrap_or_default();
    let detail = result.detail.as_deref().unwrap_or("без подробностей");
    match result.verdict {
        ModelVerdict::Ok => state.events().host_info(format!(
            "проверка модели «{}» у провайдера «{}»: работает{} ({})",
            result.model, provider.id, status, detail
        )),
        ModelVerdict::Degraded => state.events().host_info(format!(
            "проверка модели «{}» у провайдера «{}»: работает с перебоями — {}",
            result.model, provider.id, detail
        )),
        ModelVerdict::NotChatModel => state.events().host_info(format!(
            "проверка модели «{}» у провайдера «{}»: не чат-модель — {}",
            result.model, provider.id, detail
        )),
        ModelVerdict::Unknown => state.events().host_info(format!(
            "проверка модели «{}» у провайдера «{}»: статус неизвестен — {}",
            result.model, provider.id, detail
        )),
        verdict => state.events().host_warn(format!(
            "проверка модели «{}» у провайдера «{}»: {}{}, {} мс — {}",
            result.model,
            provider.id,
            verdict_text(verdict),
            status,
            result.latency_ms,
            detail
        )),
    };
}

/// Короткий человеческий текст вердикта (для журнала и UI).
pub fn verdict_text(verdict: ModelVerdict) -> &'static str {
    match verdict {
        ModelVerdict::Ok => "работает",
        ModelVerdict::Degraded => "нестабильна — ретраи помогают",
        ModelVerdict::Unavailable => "мертва",
        ModelVerdict::UpstreamError => "бэкенд упал",
        ModelVerdict::Timeout => "таймаут — очередь",
        ModelVerdict::AuthError => "нет доступа (ключ)",
        ModelVerdict::RateLimited => "лимит — ретраи помогают",
        ModelVerdict::BadRequest => "провайдер отклонил запрос",
        ModelVerdict::NotChatModel => "не чат-модель",
        ModelVerdict::Unknown => "статус неизвестен",
    }
}

/// Проба с одной повторной попыткой для transient-отказов.
///
/// 404/400/401/402/403/429 не ретраятся: повтор даст тот же ответ и сожжёт
/// лимит. Повторяются только `Timeout` и `UpstreamError`.
async fn probe_with_retry(
    state: &AppState,
    adapter: &dyn crate::protocol::VendorProtocol,
    provider: &ProviderConfig,
    config: &GatewayConfig,
    credential: &str,
    model: &str,
) -> ModelCheckResult {
    let first = probe_model(state, adapter, provider, config, credential, model).await;
    if !matches!(
        first.verdict,
        ModelVerdict::Timeout | ModelVerdict::UpstreamError
    ) {
        return first;
    }
    tokio::time::sleep(RETRY_PAUSE).await;
    probe_model(state, adapter, provider, config, credential, model).await
}

/// Чем закончилась попытка пробы.
enum ProbeAnswer {
    /// Поток ожил: пришёл содержательный кадр.
    Content,
    /// Пришёл JSON-ответ без стрима (провайдер проигнорировал `stream:true`).
    JsonOk,
    /// HTTP-ошибка с телом.
    HttpError { status: u16, body: String },
    /// Ошибка внутри потока.
    StreamError(crate::protocol::StreamError),
    /// Поток закрылся, не прислав ни одного кадра.
    Empty,
}

/// Один пробный chat-запрос со стримом и ожиданием первого кадра.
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
        "stream": true,
    });
    // Заголовки клиента пустые: проверка не должна наследовать чужие SDK-флаги.
    let headers = HeaderMap::new();
    let up = match adapter.chat_request(provider, config, credential, &headers, &payload, model) {
        Ok(up) => up,
        Err(e) => return failed(model, ModelVerdict::BadRequest, None, 0, e),
    };
    let total = up.routes.len();
    let mut last_channel_failure: Option<ModelCheckResult> = None;
    let mut unavailable_notes: Vec<String> = Vec::new();
    for (idx, candidate) in up.routes.iter().enumerate() {
        if idx > 0 && state.is_draining() {
            unavailable_notes.push("шлюз останавливается".to_string());
            break;
        }
        let route_key = candidate.route_key();
        let guard = match state.route_health().try_acquire_route(&route_key) {
            crate::route_health::RoutePick::Ready(g) => g,
            crate::route_health::RoutePick::Degraded { remaining, reason } => {
                unavailable_notes.push(format!(
                    "{}: пауза ещё {} ({reason})",
                    candidate.describe(None),
                    remaining.as_secs()
                ));
                continue;
            }
        };
        let req = match crate::proxy::build_reqwest_for_route(state, &up, candidate) {
            Ok(req) => req,
            Err(e) => return failed(model, ModelVerdict::BadRequest, None, 0, e),
        };
        let started = Instant::now();
        let outcome = tokio::time::timeout(CHECK_TIMEOUT, async {
            use futures_util::StreamExt;
            let response = req
                .execute()
                .await
                .map_err(|e| format!("сеть: {}", crate::neterr::describe(&e)))?;
            let status = response.status();
            if !status.is_success() {
                let text = response.text().await.unwrap_or_default();
                return Ok::<_, String>(ProbeAnswer::HttpError {
                    status: status.as_u16(),
                    body: text,
                });
            }
            let is_sse = response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|v| adapter.is_stream_response(v))
                .unwrap_or(false);
            if !is_sse {
                let text = response.text().await.unwrap_or_default();
                if text.trim().is_empty() {
                    return Ok(ProbeAnswer::Empty);
                }
                return Ok(ProbeAnswer::JsonOk);
            }
            let mut stream = response.bytes_stream();
            let mut buf: Vec<u8> = Vec::new();
            loop {
                match stream.next().await {
                    Some(Ok(chunk)) => {
                        buf.extend_from_slice(&chunk);
                        while let Some(end) = crate::streamprobe::frame_end(&buf) {
                            let frame: Vec<u8> = buf.drain(..end).collect();
                            if let Some(error) = adapter.classify_stream_frame(&frame) {
                                return Ok(ProbeAnswer::StreamError(error));
                            }
                            if adapter.frame_has_content(&frame) {
                                return Ok(ProbeAnswer::Content);
                            }
                        }
                    }
                    Some(Err(e)) => {
                        return Err(format!("сеть: {}", crate::neterr::describe(&e)));
                    }
                    None => return Ok(ProbeAnswer::Empty),
                }
            }
        })
        .await;
        let latency_ms = started.elapsed().as_millis() as u64;

        match outcome {
            Err(_) => {
                let recovered = match guard {
                    Some(g) => g.settle_success(),
                    None => state.route_health().note_success(&route_key),
                };
                state.note_route_success(&route_key, recovered);
                return failed(
                    model,
                    ModelVerdict::Timeout,
                    None,
                    latency_ms,
                    format!(
                        "не ответила за {} с — возможна очередь у провайдера; ретраи могут помочь",
                        CHECK_TIMEOUT.as_secs()
                    ),
                );
            }
            Ok(Err(e)) => {
                state.note_route_transport_error(&route_key, &provider.id, &e);
                last_channel_failure = Some(failed(
                    model,
                    ModelVerdict::UpstreamError,
                    None,
                    latency_ms,
                    e,
                ));
                if idx + 1 < total {
                    continue;
                }
                return last_channel_failure.take().unwrap();
            }
            Ok(Ok(ProbeAnswer::HttpError { status, body })) => {
                let kind = cloud_routers_core::keys::classify_with_retry_after_via_relay(
                    status,
                    &body,
                    &provider.busy_error_codes,
                    &config.retry.quota_error_markers,
                    None,
                    candidate.is_relay(),
                );
                let relay_upstream_failed =
                    candidate.is_relay() && body.contains("upstream fetch failed");
                let channel_down = matches!(
                    kind,
                    Some(
                        cloud_routers_core::keys::FailureKind::RelayDown
                            | cloud_routers_core::keys::FailureKind::CdnBlocked
                    )
                ) || relay_upstream_failed;
                if kind == Some(cloud_routers_core::keys::FailureKind::RelayDown) {
                    if let Some(g) = guard {
                        g.release();
                    }
                    state.route_health().note_relay_platform_down(
                        &route_key,
                        &provider.id,
                        "платформа релея отказала (RelayDown)",
                    );
                } else if channel_down {
                    if let Some(g) = guard {
                        g.release();
                    }
                } else {
                    let recovered = match guard {
                        Some(g) => g.settle_success(),
                        None => state.route_health().note_success(&route_key),
                    };
                    state.note_route_success(&route_key, recovered);
                }
                let verdict = http_verdict(model, status, &body, latency_ms, provider);
                if channel_down {
                    last_channel_failure = Some(verdict);
                    if idx + 1 < total {
                        continue;
                    }
                    return last_channel_failure.take().unwrap();
                }
                return verdict;
            }
            Ok(Ok(ProbeAnswer::Content | ProbeAnswer::JsonOk)) => {
                let recovered = match guard {
                    Some(g) => g.settle_success(),
                    None => state.route_health().note_success(&route_key),
                };
                state.note_route_success(&route_key, recovered);
                return result(
                    model,
                    ModelVerdict::Ok,
                    CheckSource::Probe,
                    Some(200),
                    latency_ms,
                    Some(format!("ответила первым кадром за {latency_ms} мс")),
                );
            }
            Ok(Ok(ProbeAnswer::Empty)) => {
                let recovered = match guard {
                    Some(g) => g.settle_success(),
                    None => state.route_health().note_success(&route_key),
                };
                state.note_route_success(&route_key, recovered);
                return failed(
                    model,
                    ModelVerdict::UpstreamError,
                    Some(200),
                    latency_ms,
                    "HTTP 200, но поток закрылся без единого кадра".to_string(),
                );
            }
            Ok(Ok(ProbeAnswer::StreamError(error))) => {
                let recovered = match guard {
                    Some(g) => g.settle_success(),
                    None => state.route_health().note_success(&route_key),
                };
                state.note_route_success(&route_key, recovered);
                return stream_verdict(model, &error, latency_ms, provider);
            }
        }
    }
    if let Some(result) = last_channel_failure {
        return result;
    }
    let detail = if unavailable_notes.is_empty() {
        "ни один кандидат маршрута не ответил".to_string()
    } else {
        format!(
            "ни один кандидат маршрута не доступен: {}",
            unavailable_notes.join("; ")
        )
    };
    failed(model, ModelVerdict::UpstreamError, None, 0, detail)
}

/// Вердикт по HTTP-статусу пробы.
fn http_verdict(
    model: &str,
    status: u16,
    body: &str,
    latency_ms: u64,
    provider: &ProviderConfig,
) -> ModelCheckResult {
    let snippet = truncate_detail(body);
    let verdict = match status {
        401 | 403 => ModelVerdict::AuthError,
        402 | 429 => ModelVerdict::RateLimited,
        404 => ModelVerdict::Unavailable,
        400 | 422 if body_says_model_unavailable(body) => ModelVerdict::Unavailable,
        400 | 422 if body_says_not_chat(body) => ModelVerdict::NotChatModel,
        400 | 422 => ModelVerdict::BadRequest,
        500..=599 => ModelVerdict::UpstreamError,
        _ => ModelVerdict::UpstreamError,
    };
    let detail = match verdict {
        ModelVerdict::Unavailable => format!(
            "HTTP {status}: модель недоступна у провайдера «{}» — {snippet}",
            provider.id
        ),
        ModelVerdict::AuthError => {
            format!("HTTP {status}: нет доступа — проверьте ключ ({snippet})")
        }
        ModelVerdict::RateLimited => {
            format!("HTTP {status}: лимит запросов/квоты — ретраи помогут ({snippet})")
        }
        ModelVerdict::BadRequest => {
            format!("HTTP {status}: провайдер отклонил запрос — {snippet}")
        }
        ModelVerdict::UpstreamError => {
            format!("HTTP {status}: бэкенд провайдера упал — {snippet}")
        }
        ModelVerdict::NotChatModel => format!("HTTP {status}: {snippet}"),
        _ => format!("HTTP {status}: {snippet}"),
    };
    result(
        model,
        verdict,
        CheckSource::Probe,
        Some(status),
        latency_ms,
        Some(detail),
    )
}

/// Вердикт по ошибке внутри потока.
fn stream_verdict(
    model: &str,
    error: &crate::protocol::StreamError,
    latency_ms: u64,
    provider: &ProviderConfig,
) -> ModelCheckResult {
    let busy = cloud_routers_core::keys::busy_kind_for_codes(
        error.code.as_deref(),
        error.status.as_deref(),
        &provider.busy_error_codes,
    );
    let verdict = if busy.is_some() {
        ModelVerdict::RateLimited
    } else if error
        .code
        .as_deref()
        .is_some_and(body_says_model_unavailable)
        || body_says_model_unavailable(&error.message)
    {
        ModelVerdict::Unavailable
    } else {
        ModelVerdict::UpstreamError
    };
    let code = error.code.as_deref().unwrap_or("stream_error");
    let detail = match verdict {
        ModelVerdict::RateLimited => format!(
            "поток: провайдер занят ({code}) — ретраи помогут: {}",
            truncate_detail(&error.message)
        ),
        ModelVerdict::Unavailable => format!(
            "поток: модель недоступна ({code}): {}",
            truncate_detail(&error.message)
        ),
        _ => format!(
            "поток: ошибка апстрима ({code}): {}",
            truncate_detail(&error.message)
        ),
    };
    result(
        model,
        verdict,
        CheckSource::Probe,
        None,
        latency_ms,
        Some(detail),
    )
}

#[allow(clippy::too_many_arguments)]
fn result(
    model: &str,
    verdict: ModelVerdict,
    source: CheckSource,
    status: Option<u16>,
    latency_ms: u64,
    detail: Option<String>,
) -> ModelCheckResult {
    ModelCheckResult {
        model: model.to_string(),
        verdict,
        source,
        status,
        latency_ms,
        uptime_24h: None,
        latency_p50_ms: None,
        best_provider: None,
        detail: detail.filter(|d| !d.trim().is_empty()),
    }
}

fn failed(
    model: &str,
    verdict: ModelVerdict,
    status: Option<u16>,
    latency_ms: u64,
    detail: impl Into<String>,
) -> ModelCheckResult {
    result(
        model,
        verdict,
        CheckSource::Probe,
        status,
        latency_ms,
        Some(detail.into()),
    )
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
            let reason =
                non_chat_reason(model).unwrap_or_else(|| panic!("{model} должен быть не-чат"));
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

    #[test]
    fn catalog_verdicts_follow_status_and_traffic() {
        let cat = crate::provider_health::parse_catalog(
            r#"{"models":[
              {"id":"live","status":"operational","providers":[{"codename":"a","uptime_24h":0.99,"history":[{"ok":10,"fail":0}]}]},
              {"id":"slow","status":"degraded","providers":[{"codename":"b","uptime_24h":0.37,"latency_p50_ms":12128,"history":[{"ok":222,"fail":529}]}]},
              {"id":"dead","status":"down","providers":[{"codename":"c","uptime_24h":0.0,"history":[{"ok":0,"fail":176}]}]},
              {"id":"quiet","status":"unknown","providers":[{"codename":"d","uptime_24h":null}]}
            ]}"#,
        )
        .expect("схема");
        assert_eq!(
            catalog_result("live", cat.get("live").unwrap()).verdict,
            ModelVerdict::Ok
        );
        let slow = catalog_result("slow", cat.get("slow").unwrap());
        assert_eq!(slow.verdict, ModelVerdict::Degraded);
        assert!(slow.is_retryable());
        assert_eq!(slow.uptime_24h, Some(0.37));
        assert_eq!(slow.latency_p50_ms, Some(12128));
        assert_eq!(
            catalog_result("dead", cat.get("dead").unwrap()).verdict,
            ModelVerdict::Unavailable
        );
        assert_eq!(
            catalog_result("quiet", cat.get("quiet").unwrap()).verdict,
            ModelVerdict::Unknown
        );
    }

    #[test]
    fn http_codes_map_to_specific_verdicts() {
        let provider = ProviderConfig {
            id: "p".into(),
            ..Default::default()
        };
        let cases = [
            (
                404,
                r#"{"error":{"code":"model_unavailable"}}"#,
                ModelVerdict::Unavailable,
            ),
            (502, "bad gateway", ModelVerdict::UpstreamError),
            (503, "busy", ModelVerdict::UpstreamError),
            (401, "no key", ModelVerdict::AuthError),
            (403, "forbidden", ModelVerdict::AuthError),
            (429, "slow down", ModelVerdict::RateLimited),
            (402, "quota", ModelVerdict::RateLimited),
            (400, "invalid", ModelVerdict::BadRequest),
        ];
        for (status, body, expected) in cases {
            let r = http_verdict("m", status, body, 5, &provider);
            assert_eq!(r.verdict, expected, "HTTP {status}: {:?}", r.detail);
        }
        let not_chat = http_verdict("m", 400, "model is not a chat model", 5, &provider);
        assert_eq!(not_chat.verdict, ModelVerdict::NotChatModel);
    }

    /// Отказ проверки обязан попадать в журнал как `warn` с моделью,
    /// провайдером и текстом апстрима.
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
            verdict: ModelVerdict::UpstreamError,
            source: CheckSource::Probe,
            status: Some(502),
            latency_ms: 12,
            uptime_24h: None,
            latency_p50_ms: None,
            best_provider: None,
            detail: Some("HTTP 502: бэкенд провайдера упал".into()),
        };
        log_verdict(&state, &provider, &result);
        let events = state.events().tail(1);
        let ev = events.first().expect("событие обязано появиться");
        assert_eq!(
            ev.level, "warn",
            "отказ — warn (только warn/error идут в gateway.log)"
        );
        for needle in ["some-model", "foglare", "HTTP 502", "бэкенд"] {
            assert!(
                ev.message.contains(needle),
                "в «{}» нет «{needle}»",
                ev.message
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
