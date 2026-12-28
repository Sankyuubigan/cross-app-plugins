// Заготовки Kiro-протокола: активная разработка (PRP 16.11.26), не мёртвый код.
#![allow(dead_code)]

//! Протоколы вендоров: каким языком шлюз говорит с каждым апстримом.
//!
//! ## Зачем трейт, а не `if protocol == Kiro`
//!
//! До этого модуля протокол был захардкожен как единственная реальность:
//! `resolve_route` клеил `base_url + path`, `auth_header` всегда ставил Bearer,
//! `parse_models_response` требовал `data[].id`. Любой новый вендор превращался
//! бы в россыпь `if kiro` по `proxy.rs`/`upstream.rs` — то есть в костыль,
//! который следующий вендор ломает. Трейт делает добавление вендора
//! конструктивно чистым: новый файл с реализацией контракта, ноль правок в
//! существующем коде прокси.
//!
//! ## Граница движения
//!
//! Адаптер строит **запрос** (URL, метод, заголовки, тело) и разбирает
//! **ответ** (модели, поток). Ретраи по ключам, кулдауны, деактивация ключей,
//! маскировка ошибок — остаются в `proxy.rs`: это политика шлюза, одинаковая
//! для всех вендоров. Адаптер не знает про ключи вообще — ему дают готовый
//! bearer-токен строкой.
//!
//! ## OpenAI-адаптер — вынос, не переписывание
//!
//! `OpenAiProtocol` — побайтово то поведение, что было вшито в `proxy.rs` и
//! `upstream.rs`: те же пути, те же заголовки, тот же разбор. Гейт шага 2:
//! весь существующий сьют зелёный без изменений.

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use cloud_routers_core::config::DiscoveredModel;
use cloud_routers_core::config::{GatewayConfig, ProviderConfig};

use crate::upstream::{
    resolve_routes, ResolvedRoute, CHAT_COMPLETIONS_PATH, MODELS_PATH,
};

/// Запрос к апстриму, готовый к отправке через `reqwest`.
///
/// Тело — байты (уже сериализованный JSON): адаптер сам решает формат.
/// `routes` — упорядоченные кандидаты (Direct или цепочка слотов релея),
/// `headers` — без route-заголовков: их добавляет `build_reqwest` на копии
/// заголовков для конкретного кандидата.
pub struct UpstreamRequest {
    pub routes: Vec<ResolvedRoute>,
    pub method: reqwest::Method,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl UpstreamRequest {
    /// Первый кандидат (для путей без failover и обратной совместимости).
    pub fn primary_route(&self) -> &ResolvedRoute {
        &self.routes[0]
    }
}

/// Контракт вендора. Реализация обязана быть чистой функцией от
/// (провайдер, конфиг, токен, вход) — без чтения диска и глобального стейта.
pub trait VendorProtocol: Send + Sync {
    /// Какой протокол реализует (для диагностики).
    fn name(&self) -> &'static str;

    /// Запрос списка моделей. Токен — готовый секрет (ключ или access-токен).
    fn models_request(
        &self,
        provider: &ProviderConfig,
        config: &GatewayConfig,
        credential: &str,
    ) -> Result<UpstreamRequest, String>;

    /// Разобрать тело ответа списка моделей.
    fn parse_models(&self, body: &str) -> Result<Vec<DiscoveredModel>, String>;

    /// Запрос инференса. `payload` — исходное тело клиента (OpenAI-формат);
    /// адаптер переводит его в формат вендора.
    fn chat_request(
        &self,
        provider: &ProviderConfig,
        config: &GatewayConfig,
        credential: &str,
        client_headers: &HeaderMap,
        payload: &serde_json::Value,
        upstream_model: &str,
    ) -> Result<UpstreamRequest, String>;

    /// Ответ апстрима — потоковый? Решает по content-type ответа.
    ///
    /// Дефолт — OpenAI-правило (`text/event-stream`); Kiro переопределяет
    /// (бинарный EventStream).
    fn is_stream_response(&self, content_type: &str) -> bool {
        content_type.starts_with("text/event-stream")
    }

    /// Кадр потока — это ошибка апстрима? `None` — обычный кадр (контент,
    /// пинг, служебная метка) либо поток не размечен ошибками вовсе.
    ///
    /// ## Зачем
    ///
    /// Часть апстримов сообщает об отказе **внутри успешного потока**: HTTP
    /// `200`, а в теле — `data: {"error":{...,"code":"upstream_busy"}}`. По
    /// HTTP-статусу такой отказ неотличим от нормального ответа, поэтому шлюз
    /// не может ни пометить ключ, ни перейти к следующему — клиент получает
    /// ошибку в потоке и сам решает, что делать (обычно ничего: формат
    /// нестандартный).
    ///
    /// Разбор — **вендор-специфичная** часть (формат кадра знает только
    /// адаптер), а решение «что делать с отказом» остаётся политикой
    /// `proxy.rs` — граница из шапки модуля не нарушается.
    ///
    /// Дефолт `None` — «поток ошибок не размечивает»: Kiro (бинарный
    /// EventStream) и любой будущий протокол ведут себя как раньше, пока явно
    /// не научатся.
    fn classify_stream_frame(&self, _frame: &[u8]) -> Option<StreamError> {
        None
    }

    /// Кадр потока содержит полезный контент (токен/вызов инструмента)?
    ///
    /// Нужно «пробе» начала потока: пустые кадры, `: ping` и метаданные
    /// (одна `role`, пустая `delta`) не должны считаться «поток ожил» — иначе
    /// ошибка, пришедшая сразу после них, ушла бы клиенту.
    ///
    /// Дефолт `true`: протокол без разметки считается «любой кадр — контент»,
    /// то есть проба не ждёт лишнего.
    fn frame_has_content(&self, _frame: &[u8]) -> bool {
        true
    }

    /// Кадр — штатная метка конца потока (протокол сказал «ответ закончен»,
    /// а не оборвался)?
    ///
    /// Нужно учёту входящих запросов ([`crate::client_track`]): клиент может
    /// снять тело после метки конца (гипер отпускает задачу по `[DONE]`) —
    /// такой запрос успешен, а раньше `TrackedBody::drop` безусловно писал
    /// `failed`. Разбор — вендор-специфичная часть: OpenAI-совместимый поток
    /// говорит `data: [DONE]`, Anthropic-совместимые релеи — `message_stop`,
    /// Gemini-совместимые — `finishReason`. Дефолт `false`: Kiro (бинарный
    /// EventStream) метки конца по SSE-правилам не знает (P10, спец B37).
    fn frame_is_stream_end(&self, _frame: &[u8]) -> bool {
        false
    }

    /// Нестримовое тело ответа пусто (нет сгенерированного контента/отказа).
    ///
    /// Дефолт `false`: неизвестные протоколы не осуждаются, failover по
    /// пустоте работает только там, где адаптер умеет это доказать.
    fn response_is_empty(&self, _content_type: &str, _body: &[u8]) -> bool {
        false
    }

    /// Поток протокола состоит из кадров, которые умеет разбирать
    /// [`Self::classify_stream_frame`]?
    ///
    /// Нужно, чтобы шлюз не «пробовал» поток, размеченный не по правилам SSE:
    /// Kiro отдаёт бинарный EventStream, где поиск разделителя `\n\n` бессмыслен
    /// и добавил бы задержку до первого байта. Дефолт `false` — проба не
    /// делается, поведение прежнее.
    fn stream_frames_are_inspectable(&self) -> bool {
        false
    }
}

/// Ошибка, пришедшая **внутри** потока (а не HTTP-статусом).
///
/// `code` — код апстрима (`upstream_busy`, `rate_limit_error`, ...): по нему
/// [`crate::proxy`] решает, какой [`cloud_routers_core::FailureKind`] применить.
/// `status` — второе обозначение того же отказа, если вендор его прислал
/// (Google: gRPC-имя `"UNAVAILABLE"` рядом с числовым `code: 503`).
/// `message` — текст для журнала и для тела ответа клиенту; апстрим часто
/// кладёт туда ссылку на биллинг, и терять её нельзя.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamError {
    pub code: Option<String>,
    pub status: Option<String>,
    pub message: String,
}

/// Строковое обозначение кода ошибки из JSON-поля.
///
/// Поле `code` у разных вендоров бывает строкой (`"upstream_busy"`) **и**
/// числом (`503` у Google). Обе формы означают одно и то же — код отказа, —
/// поэтому приводятся к строке здесь, в единственной точке разбора. Пока
/// число отбрасывалось, кадр Google оставался «без кода»: проба не могла
/// решить, что это «занято», и отдавала его клиенту.
fn code_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Разобрать тело ошибки апстрима (JSON) в [`StreamError`].
///
/// Один разбор на два пути: кадр внутри SSE (`data: {...}`) и обычное тело
/// ответа со статусом (`503` + `{"error":{...}}`). Формы одни и те же — значит
/// и разбор должен быть один, иначе код «занято» распознавался бы в потоке, но
/// не в статусе (живой случай 26.11.2026: 100milionseek отвечает и так, и так).
///
/// `None` — тело не про ошибку (нет `error`, нет `type: error`): вызывающий
/// решает сам.
pub fn error_from_value(value: &serde_json::Value) -> Option<StreamError> {
    // Релей google завернул ту же ошибку в массив: `[{"error":{...}}]`
    // (живой дамп 01.12.2026). Разбор один — снимаем массив верхнего уровня,
    // не заводя второй ветки классификации.
    let value = match value {
        serde_json::Value::Array(items) => items.first()?,
        other => other,
    };
    let obj = value.as_object()?;

    // Обёртка `error` — основной путь. `error` строкой тоже бывает
    // (`{"error":"busy"}`): тогда это и код, и сообщение.
    let (code, status, message) = match obj.get("error") {
        Some(serde_json::Value::Object(err)) => (
            err.get("code").and_then(code_text),
            err.get("status").and_then(code_text),
            err.get("message")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        ),
        Some(serde_json::Value::String(text)) => (Some(text.clone()), None, Some(text.clone())),
        _ => {
            // Тело без обёртки: `{"type":"error","message":"..."}`.
            let is_error_frame = obj
                .get("type")
                .and_then(|v| v.as_str())
                .map(|t| t.eq_ignore_ascii_case("error"))
                .unwrap_or(false)
                || obj.contains_key("error_code");
            if !is_error_frame {
                return None;
            }
            (
                obj.get("code")
                    .or_else(|| obj.get("error_code"))
                    .and_then(code_text),
                obj.get("status").and_then(code_text),
                obj.get("message")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            )
        }
    };

    Some(StreamError {
        code: code.map(|c| c.trim().to_string()).filter(|c| !c.is_empty()),
        status: status
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        message: message
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "Апстрим вернул ошибку".to_string()),
    })
}

/// Убрать дубль `max_tokens`/`max_completion_tokens` из тела запроса.
///
/// Некоторые OpenAI-совместимые прокси (foglare) объявляют
/// `max_completion_tokens` алиасом поля `max_tokens`: при наличии обоих
/// serde отвечает `422 duplicate field max_tokens`. Клиент вправе прислать
/// оба поля, в т.ч. с разными значениями — это не ошибка запроса.
///
/// Значение всегда берётся из `max_completion_tokens` (более новое поле).
/// Оставить нужно то имя, которое понимает апстрим: сам OpenAI — только
/// `max_completion_tokens` для новых моделей, остальные прокси — `max_tokens`.
fn dedup_max_tokens(body: &mut serde_json::Value, prefer_completion: bool) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let Some(value) = obj.get("max_completion_tokens").cloned() else {
        return;
    };
    if !obj.contains_key("max_tokens") {
        return;
    }
    obj.remove("max_tokens");
    obj.remove("max_completion_tokens");
    obj.insert(
        if prefer_completion {
            "max_completion_tokens"
        } else {
            "max_tokens"
        }
        .to_string(),
        value,
    );
}

/// OpenAI-совместимый вендор: поведение, ранее вшитое в прокси напрямую.
pub struct OpenAiProtocol;

impl OpenAiProtocol {
    /// Заголовок авторизации — только при живом секрете. Пустая строка —
    /// режим провайдера без ключа (`ProviderAuth::None`): публичный endpoint
    /// (OVH AI Endpoints) отвечает 403 даже на `Authorization: Bearer ` с
    /// пустым токеном, поэтому заголовок не ставится вовсе.
    fn insert_auth(headers: &mut HeaderMap, credential: &str) {
        if !credential.trim().is_empty() {
            headers.insert(
                HeaderName::from_static("authorization"),
                crate::upstream::auth_header(credential),
            );
        }
    }
}

impl VendorProtocol for OpenAiProtocol {
    fn name(&self) -> &'static str {
        "openai"
    }

    /// SSE-поток размечен `\n\n`-кадрами — проба начала потока применима.
    fn stream_frames_are_inspectable(&self) -> bool {
        true
    }

    fn models_request(
        &self,
        provider: &ProviderConfig,
        config: &GatewayConfig,
        credential: &str,
    ) -> Result<UpstreamRequest, String> {
        let routes = resolve_routes(provider, config, MODELS_PATH)?;
        let mut headers = HeaderMap::new();
        Self::insert_auth(&mut headers, credential);
        Ok(UpstreamRequest {
            routes,
            method: reqwest::Method::GET,
            headers,
            body: Vec::new(),
        })
    }

    fn parse_models(&self, body: &str) -> Result<Vec<DiscoveredModel>, String> {
        cloud_routers_core::models::parse_models_response(body)
    }

    fn chat_request(
        &self,
        provider: &ProviderConfig,
        config: &GatewayConfig,
        credential: &str,
        client_headers: &HeaderMap,
        payload: &serde_json::Value,
        upstream_model: &str,
    ) -> Result<UpstreamRequest, String> {
        // Единственное изменение тела — подстановка модели (бывший rewrite_body).
        let mut body = payload.clone();
        let Some(obj) = body.as_object_mut() else {
            return Err("Тело запроса должно быть JSON-объектом".to_string());
        };
        obj.insert(
            "model".to_string(),
            serde_json::Value::String(upstream_model.to_string()),
        );
        // Дубль полей лимита — до сериализации: foglare отвечает на него 422
        // `duplicate field max_tokens`, хотя запрос валиден по OpenAI-схеме.
        dedup_max_tokens(
            &mut body,
            provider
                .base_url
                .to_ascii_lowercase()
                .contains("api.openai.com"),
        );
        let bytes = serde_json::to_vec(&body)
            .map_err(|e| format!("Не удалось сериализовать тело запроса: {}", e))?;

        let routes = resolve_routes(provider, config, CHAT_COMPLETIONS_PATH)?;
        let mut headers = crate::upstream::forward_headers(client_headers);
        Self::insert_auth(&mut headers, credential);
        // `content-type` только когда есть тело (бывшее правило build_request).
        if !bytes.is_empty() {
            headers.insert(
                HeaderName::from_static("content-type"),
                HeaderValue::from_static("application/json"),
            );
        }
        Ok(UpstreamRequest {
            routes,
            method: reqwest::Method::POST,
            headers,
            body: bytes,
        })
    }

    /// OpenAI-поток: ошибка приходит кадром `data: {"error":{...}}`.
    ///
    /// Формы, которые встречаются в живых апстримах (проверено на дампах
    /// шлюза 26.11.2026):
    ///
    /// ```text
    /// data: {"error":{"message":"...","type":"server_error","code":"upstream_busy"}}
    /// event: error
    /// data: {"error":{"message":"..."}}
    /// data: {"message":"...","type":"error"}          // без обёртки error
    /// ```
    ///
    /// Кадр без `error` (обычный контент, `[DONE]`, `: ping`) — `None`:
    /// классификация не должна срабатывать на здоровом потоке.
    fn classify_stream_frame(&self, frame: &[u8]) -> Option<StreamError> {
        let payload = sse_payload(frame)?;
        let value: serde_json::Value = serde_json::from_str(&payload).ok()?;
        error_from_value(&value)
    }

    /// Контентный кадр OpenAI: непустой `delta` (текст, reasoning, tool_calls,
    /// refusal/audio) либо `finish_reason == "content_filter"`. Пустая `delta`
    /// (`stop`, `length`, прочие) — не контент: проба доходит до конца потока →
    /// `EndOfStream` → пустой HTTP 200 / failover комбо. `content_filter` —
    /// осознанный отказ модели по политике, а не пустой сбой апстрима.
    fn frame_has_content(&self, frame: &[u8]) -> bool {
        let signals = frame_signals(frame);
        if signals.has_content || signals.has_reasoning || signals.has_tool_calls {
            return true;
        }
        matches!(signals.finish_reason.as_deref(), Some("content_filter"))
    }

    /// Штатный конец потока (P10, спец B37): `data: [DONE]` — OpenAI-совместимый
    /// кадр; `type == "message_stop"` — Anthropic-совместимые релеи;
    /// `finishReason` (топ-уровень или `candidates[0]`) — Gemini-совместимые.
    /// Ошибка посреди потока метку не отменяет: приоритет отказа решает
    /// наблюдатель (`mark_failed` перебивает `mark_completed_ok`).
    fn frame_is_stream_end(&self, frame: &[u8]) -> bool {
        if sse_data_is_done(frame) {
            return true;
        }
        let Some(payload) = sse_payload(frame) else {
            return false;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
            return false;
        };
        if value.get("type").and_then(|v| v.as_str()) == Some("message_stop") {
            return true;
        }
        value.get("finishReason").is_some()
            || value.pointer("/candidates/0/finishReason").is_some()
    }

    /// Нестримовый ответ OpenAI без сгенерированного контента и без
    /// `content_filter` — пустой HTTP 200 (SandBase `completion_tokens: 0`,
    /// инцидент 12.12 `length`, `choices: []`).
    /// Не-OpenAI/битый JSON/не-JSON content-type не осуждаются.
    fn response_is_empty(&self, content_type: &str, body: &[u8]) -> bool {
        if !content_type.is_empty() && !content_type.to_ascii_lowercase().contains("json") {
            return false;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
            return false;
        };
        let Some(object) = value.as_object() else {
            return false;
        };
        let Some(choices) = object.get("choices").and_then(|c| c.as_array()) else {
            return false;
        };
        if choices.is_empty() {
            return true;
        }
        for choice in choices {
            if let Some(message) = choice.get("message").and_then(|m| m.as_object()) {
                if object_has_content(message) {
                    return false;
                }
            }
            if choice.get("finish_reason").and_then(|v| v.as_str()) == Some("content_filter") {
                return false;
            }
        }
        true
    }
}

/// Сигналы одного SSE-кадра OpenAI-формы: что реально пришло в `delta`
/// и чем кадр закончился. Единый источник предикатов пустоты внутри крейта
/// (вердикт спеца §5.2): проба (`frame_has_content`), наблюдатель метрик
/// (`observe::inspect_frame`) и любой будущий потребитель читают одни и те
/// же флаги — копии правил расходятся незаметно и превращаются в баги
/// класса «length считался контентом» (инцидент 12.12.2026).
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct FrameSignals {
    pub has_content: bool,
    pub has_reasoning: bool,
    pub has_tool_calls: bool,
    pub has_error: bool,
    pub finish_reason: Option<String>,
}

/// Непусто ли значение delta-поля: строка/массив/объект с содержимым.
fn delta_field_nonempty(value: Option<&serde_json::Value>) -> bool {
    match value {
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(serde_json::Value::Array(a)) => !a.is_empty(),
        Some(serde_json::Value::Object(o)) => !o.is_empty(),
        _ => false,
    }
}

fn object_has_plain_content(object: &serde_json::Map<String, serde_json::Value>) -> bool {
    ["content", "refusal", "audio"]
        .iter()
        .any(|field| delta_field_nonempty(object.get(*field)))
}

fn object_has_reasoning(object: &serde_json::Map<String, serde_json::Value>) -> bool {
    ["reasoning_content", "reasoning"]
        .iter()
        .any(|field| delta_field_nonempty(object.get(*field)))
}

fn object_has_tool_calls(object: &serde_json::Map<String, serde_json::Value>) -> bool {
    ["tool_calls", "function_call"]
        .iter()
        .any(|field| delta_field_nonempty(object.get(*field)))
}

/// Есть ли в объекте сообщения/дельты хоть какой-то полезный контент.
///
/// Единый предикат для стрима (`FrameSignals`) и нестрима
/// (`response_is_empty`): поля `content`, `reasoning_content`, `reasoning`,
/// `tool_calls`, `function_call`, `refusal`, `audio`.
pub(crate) fn object_has_content(object: &serde_json::Map<String, serde_json::Value>) -> bool {
    object_has_plain_content(object)
        || object_has_reasoning(object)
        || object_has_tool_calls(object)
}

/// Разобрать payload кадра в FrameSignals. Кадр без choices (usage-кадр и
/// т.п.) даёт только error/finish — сигнатура не врёт о содержимом.
/// `[DONE]`/пинг/мусор — все флаги false, finish None.
pub(crate) fn frame_signals(frame: &[u8]) -> FrameSignals {
    let mut signals = FrameSignals::default();
    let Some(payload) = sse_payload(frame) else {
        return signals;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
        return signals;
    };
    signals.has_error = value.get("error").is_some();
    let Some(choice) = value
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
    else {
        return signals;
    };
    if let Some(delta) = choice.get("delta").and_then(|d| d.as_object()) {
        signals.has_content = object_has_plain_content(delta);
        signals.has_reasoning = object_has_reasoning(delta);
        signals.has_tool_calls = object_has_tool_calls(delta);
    }
    signals.finish_reason = choice
        .get("finish_reason")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    signals
}

/// Достать JSON-payload из SSE-кадра (`data: ...`).
///
/// Кадр может содержать несколько строк `data:` (многострочный JSON) — они
/// склеиваются, как требует SSE. Комментарии (`: ping`) и прочие поля
/// (`event:`, `id:`) игнорируются. `[DONE]` и пустой payload — `None`.
///
/// `pub(crate)`: разбор кадра нужен наблюдателю метрик
/// ([`crate::observe::inspect_frame`]) — второй такой парсер разошёлся бы с
/// боевым разбором пробы.
pub(crate) fn sse_payload(frame: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(frame).ok()?;
    let mut data = String::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with(':') {
            continue; // комментарий/пинг
        }
        let Some(rest) = line.strip_prefix("data:") else {
            continue;
        };
        let rest = rest.strip_prefix(' ').unwrap_or(rest);
        if !data.is_empty() {
            data.push('\n');
        }
        data.push_str(rest);
    }
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    Some(data.to_string())
}

/// SSE-кадр содержит строку `data: [DONE]` — штатную метку конца
/// OpenAI-совместимого потока (P10, спец B37).
///
/// Отдельно от [`sse_payload`]: тот намеренно отдаёт `None` для `[DONE]` —
/// это не JSON-payload. Без этого различия `frame_is_stream_end` не мог бы
/// отличить `[DONE]` от пустого/битого кадра.
pub(crate) fn sse_data_is_done(frame: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(frame) else {
        return false;
    };
    text.lines().any(|line| {
        line.trim_end_matches('\r')
            .strip_prefix("data:")
            .map(|rest| rest.trim() == "[DONE]")
            .unwrap_or(false)
    })
}

/// Выбрать адаптер по протоколу провайдера.
///
/// Неизвестного протокола здесь быть не может: `VendorProtocol::parse`
/// в core отвергает его при чтении конфига. Поэтому `unreachable!` запрещён —
/// возвращаем ошибку текстом.
pub fn adapter_for(
    protocol: cloud_routers_core::protocol::VendorProtocol,
) -> Result<Box<dyn VendorProtocol>, String> {
    use cloud_routers_core::protocol::VendorProtocol as P;
    match protocol {
        P::Openai => Ok(Box::new(OpenAiProtocol)),
        P::Kiro => Ok(Box::new(crate::protocol_kiro::KiroProtocol)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cloud_routers_core::config::AccountKey;

    fn provider() -> ProviderConfig {
        ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            is_enabled: true,
            use_relay: false,
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk-1".into(),
                is_active: true,
                name: None,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn openai_models_request_matches_legacy_behavior() {
        let p = OpenAiProtocol;
        let cfg = GatewayConfig::default();
        let req = p.models_request(&provider(), &cfg, "gsk-1").expect("req");
        assert_eq!(req.method, reqwest::Method::GET);
        assert_eq!(
            req.routes[0].request_url(),
            "https://api.groq.com/openai/v1/models"
        );
        assert_eq!(
            req.headers
                .get("authorization")
                .expect("auth")
                .to_str()
                .expect("str"),
            "Bearer gsk-1"
        );
        assert!(req.body.is_empty(), "у GET /models тела быть не должно");
    }

    #[test]
    fn keyless_requests_omit_authorization() {
        // OVH AI Endpoints: публичный /v1, любой Authorization (даже пустой
        // Bearer) даёт 403. Гатевей обязан не ставить заголовок вовсе.
        let p = OpenAiProtocol;
        let cfg = GatewayConfig::default();
        let mut prov = provider();
        prov.auth = cloud_routers_core::protocol::ProviderAuth::None;
        prov.keys.clear();

        let models = p.models_request(&prov, &cfg, "").expect("models");
        assert!(
            models.headers.get("authorization").is_none(),
            "публичный /models должен уходить без Authorization"
        );

        let payload = serde_json::json!({"model": "ovh/x", "messages": []});
        // Клиентская IDE обычно присылает свой gateway-ключ: он не должен
        // протечь к публичному апстриму (forward_headers его и так режет —
        // проверяем, что и insert_auth не добавит).
        let mut client = HeaderMap::new();
        client.insert(
            "authorization",
            HeaderValue::from_static("Bearer client-own-key"),
        );
        let chat = p
            .chat_request(
                &prov,
                &cfg,
                "",
                &client,
                &payload,
                "DeepSeek-V4.1-Flash-1017",
            )
            .expect("chat");
        assert!(
            chat.headers.get("authorization").is_none(),
            "Authorization клиента/пустой не должен уходить публичному провайдеру"
        );
        let body: serde_json::Value = serde_json::from_slice(&chat.body).expect("body");
        assert_eq!(body["model"], "DeepSeek-V4.1-Flash-1017");
    }

    #[test]
    fn openai_models_request_carries_relay_headers() {
        // Регресс 25.10.2026: models_request строил relay-URL без
        // x-relay-token/x-target-url, и воркер отвечал 401 «missing or invalid
        // x-relay-token» на «Обновить модели» любого relay-провайдера.
        let p = OpenAiProtocol;
        let mut provider = provider();
        // Релей назначается провайдеру привязкой к слоту (27.10.2026).
        provider.relay_id = Some("vercel".into());
        let cfg = GatewayConfig {
            relays: vec![cloud_routers_core::config::RelaySlot {
                id: "vercel".into(),
                kind: cloud_routers_core::config::RELAY_KIND_VERCEL.into(),
                url: Some("https://relay.workers.dev".into()),
                relay_secret: Some("s3cret".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let req = p.models_request(&provider, &cfg, "gsk-1").expect("req");
        assert!(req.routes[0].is_relay());
        assert_eq!(
            req.routes[0].request_url(),
            "https://relay.workers.dev/api/gateway/models"
        );
        // Служебные заголовки воркера применяются к копии на отправке
        // (build_reqwest_for_route), а не живут в общих headers запроса.
        let mut relay_headers = req.headers.clone();
        crate::upstream::apply_route_headers(&req.routes[0].route, &mut relay_headers);
        assert_eq!(
            relay_headers
                .get(crate::upstream::HDR_RELAY_TOKEN)
                .expect("token")
                .to_str()
                .expect("str"),
            "s3cret"
        );
        assert_eq!(
            relay_headers
                .get(crate::upstream::HDR_TARGET_URL)
                .expect("target")
                .to_str()
                .expect("str"),
            "https://api.groq.com/openai/v1/models"
        );
    }

    #[test]
    fn openai_chat_request_joins_version_inclusive_base() {
        // Конвенция (08.11.2026): base_url включает версионный сегмент,
        // путь ресурса — без `/v1`. Итог: ровно один `/v1` в URL.
        let p = OpenAiProtocol;
        let cfg = GatewayConfig::default();
        let payload = serde_json::json!({"model": "groq/llama", "messages": []});
        let req = p
            .chat_request(
                &provider(),
                &cfg,
                "gsk-1",
                &HeaderMap::new(),
                &payload,
                "llama",
            )
            .expect("req");
        assert_eq!(req.method, reqwest::Method::POST);
        assert_eq!(
            req.routes[0].request_url(),
            "https://api.groq.com/openai/v1/chat/completions"
        );
        let body: serde_json::Value = serde_json::from_slice(&req.body).expect("json");
        assert_eq!(body["model"], "llama", "модель подставлена апстримная");
        assert_eq!(
            req.headers
                .get("content-type")
                .expect("ct")
                .to_str()
                .expect("str"),
            "application/json"
        );
    }

    #[test]
    fn openai_chat_request_does_not_double_version_segment() {
        // Регресс 08.11.2026 (сессия 1794158295623): chat-путь
        // `/v1/chat/completions` на версионной базе openrouter
        // (`https://openrouter.ai/api/v1`) склеивался в
        // `.../api/v1/v1/chat/completions` → 404 «Not Found» на каждый чат.
        // Google-база `.../v1beta/openai` лишний сегмент прощала, поэтому баг
        // проявлялся только на строгих провайдерах.
        let p = OpenAiProtocol;
        let cfg = GatewayConfig::default();
        let mut or = provider();
        or.id = "openrouter".into();
        or.base_url = "https://openrouter.ai/api/v1".into();
        let payload = serde_json::json!({"model": "openrouter/free", "messages": []});
        let req = p
            .chat_request(
                &or,
                &cfg,
                "sk-or",
                &HeaderMap::new(),
                &payload,
                "openrouter/free",
            )
            .expect("req");
        assert_eq!(
            req.routes[0].request_url(),
            "https://openrouter.ai/api/v1/chat/completions",
            "один `/v1`: версия из базы, без дубля в пути"
        );
    }

    #[test]
    fn kiro_adapter_is_registered() {
        assert!(
            adapter_for(cloud_routers_core::protocol::VendorProtocol::Kiro).is_ok(),
            "Kiro-адаптер обязан быть зарегистрирован (шаг 3)"
        );
    }

    // ── Разметка ошибок внутри SSE-потока (26.11.2026) ──────────────────────

    #[test]
    fn stream_error_frame_is_recognised() {
        let p = OpenAiProtocol;
        // Живой кадр 100milionseek из дампа шлюза 26.11.2026.
        let frame = br#"data: {"error":{"message":"The service is busy right now. Please try again in a moment.","type":"server_error","code":"upstream_busy"}}"#;
        let err = p.classify_stream_frame(frame).expect("ошибка распознана");
        assert_eq!(err.code.as_deref(), Some("upstream_busy"));
        assert!(err.message.contains("busy"), "{}", err.message);
    }

    #[test]
    fn stream_error_frame_forms_without_code() {
        let p = OpenAiProtocol;
        // Обёртка error без code: код неизвестен, но это точно отказ.
        let err = p
            .classify_stream_frame(br#"data: {"error":{"message":"boom"}}"#)
            .expect("ошибка распознана");
        assert_eq!(err.code, None);
        assert_eq!(err.status, None);
        assert_eq!(err.message, "boom");

        // error строкой: строка служит и кодом, и сообщением.
        let err = p
            .classify_stream_frame(br#"data: {"error":"busy"}"#)
            .expect("распознана");
        assert_eq!(err.code.as_deref(), Some("busy"));

        // Кадр без обёртки, но с type=error.
        let err = p
            .classify_stream_frame(br#"data: {"type":"error","code":"x","message":"bad"}"#)
            .expect("распознана");
        assert_eq!(err.code.as_deref(), Some("x"));
    }

    #[test]
    fn numeric_code_and_grpc_status_are_read() {
        // Живая форма Google (дамп шлюза 01.12.2026): код числом, статус —
        // gRPC-именем. Раньше число отбрасывалось и кадр оставался без кода.
        let frame = br#"data: {"error":{"code":503,"message":"This model is currently experiencing high demand.","status":"UNAVAILABLE"}}"#;
        let err = OpenAiProtocol
            .classify_stream_frame(frame)
            .expect("ошибка распознана");
        assert_eq!(
            err.code.as_deref(),
            Some("503"),
            "числовой код приводится к строке"
        );
        assert_eq!(err.status.as_deref(), Some("UNAVAILABLE"));
        assert!(err.message.contains("high demand"), "{}", err.message);

        // Числовой код без status — тоже код.
        let err = OpenAiProtocol
            .classify_stream_frame(br#"data: {"error":{"code":500,"message":"boom"}}"#)
            .expect("распознана");
        assert_eq!(err.code.as_deref(), Some("500"));
        assert_eq!(err.status, None);
    }

    #[test]
    fn relay_array_wrapper_is_unwrapped() {
        // Живая форма релея google (дамп 01.12.2026): тело — массив из одного
        // объекта с той же ошибкой внутри.
        let value: serde_json::Value = serde_json::from_str(
            r#"[{"error":{"code":503,"message":"high demand","status":"UNAVAILABLE"}}]"#,
        )
        .expect("json");
        let err = error_from_value(&value).expect("ошибка распознана");
        assert_eq!(err.code.as_deref(), Some("503"));
        assert_eq!(err.status.as_deref(), Some("UNAVAILABLE"));
        // Пустой массив — не ошибка (нечего разбирать).
        assert_eq!(error_from_value(&serde_json::json!([])), None);
    }

    #[test]
    fn frame_is_stream_end_distinguishes_end_markers() {
        let p = OpenAiProtocol;
        // OpenAI-совместимая метка конца — сырой [DONE] (не JSON-payload).
        assert!(p.frame_is_stream_end(b"data: [DONE]\n\n"));
        assert!(p.frame_is_stream_end(b"data:[DONE]\r\n\r\n"));
        // Anthropic-совместимый и Gemini-совместимый концы потока.
        assert!(p.frame_is_stream_end(b"data: {\"type\":\"message_stop\"}\n\n"));
        assert!(p.frame_is_stream_end(
            b"data: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n"
        ));
        assert!(p.frame_is_stream_end(b"data: {\"finishReason\":\"STOP\"}\n\n"));
        // Контент, пинг, пустой кадр и мусор — не конец потока.
        assert!(!p.frame_is_stream_end(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n"
        ));
        assert!(!p.frame_is_stream_end(b": ping\n\n"));
        assert!(!p.frame_is_stream_end(b""));
        assert!(!p.frame_is_stream_end("data: {битый json".as_bytes()));
        // Протокол без разметки (Kiro) метку конца не знает — дефолт false.
        assert!(!crate::protocol_kiro::KiroProtocol.frame_is_stream_end(
            b"data: [DONE]\n\n"
        ));
    }

    #[test]
    fn healthy_frames_are_not_errors() {
        let p = OpenAiProtocol;
        // Обычный контентный кадр.
        assert_eq!(
            p.classify_stream_frame(br#"data: {"choices":[{"delta":{"content":"Hi"}}]}"#),
            None
        );
        // Кадр с одной role — метаданные, не ошибка.
        assert_eq!(
            p.classify_stream_frame(br#"data: {"choices":[{"delta":{"role":"assistant"}}]}"#),
            None
        );
        // [DONE], пинг и мусор — не ошибки (и не паника).
        assert_eq!(p.classify_stream_frame(b"data: [DONE]"), None);
        assert_eq!(p.classify_stream_frame(b": ping"), None);
        assert_eq!(
            p.classify_stream_frame("data: {битый json".as_bytes()),
            None
        );
        assert_eq!(p.classify_stream_frame(b""), None);
        // Валидный JSON без error и без type=error.
        assert_eq!(
            p.classify_stream_frame(br#"data: {"usage":{"total_tokens":5}}"#),
            None
        );
    }

    #[test]
    fn frame_has_content_distinguishes_metadata() {
        let p = OpenAiProtocol;
        assert!(p.frame_has_content(br#"data: {"choices":[{"delta":{"content":"a"}}]}"#));
        assert!(p.frame_has_content(
            r#"data: {"choices":[{"delta":{"reasoning_content":"думаю"}}]}"#.as_bytes()
        ));
        assert!(p.frame_has_content(
            r#"data: {"choices":[{"delta":{"reasoning":"думаю"}}]}"#.as_bytes()
        ));
        assert!(
            p.frame_has_content(br#"data: {"choices":[{"delta":{"tool_calls":[{"id":"1"}]}}]}"#)
        );
        assert!(
            p.frame_has_content(br#"data: {"choices":[{"delta":{"function_call":{"name":"f"}}}]}"#)
        );
        assert!(p.frame_has_content(
            r#"data: {"choices":[{"delta":{"refusal":"не могу"}}]}"#.as_bytes()
        ));
        assert!(p.frame_has_content(br#"data: {"choices":[{"delta":{"audio":{"data":"AA=="}}}]}"#));
        // Пустой терминальный `stop`/`length` — НЕ контент: иначе SandBase
        // (200 SSE с пустым stop) и инцидент 12.12 уходили клиенту как успех.
        assert!(!p.frame_has_content(br#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#));
        assert!(!p.frame_has_content(
            br#"data: {"choices":[{"delta":{"content":""},"finish_reason":"stop"}]}"#
        ));
        assert!(
            !p.frame_has_content(br#"data: {"choices":[{"delta":{},"finish_reason":"length"}]}"#)
        );
        // Осознанный отказ по политике — не пустой сбой апстрима.
        assert!(p.frame_has_content(
            br#"data: {"choices":[{"delta":{},"finish_reason":"content_filter"}]}"#
        ));
        // А вот контент ПОСЛЕ реальных токенов в той же delta — контент.
        assert!(p.frame_has_content(
            br#"data: {"choices":[{"delta":{"content":"x"},"finish_reason":"length"}]}"#
        ));
        // Пустая delta / только role — ещё не контент.
        assert!(!p.frame_has_content(br#"data: {"choices":[{"delta":{"role":"assistant"}}]}"#));
        assert!(!p.frame_has_content(br#"data: {"choices":[{"delta":{"content":""}}]}"#));
        assert!(!p.frame_has_content(br#"data: {"choices":[{"delta":{}}]}"#));
        assert!(!p.frame_has_content(b": ping"));
        assert!(!p.frame_has_content(b"data: [DONE]"));
    }

    #[test]
    fn response_is_empty_detects_openai_empty_200() {
        let p = OpenAiProtocol;
        let json = "application/json";
        // SandBase: content="", stop, completion_tokens=0.
        let sandbase = br#"{"choices":[{"message":{"role":"assistant","content":""},"finish_reason":"stop"}],"usage":{"completion_tokens":0}}"#;
        assert!(p.response_is_empty(json, sandbase));
        // Инцидент 12.12: пустой length даже с completion_tokens=50.
        let length = br#"{"choices":[{"message":{"role":"assistant","content":""},"finish_reason":"length"}],"usage":{"completion_tokens":50}}"#;
        assert!(p.response_is_empty(json, length));
        assert!(p.response_is_empty(json, br#"{"choices":[]}"#));
        assert!(
            p.response_is_empty("", sandbase),
            "пустой content-type допускается"
        );

        // Непустой контент/инструменты/reasoning/refusal/content_filter.
        assert!(!p.response_is_empty(
            json,
            br#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#
        ));
        assert!(!p.response_is_empty(
            json,
            br#"{"choices":[{"message":{"content":"","tool_calls":[{"id":"1","function":{"name":"f"}}]},"finish_reason":"tool_calls"}]}"#
        ));
        assert!(!p.response_is_empty(
            json,
            r#"{"choices":[{"message":{"content":"","reasoning_content":"думаю"},"finish_reason":"stop"}]}"#.as_bytes()
        ));
        assert!(!p.response_is_empty(
            json,
            r#"{"choices":[{"message":{"content":"","refusal":"не могу"},"finish_reason":"stop"}]}"#.as_bytes()
        ));
        assert!(!p.response_is_empty(
            json,
            br#"{"choices":[{"message":{"content":""},"finish_reason":"content_filter"}]}"#
        ));

        // Не-OpenAI / битый JSON / не-JSON content-type не осуждаются.
        assert!(!p.response_is_empty(json, b"{broken"));
        assert!(!p.response_is_empty("text/html", sandbase));
        assert!(!p.response_is_empty(json, br#"{"data":[{"id":"x"}]}"#));
        assert!(!p.response_is_empty(json, b"[]"));
    }

    /// FrameSignals — единый источник предикатов (вердикт §5.2): проба и
    /// наблюдатель читают одни флаги; reasoning виден в ОБОИХ именах полей.
    #[test]
    fn frame_signals_cover_both_reasoning_fields_and_finish() {
        let s = frame_signals(
            r#"data: {"choices":[{"delta":{"reasoning":"думаю"},"finish_reason":"length"}]}"#
                .as_bytes(),
        );
        assert!(s.has_reasoning, "OpenRouter-имя reasoning обязано читаться");
        assert!(!s.has_content && !s.has_tool_calls && !s.has_error);
        assert_eq!(s.finish_reason.as_deref(), Some("length"));

        let s = frame_signals(br#"data: {"choices":[{"delta":{"reasoning_content":"x"}}]}"#);
        assert!(s.has_reasoning);

        let s = frame_signals(br#"data: {"error":{"message":"boom"}}"#);
        assert!(s.has_error);

        let s = frame_signals(b"data: [DONE]");
        assert_eq!(s, FrameSignals::default());
    }

    #[test]
    fn multiline_data_is_joined() {
        // SSE разрешает многострочный data: — строки склеиваются через \n.
        // Живая форма — pretty-printed JSON, разложенный по строкам `data:`.
        let frame = concat!(
            "data: {\"error\":\n",
            "data:  {\"message\":\"busy\",\n",
            "data:   \"code\":\"upstream_busy\"}}"
        );
        let err = OpenAiProtocol
            .classify_stream_frame(frame.as_bytes())
            .expect("распознана");
        assert_eq!(err.code.as_deref(), Some("upstream_busy"));
        assert_eq!(err.message, "busy");
    }

    #[test]
    fn kiro_stream_frames_are_never_errors() {
        // Kiro не переопределяет метод: бинарный EventStream ведёт себя как раньше.
        let kiro = crate::protocol_kiro::KiroProtocol;
        assert_eq!(
            kiro.classify_stream_frame(br#"data: {"error":{"code":"x"}}"#),
            None
        );
        // И любой кадр считается контентом — проба не ждёт лишнего.
        assert!(kiro.frame_has_content(b""));
    }

    fn limit_body(a: Option<i64>, b: Option<i64>) -> serde_json::Value {
        let mut body = serde_json::json!({"model": "m"});
        if let Some(v) = a {
            body["max_tokens"] = serde_json::json!(v);
        }
        if let Some(v) = b {
            body["max_completion_tokens"] = serde_json::json!(v);
        }
        body
    }

    #[test]
    fn dedup_max_tokens_takes_value_from_completion() {
        // Разные значения — не 400: побеждает max_completion_tokens.
        let mut body = limit_body(Some(100), Some(200));
        dedup_max_tokens(&mut body, false);
        assert_eq!(body["max_tokens"], 200);
        assert!(body.get("max_completion_tokens").is_none());

        // Равные значения — тот же результат.
        let mut body = limit_body(Some(100), Some(100));
        dedup_max_tokens(&mut body, true);
        assert_eq!(body["max_completion_tokens"], 100);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn dedup_max_tokens_keeps_single_field_and_respects_target() {
        let mut only_old = limit_body(Some(100), None);
        dedup_max_tokens(&mut only_old, true);
        assert_eq!(only_old["max_tokens"], 100);
        assert!(only_old.get("max_completion_tokens").is_none());

        let mut only_new = limit_body(None, Some(200));
        dedup_max_tokens(&mut only_new, false);
        assert_eq!(only_new["max_completion_tokens"], 200);
        assert!(only_new.get("max_tokens").is_none());

        // api.openai.com (prefer_completion=true) оставляет новое имя.
        let mut openai = limit_body(Some(1), Some(2));
        dedup_max_tokens(&mut openai, true);
        assert_eq!(openai["max_completion_tokens"], 2);
        assert!(openai.get("max_tokens").is_none());

        // Прокси (false) — старое имя.
        let mut proxy = limit_body(Some(1), Some(2));
        dedup_max_tokens(&mut proxy, false);
        assert_eq!(proxy["max_tokens"], 2);
        assert!(proxy.get("max_completion_tokens").is_none());
    }

    #[test]
    fn chat_request_dedups_limit_fields_for_proxy() {
        let p = OpenAiProtocol;
        let cfg = GatewayConfig::default();
        let payload = limit_body(Some(100), Some(200));
        let req = p
            .chat_request(
                &provider(),
                &cfg,
                "gsk-1",
                &Default::default(),
                &payload,
                "m",
            )
            .expect("req");
        let sent: serde_json::Value = serde_json::from_slice(&req.body).expect("json");
        assert_eq!(sent["max_tokens"], 200);
        assert!(sent.get("max_completion_tokens").is_none());
    }
}
