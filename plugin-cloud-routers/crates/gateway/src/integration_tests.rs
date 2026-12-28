//! Интеграционные тесты прокси против локального мок-апстрима.
//!
//! ## Зачем именно так
//!
//! Модульные тесты проверяют чистые функции (ротация, разбор комбо, формы
//! ошибок). Но главные риски этого модуля — **взаимодействие** с настоящим
//! HTTP-сокетом: буферизация стрима, повтор по ключу, деактивация после `401`.
//! Их нельзя поймать тестом чистой функции — нужен апстрим, который ведёт себя
//! как вредный провайдер.
//!
//! Мок поднимается на `127.0.0.1` тем же `axum`, что и сам шлюз: тест идёт по
//! тому же коду, что и production, без подмен транспорта, которые могли бы
//! скрыть баг именно в стриминге.
//!
//! ## Две ошибки, которые здесь уже стоили времени
//!
//! 1. **Слушатель мока обязан быть неблокирующим.** `std::net::TcpListener`
//!    блокирующий, и `accept()` внутри `axum::serve` замораживал поток
//!    однопоточного рантайма теста — запросы «висли» молча, без ошибки.
//!    Поэтому только `tokio::net::TcpListener::bind`.
//!
//! 2. **Ни один `MutexGuard` не переживает `.await`.** Иначе будущее
//!    обработчика перестаёт быть `Send`, axum отказывается регистрировать
//!    обработчик — и сообщает об этом невнятно, через «trait `Handler` не
//!    реализован». Все блокировки берутся и отпускаются в пределах выражения.
//!
//! ## Чего здесь нет
//!
//! Настоящих LLM и настоящих API-ключей: тесты обязаны быть детерминированными
//! и не требовать сети. Проверка «пойдёт ли инференс у Groq» — ручной тест на
//! реальном ключе, а не юнит-тест.

#![cfg(test)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;

use cloud_routers_core::config::{
    AccountKey, ComboConfig, ComboMember, DiscoveredModel, GatewayConfig, ProviderConfig,
    RelaySlot, RetryConfig,
};
use tower::ServiceExt;

use crate::app::AppState;
use crate::proxy;

/// Ответ мока на `/models`.
fn models_body_json() -> String {
    r#"{"object":"list","data":[{"id":"m1","object":"model"},{"id":"m2","object":"model"}]}"#
        .to_string()
}

/// Канонический успешный ответ чата.
pub(crate) fn ok_chat_behavior() -> MockBehavior {
    MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"ok":true}"#.to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

/// Поведение мока.
#[derive(Clone, Default)]
pub(crate) struct MockBehavior {
    models_status: u16,
    models_body: String,
    chat_status: u16,
    chat_content_type: String,
    chat_body: Vec<u8>,
    /// Задержка перед ответом на чат (мс).
    pub(crate) chat_delay_ms: u64,
    /// Задержка между кусками SSE-потока (мс).
    chat_chunk_delay_ms: u64,
    /// Пауза ПОСЛЕ отправки заголовков и ДО первого байта тела (мс).
    ///
    /// Заголовки `200` уже у клиента, тело молчит — так выглядит зависший
    /// апстрим, на котором проверяется потолок пробы `HardCap`.
    chat_hang_ms: u64,
    /// Дополнительные заголовки ответа чата — например, `Retry-After`.
    chat_headers: Vec<(String, String)>,
    /// Отдать заголовки 2xx и оборвать чтение тела ошибкой: неоднозначная
    /// доставка без ожидания таймаута (быстрый аналог таймаута заголовков).
    chat_body_error: bool,
}

impl MockBehavior {
    /// Поведение с заданным каталогом `/models` (формат OpenAI `{"data":[…]}`)
    /// и успешными ответами — для тестов, где меняется только список моделей.
    pub(crate) fn with_models(ids: &[&str]) -> Self {
        let data: Vec<String> = ids
            .iter()
            .map(|id| format!(r#"{{"id":"{id}","object":"model"}}"#))
            .collect();
        Self {
            models_body: format!(r#"{{"object":"list","data":[{}]}}"#, data.join(",")),
            ..Default::default()
        }
    }

    /// Поведение, которым мок отвечает на «неудачные» первые вызовы.
    fn error(status: u16, body: &str) -> MockBehavior {
        MockBehavior {
            chat_status: status,
            chat_content_type: "application/json".into(),
            chat_body: body.as_bytes().to_vec(),
            models_body: models_body_json(),
            ..Default::default()
        }
    }
}

/// Состояние мока: поведение, счётчики обращений, журнал запросов.
#[derive(Default)]
pub(crate) struct MockState {
    behavior: Mutex<MockBehavior>,
    /// Поведение для «неудачных» первых вызовов.
    failure: Mutex<MockBehavior>,
    /// Сколько первых вызовов `/chat/completions` должны отдать `failure`.
    ///
    /// Так тесты ротации **детерминированы**: «первый ключ получает 429,
    /// второй — 200» не зависит от того, успел ли фоновой поток переключить
    /// поведение. Вариант с переключением из отдельного потока гоняется: на
    /// медленной машине переключение не успевало, и тест «проходил» бы не по тем
    /// ключам, которые проверял.
    fail_first_calls: AtomicUsize,
    chat_calls: AtomicUsize,
    models_calls: AtomicUsize,
    chat_auth_headers: Mutex<Vec<String>>,
    chat_models: Mutex<Vec<String>>,
    chat_header_names: Mutex<Vec<Vec<String>>>,
    /// Тела чат-запросов: по ним проверяем, что ретрай ушёл с исправленным
    /// payload (например, без полей, названных в 400).
    chat_bodies: Mutex<Vec<serde_json::Value>>,
    /// Поведение по конкретной модели запроса: один мок имитирует несколько
    /// моделей одного провайдера (например, google-участники комбо consult).
    chat_by_model: Mutex<HashMap<String, MockBehavior>>,
}

impl MockState {
    pub(crate) fn set(&self, b: MockBehavior) {
        *self.behavior.lock().unwrap_or_else(|p| p.into_inner()) = b;
    }
    fn behavior(&self) -> MockBehavior {
        self.behavior
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    /// Задать отдельное поведение для запросов с конкретным upstream-id модели.
    fn set_model_behavior(&self, model: &str, behavior: MockBehavior) {
        self.chat_by_model
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(model.to_string(), behavior);
    }
    /// Поведение конкретного вызова: модель-специфичное, если задано, иначе
    /// обычная логика `behavior_for_call` (fail_first_calls + behavior).
    fn behavior_for_model(&self, model: &str) -> MockBehavior {
        if let Some(behavior) = self
            .chat_by_model
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(model)
            .cloned()
        {
            return behavior;
        }
        self.behavior_for_call()
    }
    /// Поведение для текущего вызова: пока не исчерпан запас неудачных попыток,
    /// отдаём `failure`, иначе основное поведение.
    fn behavior_for_call(&self) -> MockBehavior {
        let remaining = self.fail_first_calls.load(Ordering::SeqCst);
        if remaining > 0 {
            self.fail_first_calls.store(remaining - 1, Ordering::SeqCst);
            return self
                .failure
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
        }
        self.behavior()
    }
    fn auths(&self) -> Vec<String> {
        self.chat_auth_headers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    fn models(&self) -> Vec<String> {
        self.chat_models
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    fn header_names(&self) -> Vec<Vec<String>> {
        self.chat_header_names
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
    pub(crate) fn chat_count(&self) -> usize {
        self.chat_calls.load(Ordering::SeqCst)
    }
    fn chat_bodies(&self) -> Vec<serde_json::Value> {
        self.chat_bodies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

async fn mock_ping() -> Response {
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/plain")],
        "203.0.113.7",
    )
        .into_response()
}

/// `GET /models` мока.
async fn mock_models(State(s): State<Arc<MockState>>) -> Response {
    s.models_calls.fetch_add(1, Ordering::SeqCst);
    let b = s.behavior();
    let status = StatusCode::from_u16(b.models_status).unwrap_or(StatusCode::OK);
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        b.models_body,
    )
        .into_response()
}

/// `POST /chat/completions` мока.
///
/// Порядок экстракторов обязателен для axum: сначала «дешёвые» части
/// (`State`, `HeaderMap`), затем **последним** читающий тело `Bytes`.
async fn mock_chat(
    State(s): State<Arc<MockState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    s.chat_calls.fetch_add(1, Ordering::SeqCst);

    // Каждый guard живёт только внутри своего выражения — см. предупреждение
    // о `Send` в заголовке модуля.
    s.chat_auth_headers
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(
            headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string(),
        );
    let names: Vec<String> = headers
        .keys()
        .map(|k| k.as_str().to_ascii_lowercase())
        .collect();
    s.chat_header_names
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(names);

    // Тело целиком: тесты проверяют, что ретрай ушёл с очищенной формой.
    let parsed_body = serde_json::from_slice::<serde_json::Value>(&body).ok();
    if let Some(v) = parsed_body.as_ref() {
        s.chat_bodies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(v.clone());
    }
    // Реально пришедшая модель: по ней судим, что подстановка
    // combo_id -> апстрим-id работает.
    let model = parsed_body
        .as_ref()
        .and_then(|v| {
            v.get("model")
                .and_then(|m| m.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_default();
    s.chat_models
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(model.clone());
    let b = s.behavior_for_model(&model);

    if b.chat_delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(b.chat_delay_ms)).await;
    }

    let status = StatusCode::from_u16(b.chat_status).unwrap_or(StatusCode::OK);
    let mut response = if b.chat_body_error {
        // Заголовки уже отправлены, но тело обрывается ошибкой чтения —
        // ровно неоднозначная доставка (запрос мог дойти до провайдера).
        let stream = async_stream::stream! {
            // Сначала отдаём заголовки и первый байт (чтобы reqwest успел
            // получить Response), затем обрываем тело ошибкой чтения.
            yield Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from_static(b" "));
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            yield Err::<bytes::Bytes, std::io::Error>(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "mock body read failure",
            ));
        };
        Response::builder()
            .status(status)
            .header(
                axum::http::header::CONTENT_TYPE,
                b.chat_content_type.clone(),
            )
            .body(Body::from_stream(stream))
            .expect("build")
    } else if b.chat_content_type.starts_with("text/event-stream") {
        // Стримим чанками с задержкой: тест «первый чанк раньше конца» возможен
        // только при настоящей потоковой передаче, а не при буферизации.
        let chunk_delay = b.chat_chunk_delay_ms;
        let hang_ms = b.chat_hang_ms;
        let chunks = b.chat_body.clone();
        let stream = async_stream::stream! {
            // Заголовки уже отправлены; молчание до первого байта — дефект,
            // который ловит `probe_hard_cap`.
            if hang_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(hang_ms)).await;
            }
            let mut buf = chunks;
            while !buf.is_empty() {
                let take = buf.len().min(48).max(1);
                let piece: Vec<u8> = buf.drain(..take).collect();
                yield Ok::<_, std::io::Error>(bytes::Bytes::from(piece));
                if chunk_delay > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(chunk_delay)).await;
                }
            }
        };
        Response::builder()
            .status(status)
            .header(
                axum::http::header::CONTENT_TYPE,
                b.chat_content_type.clone(),
            )
            .body(Body::from_stream(stream))
            .expect("build")
    } else if b.chat_hang_ms > 0 {
        // Нестримовый ответ: заголовки (200/502) уже ушли, а тело молчит до
        // дедлайна попытки — так проверяется чтение тела под `attempt_deadline`.
        let hang_ms = b.chat_hang_ms;
        let chunks = b.chat_body.clone();
        let stream = async_stream::stream! {
            tokio::time::sleep(std::time::Duration::from_millis(hang_ms)).await;
            yield Ok::<_, std::io::Error>(bytes::Bytes::from(chunks));
        };
        Response::builder()
            .status(status)
            .header(
                axum::http::header::CONTENT_TYPE,
                b.chat_content_type.clone(),
            )
            .body(Body::from_stream(stream))
            .expect("build")
    } else {
        (
            status,
            [(
                axum::http::header::CONTENT_TYPE,
                b.chat_content_type.clone(),
            )],
            b.chat_body.clone(),
        )
            .into_response()
    };
    for (name, value) in &b.chat_headers {
        if let (Ok(name), Ok(value)) = (
            axum::http::HeaderName::from_bytes(name.as_bytes()),
            axum::http::HeaderValue::from_str(value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

fn mock_router(state: Arc<MockState>) -> Router {
    // Тип состояния указан ЯВНО: обработчики с разным числом аргументов
    // (`State` против `State` + `HeaderMap` + `Bytes`) не дают выводу типа
    // согласоваться, а `.with_state(..)` его не сужает.
    Router::<Arc<MockState>>::new()
        .route("/models", get(mock_models))
        .route("/chat/completions", post(mock_chat))
        .route("/v1/chat/completions", post(mock_chat))
        // Путь через Vercel-релей: gateway шлёт на слот релея с префиксом
        // `/api/gateway` (RELAY_PATH_PREFIX). Тест RelayDown ставит url
        // слота на этот мок — запрос обязан дойти сюда же.
        .route("/api/gateway/chat/completions", post(mock_chat))
        .route("/api/gateway/v1/chat/completions", post(mock_chat))
        .route("/api/gateway/models", get(mock_models))
        .route("/api/gateway/__ping", get(mock_ping))
        .route("/api/gateway", post(mock_chat))
        // Нативный путь проверки Gemini-ключей: сегмент начинается с буквы —
        // это литерал для axum 0.7, а не параметр. Другие тесты по нему не ходят.
        .route(
            "/v1beta/models/gemini-2.0-flash:countTokens",
            post(mock_chat),
        )
        .route(
            "/api/gateway/v1beta/models/gemini-2.0-flash:countTokens",
            post(mock_chat),
        )
        .with_state(state)
}

/// Поднять мок на свободном порту. Возвращает базовый URL и состояние.
pub(crate) async fn start_mock(behavior: MockBehavior) -> (String, Arc<MockState>) {
    let state = Arc::new(MockState::default());
    state.set(behavior);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let router = mock_router(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

/// Доказательство фактического транспорта, а не только выбранного `Route`:
/// HTTP-прокси получает absolute-form URI; отвечает он сам, не проксируя origin.
#[derive(Default)]
struct HttpProxyObserved {
    targets: Mutex<Vec<(String, String)>>,
    header_names: Mutex<Vec<Vec<String>>>,
}

async fn http_proxy_handler(
    State(observed): State<Arc<HttpProxyObserved>>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    observed
        .targets
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push((method.to_string(), uri.to_string()));
    observed
        .header_names
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(
            headers
                .keys()
                .map(|k| k.as_str().to_ascii_lowercase())
                .collect(),
        );
    let body = if uri.path().ends_with("/chat/completions") {
        r#"{"id":"via-http-proxy","choices":[{"message":{"content":"ok"}}]}"#.to_string()
    } else {
        models_body_json()
    };
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

async fn start_http_proxy() -> (SocketAddr, Arc<HttpProxyObserved>) {
    let observed = Arc::new(HttpProxyObserved::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind HTTP proxy");
    let addr = listener.local_addr().expect("proxy addr");
    let router = Router::new()
        .fallback(http_proxy_handler)
        .with_state(observed.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (addr, observed)
}

/// «Чёрная дыра»: принимает соединение и сразу закрывает его, не отвечая.
/// Возвращает базовый URL и счётчик принятых соединений — так проверяем, что
/// участник связки получает ровно одну сетевую попытку при транспортном отказе.
async fn start_black_hole() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind black hole");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = count.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), count)
}

/// Поднять мок, где первые `fail_first` вызовов чата отдают `failure`.
async fn start_mock_with(
    behavior: MockBehavior,
    failure: MockBehavior,
    fail_first: usize,
) -> (String, Arc<MockState>) {
    let state = Arc::new(MockState::default());
    state.set(behavior);
    *state.failure.lock().unwrap_or_else(|p| p.into_inner()) = failure;
    state.fail_first_calls.store(fail_first, Ordering::SeqCst);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let router = mock_router(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

/// Счётчик для уникальных имён временных каталогов.
///
/// Без него тесты, идущие параллельно (`--test-threads=4`), делили один каталог:
/// чужой `remove_dir_all` удалял каталог в середине `save`, и падало всё сразу с
/// «os error 2». Имя теперь уникально на каждый вызов.
static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn tmp_dir(tag: &str) -> std::path::PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("cr_gw_it_{tag}_{seq}"));
    let _ = std::fs::remove_dir_all(&d);
    d
}

pub(crate) fn key(id: &str, secret: &str, active: bool) -> AccountKey {
    AccountKey {
        uid: format!("uid-{id}"),
        id: id.to_string(),
        key: secret.to_string(),
        is_active: active,
        name: None,
    }
}

/// Состояние шлюза с одним провайдером, указывающим на `base_url`.
fn state_for(base_url: &str, keys: Vec<AccountKey>) -> (AppState, std::path::PathBuf) {
    // Тесты не должны спать реальный backoff: production-дефолты 16–120 с
    // превратили бы «все ключи заняты» в 40-минутный прогон. Сама формула
    // ожидания проверяется отдельно (`retry_wait`), здесь важна ротация.
    state_for_retry(
        base_url,
        keys,
        RetryConfig {
            // Две попытки: ровно столько нужно, чтобы проверить ротацию ключей
            // (первый отказал — второй принял). Бюджет 20 из production здесь не
            // нужен: он превратил бы каждый тест «все ключи заняты» в минуты сна.
            max_attempts: 2,
            base_delay_ms: 1,
            max_delay_ms: 5,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    )
}

/// То же состояние, но с явно заданной политикой ретраев — для тестов,
/// которые проверяют сам бюджет/паузы, а не ротацию ключей.
fn state_for_retry(
    base_url: &str,
    keys: Vec<AccountKey>,
    retry: RetryConfig,
) -> (AppState, std::path::PathBuf) {
    let dir = tmp_dir(&format!(
        "s{}_{}",
        keys.len(),
        keys.iter()
            .map(|k| k.id.as_str())
            .collect::<Vec<_>>()
            .join("")
    ));
    let mut cfg = GatewayConfig::default();
    cfg.retry = retry;
    cfg.providers.push(ProviderConfig {
        id: "mock".into(),
        name: "Mock".into(),
        base_url: base_url.to_string(),
        is_enabled: true,
        relay_id: None,
        keys,
        // Модели уже «обнаружены»: без них провайдер не маршрутизируем, а цель
        // этих тестов — не опрос моделей, а прокси и ротация. Allowlist — «юзер
        // отметил всё»: иначе чат-каталог честно пуст (v5, 11.11.2026).
        models: vec![
            DiscoveredModel {
                id: "m1".into(),
                ..Default::default()
            },
            DiscoveredModel {
                id: "m2".into(),
                ..Default::default()
            },
        ],
        visible_models: vec!["m1".into(), "m2".into()],
        ..Default::default()
    });
    std::fs::create_dir_all(&dir).expect("mkdir");
    cloud_routers_core::save_config(&dir, &cfg).expect("save config");
    (AppState::new(&dir).expect("state"), dir)
}

/// Публичный провайдер без ключей (`auth = none`): запрос обязан уйти без
/// Authorization — OVH AI Endpoints отвечает 403 на любой заголовок.
fn state_keyless(base_url: &str) -> (AppState, std::path::PathBuf) {
    let (state, dir) = state_for_retry(
        base_url,
        Vec::new(),
        RetryConfig {
            max_attempts: 1,
            base_delay_ms: 1,
            max_delay_ms: 5,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );
    state
        .update_config(|c| {
            let p = c
                .provider_mut("mock")
                .ok_or_else(|| "mock пропал".to_string())?;
            p.auth = cloud_routers_core::protocol::ProviderAuth::None;
            Ok(())
        })
        .expect("auth none");
    (state, dir)
}

pub(crate) async fn post_chat(state: AppState, body: serde_json::Value) -> Response {
    // Тесты зовут обработчик напрямую, минуя роутер и его middleware:
    // повторяем ту же пару «гейт + счётчик до конца тела», что `drain_gate`.
    let Some(guard) = state.try_begin_proxy_request() else {
        return proxy::draining_response();
    };
    let response = proxy::chat_completions(
        axum::extract::State(state),
        HeaderMap::new(),
        axum::body::Bytes::from(serde_json::to_vec(&body).expect("serialize")),
    )
    .await;
    proxy::attach_inflight(response, guard)
}

pub(crate) async fn body_string(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    String::from_utf8_lossy(&bytes).to_string()
}

// ──────────────────────────── проксирование ────────────────────────────

#[tokio::test]
async fn oauth_transient_5xx_is_retried_on_sole_path() {
    // Дефект (внешний разбор 09.12.2026): для OAuth/keyless стоял безусловный
    // `if attempts_used > 0 { break; }`, поэтому даже 503 обрывал запрос после
    // первой попытки — на одиночном пути тоже. Ротации ключей у такого
    // провайдера нет, но transient-отказ лечится повтором того же credential.
    // keyless и OAuth идут одним и тем же путём «фиксированный credential».
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(
            503,
            r#"{"error":{"message":"temporarily unavailable","type":"server_error"}}"#,
        ),
        1,
    )
    .await;
    let (state, dir) = state_keyless(&base);
    state
        .update_config(|cfg| {
            cfg.retry.max_attempts = 3;
            Ok(())
        })
        .expect("retry config");

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "503 вылечен повтором");
    assert_eq!(
        mock.chat_count(),
        2,
        "после transient-отказа сделана вторая попытка тем же credential"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn keyless_provider_request_goes_without_authorization() {
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"choices":[{"message":{"content":"ok"}}]}"#.to_vec(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_keyless(&base);

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(mock.chat_count(), 1, "публичный провайдер обслужил запрос");
    assert_eq!(
        mock.auths(),
        vec![String::new()],
        "Authorization не должен уходить публичному апстриму"
    );
    assert!(
        !mock.header_names()[0].iter().any(|h| h == "authorization"),
        "заголовка authorization в запросе быть не должно: {:?}",
        mock.header_names()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn json_passthrough_preserves_status_and_body() {
    // Содержимое ответа на русском: байтовый литерал `br#"…"#` допускает только
    // ASCII, поэтому UTF-8 собирается явно. Заодно проверяем, что шлюз не ломает
    // многобайтные ответы — реальные апстримы отдают такой текст постоянно.
    let reply = r#"{"id":"chatcmpl-1","choices":[{"message":{"content":"привет из апстрима"}}]}"#;
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: reply.as_bytes().to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[{"role":"user","content":"привет"}],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let text = body_string(r).await;
    assert!(text.contains("chatcmpl-1"), "{text}");
    assert!(
        text.contains("привет из апстрима"),
        "многобайтный ответ обязан дойти без искажений: {text}"
    );
    assert_eq!(mock.chat_count(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn proxy_client_executes_chat_models_ping_and_model_check() {
    // Живой регрессия proxy1 (10.12.2026): build_reqwest создавал клиент с
    // прокси, но возвращал только Request. Chat/models/ping исполняли его
    // общим state.http() и уходили напрямую. Успешный origin-ответ это скрывал.
    let (origin_url, origin) = start_mock(ok_chat_behavior()).await;
    let (proxy_addr, observed) = start_http_proxy().await;
    let (state, dir) = state_for(&origin_url, vec![key("k1", "sk-1", true)]);
    state
        .update_config(|cfg| {
            cfg.relays.push(RelaySlot {
                id: "http-observer".into(),
                kind: cloud_routers_core::config::RELAY_KIND_PROXY.into(),
                proxy_type: Some(cloud_routers_core::config::PROXY_TYPE_HTTP.into()),
                host: Some(proxy_addr.ip().to_string()),
                port: Some(proxy_addr.port()),
                ..Default::default()
            });
            let provider = cfg.provider_mut("mock").expect("mock provider");
            provider.relay_id = Some("http-observer".into());
            Ok(())
        })
        .expect("bind HTTP proxy");

    let response = post_chat(
        state.clone(),
        serde_json::json!({
            "model": "mock/m1",
            "messages": [{"role": "user", "content": "ping"}],
            "stream": false
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let chat_body = body_string(response).await;

    let cfg = state.config();
    let provider = cfg.provider("mock").expect("mock provider").clone();
    let models = proxy::fetch_provider_models(&state, &provider, &cfg)
        .await
        .expect("models through proxy");
    assert_eq!(models.len(), 2);
    let ping = proxy::ping_provider(&state, &provider, &cfg)
        .await
        .expect("ping through proxy");
    assert!(ping.via_relay);
    let checks = crate::model_check::check_models(&state, &provider, &cfg, &["m1".into()])
        .await
        .expect("model check through proxy");
    assert_eq!(checks.len(), 1);

    assert!(chat_body.contains("via-http-proxy"));
    let requests = observed
        .targets
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert_eq!(requests.len(), 4, "каждый путь обязан пройти через proxy");
    for (method, uri) in &requests {
        assert!(
            uri.starts_with(&origin_url),
            "HTTP proxy должен получить absolute-form URI origin: {method} {uri}"
        );
    }
    assert_eq!(origin.chat_count(), 0, "chat не должен уйти напрямую");
    assert_eq!(origin.models_calls.load(Ordering::SeqCst), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_id_is_rewritten_to_upstream_model_id() {
    // Клиент (IDE) присылает "mock/m1"; провайдер знает модель только как "m1".
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: b"{}".to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        mock.models(),
        vec!["m1".to_string()],
        "апстрим должен получить настоящий id модели, а не combo_id"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn extra_body_fields_are_forwarded_untouched() {
    // Инструменты, temperature, max_tokens и неизвестные поля должны дойти до
    // апстрима как есть: прокси не «переводит протоколы», он меняет только
    // поле model.
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: b"{}".to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(
        state,
        serde_json::json!({
            "model": "mock/m2",
            "messages": [{"role":"user","content":"x"}],
            "temperature": 0.42,
            "max_tokens": 256,
            "tools": [{"type":"function","function":{"name":"f"}}],
            "tool_choice": "auto",
            "stream_options": {"include_usage": true},
            "some_future_field": {"a": 1}
        }),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(mock.models(), vec!["m2".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn client_secrets_are_not_forwarded_to_upstream() {
    // Локальный токен IDE и cookie браузера не должны уйти провайдеру.
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: b"{}".to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        axum::http::HeaderValue::from_static("Bearer ide-local-token"),
    );
    headers.insert(
        "x-api-key",
        axum::http::HeaderValue::from_static("ide-secret"),
    );
    headers.insert(
        axum::http::header::COOKIE,
        axum::http::HeaderValue::from_static("s=abc"),
    );
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );

    let body =
        serde_json::to_vec(&serde_json::json!({"model":"mock/m1","messages":[]})).expect("ser");
    let r = proxy::chat_completions(
        axum::extract::State(state),
        headers,
        axum::body::Bytes::from(body),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);

    let names = mock.header_names();
    let sent = &names[0];
    assert!(
        !sent.contains(&"cookie".to_string()),
        "cookie ушёл апстриму: {:?}",
        sent
    );
    assert!(
        !sent.contains(&"x-api-key".to_string()),
        "x-api-key ушёл апстриму: {:?}",
        sent
    );
    assert!(
        sent.contains(&"authorization".to_string()),
        "наш Authorization должен уйти"
    );
    assert_eq!(
        mock.auths()[0],
        "Bearer sk-1",
        "токен IDE не должен заменять ключ провайдера"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ──────────────────────────── ротация ключей ────────────────────────────

#[tokio::test]
async fn rate_limit_on_first_key_transparently_retries_with_second() {
    // Главный сценарий лазейного фейловера: 429 на ключе №1, успех на ключе
    // №2. Клиент (IDE) не должен увидеть 429.
    //
    // Ровно ПЕРВЫЙ вызов получает 429, дальше — успех. Детерминированно:
    // round-robin отдаёт k1 первым, значит 429 получает именно k1.
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(
            429,
            r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#,
        ),
        1,
    )
    .await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "клиент не должен видеть 429 провайдера"
    );
    let text = body_string(r).await;
    assert!(text.contains("\"ok\":true"), "{text}");
    assert_eq!(mock.chat_count(), 2, "ожидались две попытки");

    // Ключи действительно разные — ротация отработала, а не повтор того же.
    let auths = mock.auths();
    assert_eq!(auths[0], "Bearer sk-1");
    assert_eq!(auths[1], "Bearer sk-2");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unauthorized_key_is_deactivated_persisted_and_next_request_skips_it() {
    // 401 — не временная проблема: ключ выключается НА ДИСКЕ, чтобы после
    // перезапуска шлюза он не вернулся в ротацию.
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 401,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"error":{"message":"invalid api key","type":"authentication_error"}}"#
            .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[]}),
    )
    .await;
    // Оба ключа вернут 401 → клиент увидит ошибку апстрима.
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(mock.chat_count(), 2, "оба ключа должны были попробоваться");

    // Оба ключа выключены в конфиге на диске.
    let on_disk = cloud_routers_core::load_config(&dir);
    let keys: Vec<(String, bool)> = on_disk.providers[0]
        .keys
        .iter()
        .map(|k| (k.id.clone(), k.is_active))
        .collect();
    assert_eq!(
        keys,
        vec![("k1".to_string(), false), ("k2".to_string(), false)],
        "{:?}",
        keys
    );

    // Следующий запрос не тратит время на мёртвые ключи.
    let calls_before = mock.chat_count();
    let r2 = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    assert_eq!(
        r2.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "без живых ключей честный 503"
    );
    assert_eq!(
        mock.chat_count(),
        calls_before,
        "выключенные ключи не должны опрашиваться"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn single_401_key_fails_over_to_healthy_key() {
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(
            401,
            r#"{"error":{"message":"invalid api key","type":"authentication_error"}}"#,
        ),
        1,
    )
    .await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-bad", true), key("k2", "sk-good", true)],
    );

    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    assert_eq!(r.status(), StatusCode::OK);
    let auths = mock.auths();
    assert_eq!(auths[0], "Bearer sk-bad");
    assert_eq!(auths[1], "Bearer sk-good");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn client_error_is_not_retried_with_another_key() {
    // 400 — ошибка ЗАПРОСА, а не ключа. Повтор с другим ключом дал бы тот же
    // 400 и только задержал ответ.
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 400,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"error":{"message":"bad request","type":"invalid_request_error"}}"#
            .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(mock.chat_count(), 1, "400 не должен ретраиться");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unsupported_parameters_are_stripped_and_retried_with_same_key() {
    // 400 с перечнем неподдерживаемых полей — конфликт совместимости, а не
    // вина ключа: шлюз снимает названные thinking-поля и повторяет тем же k1.
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(
            400,
            r#"{"error":{"code":null,"message":"Validation: Unsupported parameter(s): `enable_thinking`, `reasoning`","param":null,"type":"invalid_request_error"}}"#,
        ),
        1,
    )
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(
        state,
        serde_json::json!({
            "model": "mock/m1",
            "messages": [{"role":"user","content":"x"}],
            "stream": false,
            "enable_thinking": false,
            "reasoning": {"enabled": false},
            "reasoning_effort": "none",
            "thinking": {"type": "disabled"}
        }),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(mock.chat_count(), 2, "после 400 должен быть один повтор");
    assert_eq!(
        mock.auths(),
        vec!["Bearer sk-1".to_string(), "Bearer sk-1".to_string()],
        "повтор идёт тем же ключом: 400 не вина ключа"
    );
    let bodies = mock.chat_bodies();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].get("enable_thinking").is_some());
    assert!(bodies[0].get("reasoning").is_some());
    assert!(
        bodies[1].get("enable_thinking").is_none(),
        "повтор без enable_thinking"
    );
    assert!(bodies[1].get("reasoning").is_none(), "повтор без reasoning");
    // Не названные провайдером поля и остальной запрос на месте.
    assert!(bodies[1].get("thinking").is_some());
    assert!(bodies[1].get("reasoning_effort").is_some());
    assert_eq!(bodies[1]["messages"][0]["content"], "x");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn upstream_error_body_is_reported_with_provider_and_key() {
    // Пользователь должен видеть, ЧЕЙ ключ отказал — иначе диагностика
    // превращается в угадывание.
    let (base, _mock) = start_mock(MockBehavior {
        chat_status: 500,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"error":{"message":"upstream exploded","type":"api_error"}}"#.to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let text = body_string(r).await;
    assert!(
        text.contains("mock"),
        "должен быть назван провайдер: {text}"
    );
    assert!(text.contains("k1"), "должен быть назван ключ: {text}");
    assert!(
        text.contains("upstream exploded"),
        "исходный текст провайдера должен сохраниться: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unknown_model_returns_404_without_touching_network() {
    let (base, mock) = start_mock(MockBehavior {
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/не-существует","messages":[]}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(mock.chat_count(), 0, "апстрим не должен дёргаться");
    let text = body_string(r).await;
    assert!(
        text.contains("mock/m1"),
        "в ошибке полезен список доступных: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ──────────────────────── пользовательские связки ────────────────────────

/// Состояние с двумя провайдерами (a, b — каждый на своём моке) и пользовательской
/// связкой `fast` из участников `a/m1` → `b/m1` (если `second` не задан — только `a/m1`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn state_combo(
    a_base: &str,
    a_keys: Vec<AccountKey>,
    b_base: Option<&str>,
    b_keys: Vec<AccountKey>,
    a_key_ids: Option<Vec<String>>,
    b_key_ids: Option<Vec<String>>,
) -> (AppState, std::path::PathBuf) {
    state_combo_with_attempts(a_base, a_keys, b_base, b_keys, a_key_ids, b_key_ids, 1)
}

/// То же, но с явным `max_attempts` — для тестов повторов на одном участнике.
#[allow(clippy::too_many_arguments)]
pub(crate) fn state_combo_with_attempts(
    a_base: &str,
    a_keys: Vec<AccountKey>,
    b_base: Option<&str>,
    b_keys: Vec<AccountKey>,
    a_key_ids: Option<Vec<String>>,
    b_key_ids: Option<Vec<String>>,
    max_attempts: u32,
) -> (AppState, std::path::PathBuf) {
    let dir = tmp_dir("combo");
    let mut cfg = GatewayConfig::default();
    cfg.retry = cloud_routers_core::config::RetryConfig {
        // По умолчанию одна попытка на участника: тесты связки проверяют
        // переход к следующему участнику, а не повторы на том же ключе.
        max_attempts,
        base_delay_ms: 1,
        max_delay_ms: 5,
        jitter_percent: 0,
        probe_hard_cap_secs: 5,
        ..Default::default()
    };
    let mut members = vec![ComboMember {
        provider_id: "a".into(),
        model_id: "m1".into(),
        key_ids: a_key_ids,
    }];
    cfg.providers.push(ProviderConfig {
        id: "a".into(),
        name: "A".into(),
        base_url: a_base.to_string(),
        is_enabled: true,
        relay_id: None,
        keys: a_keys,
        models: vec![DiscoveredModel {
            id: "m1".into(),
            ..Default::default()
        }],
        visible_models: vec!["m1".into()],
        ..Default::default()
    });
    if let Some(b_base) = b_base {
        members.push(ComboMember {
            provider_id: "b".into(),
            model_id: "m1".into(),
            key_ids: b_key_ids,
        });
        cfg.providers.push(ProviderConfig {
            id: "b".into(),
            name: "B".into(),
            base_url: b_base.to_string(),
            is_enabled: true,
            relay_id: None,
            keys: b_keys,
            models: vec![DiscoveredModel {
                id: "m1".into(),
                ..Default::default()
            }],
            visible_models: vec!["m1".into()],
            ..Default::default()
        });
    }
    cfg.combos.push(ComboConfig {
        name: "fast".into(),
        members,
        retry: None,
    });
    std::fs::create_dir_all(&dir).expect("mkdir");
    cloud_routers_core::save_config(&dir, &cfg).expect("save config");
    (AppState::new(&dir).expect("state"), dir)
}

/// Связка `fast` из `a/m1` → `b/m1` с явным `supports_images` в каталоге
/// моделей (`None` — каталог о модальности молчал). Для тестов мгновенного
/// пропуска текстовых моделей на запросах с картинками.
fn state_combo_with_supports(
    a_base: &str,
    a_supports_images: Option<bool>,
    b_base: Option<&str>,
    b_supports_images: Option<bool>,
) -> (AppState, std::path::PathBuf) {
    let dir = tmp_dir("combo-img");
    let mut cfg = GatewayConfig::default();
    cfg.retry = cloud_routers_core::config::RetryConfig {
        max_attempts: 1,
        base_delay_ms: 1,
        max_delay_ms: 5,
        jitter_percent: 0,
        probe_hard_cap_secs: 5,
        ..Default::default()
    };
    let mut members = vec![ComboMember {
        provider_id: "a".into(),
        model_id: "m1".into(),
        key_ids: None,
    }];
    cfg.providers.push(ProviderConfig {
        id: "a".into(),
        name: "A".into(),
        base_url: a_base.to_string(),
        is_enabled: true,
        relay_id: None,
        keys: vec![key("ka1", "sk-a1", true)],
        models: vec![DiscoveredModel {
            id: "m1".into(),
            supports_images: a_supports_images,
            ..Default::default()
        }],
        visible_models: vec!["m1".into()],
        ..Default::default()
    });
    if let Some(b_base) = b_base {
        members.push(ComboMember {
            provider_id: "b".into(),
            model_id: "m1".into(),
            key_ids: None,
        });
        cfg.providers.push(ProviderConfig {
            id: "b".into(),
            name: "B".into(),
            base_url: b_base.to_string(),
            is_enabled: true,
            relay_id: None,
            keys: vec![key("kb1", "sk-b1", true)],
            models: vec![DiscoveredModel {
                id: "m1".into(),
                supports_images: b_supports_images,
                ..Default::default()
            }],
            visible_models: vec!["m1".into()],
            ..Default::default()
        });
    }
    cfg.combos.push(ComboConfig {
        name: "fast".into(),
        members,
        retry: None,
    });
    std::fs::create_dir_all(&dir).expect("mkdir");
    cloud_routers_core::save_config(&dir, &cfg).expect("save config");
    (AppState::new(&dir).expect("state"), dir)
}

#[tokio::test]
async fn user_combo_routes_to_first_member_and_rewrites_model_id() {
    // Счастливый путь: запрос `model=fast` уходит первому участнику, и апстрим
    // получает НАСТОЯЩИЙ id модели (m1), а не имя связки.
    let (base_a, mock_a) = start_mock(ok_chat_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let r = post_chat(state, serde_json::json!({"model":"fast","messages":[]})).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        mock_a.models(),
        vec!["m1".to_string()],
        "апстрим получает настоящий id"
    );
    assert_eq!(mock_a.auths(), vec!["Bearer sk-a1"]);
    assert_eq!(
        mock_b.chat_count(),
        0,
        "второй участник не должен опрашиваться при живом первом"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn user_combo_falls_over_to_second_member_when_first_exhausts_keys() {
    // Главный сценарий связки: первый участник отвечает ошибкой апстрима на все
    // свои ключи — запрос уходит второму, клиент видит успех.
    let (base_a, mock_a) = start_mock(MockBehavior::error(
        500,
        r#"{"error":{"message":"upstream exploded","type":"api_error"}}"#,
    ))
    .await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let r = post_chat(state, serde_json::json!({"model":"fast","messages":[]})).await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "fallback обязан быть прозрачным для клиента"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\":true"),
        "ответ пришёл со второго участника: {text}"
    );
    assert_eq!(
        mock_a.chat_count(),
        1,
        "первый участник опрошен один раз (один ключ)"
    );
    assert_eq!(mock_b.chat_count(), 1, "второй участник принял запрос");
    assert_eq!(mock_b.models(), vec!["m1".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn user_combo_stream_fails_over_instead_of_keepalive_on_cooling_member() {
    // Живой инцидент (02.12.2026): все ключи первого участника в кулдауне,
    // запрос `stream:true`. До фикса шлюз отдавал 200 keep-alive и засыпал на
    // первом участнике — клиент ждал весь бюджет, а второй участник не получал
    // запрос вообще. В связке с живым следующим участником спать на текущем
    // нельзя: исчерпание возвращается связке сразу, failover — мгновенный.
    let (base_a, mock_a) = start_mock(ok_sse_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    state.rotation().mark_failure(
        "a",
        "ka1",
        cloud_routers_core::keys::FailureKind::KeyRateLimit,
        None,
    );

    let started = std::time::Instant::now();
    let r = post_chat(
        state,
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    let elapsed = started.elapsed();

    assert_eq!(r.status(), StatusCode::OK);
    let ct = r
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.contains("text/event-stream"), "тип ответа: {ct}");
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\""),
        "клиент получил поток второго участника: {text}"
    );
    assert!(
        !text.contains(": gateway retry"),
        "keep-alive на первом участнике при живом втором — дефект: {text}"
    );
    assert_eq!(
        mock_a.chat_count(),
        0,
        "в спящий ключ первого участника запросов нет"
    );
    assert_eq!(mock_b.chat_count(), 1, "второй участник принял запрос");
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "переход обязан быть мгновенным, а не через backoff: {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn member_413_does_not_quarantine_provider_for_small_requests() {
    // Дефект (внешний разбор 09.12.2026): `413 payload_too_large` — свойство
    // размера запроса, а не поломка участника. Шлюз ставил карантин участнику,
    // и один большой контекст выключал провайдера и для коротких вопросов.
    // Теперь 413 в связке — пропуск без памяти: следующий участник получает
    // запрос, а провайдер остаётся доступным для обычных запросов.
    let (base_a, mock_a) = start_mock(MockBehavior {
        chat_status: 413,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"error":{"message":"payload too large","code":"payload_too_large"}}"#
            .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    // Первый запрос — заведомо большой: `413` запоминает порог размера, и
    // повторять его на том же объёме бессмысленно.
    let big = "x".repeat(4000);
    let r = post_chat(
        state.clone(),
        serde_json::json!({
            "model":"fast",
            "messages":[{"role":"user","content": big}],
            "stream":true
        }),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "ответ дал второй участник");
    let text = body_string(r).await;
    assert!(text.contains("\"ok\""), "{text}");
    assert!(
        state.member_health().cooling("a", "m1").is_none(),
        "413 не должен выключать участника"
    );

    // Второй, короткий запрос снова идёт к первому участнику: карантина нет,
    // а запомненный порог размера короткий запрос не задевает.
    let r = post_chat(
        state,
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(
        mock_a.chat_count(),
        2,
        "первый участник не пропускается: карантина после 413 нет"
    );
    assert_eq!(mock_b.chat_count(), 2, "второй участник принял оба запроса");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_member_400_is_client_fault_without_member_quarantine() {
    // Дефект (разбор спеца §6.3, 09.12.2026): `400` — вина клиента, но середина
    // связки карантинила участника (`MemberFailure::BadRequest`), а хвост — нет.
    // Один битый промпт выключал провайдера и для остальных чатов. Теперь 400 в
    // связке — пропуск без памяти (как у `413`): следующий участник получает
    // запрос, а первый остаётся доступным.
    let (base_a, mock_a) = start_mock(MockBehavior {
        chat_status: 400,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"error":{"message":"bad request","code":"invalid_request_error"}}"#
            .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({
            "model":"fast",
            "messages":[{"role":"user","content":"hi"}],
            "stream":true
        }),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "ответ дал второй участник");
    let text = body_string(r).await;
    assert!(text.contains("\"ok\""), "{text}");
    assert!(
        state.member_health().cooling("a", "m1").is_none(),
        "400 — вина клиента, участник не выключается"
    );

    // Второй запрос снова идёт к первому участнику: карантина после 400 нет.
    let r = post_chat(
        state,
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(mock_a.chat_count(), 2, "первый участник не пропускается");
    assert_eq!(mock_b.chat_count(), 2, "второй участник принял оба запроса");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_member_transient_fails_over_after_single_attempt() {
    // ТЗ спеца 09.12.2026 (баг 1): внутри связки участник НЕ повторяется.
    // Раньше `502`/пустой `200`/тихий `HardCap` растили серию transient
    // (`streak < 2`), ключ не кулдаунился, и цикл снова бил в ту же сломанную
    // пару `(провайдер, ключ, модель)` — один зависший участник съедал до 75%
    // бюджета связки. Инвариант PRP §1: «внутри связки не спим, не повторяем,
    // не держим клиента — участник честно сообщает свой класс отказа».
    let (base_a, mock_a) = start_mock(MockBehavior::error(
        502,
        r#"{"error":{"message":"bad gateway","type":"api_error"}}"#,
    ))
    .await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        // 20 попыток как в production: без правки первый участник получил бы
        // до 20 ударов подряд.
        20,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "ответ дал второй участник");
    let text = body_string(r).await;
    assert!(text.contains("\"ok\""), "{text}");
    assert_eq!(
        mock_a.chat_count(),
        1,
        "ровно одна попытка: в связке transient не повторяется"
    );
    assert_eq!(mock_b.chat_count(), 1, "переход ко второму участнику");
    let cooling = state
        .member_health()
        .cooling("a", "m1")
        .expect("transient — отказ участника, карантин обязан быть");
    assert_eq!(
        cooling.class,
        cloud_routers_core::member_health::MemberFailure::ProviderTransient
    );

    // Контроль: одиночный путь тот же `502` по-прежнему повторяет.
    let (base_s, mock_s) = start_mock(MockBehavior::error(
        502,
        r#"{"error":{"message":"bad gateway","type":"api_error"}}"#,
    ))
    .await;
    let (state_s, dir_s) = state_for_retry(
        &base_s,
        vec![key("k1", "sk-1", true)],
        RetryConfig {
            max_attempts: 3,
            base_delay_ms: 1,
            max_delay_ms: 5,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );
    let r = post_chat(
        state_s,
        serde_json::json!({"model":"mock/m1","messages":[]}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    assert!(
        mock_s.chat_count() > 1,
        "одиночный путь повторяет transient: {}",
        mock_s.chat_count()
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir_s);
}

#[tokio::test]
async fn combo_member_transport_error_fails_over_after_single_attempt() {
    // ТЗ спеца 09.12.2026 (баг 1, первый пункт списка): транспортная ошибка
    // («не удалось связаться», обрыв соединения) — тот же `ProviderTransient`.
    // Раньше в связке она делала `continue` и цикл бил в тот же мёртвый адрес
    // до `max_attempts`, а участник уходил без класса отказа (Neutral, без
    // карантина). Теперь — класс отказа сразу и переход ко второму участнику.
    //
    // Провайдер `a` смотрит в «чёрную дыру»: соединение принимается и сразу
    // закрывается, ответа нет — это транспортный отказ. Счётчик принятых
    // соединений и есть число сетевых попыток участника.
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (base_a, attempts_a) = start_black_hole().await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        20,
    );

    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(r.status(), StatusCode::OK, "ответ дал второй участник");
    let text = body_string(r).await;
    assert!(text.contains("\"ok\""), "{text}");
    assert_eq!(mock_b.chat_count(), 1, "переход ко второму участнику");
    assert_eq!(
        attempts_a.load(Ordering::SeqCst),
        1,
        "ровно одна сетевая попытка: в связке транспортный отказ не повторяется"
    );
    let cooling = state
        .member_health()
        .cooling("a", "m1")
        .expect("транспортный отказ — отказ участника, карантин обязан быть");
    assert_eq!(
        cooling.class,
        cloud_routers_core::member_health::MemberFailure::ProviderTransient
    );
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "в связке транспортный отказ не пережидается повторами: {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_member_busy_frame_fails_over_after_single_attempt() {
    // ТЗ спеца 09.12.2026 (баг 1): `upstream_busy` внутри `200 SSE` — тот же
    // `ProviderTransient`. На одиночном пути его правильно пережидают паузой и
    // повторяют тем же ключом (ТЗ 08.12.2026), но в связке это второй удар в
    // ту же сломанную пару: участник обязан отдать класс отказа сразу.
    let (base_a, mock_a) = start_mock(busy_sse_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        20,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "ответ дал второй участник");
    let text = body_string(r).await;
    assert!(text.contains("\"ok\""), "{text}");
    assert_eq!(
        mock_a.chat_count(),
        1,
        "ровно одна попытка: busy-кадр в связке не повторяется"
    );
    assert_eq!(mock_b.chat_count(), 1, "переход ко второму участнику");
    let cooling = state
        .member_health()
        .cooling("a", "m1")
        .expect("transient-кадр — отказ участника, карантин обязан быть");
    assert_eq!(
        cooling.class,
        cloud_routers_core::member_health::MemberFailure::ProviderTransient
    );
    // Контроль: одиночный путь тот же busy-кадр по-прежнему повторяет тем же
    // ключом (поведение ТЗ 08.12.2026 не сломано).
    let (base_s, mock_s) = start_mock_with(ok_sse_behavior(), busy_sse_behavior(), 1).await;
    let (state_s, dir_s) = state_for(
        &base_s,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );
    let r = post_chat(
        state_s,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "после повтора ответ прошёл");
    assert_eq!(
        mock_s.chat_count(),
        2,
        "одиночный путь повторил тем же ключом"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir_s);
}

#[tokio::test]
async fn combo_bad_request_has_same_class_on_every_position() {
    // ТЗ спеца (Q2): `400` — свойство ЗАПРОСА, а не позиции. Хвост связки
    // обязан вести себя как середина: `MemberUnavailable` с нейтральным
    // вердиктом (карантина нет), а клиент получает то же тело хвостового
    // участника через `last`.
    let (base_a, _mock_a) = start_mock(MockBehavior::error(
        502,
        r#"{"error":{"message":"bad gateway","type":"api_error"}}"#,
    ))
    .await;
    let (base_b, mock_b) = start_mock(MockBehavior {
        chat_status: 400,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"error":{"message":"bad request","code":"invalid_request_error"}}"#
            .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({
            "model":"fast",
            "messages":[{"role":"user","content":"hi"}],
            "stream":true
        }),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::BAD_REQUEST,
        "хвост отдаёт клиенту свой реальный 400"
    );
    let text = body_string(r).await;
    assert!(text.contains("bad request"), "тело хвоста: {text}");
    assert_eq!(mock_b.chat_count(), 1, "хвост спросили ровно один раз");
    assert!(
        state.member_health().cooling("b", "m1").is_none(),
        "400 — вина клиента: хвост связки в карантин не уходит"
    );
    assert!(
        state.member_health().cooling("a", "m1").is_some(),
        "transient первого участника — его отказ, карантин есть"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_tail_413_remembers_size_limit() {
    // ТЗ спеца (Q4): порог размера запоминается у ЛЮБОЙ позиции связки.
    // Раньше `note_rejected_above` вызывался только внутри позиционной ветки
    // середины, а `413` хвоста уходил в `settled`: хвостовой участник заново
    // получал тот же `413` по сети на каждый большой запрос.
    let (base_a, _mock_a) = start_mock(MockBehavior::error(
        502,
        r#"{"error":{"message":"bad gateway","type":"api_error"}}"#,
    ))
    .await;
    let (base_b, mock_b) = start_mock(MockBehavior::error(
        413,
        r#"{"error":{"message":"payload too large"}}"#,
    ))
    .await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({
            "model":"fast",
            "messages":[{"role":"user","content":"hi"}],
            "stream":true
        }),
    )
    .await;
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let _ = body_string(r).await;
    assert_eq!(mock_b.chat_count(), 1);
    assert!(
        state.member_health().rejected_above("b", "m1").is_some(),
        "порог размера обязан помниться и на хвосте связки"
    );
    assert!(
        state.member_health().cooling("b", "m1").is_none(),
        "413 — свойство размера запроса, карантина нет"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_rejected_above_skips_member_only_when_another_one_remains() {
    // ТЗ спеца (Q3+Q7): пропуск по размеру переехал в `route_user_combo` и
    // работает только если дальше есть хотя бы один потенциально пригодный
    // участник. Участник, оставшийся единственным, обязан честно сходить в
    // апстрим (лимит мог вырасти) и отдать реальный `413` — синтетики
    // «переходим к следующему» на хвосте быть не должно.
    let (base_a, mock_a) = start_mock(MockBehavior::error(
        413,
        r#"{"error":{"message":"payload too large"}}"#,
    ))
    .await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    let big = serde_json::json!({
        "model":"fast",
        "messages":[{"role":"user","content":"hi"}],
        "stream":true
    });

    // 1) Первый запрос: `a` отвечает `413`, связка идёт к `b`, порог запомнен.
    let r = post_chat(state.clone(), big.clone()).await;
    assert_eq!(r.status(), StatusCode::OK, "поток дал второй участник");
    let _ = body_string(r).await;
    assert_eq!(mock_a.chat_count(), 1);
    assert!(
        state.member_health().rejected_above("a", "m1").is_some(),
        "порог размера запомнен"
    );

    // 2) Тот же размер, `b` пригоден → `a` пропускается БЕЗ сетевой попытки.
    let r = post_chat(state.clone(), big.clone()).await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(
        mock_a.chat_count(),
        1,
        "пропуск по размеру: второй раз в `a` не ходим"
    );
    assert_eq!(mock_b.chat_count(), 2);

    // 3) `b` выключен — `a` остался единственным: пропуска нет.
    state
        .update_config(|cfg| {
            cfg.provider_mut("b").expect("b есть").is_enabled = false;
            Ok(())
        })
        .expect("disable b");
    let r = post_chat(state.clone(), big).await;
    assert_eq!(
        r.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "единственный оставшийся участник отдаёт честный 413, а не синтетику"
    );
    let _ = body_string(r).await;
    assert_eq!(
        mock_a.chat_count(),
        2,
        "единственный оставшийся участник обязан сходить в апстрим"
    );
    assert!(
        state.member_health().cooling("a", "m1").is_none(),
        "413 — не отказ участника"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_tail_cdn_blocked_member_is_quarantined_like_middle() {
    // ТЗ спеца (Q1): `CdnBlocked` — отказ УЧАСТНИКА в любой позиции. Раньше
    // середина получала `exhausted_by(ProviderTransient)` (карантин), а хвост —
    // `exhausted` (Neutral): один и тот же заблокированный канал «наказывался»
    // только в середине и получал запросы снова и снова на каждой итерации.
    let (base_a, _mock_a) = start_mock(MockBehavior::error(
        502,
        r#"{"error":{"message":"bad gateway","type":"api_error"}}"#,
    ))
    .await;
    let (base_b, mock_b) = start_mock(MockBehavior {
        chat_status: 403,
        chat_content_type: "text/html".into(),
        chat_body: concat!(
            "<!DOCTYPE html><html><head><title>Attention Required! | Cloudflare",
            "</title></head><body><h1>error code: 1010</h1></body></html>"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_ne!(r.status(), StatusCode::OK, "CDN-блок — не успех");
    let _ = body_string(r).await;
    assert_eq!(
        mock_b.chat_count(),
        1,
        "в CDN-заблокированный канал ходим один раз"
    );
    let cooling = state
        .member_health()
        .cooling("b", "m1")
        .expect("CDN-блок на хвосте — карантин участника, как в середине");
    assert_eq!(
        cooling.class,
        cloud_routers_core::member_health::MemberFailure::ProviderTransient
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_in_stream_channel_busy_and_model_unavailable_fail_over_immediately() {
    // ТЗ спеца (баг 2): ошибки внутри `200 SSE` классифицируются по смыслу, а
    // не «всё в transient»: `model_concurrency` → `ChannelBusy`,
    // `404 model not found` → `ModelUnavailable`, `KeyRateLimit` → `429`
    // (раньше любой не-ключевой класс становился `ProviderTransient`, а
    // лимит скорости отдавался как `402 Payment Required`).
    let busy_frame = MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: concat!(
            "data: {\"error\":{\"message\":\"concurrency limit reached\",",
            "\"code\":\"model_concurrency\"}}\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    };
    let (base_a, mock_a) = start_mock(busy_frame).await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        20,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "поток дал второй участник");
    let text = body_string(r).await;
    assert!(text.contains("\"ok\""), "{text}");
    assert_eq!(
        mock_a.chat_count(),
        1,
        "busy внутри потока в связке не повторяется"
    );
    assert_eq!(mock_b.chat_count(), 1);
    let cooling = state
        .member_health()
        .cooling("a", "m1")
        .expect("занятость канала — карантин участника");
    assert_eq!(
        cooling.class,
        cloud_routers_core::member_health::MemberFailure::ChannelBusy,
        "класс обязан быть ChannelBusy, а не ProviderTransient"
    );

    // «Модель недоступна» внутри потока: кадр с числовым `404`.
    let not_found = MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: concat!(
            "data: {\"error\":{\"code\":404,",
            "\"message\":\"model not found\"}}\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    };
    let (base_c, mock_c) = start_mock(not_found).await;
    let (base_d, mock_d) = start_mock(ok_sse_behavior()).await;
    let (state2, dir2) = state_combo_with_attempts(
        &base_c,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_d),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        20,
    );
    let r = post_chat(
        state2.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "поток дал второй участник");
    let _ = body_string(r).await;
    assert_eq!(
        mock_c.chat_count(),
        1,
        "модель недоступна — повтор в связке не нужен"
    );
    assert_eq!(mock_d.chat_count(), 1);
    let cooling = state2
        .member_health()
        .cooling("a", "m1")
        .expect("модель недоступна — карантин участника");
    assert_eq!(
        cooling.class,
        cloud_routers_core::member_health::MemberFailure::ModelUnavailable
    );

    // Лимит скорости внутри потока: клиенту `429`, а не `402`.
    let rate_frame = MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: concat!(
            "data: {\"error\":{\"message\":\"Rate limit exceeded\",",
            "\"type\":\"rate_limit_exceeded\",\"code\":\"rate_limit_exceeded\"}}\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    };
    let (base_e, mock_e) = start_mock(rate_frame).await;
    let (state3, dir3) = state_combo(
        &base_e,
        vec![key("ka1", "sk-a1", true)],
        None,
        Vec::new(),
        None,
        None,
    );
    let r = post_chat(
        state3.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "лимит скорости — 429, а не 402 Payment Required"
    );
    let text = body_string(r).await;
    assert!(text.contains("rate_limit"), "{text}");
    assert_eq!(mock_e.chat_count(), 1);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
    let _ = std::fs::remove_dir_all(&dir3);
}

#[tokio::test]
async fn member_with_all_keys_cooling_does_not_escalate_quarantine() {
    // Дефект (внешний разбор 09.12.2026): участник, у которого все ключи в
    // кулдауне, вообще не ходил в апстрим, но получал `ProviderTransient` →
    // карантин участника с эскалацией 15 → 45 → 135 → 300 с. Один 60-секундный
    // кулдаун ключа разгонял карантин провайдера до 5 минут без единой новой
    // ошибки. «Попытки не было» — не отказ участника: памяти не оставляем.
    let (base_a, mock_a) = start_mock(ok_sse_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    state.rotation().mark_failure(
        "a",
        "ka1",
        cloud_routers_core::keys::FailureKind::KeyRateLimit,
        None,
    );

    for attempt in 1..=3 {
        let r = post_chat(
            state.clone(),
            serde_json::json!({"model":"fast","messages":[],"stream":true}),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK, "запрос {attempt}");
        let text = body_string(r).await;
        assert!(text.contains("\"ok\""), "запрос {attempt}: {text}");
    }

    assert_eq!(mock_a.chat_count(), 0, "в спящий ключ запросов не было");
    assert_eq!(
        mock_b.chat_count(),
        3,
        "каждый запрос принял второй участник"
    );
    assert!(
        state.member_health().cooling("a", "m1").is_none(),
        "участник без единой сетевой попытки не должен уходить в карантин"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_in_stream_rate_limit_frame_fails_over_instead_of_serving() {
    // Дефект (внешний разбор 09.12.2026): провайдер отдаёт `200`, а в первом
    // кадре — ошибка `429 rate_limit_exceeded`. Шлюз отфильтровывал все классы,
    // кроме «мёртвый ключ / квота», отдавал этот поток клиенту как есть и
    // помечал ключ успешным (`mark_success_for`) — связка считала исход
    // финальным и к следующему участнику не переходила.
    //
    // Ожидание: ошибка первого кадра — это отказ УЧАСТНИКА. Ключ получает
    // кулдаун, связка идёт дальше, клиент получает настоящий поток второго
    // участника, а не «успех» с ошибкой внутри.
    let error_frame = MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: concat!(
            "data: {\"error\":{\"message\":\"Rate limit exceeded\",",
            "\"type\":\"rate_limit_exceeded\",\"code\":\"rate_limit_exceeded\"}}\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    };
    let (base_a, mock_a) = start_mock(error_frame).await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        2,
    );

    let r = post_chat(
        state,
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    let status = r.status();
    let text = body_string(r).await;

    assert!(
        mock_a.chat_count() >= 1,
        "первый участник обязан получить попытку"
    );
    assert!(
        mock_b.chat_count() >= 1,
        "ошибка в первом кадре обязана перевести связку на следующего участника: {text}"
    );
    assert_eq!(
        status,
        StatusCode::OK,
        "второй участник отдал поток: {text}"
    );
    assert!(
        text.contains("\"ok\""),
        "клиент получил поток второго участника: {text}"
    );
    assert!(
        !text.contains("Rate limit exceeded"),
        "поток с ошибкой первого участника не должен уходить клиенту как успех: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_empty_hard_cap_prefix_is_treated_as_busy_and_fails_over() {
    // Дефект (внешний разбор 09.12.2026): позиция отдала `200` и молчала до
    // потолка пробы, не прислав ни одного байта. `prefix_is_comments_only(b"")`
    // = false (пусто — это не «только комментарии»), поэтому пустой поток
    // отдавался клиенту как «думающая модель», а связка не переходила дальше.
    //
    // Ожидание: в связке пустой `HardCap` — зависание канала, а не ответ.
    let silent = MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: Vec::new(),
        chat_hang_ms: 30_000,
        models_body: models_body_json(),
        ..Default::default()
    };
    let (base_a, _mock_a) = start_mock(silent).await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        4,
    );
    state
        .update_config(|cfg| {
            cfg.retry.probe_hard_cap_secs = 1;
            cfg.retry.max_total_secs = 20;
            Ok(())
        })
        .expect("probe cap");

    let started = std::time::Instant::now();
    let r = post_chat(
        state,
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    let elapsed = started.elapsed();
    let status = r.status();
    let text = body_string(r).await;

    assert!(
        mock_b.chat_count() >= 1,
        "пустой зависший поток обязан перевести связку дальше: {text}"
    );
    assert_eq!(
        status,
        StatusCode::OK,
        "второй участник отдал поток: {text}"
    );
    assert!(
        text.contains("\"ok\""),
        "клиент получил поток второго участника: {text}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(8),
        "пустой поток не должен съедать бюджет связки: {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn user_combo_tail_member_transient_does_not_hold_client_with_keepalive() {
    // Живой инцидент 09.12.2026 («комбо виснет бесконечно»): последний участник
    // связки отвечает 5xx. Шлюз отдаёт клиенту `200 text/event-stream` с
    // комментариями `: gateway retry` и ретраит хвост до `max_attempts` раз
    // (в логе: «запрос <комбо>: пауза 15 с перед возобновлением ретраев
    // (попытка 3/20)»). Клиент видит открытый поток без контента и ждёт.
    //
    // Хвост связки — не единственный путь: переходить дальше некуда, но и
    // держать клиента keep-alive он не имеет права. Ожидаемое поведение:
    // честная ошибка (не 200) и никаких `: gateway retry`.
    let fail = MockBehavior::error(
        503,
        r#"{"error":{"message":"upstream unavailable","type":"api_error"}}"#,
    );
    let (base_a, mock_a) = start_mock(fail.clone()).await;
    let (base_b, mock_b) = start_mock(fail).await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        20,
    );
    state
        .update_config(|cfg| {
            cfg.retry.max_total_secs = 2;
            Ok(())
        })
        .expect("retry config");

    let started = std::time::Instant::now();
    let r = post_chat(
        state,
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    let elapsed = started.elapsed();
    let status = r.status();
    let text = body_string(r).await;

    assert!(
        mock_a.chat_count() >= 1,
        "первый участник обязан получить попытку"
    );
    assert!(mock_b.chat_count() >= 1, "хвост связки обязан быть опрошен");
    assert_ne!(
        status,
        StatusCode::OK,
        "хвост связки не отдаёт 200 keep-alive, а честную ошибку: {status} {text}"
    );
    assert!(
        !text.contains(": gateway retry"),
        "keep-alive на хвосте связки — дефект: {text}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "хвост обязан ответить быстро, а не через backoff: {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_expired_budget_keeps_previous_member_error() {
    // Дефект (внешний разбор 09.12.2026): когда бюджет связки исчерпан,
    // следующий участник всё равно вызывался, выходил из цикла без попыток
    // (`last = None`) и возвращал ВЫДУМАННУЮ ошибку «не осталось ключей»
    // (`insufficient_quota`), которая перетирала реальную ошибку предыдущей
    // позиции. Клиент должен видеть настоящий отказ, а не синтетику.
    let mut fail = MockBehavior::error(
        503,
        r#"{"error":{"message":"upstream exploded","type":"server_error"}}"#,
    );
    fail.chat_delay_ms = 1200;
    let (base_a, mock_a) = start_mock(fail).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    state
        .update_config(|cfg| {
            cfg.retry.max_total_secs = 1;
            Ok(())
        })
        .expect("retry config");

    let r = post_chat(state.clone(), serde_json::json!({"model":"fast","messages":[]})).await;
    // 23.12.2026: попытка до ответа теперь ограничена дедлайном бюджета (1 с),
    // поэтому зависший на 1.2 с первый участник обрывается честным 504, а не
    // успевает отдать 503 после истечения бюджета.
    assert_eq!(r.status(), StatusCode::GATEWAY_TIMEOUT);
    let text = body_string(r).await;
    assert!(
        text.contains("request_timeout") && text.contains("не ответил"),
        "клиент видит честный таймаут попытки: {text}"
    );
    assert!(
        !text.contains("не осталось ключей"),
        "выдуманная ошибка не перетирает реальную: {text}"
    );
    assert_eq!(
        mock_a.chat_count(),
        1,
        "первый участник действительно получил запрос"
    );
    assert_eq!(
        mock_b.chat_count(),
        0,
        "после дедлайна следующий участник не вызывается"
    );
    let logs = all_event_messages(&state);
    assert!(
        logs.contains("бюджет failover 1 с исчерпан"),
        "журнал честно объясняет остановку: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_channel_busy_moves_to_next_member_without_waiting() {
    // B9 (внешний разбор 09.12.2026): `model_concurrency` — занят канал пары
    // «провайдер + модель», ключ здоров. Связка не ждёт чужую занятость и не
    // тратит попытки: сразу следующий участник. Карантин A — короткий класс
    // `ChannelBusy`, ключ не выключается.
    let (base_a, mock_a) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(
            429,
            r#"{"error":{"message":"Model concurrency limit reached","code":"model_concurrency"}}"#,
        ),
        100,
    )
    .await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "ответ дал второй участник");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "занятый канал не задерживает связку: {:?}",
        started.elapsed()
    );
    assert_eq!(mock_a.chat_count(), 1, "у занятого участника одна попытка");
    assert_eq!(mock_b.chat_count(), 1, "следующий участник спрошен сразу");
    let cooling = state
        .member_health()
        .cooling("a", "m1")
        .expect("занятость канала — короткий карантин участника");
    assert_eq!(
        cooling.class,
        cloud_routers_core::member_health::MemberFailure::ChannelBusy
    );
    assert!(
        state.rotation().is_available("a", "ka1"),
        "ключ занятого канала не кулдаунится и не выключается"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_member_at_local_concurrency_limit_is_skipped() {
    // `max_concurrency` (решение §3.4): когда канал участника занят своим же
    // параллельным запросом, связка не встаёт в очередь — идёт к следующему.
    // Занятость локальная, поэтому карантина нет.
    let (base_a, mock_a) = start_mock(ok_chat_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    state
        .update_config(|cfg| {
            if let Some(provider) = cfg.provider_mut("a") {
                provider.max_concurrency = Some(1);
            }
            Ok(())
        })
        .expect("config");
    let held = state
        .try_model_permit("a", "m1", 1)
        .expect("канал A свободен — пропуск наш");

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "ответ дал второй участник");
    assert_eq!(
        mock_a.chat_count(),
        0,
        "занятый своим лимитом участник не звонит в апстрим"
    );
    assert_eq!(mock_b.chat_count(), 1);
    assert!(
        state.member_health().cooling("a", "m1").is_none(),
        "локальная занятость — не отказ участника: карантина нет"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_activity_shows_who_is_working_now_and_who_served_last() {
    // Вкладка «Комбо» обязана отвечать «кто пашет прямо сейчас»: во время
    // запроса снимок показывает работающую позицию, после — последнюю
    // сработавшую. Соло-путь память комбо не трогает.
    let (base_a, _mock_a) =
        start_mock_with(ok_chat_behavior(), MockBehavior::error(503, "{}"), 1).await;
    let (base_b, _mock_b) = start_mock(MockBehavior {
        chat_delay_ms: 400,
        ..ok_chat_behavior()
    })
    .await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    let activity = state.combo_activity();
    assert!(activity.snapshot().is_empty(), "до запросов снимок пуст");

    let join = tokio::spawn({
        let state = state.clone();
        async move { post_chat(state, serde_json::json!({"model":"fast","messages":[]})).await }
    });
    // Пока запрос в работе (B отвечает с задержкой), позиция 2 видна в «now».
    let mut saw_now_second = false;
    for _ in 0..80 {
        let snap = activity.snapshot();
        if snap.iter().any(|s| {
            s.combo == "fast"
                && s.now
                    .iter()
                    .any(|m| m.provider_id == "b" && m.position == 2)
        }) {
            saw_now_second = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        saw_now_second,
        "во время запроса позиция 2 должна быть в «сейчас работает»"
    );

    let resp = join.await.expect("запрос комбо завершился");
    assert_eq!(resp.status(), StatusCode::OK, "ответил второй участник");
    let _ = body_string(resp).await;

    let snap = activity.snapshot();
    assert_eq!(snap.len(), 1, "память только этого комбо: {snap:?}");
    assert_eq!(snap[0].combo, "fast");
    assert!(snap[0].now.is_empty(), "тело прочитано — «сейчас» пусто");
    let (served, _) = snap[0].last_served.clone().expect("last_served записан");
    assert_eq!(served.provider_id, "b");
    assert_eq!(served.model_id, "m1");
    assert_eq!(served.position, 2, "последней сработала позиция 2");

    // Соло-запрос того же провайдера/модели комбо-память не трогает.
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"b/m1","messages":[]}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    let snap = activity.snapshot();
    assert_eq!(snap.len(), 1, "соло не создаёт записей комбо");
    assert_eq!(snap[0].combo, "fast");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_member_without_keys_does_not_suppress_aligned_wait() {
    // Дефект (внешний разбор 09.12.2026): `attempted` ставился ДО вызова
    // участника, поэтому позиция вообще без ключей отменяла ожидание короткого
    // карантина у остальных и подставляла свою синтетическую ошибку.
    // «Попытки не было» — повод подождать ближайшего, а не сдаваться.
    let (base_a, mock_a) = start_mock(ok_chat_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", false)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    state.member_health().set_time_scale(0.02);
    state.member_health().mark_failure(
        "b",
        "m1",
        cloud_routers_core::member_health::MemberFailure::ProviderTransient,
    );

    let r = post_chat(state, serde_json::json!({"model":"fast","messages":[]})).await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "участник без ключей не отменяет ожидание короткого карантина"
    );
    let text = body_string(r).await;
    assert!(text.contains("\"ok\""), "ответ дал второй участник: {text}");
    assert_eq!(mock_a.chat_count(), 0, "у первого участника нет ключей");
    assert_eq!(mock_b.chat_count(), 1, "второй участник получил запрос");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_tail_cooling_keys_does_not_wait_but_reports_honestly() {
    // Хвост связки — не «одиночный путь»: ждать в нём чужой кулдаун ключа
    // нельзя. Раньше ветка «все ключи в кулдауне» спала до конца бюджета даже
    // у последнего участника, и клиент получал ошибку через минуты. Теперь
    // отдаём честный отказ сразу, а ожидание остаётся только одиночному пути.
    let (base_a, _mock_a) = start_mock(MockBehavior::error(
        500,
        r#"{"error":{"message":"upstream down","type":"server_error"}}"#,
    ))
    .await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    state
        .update_config(|cfg| {
            // Прод-подобные паузы: с тестовыми миллисекундами сон хвоста
            // незаметен, а дефект именно в нём — ожидании чужого кулдауна.
            cfg.retry.max_attempts = 20;
            cfg.retry.base_delay_ms = 500;
            cfg.retry.max_delay_ms = 60_000;
            cfg.retry.max_total_secs = 2;
            Ok(())
        })
        .expect("retry config");
    state.rotation().mark_failure(
        "b",
        "kb1",
        cloud_routers_core::keys::FailureKind::KeyRateLimit,
        None,
    );

    let started = std::time::Instant::now();
    let r = post_chat(state, serde_json::json!({"model":"fast","messages":[]})).await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "хвост не спит чужой кулдаун: {elapsed:?}"
    );
    assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let text = body_string(r).await;
    assert!(
        text.contains("upstream down"),
        "реальная ошибка предыдущей позиции: {text}"
    );
    assert_eq!(mock_b.chat_count(), 0, "в спящий ключ хвоста запросов нет");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_tail_model_unavailable_is_not_retried() {
    // 404 «модель недоступна» на хвосте связки раньше повторялся дважды с
    // секундной паузой: три одинаковых запроса и три записи в метрики. В
    // связке повтор не имеет смысла — переходить некуда, а ответ уже известен.
    // Повторы 404 остаются только одиночному пути (там они лечат гонку каталога).
    let (base_a, _mock_a) = start_mock(MockBehavior::error(
        500,
        r#"{"error":{"message":"upstream down","type":"server_error"}}"#,
    ))
    .await;
    let (base_b, mock_b) = start_mock(MockBehavior::error(
        404,
        r#"{"error":{"message":"The requested model is unavailable.","code":"model_unavailable"}}"#,
    ))
    .await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        20,
    );

    let started = std::time::Instant::now();
    let r = post_chat(state, serde_json::json!({"model":"fast","messages":[]})).await;
    let elapsed = started.elapsed();

    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let text = body_string(r).await;
    assert!(text.contains("model is unavailable"), "{text}");
    assert_eq!(
        mock_b.chat_count(),
        1,
        "404 модели на хвосте связки не повторяется"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "без секундных пауз между повторами: {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_failover_phase_is_bounded_by_deadline() {
    // `max_total_secs` — бюджет ФАЗЫ FAILOVER и общий для всей связки, включая
    // последнего участника. Пока у запроса есть неиспробованный участник,
    // перебор ключей текущего обязан уложиться в дедлайн, иначе несколько
    // медленных участников дали бы N бюджетов.
    //
    // Фикс 07.12.2026: если бюджет исчерпан до последнего участника, он НЕ
    // вызывается — клиент получает последнюю ошибку. Раньше у последнего
    // дедлайна не было вовсе, и он мог тянуть запрос минутами (drain/обновление
    // не могли дождаться `inflight == 0`).
    let mut fail = MockBehavior::error(
        429,
        r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#,
    );
    fail.chat_delay_ms = 400;
    let (base_a, mock_a) = start_mock(fail).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![
            key("ka1", "sk-a1", true),
            key("ka2", "sk-a2", true),
            key("ka3", "sk-a3", true),
            key("ka4", "sk-a4", true),
            key("ka5", "sk-a5", true),
        ],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    // Одна попытка из `state_combo` — для этого теста мало: нужен перебор
    // ключей первого участника до дедлайна.
    state
        .update_config(|cfg| {
            cfg.retry.max_attempts = 20;
            cfg.retry.max_total_secs = 1;
            Ok(())
        })
        .expect("retry config");

    let r = post_chat(state, serde_json::json!({"model":"fast","messages":[]})).await;

    // 23.12.2026: попытка до ответа ограничена дедлайном бюджета (1 с).
    // Перебор ключей первого участника режется не между попытками, а на
    // `req.execute()`: клиент получает честный 504 request_timeout, а не
    // поздний 429/синтетическое «не осталось ключей».
    assert_eq!(
        r.status(),
        StatusCode::GATEWAY_TIMEOUT,
        "бюджет исчерпан — честный таймаут попытки, а не поздний успех последнего"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("request_timeout") && text.contains("не ответил"),
        "текст называет таймаут: {text}"
    );
    assert!(
        !text.contains("не осталось ключей"),
        "синтетика не перетирает реальную ошибку: {text}"
    );
    assert_eq!(
        mock_b.chat_count(),
        0,
        "последний участник не имеет привилегии: после исчерпания бюджета он не вызывается"
    );
    // 3–4 вызова по 400 мс: дедлайн 1 с обрывает перебор ключей первого
    // участника; без дедлайна было бы 5.
    let a_calls = mock_a.chat_count();
    assert!(
        (3..=4).contains(&a_calls),
        "дедлайн обязан ограничить фазу failover первого участника: {a_calls} вызовов"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn drain_stops_retries_and_combo_hops() {
    // Мягкое обновление разрешает доработать только УЖЕ текущий запрос к LLM.
    // Ретрай и переход к следующему участнику — новые запросы: при drain они
    // не начинаются, иначе ошибка на 5-й из 10 позиций вела бы к перебору до
    // конца, `inflight` не падал бы, обновление висело до ручного «Стоп».
    let mut fail = MockBehavior::error(
        429,
        r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#,
    );
    fail.chat_delay_ms = 300;
    let (base_a, mock_a) = start_mock(fail).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![
            key("ka1", "sk-a1", true),
            key("ka2", "sk-a2", true),
            key("ka3", "sk-a3", true),
            key("ka4", "sk-a4", true),
            key("ka5", "sk-a5", true),
        ],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    state
        .update_config(|cfg| {
            cfg.retry.max_attempts = 20;
            cfg.retry.max_total_secs = 0; // без дедлайна: останавливает только drain
            Ok(())
        })
        .expect("retry config");

    let request_state = state.clone();
    let request = tokio::spawn(async move {
        post_chat(
            request_state,
            serde_json::json!({"model":"fast","messages":[]}),
        )
        .await
    });
    // Дождаться, пока первый участник реально начнёт текущий запрос.
    for _ in 0..200 {
        if mock_a.chat_count() > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(mock_a.chat_count() > 0, "первый участник начал запрос");
    let inflight = state.start_drain();
    assert!(inflight >= 1, "drain видит уже начатый запрос");

    let r = request.await.expect("запрос завершился");
    state.cancel_drain();

    assert_ne!(r.status(), StatusCode::OK);
    assert!(
        mock_a.chat_count() <= 2,
        "при drain новые ретраи ключей не начинаются: {} вызовов",
        mock_a.chat_count()
    );
    assert_eq!(
        mock_b.chat_count(),
        0,
        "при drain связка не переходит на следующего участника"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn single_provider_retries_past_failover_deadline_until_attempt_limit() {
    // Фикс 02.12.2026: `max_total_secs` — бюджет ФАЗЫ FAILOVER связки, а не
    // срок жизни единственного пути. Живой случай: бюджет обрывал ретраи на
    // попытке 6/20, хотя клиент (ZCode) ждёт ≥289 с; обрыв единственного пути
    // по таймеру — гарантированный отказ при живом механизме повторов.
    //
    // 429 (лимит ключа) выбран вместо 500: у 5xx после двух отказов включается
    // provider-backoff, и тест спал бы 15-секундный кулдаун. Мок задерживает
    // каждый ответ на 450 мс: 4 попытки ≈ 1.8 с — заведомо больше бюджета 1 с.
    // Старая семантика обрывалась на 3-м вызове, новая исчерпывает
    // `max_attempts`.
    let mut fail = MockBehavior::error(
        429,
        r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#,
    );
    fail.chat_delay_ms = 450;
    let (base, mock) = start_mock(fail).await;
    let (state, dir) = state_for_retry(
        &base,
        vec![
            key("k1", "sk-1", true),
            key("k2", "sk-2", true),
            key("k3", "sk-3", true),
            key("k4", "sk-4", true),
        ],
        RetryConfig {
            max_attempts: 4,
            base_delay_ms: 10,
            max_delay_ms: 10,
            jitter_percent: 0,
            max_total_secs: 1,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );

    let started = std::time::Instant::now();
    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    let elapsed = started.elapsed();

    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        mock.chat_count(),
        4,
        "единственный путь ограничен max_attempts, а не таймером: {elapsed:?}"
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(1500),
        "4 попытки по 450 мс обязаны занять больше секунды бюджета: {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn drain_pauses_new_requests_and_waits_for_inflight() {
    // Обновление шлюза «на ходу» (P2): drain обязан (1) не обрывать уже
    // начатый ответ, (2) мгновенно отвечать новым клиентам 503
    // `gateway_updating` с `Retry-After`, (3) отдавать точный счётчик
    // активных запросов, по которому хост решает, когда останавливать
    // процесс. Без счётчика «остановить после drain» означало бы обрыв
    // текущей генерации — ровно то, что обновление не должно делать.
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"ok":true}"#.to_vec(),
        chat_delay_ms: 400,
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    // Запрос в полёте: обработчик ещё ждёт апстрим, ответ не отдан.
    let inflight_state = state.clone();
    let running = tokio::spawn(async move {
        post_chat(
            inflight_state,
            serde_json::json!({"model":"mock/m1","messages":[]}),
        )
        .await
    });
    let mut waited = 0u64;
    while state.proxy_inflight() == 0 && waited < 2000 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        waited += 10;
    }
    assert_eq!(
        state.proxy_inflight(),
        1,
        "начатый запрос обязан учитываться как активный"
    );

    let active_at_drain = state.start_drain();
    assert_eq!(active_at_drain, 1, "drain видит уже начатый запрос");

    // Новый запрос во время drain: 503 + Retry-After, без обращения к апстриму.
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[]}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        r.headers()
            .get(axum::http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("5"),
        "клиент обязан получить Retry-After, а не молчаливый отказ"
    );
    let paused_body = body_string(r).await;
    assert!(
        paused_body.contains("gateway_updating"),
        "тип ошибки обязан быть машинно читаемым: {paused_body}"
    );
    assert_eq!(
        mock.chat_count(),
        1,
        "во время drain новых вызовов апстрима нет"
    );

    // Уже начатый запрос дорабатывает и отдаёт полноценный ответ.
    let done = running.await.expect("in-flight request");
    assert_eq!(done.status(), StatusCode::OK);
    assert!(
        body_string(done).await.contains("\"ok\""),
        "начатый ответ обязан дойти целиком"
    );

    let mut waited = 0u64;
    while state.proxy_inflight() != 0 && waited < 2000 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        waited += 10;
    }
    assert_eq!(
        state.proxy_inflight(),
        0,
        "после завершения тела счётчик обязан обнулиться"
    );

    // Отмена drain возвращает приём без перезапуска.
    state.cancel_drain();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[]}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(mock.chat_count(), 2, "после отмены приём возобновлён");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn user_combo_key_subset_sends_only_allowed_key() {
    // key_ids=["k2"] → в Authorization уходит именно k2, k1 не тратит попытки.
    let (base_a, mock_a) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
        None,
        vec![],
        Some(vec!["k2".into()]),
        None,
    );

    let r = post_chat(state, serde_json::json!({"model":"fast","messages":[]})).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        mock_a.chat_count(),
        1,
        "один разрешённый ключ — одна попытка"
    );
    assert_eq!(
        mock_a.auths(),
        vec!["Bearer sk-2"],
        "разрешённое подмножество определяет ключ"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn user_combo_skips_member_whose_model_is_unavailable() {
    // Живой сценарий 01.12.2026 (`foglare-combo`): первый участник отвечает
    // 404 «The requested model is unavailable». Это НЕ ошибка запроса: модель
    // снята у провайдера, ключ жив, а связка существует ровно ради перехода к
    // следующей модели. До фикса клиент получал фатальный 404 и связка стояла
    // на первом участнике.
    let (base_a, mock_a) = start_mock(MockBehavior::error(
        404,
        r#"{"error":{"message":"The requested model is unavailable.","code":"model_unavailable"}}"#,
    ))
    .await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "«модель недоступна» — повод перейти к следующей модели связки, а не финальный ответ"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\":true"),
        "ответ пришёл со второго участника: {text}"
    );
    assert_eq!(
        mock_a.chat_count(),
        1,
        "у первого участника ровно одна попытка"
    );
    assert_eq!(mock_b.chat_count(), 1, "второй участник принял запрос");
    // Ключ первого участника НЕ в кулдауне и НЕ выключен: свойство модели не
    // должно наказывать аккаунт.
    assert!(
        state.rotation().is_available("a", "ka1"),
        "ключ жив — «модель недоступна» не про ключ"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn user_combo_skips_member_whose_model_vanished_from_provider_list() {
    // Дефект 13.12.2026: «Обновить модели» принёс список без `a/m1`. Связку не
    // правим и не удаляем — участник помечается как повисший и пропускается,
    // запрос обслуживает следующий. Исчезновение модели у провайдера не
    // превращается в ошибку чата.
    let (base_a, mock_a) = start_mock(ok_chat_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (_state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    let mut cfg = cloud_routers_core::load_config(&dir);
    cfg.providers[0].models.clear();
    cfg.providers[0].visible_models.clear();
    cloud_routers_core::save_config(&dir, &cfg).expect("повисший участник не мешает сохранить");

    let state = AppState::new(&dir).expect("state");
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "повисший участник — повод перейти к следующему, а не ошибка"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\":true"),
        "ответ пришёл со второго участника: {text}"
    );
    assert_eq!(
        mock_a.chat_count(),
        0,
        "повисший участник не получает трафика"
    );
    assert_eq!(mock_b.chat_count(), 1, "второй участник обслужил запрос");
    assert!(
        state.events().since(0).iter().any(|e| e
            .message
            .contains("модель «m1» больше не обнаружена у провайдера «a», пропущен")),
        "журнал объясняет, почему первый участник не отвечал"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn user_combo_skips_member_whose_allowed_keys_were_deleted() {
    // Разрешённый участнику ключ удалили из провайдера. Ссылка на него в
    // `key_ids` остаётся (участник помечается как повисший), а запрос идёт
    // дальше по цепочке — без попытки с ключом, которого участнику не давали.
    let (base_a, mock_a) = start_mock(ok_chat_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (_state, dir) = state_combo(
        &base_a,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        Some(vec!["k2".into()]),
        None,
    );
    let mut cfg = cloud_routers_core::load_config(&dir);
    cfg.providers[0].keys.retain(|k| k.id != "k2");
    cloud_routers_core::save_config(&dir, &cfg).expect("повисший ключ не мешает сохранить");

    let state = AppState::new(&dir).expect("state");
    let r = post_chat(state, serde_json::json!({"model":"fast","messages":[]})).await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "участник без разрешённого ключа — повод перейти к следующему, а не ошибка"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\":true"),
        "ответ пришёл со второго участника: {text}"
    );
    assert_eq!(
        mock_a.chat_count(),
        0,
        "оставшийся k1 участнику не разрешён — к апстриму не идём"
    );
    assert_eq!(mock_b.chat_count(), 1, "второй участник обслужил запрос");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_member_in_quarantine_is_not_probed_again() {
    // До карантина участника отказ «модель недоступна» (404) не оставлял памяти
    // ВООБЩЕ: `KeyRotation::mark_failure_for` выходит рано для `ModelUnavailable`
    // и `BadRequest`. Первый участник с мёртвой моделью получал ровно один запрос
    // к апстриму на КАЖДЫЙ запрос клиента — бесконечно.
    let (base_a, mock_a) = start_mock(MockBehavior::error(
        404,
        r#"{"error":{"message":"The requested model is unavailable.","code":"model_unavailable"}}"#,
    ))
    .await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let first = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK, "ответ дал второй участник");
    assert_eq!(
        mock_a.chat_count(),
        1,
        "первый запрос дошёл до мёртвой модели"
    );
    let cooling = state
        .member_health()
        .cooling("a", "m1")
        .expect("отказ участника поставлен в карантин");
    assert_eq!(
        cooling.class,
        cloud_routers_core::member_health::MemberFailure::ModelUnavailable
    );
    assert_eq!(cooling.streak, 1, "первый отказ — первая ступень");
    assert!(
        state.rotation().is_available("a", "ka1"),
        "карантин участника — не про ключ: ключ остаётся живым"
    );

    let second = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(
        mock_a.chat_count(),
        1,
        "участник в карантине не получает запросов к апстриму"
    );
    assert_eq!(
        mock_b.chat_count(),
        2,
        "оба запроса обслужил второй участник"
    );
    assert_eq!(
        state
            .member_health()
            .cooling("a", "m1")
            .expect("карантин ещё идёт")
            .skips,
        1,
        "пропуск участника посчитан для дашборда"
    );
    // Пропуск обязан быть виден в журнале: молчаливый карантин выглядел бы как
    // «связка игнорирует участника без причины».
    assert!(
        state
            .events()
            .tail(30)
            .iter()
            .any(|e| e.message.contains("в карантине ещё")),
        "журнал содержит warn о пропуске участника"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn metrics_endpoint_shows_member_quarantine_beside_success_rate() {
    // Шаг 4 PRP: дашборд обязан видеть карантин ОТДЕЛЬНО от процента успешности
    // (процент показывается всегда — требование владельца 07.12.26). Карантины
    // идут полем `members`, а `404` модели — счётчиком `model_unavailable` в
    // серии модели: в дробь успешности он не входит, поэтому без счётчика
    // мёртвая модель выглядела бы как «100% успешных» по старым попыткам.
    let (base_a, mock_a) = start_mock(MockBehavior::error(
        404,
        r#"{"error":{"message":"The requested model is unavailable.","code":"model_unavailable"}}"#,
    ))
    .await;
    let (base_b, _mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let first = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK, "ответ дал второй участник");
    assert_eq!(mock_a.chat_count(), 1);

    let app = crate::server::build(state.clone());
    let r = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/metrics")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("response");
    assert_eq!(r.status(), StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body"),
    )
    .expect("json");

    assert_eq!(v["window_days"], 7, "окно подписано честно");
    let members = v["members"].as_array().expect("members — массив");
    assert_eq!(members.len(), 1, "ровно один карантин: {members:?}");
    assert_eq!(members[0]["provider_id"], "a");
    assert_eq!(members[0]["model_id"], "m1");
    assert_eq!(members[0]["class"], "model_unavailable");
    assert_eq!(members[0]["reason"], "модель недоступна");
    assert_eq!(members[0]["streak"], 1);
    assert!(
        members[0]["remaining_sec"].as_u64().expect("remaining_sec") >= 1,
        "остаток карантина нужен для обратного отсчёта в дашборде"
    );

    // Серия модели участника: 404 — отказ для статистики (требование владельца
    // 07.12.26: статистика отражает стабильность модели), поэтому он входит и
    // в знаменатель, и в `fail_rate`; отдельный счётчик называет причину.
    let model = v["providers"]
        .as_object()
        .expect("providers")
        .values()
        .flat_map(|p| p["models"].as_array().cloned().unwrap_or_default())
        .find(|m| m["model"] == "m1")
        .expect("серия модели m1 есть в метриках");
    assert_eq!(model["attempts"], 1, "404 — попытка для дроби");
    assert_eq!(model["fails"], 0, "канал связи не падал");
    assert_eq!(model["model_unavailable"], 1);
    assert_eq!(model["fail_rate"].as_f64(), Some(1.0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn metrics_reports_degraded_route_for_combo_header() {
    // Бейдж релея в шапке связки (дашборд, вкладка «Комбо»): `/api/metrics`
    // отдаёт ТОЛЬКО деградированные маршруты (RouteHealth) — здоровые не
    // отдаются, иначе дашборд не отличит «нет записи» от «всё ок».
    // Деградация наступает, когда транспорт падает у двух РАЗНЫХ провайдеров
    // одного маршрута (один провайдер маршрут не роняет).
    let (base_a, _mock_a) = start_mock(ok_chat_behavior()).await;
    let (base_b, _mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    // У state_combo у провайдеров нет relay_id → маршрут `direct`.
    assert!(
        !state
            .route_health()
            .note_transport_error("direct", "a", "tls handshake eof"),
        "один провайдер маршрут не деградирует"
    );
    assert!(
        state
            .route_health()
            .note_transport_error("direct", "b", "tls handshake eof"),
        "второй провайдер на том же маршруте — деградация"
    );

    let app = crate::server::build(state.clone());
    let r = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/metrics")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("response");
    assert_eq!(r.status(), StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body"),
    )
    .expect("json");

    let routes = v["routes"].as_array().expect("routes — массив");
    assert_eq!(
        routes.len(),
        1,
        "ровно один деградированный маршрут: {routes:?}"
    );
    assert_eq!(routes[0]["key"], "direct");
    assert_eq!(routes[0]["degraded"], true);
    assert_eq!(routes[0]["reason"], "tls handshake eof");
    assert!(
        routes[0]["remaining_sec"].as_u64().expect("remaining_sec") >= 1,
        "остаток паузы нужен для обратного отсчёта в бейдже"
    );
    let mut providers: Vec<&str> = routes[0]["providers"]
        .as_array()
        .expect("providers — массив")
        .iter()
        .map(|p| p.as_str().expect("provider id"))
        .collect();
    providers.sort_unstable();
    assert_eq!(
        providers,
        vec!["a", "b"],
        "бейдж называет всех провайдеров на деградированном маршруте"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_member_quarantine_expires_and_member_is_probed_again() {
    // Карантин — временный, а не приговор: по истечении TTL участник снова
    // получает запрос, и только новый отказ продлевает карантин.
    let (base_a, mock_a) = start_mock(MockBehavior::error(
        404,
        r#"{"error":{"message":"The requested model is unavailable.","code":"model_unavailable"}}"#,
    ))
    .await;
    let (base_b, _mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    // Масштаб времени: база карантина «модель недоступна» 60 с → 1,2 с. Тест
    // прогоняет тот же код, что бой, только ждёт секунду вместо минуты.
    state.member_health().set_time_scale(0.02);

    let _ = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    assert_eq!(mock_a.chat_count(), 1);
    assert!(
        state.member_health().cooling("a", "m1").is_some(),
        "отказ поставил карантин"
    );

    tokio::time::sleep(std::time::Duration::from_millis(1_400)).await;
    assert!(
        state.member_health().cooling("a", "m1").is_none(),
        "TTL истёк — участник свободен"
    );

    let again = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    assert_eq!(again.status(), StatusCode::OK);
    assert_eq!(
        mock_a.chat_count(),
        2,
        "после истечения TTL участник снова получает запрос к апстриму"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn lone_quarantined_member_is_waited_for_then_probed_and_success_clears_quarantine() {
    // Связка из одного участника: пропускать его некуда, но и долбить сразу
    // нельзя — карантин означает «подожди». Если ближайший срок ≤60 с, связка
    // ждёт его и пробует один раз; успех снимает карантин. Дольше 60 с —
    // честный 429 (проверяется отдельным тестом).
    let (base_a, mock_a) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        None,
        vec![],
        None,
        None,
    );
    // База карантина ModelUnavailable 60 с → 1,2 с; ждём ~2,2 с вместо минуты.
    state.member_health().set_time_scale(0.02);
    state.member_health().mark_failure(
        "a",
        "m1",
        cloud_routers_core::member_health::MemberFailure::ModelUnavailable,
    );
    assert!(state.member_health().cooling("a", "m1").is_some());

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        mock_a.chat_count(),
        1,
        "единственного участника дождались и пробуем, а не пропускаем"
    );
    assert!(
        state.member_health().cooling("a", "m1").is_none(),
        "успех снял карантин"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn repeated_member_failures_escalate_member_quarantine() {
    // Повторные отказы удлиняют карантин — как `base_ejection_time × число
    // выбросов` в Envoy. Связка здесь из одного участника: только там он
    // гарантированно пробуется снова и вторая ошибка действительно его.
    let (base_a, mock_a) = start_mock(MockBehavior::error(
        404,
        r#"{"error":{"message":"The requested model is unavailable.","code":"model_unavailable"}}"#,
    ))
    .await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        None,
        vec![],
        None,
        None,
        // Попытки берём как в бою: лимит попыток не должен влиять на решение
        // «404 в связке не повторяется» — проверяем именно его.
        20,
    );
    // Карантин 60 с → 1,2 с, чтобы второй запрос дождался возврата, а не спал
    // реальную минуту.
    state.member_health().set_time_scale(0.02);
    let _ = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    let first = state.member_health().cooling("a", "m1").expect("карантин");
    assert_eq!(first.streak, 1);

    let _ = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    let second = state.member_health().cooling("a", "m1").expect("карантин");
    assert_eq!(second.streak, 2, "серия отказов выросла");
    assert!(
        second.remaining > first.remaining,
        "серия удлинила карантин: {:?} → {:?}",
        first.remaining,
        second.remaining
    );
    assert_eq!(
        mock_a.chat_count(),
        2,
        "два запроса по одному участнику: 404 в связке не повторяется (повторы — только одиночным путём)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn model_concurrency_429_retries_same_key_without_key_cooldown() {
    // dahl (08.12.2026): 429 `model_concurrency` — занята модель, ключ здоров.
    // Повтор идёт ТЕМ ЖЕ ключом (как busy), ключ не уходит в кулдаун и не
    // выключается: иначе все ключи упрутся в ту же занятость по кругу.
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(
            429,
            r#"{"error":{"message":"Model concurrency limit reached","code":"model_concurrency"}}"#,
        ),
        1,
    )
    .await;
    let (state, dir) = state_for_retry(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
        RetryConfig {
            max_attempts: 2,
            base_delay_ms: 1,
            max_delay_ms: 5,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;

    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(mock.chat_count(), 2, "первая попытка — 429, вторая — успех");
    let auths = mock.auths();
    assert_eq!(auths.len(), 2);
    assert_eq!(
        auths[0], auths[1],
        "model_concurrency — transient провайдера: повтор тем же ключом"
    );
    assert!(
        state.rotation().is_available("mock", "k1") && state.rotation().is_available("mock", "k2"),
        "ключи не кулдаунятся"
    );
    assert!(
        state.rotation().is_available_for("mock", "k1", "m1")
            && state.rotation().is_available_for("mock", "k2", "m1"),
        "модель не кулдаунится: занятость лечится повтором"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn parallel_key_limit_429_rotates_to_next_key() {
    // dahl `parallel_key_limit` — лимит одновременных запросов НА КЛЮЧ.
    // Лечится сменой ключа, а не ожиданием модели: второй ключ доступен сразу.
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(
            429,
            r#"{"error":{"message":"Parallel key limit exceeded","code":"parallel_key_limit"}}"#,
        ),
        1,
    )
    .await;
    let (state, dir) = state_for_retry(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
        RetryConfig {
            max_attempts: 2,
            base_delay_ms: 1,
            max_delay_ms: 5,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;

    assert_eq!(r.status(), StatusCode::OK);
    let auths = mock.auths();
    assert_eq!(auths.len(), 2);
    assert_ne!(
        auths[0], auths[1],
        "parallel_key_limit — лимит ключа: берём следующий ключ"
    );
    let failed = if auths[0] == "Bearer sk-1" {
        "k1"
    } else {
        "k2"
    };
    assert!(
        !state.rotation().is_available("mock", failed),
        "ключ с parallel_key_limit должен получить кулдаун"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn all_quarantined_combo_waits_for_nearest_short_quarantine() {
    // Все участники в карантине, ближайший вернётся через ~1,2 с (масштаб
    // 0,02 от 60 с): связка ждёт его и отвечает, а не отдаёт 429 сразу.
    let (base_a, mock_a) = start_mock(ok_chat_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    state.member_health().set_time_scale(0.02);
    for (provider, model) in [("a", "m1"), ("b", "m1")] {
        state.member_health().mark_failure(
            provider,
            model,
            cloud_routers_core::member_health::MemberFailure::ModelUnavailable,
        );
    }

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;

    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        mock_a.chat_count(),
        1,
        "дождались ближайшего участника и получили ответ"
    );
    assert_eq!(
        mock_b.chat_count(),
        0,
        "второго участника не дёргали: первый вернулся и ответил"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn all_quarantined_combo_with_long_quarantine_returns_429_with_retry_after() {
    // Все в карантине, ближайший вернётся через 5 минут: ждать 120 с впустую
    // нельзя. Честный 429 + Retry-After, ноль обращений к апстриму.
    let (base_a, mock_a) = start_mock(ok_chat_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    for (provider, model) in [("a", "m1"), ("b", "m1")] {
        state.member_health().mark_failure(
            provider,
            model,
            cloud_routers_core::member_health::MemberFailure::KeysExhausted,
        );
    }

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;

    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after = r
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .expect("Retry-After с ближайшим сроком возврата");
    assert!(
        retry_after >= 290,
        "Retry-After — срок ближайшего участника, а не 120-с бюджет: {retry_after}"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("все участники в карантине"),
        "текст честно объясняет причину: {text}"
    );
    assert!(
        text.contains("ключи исчерпаны"),
        "класс ближайшего участника назван: {text}"
    );
    assert_eq!(mock_a.chat_count(), 0);
    assert_eq!(mock_b.chat_count(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn single_provider_model_unavailable_is_reported_honestly() {
    // Без связки переходить некуда: клиент получает честный 404 апстрима с
    // типом `model_unavailable`, а не выдуманный успех.
    let (base_a, mock_a) = start_mock(MockBehavior::error(
        404,
        r#"{"error":{"message":"The requested model is unavailable."}}"#,
    ))
    .await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        None,
        vec![],
        None,
        None,
        // Бюджет намеренно большой: ограничивать должен счётчик
        // `MODEL_UNAVAILABLE_RETRIES`, а не общий `max_attempts`.
        20,
    );
    let r = post_chat(state, serde_json::json!({"model":"a/m1","messages":[]})).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let text = body_string(r).await;
    assert!(
        text.contains("model_unavailable"),
        "тип ошибки честно называет причину: {text}"
    );
    assert_eq!(
        mock_a.chat_count(),
        3,
        "постоянный 404 — первая попытка и ровно два повтора, а не 20"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stability_series_marks_model_unavailable_as_retry_curable() {
    // Тот же живой сценарий foglare, но через общий модуль кнопки/консоли:
    // 404 model_unavailable, затем успех. Серия обязана назвать ошибку
    // транзиентной (единственный отказ вылечен следующей попыткой), а в JSON
    // отчёта не должно быть секрета ключа.
    let (base_a, _mock_a) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(
            404,
            r#"{"error":{"message":"The requested model is unavailable.","code":"model_unavailable"}}"#,
        ),
        1,
    )
    .await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        None,
        vec![],
        None,
        None,
    );
    let params = crate::provider_stability::StabilityParams {
        requests: 3,
        pause_ms: 1,
        timeout_secs: 10,
        max_tokens: 8,
        total_budget_secs: Some(30),
    };
    let report = crate::provider_stability::run_series(&state, "a", "m1", &params, None)
        .await
        .expect("серия должна отработать");
    assert_eq!(report.total, 3, "все три попытки выполнены");
    assert_eq!(report.ok_count, 2, "отказ только у первой попытки");
    assert_eq!(
        report.verdict_code, "transient",
        "404, вылеченный следующей попыткой, — транзиентный: {}",
        report.verdict
    );
    assert_eq!(
        report.cured_by_next, 1,
        "следующий запрос после 404 успешен"
    );
    let json = serde_json::to_string(&report).expect("отчёт сериализуется");
    assert!(
        !json.contains("sk-a1"),
        "секрет ключа не должен попадать в отчёт: {json}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn single_provider_model_unavailable_is_retried_then_succeeds() {
    // Живой замер foglare 04.12.2026: мета-роутер отвечает 404, когда в этот
    // момент не нашёл живой бэкенд, но следующий запрос той же модели часто
    // проходит (8 запросов подряд: 4×200, 2×404, 1×502, 1×400). Два первых
    // 404 → третий ответ 200 обязан дойти до клиента, а не превратиться в
    // фатальную ошибку.
    let (base_a, mock_a) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(
            404,
            r#"{"error":{"message":"The requested model is unavailable.","code":"model_unavailable"}}"#,
        ),
        2,
    )
    .await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        None,
        vec![],
        None,
        None,
        3,
    );
    let r = post_chat(state, serde_json::json!({"model":"a/m1","messages":[]})).await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "третий запрос после двух 404 должен вернуть успех"
    );
    assert_eq!(
        mock_a.chat_count(),
        3,
        "две неудачные попытки и одна успешная"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn user_combo_all_members_down_returns_last_upstream_error() {
    // Оба участника отказали: клиент получает ЧЕСТНУЮ последнюю ошибку апстрима,
    // а не выдуманный «успех» или пустой 503.
    let (base_a, _mock_a) = start_mock(MockBehavior::error(
        429,
        r#"{"error":{"message":"limited"}}"#,
    ))
    .await;
    let (base_b, _mock_b) =
        start_mock(MockBehavior::error(503, r#"{"error":{"message":"down"}}"#)).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let r = post_chat(state, serde_json::json!({"model":"fast","messages":[]})).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let text = body_string(r).await;
    assert!(
        text.contains("down"),
        "ошибка последнего участника доходит до клиента: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn user_combo_appears_in_models_lists_and_unknown_404_lists_it() {
    // /v1/models и /api/combos содержат связку; 404 по чужому имени перечисляет
    // её в подсказке (единый построитель list_all_combos).
    let (base_a, _mock) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        None,
        vec![],
        None,
        None,
    );

    let app = crate::server::build(state);
    let r = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/v1/models")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("response");
    assert_eq!(r.status(), StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body"),
    )
    .expect("json");
    let ids: Vec<&str> = v["data"]
        .as_array()
        .expect("data")
        .iter()
        .map(|m| m["id"].as_str().expect("id"))
        .collect();
    assert_eq!(
        ids.first(),
        Some(&"fast"),
        "связка первая в списке: {ids:?}"
    );
    assert!(
        ids.contains(&"a/m1"),
        "per-provider комбо не потеряны: {ids:?}"
    );

    let r = app
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/v1/chat/completions")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"model":"nope","messages":[]}"#))
                .expect("req"),
        )
        .await
        .expect("response");
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let text = body_string(r).await;
    assert!(
        text.contains("fast"),
        "404 перечисляет пользовательскую связку: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ────────────────────────────── стриминг SSE ──────────────────────────────

#[tokio::test]
async fn sse_stream_is_passed_through_chunk_by_chunk() {
    // Ключевой тест «zero-copy»: первый чанк должен прийти ДО того, как апстрим
    // закончит отправку. При буферизации в память это невозможно.
    //
    // Содержимое на русском собираем из строкового литерала: байтовый `b"…"`
    // допускает только ASCII, а проверить нужно именно UTF-8 в потоке.
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"При\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"вет\"}}]}\n\n",
        "data: [DONE]\n\n"
    )
    .as_bytes()
    .to_vec();
    let (base, _mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: sse,
        // Каждый кусок спит 120 мс: при буферизации весь ответ занял бы секунды.
        chat_chunk_delay_ms: 120,
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream"),
        "Content-Type проксируется от апстрима"
    );
    assert!(
        !r.headers().contains_key(axum::http::header::CONTENT_LENGTH),
        "у потока не может быть content-length"
    );
    assert_eq!(
        r.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );

    let started = std::time::Instant::now();
    let body = r.into_body();
    let mut stream = body.into_data_stream();
    use futures_util::StreamExt;

    // Первый фрагмент обязан прийти заметно раньше конца всего потока.
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), stream.next())
        .await
        .expect("первый чанк не пришёл")
        .expect("поток закрыт")
        .expect("ошибка чтения");
    let first_delay = started.elapsed();
    assert!(
        !first.is_empty(),
        "первый фрагмент не должен быть пустым — иначе это хвост буфера"
    );

    // Копим БАЙТЫ и декодируем один раз в конце. Так проверяется именно
    // побайтовая передача: шлюз не трогает содержимое, поэтому границы чанков
    // (а мок режет поток по 48 байт и может разрезать символ пополам) не должны
    // влиять на результат. Декодировать каждый фрагмент отдельно означало бы
    // проверить не шлюз, а собственную сборку строк в тесте.
    let mut raw: Vec<u8> = first.to_vec();
    while let Some(chunk) = stream.next().await {
        raw.extend_from_slice(&chunk.expect("chunk"));
    }
    let all = String::from_utf8(raw).expect("поток обязан прийти валидным UTF-8");
    // «При» и «вет» приходят РАЗНЫМИ чанками, поэтому в сыром потоке они не
    // соседние строки — искать их склеенными нельзя: шлюз не склеивает
    // дельты, IDE собирает текст сам.
    assert!(all.contains("При"), "первый чанк должен дойти: {all}");
    assert!(all.contains("вет"), "второй чанк должен дойти: {all}");
    assert!(
        all.contains("[DONE]"),
        "маркер завершения обязан дойти: {all}"
    );

    // При буферизации всего ответа первый фрагмент пришёл бы только в конце
    // (~1 с). Верхняя граница — с запасом на медленную машину.
    assert!(
        first_delay < std::time::Duration::from_millis(900),
        "первый чанк пришёл через {:?} — похоже на буферизацию всего ответа",
        first_delay
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn long_stream_survives_without_total_request_timeout() {
    // Регрессия, из-за которой был бы сломан весь модуль инференса: общий
    // `Client::timeout` убивает поток на первой длинной генерации. Здесь ответ
    // идёт дольше, чем разумный «общий» таймаут, и обязан выжить.
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n",
        "data: [DONE]\n\n"
    )
    .as_bytes()
    .to_vec();
    let (base, _mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: sse,
        // 4 куска по 400 мс = ~1.6 с ответа.
        chat_chunk_delay_ms: 400,
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);

    use futures_util::StreamExt;
    let mut stream = r.into_body().into_data_stream();
    let mut total = 0usize;
    while let Some(chunk) = stream.next().await {
        total += chunk.expect("chunk").len();
    }
    assert!(total > 0, "поток должен был что-то отдать");
    let _ = std::fs::remove_dir_all(&dir);
}

// ───────────────── ошибка «занято» внутри SSE-потока (26.11.2026) ─────────────────

/// SSE-поток с кадром-ошибкой «апстрим занят» — ровно так отвечает
/// 100milionseek (подтверждено дампом шлюза 26–29.11.2026): HTTP 200,
/// `text/event-stream`, ошибка внутри потока. Задержка перед кадром нужна,
/// чтобы проверить: проба не сдаётся по тишине и дожидается busy-кадра.
fn busy_sse_behavior() -> MockBehavior {
    MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_chunk_delay_ms: 100,
        chat_body: concat!(
            ": waiting for the model\n\n",
            ": ping\n\n",
            "data: {\"error\":{\"message\":\"The service is busy right now. Please try again in a moment.\",",
            "\"type\":\"server_error\",\"code\":\"upstream_busy\"}}\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

/// SSE-поток с кадром-отказом ключа: HTTP 200, но внутри `insufficient_quota`.
/// Так апстрим (New-API/OpenAI-совместимые) сообщает, что ключ исчерпал
/// квоту уже после заголовков. Это не transient: нужен другой ключ.
fn quota_sse_behavior() -> MockBehavior {
    MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_chunk_delay_ms: 50,
        chat_body: concat!(
            ": waiting for the model\n\n",
            "data: {\"error\":{\"message\":\"You exceeded your current quota. ",
            "Please check your plan and billing details.\",\"type\":\"insufficient_quota\",",
            "\"code\":\"insufficient_quota\"}}\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

/// Поздний отказ того же провайдера: сначала валидный контент, затем кадр
/// `upstream_error`. HTTP 200 уже отдан, поэтому клиент должен увидеть не
/// неизвестный код, а переписанный ретраибельный `rate_limit_error`.
fn late_upstream_error_sse_behavior() -> MockBehavior {
    MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_chunk_delay_ms: 100,
        chat_body: concat!(
            ": waiting for the model\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: {\"error\":{\"message\":\"The model failed to answer. Try again; failed requests are not counted.\",",
            "\"type\":\"server_error\",\"code\":\"upstream_error\"}}\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

/// Google-форма «занято» внутри SSE: код **числом**, статус — gRPC-именем.
/// Живой случай 01.12.2026 (дамп шлюза): HTTP 200, кадр
/// `{"error":{"code":503,…,"status":"UNAVAILABLE"}}`. Пока числовой код не
/// читался, кадр оставался «без кода» и уходил клиенту вместо failover.
fn google_unavailable_sse_behavior() -> MockBehavior {
    MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_chunk_delay_ms: 100,
        chat_body: concat!(
            ": waiting for the model\n\n",
            "data: {\"error\":{\"code\":503,\"message\":\"This model is currently experiencing high demand.",
            " Spikes in demand are usually temporary. Please try again later.\",\"status\":\"UNAVAILABLE\"}}\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

/// Здоровый SSE-поток с одним токеном и завершением.
fn ok_sse_behavior() -> MockBehavior {
    MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

/// Инцидентная форма пустого 200: терминальный кадр с пустой delta и
/// `finish_reason="length"` — провайдер сжёг бюджет вывода на скрытых
/// рассуждениях, не отдав ни одного полезного токена (12.12.2026,
/// LocalBookmarksHub: 41 такой ответ подряд от первого участника комбо).
fn empty_length_sse_behavior() -> MockBehavior {
    MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: concat!(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

#[tokio::test]
async fn user_combo_stream_fails_over_on_empty_length() {
    // Регрессия 12.12.2026: первый участник комбо отвечает 200 с единственным
    // пустым терминальным кадром `finish_reason="length"`. До фикса проба
    // считала любой finish_reason контентом (PassReason::Content), поток
    // уходил клиенту «успешно пустым», и failover не срабатывал — каждый
    // запрос хоста заново упирался в того же участника.
    // Теперь пустой length не контент: проба доходит до EndOfStream, ветка
    // пустого 200 помечает участника ProviderTransient-exhausted, и связка
    // переходит ко второму участнику ВНУТРИ одного запроса клиента.
    let (base_a, mock_a) = start_mock(empty_length_sse_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let r = post_chat(
        state,
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "клиент видит успех второго участника"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\""),
        "контент пришёл со второго участника: {text}"
    );
    assert!(
        !text.contains("length"),
        "пустой кадр первого участника не должен дойти до клиента: {text}"
    );
    assert_eq!(
        mock_a.chat_count(),
        1,
        "первый участник опрошен ровно один раз"
    );
    assert_eq!(mock_b.chat_count(), 1, "второй участник принял запрос");
    assert_eq!(mock_b.models(), vec!["m1".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Пустой нестримовый SandBase-200 (живой дамп 19.12.2026): HTTP 200,
/// `content:""`, `finish_reason:"stop"`, `usage.completion_tokens: 0`.
/// До ТЗ спеца такой ответ уходил клиенту «успехом», и failover не срабатывал.
fn empty_nonstream_json_behavior() -> MockBehavior {
    MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"id":"chatcmpl-x","choices":[{"message":{"content":"","role":"assistant"},"finish_reason":"stop"}],"usage":{"completion_tokens":0,"prompt_tokens":10}}"#
            .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

/// Та же SandBase-пустота, но в потоковом виде (живой дамп
/// logs/dump_2026-12-19.jsonl.1): role → пустая content → stop → `[DONE]`.
fn empty_sandbase_sse_behavior() -> MockBehavior {
    MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"completion_tokens\":0}}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

/// `tool_calls` при пустом `content` — НЕ пустой ответ: вызов инструмента и
/// есть полезный результат, ключ обязан остаться успешным.
fn tool_calls_nonstream_behavior() -> MockBehavior {
    MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"choices":[{"message":{"content":"","role":"assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"f","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#
            .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

#[tokio::test]
async fn user_combo_nonstream_empty_200_fails_over_to_second_member() {
    // ТЗ спеца (03-ответ, п.10): нестримовый HTTP 200 без контента —
    // `response_is_empty` распознаёт его ДО mark_success_for, участник
    // получает класс ProviderTransient, связка идёт ко второму. Fail в
    // метрику первого пишется ровно один раз (без двойного учёта).
    let (base_a, mock_a) = start_mock(empty_nonstream_json_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "клиент видит успех второго участника"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\":true"),
        "контент пришёл со второго участника: {text}"
    );
    assert_eq!(mock_a.chat_count(), 1, "первый участник опрошен один раз");
    assert_eq!(mock_b.chat_count(), 1, "второй участник принял запрос");

    // Метрика первого участника: ровно одна попытка и один Fail —
    // успех (mark_success_for) на пустом ответе не фиксируется.
    let s = state.metrics().series("a", "m1");
    assert_eq!(s.attempts, 1, "пустой 200 — ровно одна попытка в метрике");
    assert_eq!(s.fails, 1, "пустой 200 обязан быть Fail, а не Success");
    let sb = state.metrics().series("b", "m1");
    assert_eq!(sb.fails, 0, "второй участник успешен");

    let events = state.events().since(0);
    assert!(
        events
            .iter()
            .any(|e| e.level == "warn" && e.message.contains("пустой HTTP 200")),
        "журнал объясняет отказ участника: {:?}",
        events.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn user_combo_stream_empty_sandbase_fails_over_like_provider_transient() {
    // Потоковый вариант того же живого дефекта: проба доходит до EndOfStream,
    // пустой 200 помечает участника ProviderTransient-exhausted, и связка
    // переходит ко второму участнику внутри одного запроса.
    let (base_a, mock_a) = start_mock(empty_sandbase_sse_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let r = post_chat(
        state,
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "успех второго участника");
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\""),
        "контент пришёл со второго участника: {text}"
    );
    assert!(
        !text.contains("completion_tokens\":0"),
        "пустые кадры первого участника не должны дойти до клиента: {text}"
    );
    assert_eq!(mock_a.chat_count(), 1, "первый участник опрошен один раз");
    assert_eq!(mock_b.chat_count(), 1, "второй участник принял запрос");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tool_calls_with_empty_content_is_not_empty_200() {
    // `content:""` с `tool_calls` — законный результат (вызов инструмента),
    // а не пустой ответ: первый участник остаётся успешным, второй не опрашивается.
    let (base_a, mock_a) = start_mock(tool_calls_nonstream_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let text = body_string(r).await;
    assert!(
        text.contains("tool_calls"),
        "tool_calls — контент, ответ первого участника должен дойти: {text}"
    );
    assert_eq!(mock_a.chat_count(), 1);
    assert_eq!(
        mock_b.chat_count(),
        0,
        "второй участник не должен опрашиваться: tool_calls — не пустота"
    );
    let s = state.metrics().series("a", "m1");
    assert_eq!(s.fails, 0, "tool_calls — успех, не Fail");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sole_provider_nonstream_empty_200_retries_same_key_then_502() {
    // Одиночный путь: пустой 200 — свойство провайдера, не ключа. Ключ не
    // кулдаунится, запрос повторяется ТЕМ ЖЕ ключом до исчерпания попыток,
    // затем клиент получает 502 upstream_empty_response (а не пустой 200).
    let (base, mock) = start_mock(empty_nonstream_json_behavior()).await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::BAD_GATEWAY,
        "пустой 200 обязан стать 502, а не уйти клиенту успехом"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("upstream_empty_response"),
        "код ошибки обязателен: {text}"
    );
    assert_eq!(
        mock.chat_count(),
        2,
        "обе попытки — тем же ключом, без ротации"
    );
    assert_eq!(
        mock.auths(),
        vec!["Bearer sk-1", "Bearer sk-1"],
        "повтор строго тем же ключом"
    );
    let s = state.metrics().series("mock", "m1");
    assert_eq!(s.attempts, 2);
    assert_eq!(s.fails, 2, "каждая пустая попытка — Fail");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn busy_inside_stream_retries_same_key_without_cooldown() {
    // ТЗ 08.12.2026: «занят» внутри 200 SSE — свойство провайдера, а не ключа.
    // Шлюз не отдаёт кадр клиенту и не кулдаунит ключ: он повторяет запрос
    // ТЕМ ЖЕ ключом (иначе fill-first уйдёт на следующий и начнёт гонять пул
    // по кругу, а после каждого busy все ключи будут спать).
    let (base, mock) = start_mock_with(ok_sse_behavior(), busy_sse_behavior(), 1).await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;

    assert_eq!(
        r.status(),
        StatusCode::OK,
        "клиент должен увидеть успех повтора того же ключа"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\""),
        "контент повтора обязан дойти: {text}"
    );
    assert!(
        !text.contains("upstream_busy"),
        "кадр-ошибка первого ключа не должен уйти клиенту: {text}"
    );

    let auths = mock.auths();
    assert_eq!(auths.len(), 2, "должны быть ровно две попытки: {auths:?}");
    assert_eq!(auths[0], "Bearer sk-1");
    assert_eq!(auths[1], "Bearer sk-1", "повтор тем же ключом, не k2");
    assert!(
        state.rotation().is_available_for("mock", "k1", "m1"),
        "busy не кулдаунит ключ: серия transient живёт только в запросе"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn quota_inside_stream_switches_to_next_key() {
    // Квота/мёртвый ключ внутри уже открытого 200 SSE — отказ КЛЮЧА, а не
    // провайдера: шлюз обязан пометить ключ и взять другой, а не отдать
    // клиенту «успешный поток» с кадром insufficient_quota.
    let (base, mock) = start_mock_with(ok_sse_behavior(), quota_sse_behavior(), 1).await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;

    assert_eq!(
        r.status(),
        StatusCode::OK,
        "клиент получает поток второго ключа"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\""),
        "контент второго ключа обязан дойти: {text}"
    );
    assert!(
        !text.contains("insufficient_quota"),
        "кадр квоты не должен уйти клиенту: {text}"
    );
    let auths = mock.auths();
    assert_eq!(auths.len(), 2, "две попытки: отказ ключа и успех");
    assert_eq!(auths[0], "Bearer sk-1");
    assert_eq!(auths[1], "Bearer sk-2", "квота переключает ключ");
    assert!(
        !state.rotation().is_available_for("mock", "k1", "m1"),
        "ключ с исчерпанной квотой уходит в карантин"
    );
    let on_disk = cloud_routers_core::load_config(&dir);
    assert!(
        on_disk.providers[0].keys[0].is_active,
        "исчерпанная квота не выключает ключ на диске (он оживёт после сброса)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn server_error_retries_same_key_without_cooldown() {
    // HTTP 503 без busy-кода — тоже transient провайдера (ТЗ 08.12.2026):
    // ключ не кулдаунится, повтор идёт тем же ключом.
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(
            503,
            r#"{"error":{"message":"upstream exploded","type":"api_error"}}"#,
        ),
        1,
    )
    .await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[]}),
    )
    .await;

    assert_eq!(r.status(), StatusCode::OK, "повтор тем же ключом успешен");
    assert_eq!(mock.chat_count(), 2, "ровно две попытки");
    let auths = mock.auths();
    assert_eq!(auths[0], "Bearer sk-1");
    assert_eq!(auths[1], "Bearer sk-1", "503 не переключает ключ");
    assert!(
        state.rotation().is_available("mock", "k1"),
        "transient не кулдаунит ключ"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// «Занято», но кадр busy приходит ПОЗДНО: как очередь 100milionseek —
/// сначала десятки секунд `: waiting for the model`, и только потом ошибка.
///
/// Мок режет тело по 48 байт с задержкой 100 мс на чанк: 20 комментариев
/// (560 байт ≈ 12 чанков) дают ~1.2 с до кадра-ошибки.
fn late_busy_sse_behavior() -> MockBehavior {
    let mut body = String::new();
    for _ in 0..20 {
        body.push_str(": waiting for the model\n\n");
    }
    body.push_str(
        "data: {\"error\":{\"message\":\"The service is busy right now.\",\"type\":\"server_error\",\"code\":\"upstream_busy\"}}\n\n",
    );
    MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_chunk_delay_ms: 100,
        chat_body: body.into_bytes(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

/// Чистая очередь: только SSE-комментарии, ни одного `data:`-кадра.
/// Так апстрим держит модель в очереди, пока не освободится слот.
fn queue_only_sse_behavior() -> MockBehavior {
    let mut body = String::new();
    for _ in 0..20 {
        body.push_str(": waiting for the model\n\n");
    }
    MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_chunk_delay_ms: 100,
        chat_body: body.into_bytes(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

#[tokio::test]
async fn queue_only_prefix_at_hard_cap_is_retried_as_busy() {
    // Вердикт эксперта 02.12.2026: если к потолку пробы в префиксе ТОЛЬКО
    // SSE-комментарии (`: waiting for the model`) и ни одного `data:`-кадра,
    // это очередь апстрима, а не размышление модели. Поток клиенту ещё не
    // отдан — очередь считается занятостью, и попытка повторяется.
    // Thinking-модель присылает `data:` role-чанк или молчит (пустой префикс
    // под правило не попадает).
    let (base, mock) = start_mock_with(ok_sse_behavior(), queue_only_sse_behavior(), 1).await;
    let (state, dir) = state_for_retry(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
        RetryConfig {
            max_attempts: 3,
            base_delay_ms: 10,
            max_delay_ms: 10,
            jitter_percent: 0,
            max_total_secs: 1,
            probe_hard_cap_secs: 1,
            ..Default::default()
        },
    );

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;

    assert_eq!(r.status(), StatusCode::OK);
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\""),
        "клиент должен получить поток повтора: {text}"
    );
    assert!(
        !text.contains("waiting for the model"),
        "комментарии очереди не должны уйти клиенту: {text}"
    );
    assert_eq!(
        mock.chat_count(),
        2,
        "первая попытка — очередь без данных, вторая — успех"
    );
    let auths = mock.auths();
    assert_eq!(auths[0], "Bearer sk-1");
    assert_eq!(
        auths[1], "Bearer sk-1",
        "очередь — transient провайдера: повтор тем же ключом"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn late_busy_frame_is_retried_instead_of_forwarded_for_sole_provider() {
    // Регресс живой жалобы 02.12.2026 (ZCode «Model request failed»,
    // TraceID hydrate-trace). Очередь 100milionseek присылает busy-кадр
    // позже «разумного» потолка, и пока потолок пробы урезался остатком
    // бюджета (живой лог: сдалась за 37 с), поток уходил клиенту как 200 —
    // повтор становился невозможен. Теперь единственный путь пробует до
    // полного `probe_hard_cap` и повторяет ТЕМ ЖЕ ключом (transient — вина
    // провайдера, ключ не кулдаунится).
    //
    // `max_total_secs=1` намеренно меньше времени до busy-кадра (~1.2 с):
    // старая семантика сдалась бы по бюджету и отдала поток как есть.
    let (base, mock) = start_mock_with(ok_sse_behavior(), late_busy_sse_behavior(), 1).await;
    let (state, dir) = state_for_retry(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
        RetryConfig {
            max_attempts: 3,
            base_delay_ms: 10,
            max_delay_ms: 10,
            jitter_percent: 0,
            max_total_secs: 1,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;

    assert_eq!(r.status(), StatusCode::OK);
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\""),
        "клиент должен получить поток повтора: {text}"
    );
    assert!(
        !text.contains("upstream_busy"),
        "поздний busy-кадр не должен уйти клиенту: {text}"
    );
    assert_eq!(
        mock.chat_count(),
        2,
        "первая попытка — поздний busy, вторая — успех"
    );
    let auths = mock.auths();
    assert_eq!(auths[0], "Bearer sk-1");
    assert_eq!(auths[1], "Bearer sk-1", "поздний busy не переключает ключ");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn all_keys_busy_returns_429_with_original_code() {
    // Провайдер занят на всех попытках → клиент получает честный 429: его
    // ретраят все IDE (и ZCode — без патча бандла). Исходный код апстрима
    // сохраняется. Ключи при этом не перебираются и не кулдаунятся.
    let (base, mock) = start_mock(busy_sse_behavior()).await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;

    assert_eq!(
        r.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "наружу обязан быть 429"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("rate_limit_error"),
        "тип ошибки OpenAI-формы: {text}"
    );
    assert!(
        text.contains("upstream_busy"),
        "исходный код не теряется: {text}"
    );
    assert!(
        text.contains("The service is busy"),
        "текст апстрима сохранён: {text}"
    );
    assert_eq!(mock.chat_count(), 2, "обе попытки — по лимиту max_attempts");
    let auths = mock.auths();
    assert_eq!(
        auths,
        vec!["Bearer sk-1".to_string(), "Bearer sk-1".to_string()],
        "busy не перебирает ключи: повтор тем же"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn late_upstream_error_frame_is_rewritten_to_retryable_code() {
    // Живой случай 30.11.2026: заголовки 200 уже отданы, поэтому заменить
    // статус на 429 нельзя. Кадр отказа переписывается в `rate_limit_error` —
    // ZCode знает этот код как retryable:true.
    let (base, mock) = start_mock(late_upstream_error_sse_behavior()).await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;

    assert_eq!(
        r.status(),
        StatusCode::OK,
        "заголовки уже отданы как HTTP 200"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("\"content\":\"ok\""),
        "контент до ошибки сохранён: {text}"
    );
    assert!(text.contains("rate_limit_error"), "код переписан: {text}");
    assert!(
        !text.contains("\"code\":\"upstream_error\""),
        "неизвестный код не ушёл: {text}"
    );
    assert!(
        text.contains("исходный код upstream_error"),
        "диагностика сохранена: {text}"
    );
    assert_eq!(
        mock.chat_count(),
        1,
        "ретраев по ключам нет: поток уже отдан"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn busy_key_is_not_deactivated_and_not_cooled_down() {
    // «Занято» — не вина ключа: выключать его на диске нельзя, иначе одна
    // перегрузка провайдера «сожгла» бы все ключи пользователя. Кулдаун ключу
    // тоже не нужен (ТЗ 08.12.2026): серия transient живёт внутри запроса.
    let (base, _mock) = start_mock(busy_sse_behavior()).await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    // Одна попытка: проверяем состояние ключа после «занято», а не серию
    // повторов (иначе после первого отказа включится keep-alive-поток).
    state
        .update_config(|c| {
            c.retry.max_attempts = 1;
            Ok(())
        })
        .expect("config");

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);

    let on_disk = cloud_routers_core::load_config(&dir);
    assert!(
        on_disk.providers[0].keys[0].is_active,
        "ключ обязан остаться включённым"
    );
    assert!(
        state.rotation().is_available("mock", "k1"),
        "ключ остаётся живым: transient — свойство провайдера"
    );
    assert!(
        state.rotation().is_available_for("mock", "k1", "m1"),
        "модель не кулдаунится: повтор тем же ключом решает серия в запросе"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn spending_limit_402_is_not_deactivated() {
    // Живой случай 07.12.2026 (LLMTR): 402 `spending_limit_exceeded` на живой
    // ключ → шлюз считал его мёртвым и выключал на диске навсегда. Payment
    // required — исчерпанный лимит: ключ обязан остаться активным в конфиге,
    // а ждать — в кулдауне исчерпанной квоты.
    let (base, _mock) = start_mock(MockBehavior {
        chat_status: 402,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"error":{"message":"This API key's spending limit has been reached","code":"spending_limit_exceeded"}}"#
            .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    state
        .update_config(|c| {
            c.retry.max_attempts = 1;
            Ok(())
        })
        .expect("config");

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::PAYMENT_REQUIRED);

    let on_disk = cloud_routers_core::load_config(&dir);
    assert!(
        on_disk.providers[0].keys[0].is_active,
        "ключ с исчерпанным лимитом обязан остаться включённым на диске"
    );
    assert!(
        !state.rotation().is_available("mock", "k1"),
        "ключ уходит в карантин исчерпанной квоты, но не выключается"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cloudflare_html_403_does_not_deactivate_key() {
    // Живой случай 08.12.2026 (foglare через релей vercel): апстрим за
    // Cloudflare отвечал 403 HTML «Attention Required!», шлюз считал ключ
    // мёртвым и выключал его на диске навсегда. HTML-интерстишиал приходит
    // ДО API — ключ не проверялся; виноват канал (CdnBlocked).
    let (base, _mock) = start_mock(MockBehavior {
        chat_status: 403,
        chat_content_type: "text/html".into(),
        chat_body: br#"<!DOCTYPE html><html><head><title>Attention Required! | Cloudflare</title></head><body><center><h1>error code: 1010</h1></center></body></html>"#
            .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    state
        .update_config(|c| {
            c.retry.max_attempts = 1;
            Ok(())
        })
        .expect("config");

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);

    let on_disk = cloud_routers_core::load_config(&dir);
    assert!(
        on_disk.providers[0].keys[0].is_active,
        "ключ за CDN-блоком обязан остаться включённым на диске"
    );
    let keys = state.config().providers[0].keys.clone();
    let remaining = state
        .rotation()
        .min_cooldown_remaining_for("mock", &keys, None, Some("m1"))
        .expect("кулдаун выставлен");
    assert!(
        remaining <= std::time::Duration::from_secs(121),
        "кулдаун CDN-блока — 120 с (CdnBlocked), а не часовой 401-ный: {remaining:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cdn_block_does_not_try_other_keys() {
    // CdnBlocked — свойство канала, а не ключа: второй ключ пойдёт в тот же
    // заблокированный релей и получит тот же интерстишиал. Поэтому в одиночном
    // пути не перебираем пул, а сразу отдаём 403 клиенту (ТЗ 08.12.2026).
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior {
            chat_status: 403,
            chat_content_type: "text/html".into(),
            chat_body: concat!(
                "<!DOCTYPE html><html><head><title>Attention Required! | Cloudflare</title></head>",
                "<body><h1>error code: 1020</h1></body></html>"
            )
            .as_bytes()
            .to_vec(),
            models_body: models_body_json(),
            ..Default::default()
        },
        1,
    )
    .await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;

    assert_eq!(
        r.status(),
        StatusCode::FORBIDDEN,
        "клиент видит блок канала"
    );
    assert_eq!(
        mock.chat_count(),
        1,
        "CDN-блок не перебирает ключи: второй в тот же канал не идёт"
    );
    let auths = mock.auths();
    assert_eq!(auths, vec!["Bearer sk-1".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_deployment_disabled_does_not_burn_keys_or_lie_to_client() {
    // Живой случай 10.12.2026: Vercel-релей мёртв (DEPLOYMENT_DISABLED,
    // 402 plain-text до воркера). Провайдер не вызывался, но шлюз писал
    // «квота/баланс исчерпаны», клиенту отдавал insufficient_quota и
    // перебирал весь пул ключей по мёртвому релею — комбо висло, владелец
    // чинил живые ключи. Требуем: один вызов, ключ на диске жив, ответ
    // клиенту — не insufficient_quota и называет релей.
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior {
            chat_status: 402,
            chat_body: b"Payment required\n\nDEPLOYMENT_DISABLED\n\narn1::test-123\n".to_vec(),
            ..Default::default()
        },
        1,
    )
    .await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );
    let relay_base = base.clone();
    state
        .update_config(move |c| {
            // Провайдер идёт через релей, а слот релея смотрит на мок:
            // gateway шлёт запрос на `{slot.url}/api/gateway/chat/completions`
            // с x-target-url — мок отвечает тем же plain-text 402, что
            // живая платформа Vercel. Сеть на настоящий vercel.app в тесте
            // не ходим.
            c.relays.push(cloud_routers_core::config::RelaySlot {
                id: "vercel".into(),
                kind: cloud_routers_core::config::RELAY_KIND_VERCEL.into(),
                url: Some(relay_base),
                relay_secret: Some("tok".into()),
                ..Default::default()
            });
            c.providers[0].relay_id = Some("vercel".into());
            c.retry.max_attempts = 1;
            Ok(())
        })
        .expect("config");

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    let status = r.status();
    let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();

    assert_eq!(
        mock.chat_count(),
        1,
        "мёртвый релей не перебирает пул ключей: {text}"
    );
    assert!(
        !text.contains("insufficient_quota"),
        "клиенту нельзя врать про квоту ключа, когда мёртв релей: {text}"
    );
    assert!(
        text.to_lowercase().contains("релей") || text.to_lowercase().contains("relay"),
        "ответ клиенту обязан называть релей как причину: {text}"
    );
    assert!(
        status == StatusCode::BAD_GATEWAY || status == StatusCode::SERVICE_UNAVAILABLE,
        "отказ канала — 502/503, а не {status}: {text}"
    );
    let on_disk = cloud_routers_core::load_config(&dir);
    assert!(
        on_disk.providers[0].keys.iter().all(|k| k.is_active),
        "ключи обязаны остаться включёнными на диске"
    );
    let _ = dir;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn healthy_stream_passes_through_probe_unchanged() {
    // Проба не имеет права ни задержать, ни испортить здоровый поток:
    // байты доходят те же, в том же порядке, с тем же content-type.
    let (base, _mock) = start_mock(MockBehavior {
        chat_chunk_delay_ms: 20,
        ..ok_sse_behavior()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    assert!(
        !r.headers().contains_key(axum::http::header::CONTENT_LENGTH),
        "у потока не может быть content-length"
    );
    let text = body_string(r).await;
    assert!(text.contains("\"ok\""), "{text}");
    assert!(
        text.contains("[DONE]"),
        "маркер завершения обязан дойти: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn first_frame_unknown_error_is_an_honest_error_not_a_stream() {
    // Раньше этот случай отдавался клиенту «как есть»: 200 + кадр с ошибкой.
    // Это выдавало отказ за успех: ключ помечался здоровым, а клиент получал
    // поток без ответа. До клиента не ушло ни байта — значит исход можно
    // заменить честной ошибкой (и повторить запрос, если бюджет разрешает).
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: concat!(
            "data: {\"error\":{\"message\":\"some vendor thing\",\"code\":\"vendor_specific\"}}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::BAD_GATEWAY,
        "кадр с ошибкой в первом кадре — не 200-поток"
    );
    let content_type = r
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        !content_type.contains("text/event-stream"),
        "ошибка не маскируется под поток: {content_type}"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("some vendor thing"),
        "текст апстрима сохранён: {text}"
    );
    assert_eq!(
        mock.chat_count(),
        2,
        "обе попытки бюджета израсходованы, затем честный отказ"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn non_stream_json_is_untouched_by_probe() {
    // Нестримовый ответ проба не трогает вообще: это другой путь.
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"ok":true}"#.to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body_string(r).await, r#"{"ok":true}"#);
    assert_eq!(mock.chat_count(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn google_numeric_503_inside_stream_retries_same_key() {
    // Живая форма Google (01.12.2026): HTTP 200, в потоке кадр с числовым
    // `code: 503` и `status: "UNAVAILABLE"`. Это «занято», а не «неизвестная
    // ошибка»: шлюз обязан уйти в повтор, а не отдавать кадр клиенту.
    // Ключ при этом не кулдаунится — transient лечится серией в запросе.
    let (base, mock) =
        start_mock_with(ok_sse_behavior(), google_unavailable_sse_behavior(), 1).await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;

    assert_eq!(
        r.status(),
        StatusCode::OK,
        "клиент должен увидеть успех повтора"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\""),
        "контент повтора обязан дойти: {text}"
    );
    assert!(
        !text.contains("UNAVAILABLE"),
        "кадр-ошибка первой попытки не должен уйти клиенту: {text}"
    );
    let auths = mock.auths();
    assert_eq!(auths.len(), 2, "ровно две попытки");
    assert_eq!(auths[0], "Bearer sk-1");
    assert_eq!(auths[1], "Bearer sk-1", "повтор тем же ключом");
    assert!(
        state.rotation().is_available_for("mock", "k1", "m1"),
        "«занято» не даёт кулдаун: ключ и модель остаются доступными"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn google_numeric_503_without_status_retries_same_key() {
    // Числовой код без `status`: класс тот же (503 — transient). Вторая форма
    // встречается у релеев, которые вырезают gRPC-имя из тела.
    let behavior = MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_chunk_delay_ms: 50,
        chat_body: concat!("data: {\"error\":{\"code\":503,\"message\":\"high demand\"}}\n\n")
            .as_bytes()
            .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    };
    let (base, mock) = start_mock_with(ok_sse_behavior(), behavior, 1).await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;

    assert_eq!(r.status(), StatusCode::OK);
    let text = body_string(r).await;
    assert!(text.contains("\"ok\""), "услуга повтора доставлена: {text}");
    let auths = mock.auths();
    assert_eq!(auths.len(), 2, "ровно две попытки");
    assert_eq!(auths[0], "Bearer sk-1");
    assert_eq!(auths[1], "Bearer sk-1", "повтор тем же ключом");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn late_google_numeric_503_is_rewritten_after_content() {
    // Если «занято» пришло ПОСЛЕ первого контентного кадра, failover уже
    // невозможен (заголовки 200 ушли клиенту). Единственный доступный канал —
    // переписать кадр в ретраибельный код: ZCode увидит rate_limit_error и
    // повторит запрос сам.
    let behavior = MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_chunk_delay_ms: 50,
        chat_body: concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: {\"error\":{\"code\":503,\"message\":\"This model is currently experiencing high demand.\",",
            "\"status\":\"UNAVAILABLE\"}}\n\n"
        )
        .as_bytes()
        .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    };
    let (base, _mock) = start_mock(behavior).await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;

    assert_eq!(
        r.status(),
        StatusCode::OK,
        "контент уже пошёл — статус не переиграть"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("\"content\":\"ok\""),
        "контент сохранён: {text}"
    );
    assert!(
        text.contains("rate_limit_error"),
        "поздний числовой 503 переписан в ретраибельный код: {text}"
    );
    assert!(
        !text.contains("\"code\":503"),
        "числовой код не уходит клиенту: {text}"
    );
    assert!(
        text.contains("исходный код 503"),
        "диагностика сохранена: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn empty_200_sse_is_retried_on_same_key() {
    // «Пустой 200»: апстрим принял запрос, но закрыл поток, не отдав ни байта
    // (PassReason::EndOfStream). Клиенту это уходить не должно — это
    // transient-отказ провайдера: повтор тем же ключом, без кулдауна.
    let (base, mock) = start_mock_with(
        ok_sse_behavior(),
        MockBehavior {
            chat_status: 200,
            chat_content_type: "text/event-stream".into(),
            chat_body: Vec::new(),
            models_body: models_body_json(),
            ..Default::default()
        },
        1,
    )
    .await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "поток повтора доставлен");
    let text = body_string(r).await;
    assert!(
        text.contains("\"ok\""),
        "клиент получил данные, а не тишину: {text}"
    );
    assert_eq!(mock.chat_count(), 2, "пустой 200 обязан уйти в повтор");
    let auths = mock.auths();
    assert_eq!(auths[0], "Bearer sk-1");
    assert_eq!(
        auths[1], "Bearer sk-1",
        "пустой 200 — transient провайдера: ключ не меняем"
    );
    assert!(
        state.rotation().is_available_for("mock", "k1", "m1"),
        "пустой 200 не кулдаунит ключ"
    );
    assert!(
        state.rotation().is_available_for("mock", "k2", "m1"),
        "второй ключ вообще не участвовал"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn all_keys_cooling_down_stream_gets_keepalive_then_error_frame() {
    // Клиент ждёт: ключи в честном кулдауне. До первой дельты апстрима
    // заголовки ещё не отданы, поэтому шлюз обязан ответить 200 SSE с
    // комментарием-keep-alive, а финальную ошибку прислать кадром data:
    // (SseReducer клиента уже превращает это в InStreamError).
    let (base, mock) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    state.rotation().mark_failure(
        "mock",
        "k1",
        cloud_routers_core::keys::FailureKind::KeyRateLimit,
        None,
    );

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "до дельты отвечаем 200 SSE");
    let ct = r
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.contains("text/event-stream"), "тип ответа: {ct}");
    let text = body_string(r).await;
    assert!(
        text.contains(": gateway retry"),
        "keep-alive комментарий: {text}"
    );
    assert!(
        text.contains("\"error\""),
        "финальная ошибка кадром: {text}"
    );
    assert_eq!(mock.chat_count(), 0, "в спящий ключ ни одного запроса");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn long_quota_cooldown_fails_fast_with_retry_after() {
    // Живой случай 07.12.2026 (LLMTR): 429 с `Retry-After: 76353` и
    // `details.reason = free_quota_exhausted`. Раньше шлюз спал 20 попыток
    // по `max_delay_ms` (~40 минут) и лишь потом отдавал ошибку, а стрим всё
    // это время держал 200 SSE с keep-alive — в IDE «вечное ожидание».
    // Теперь: одно обращение к апстриму, сразу отказ клиенту, срок — в
    // `Retry-After`, текст провайдера (с датой) — в теле.
    let (base, mock) = start_mock_with(
        ok_sse_behavior(),
        MockBehavior {
            chat_status: 429,
            chat_content_type: "application/json".into(),
            chat_body: concat!(
                r#"{"error":{"message":"Free models are busy right now. "#,
                r#"Please try again after 2026-12-08 15:56 UTC.","#,
                r#""type":"rate_limit_error","details":{"reason":"free_quota_exhausted","#,
                r#""retryAfterSeconds":76353}}}"#
            )
            .as_bytes()
            .to_vec(),
            chat_headers: vec![("retry-after".into(), "76353".into())],
            models_body: models_body_json(),
            ..Default::default()
        },
        1,
    )
    .await;
    let (state, dir) = state_for_retry(
        &base,
        vec![key("k1", "sk-1", true)],
        RetryConfig {
            // Пять попыток с паузой 1 с: если бы fail-fast не сработал, тест
            // провисел бы ~4 с и упал на проверке времени.
            max_attempts: 5,
            base_delay_ms: 1,
            max_delay_ms: 1_000,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );

    let started = std::time::Instant::now();
    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    let elapsed = started.elapsed();

    let status = r.status();
    let ra = r
        .headers()
        .get(axum::http::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let text = body_string(r).await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "клиент обязан получить 429 сразу, а не вечное ожидание"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "ответ сразу, без сна-цикла: {elapsed:?}"
    );
    assert_eq!(
        ra.as_deref(),
        Some("76353"),
        "срок провайдера проброшен в Retry-After"
    );
    assert_eq!(
        mock.chat_count(),
        1,
        "одно обращение к апстриму: повторов в спящий ключ нет"
    );
    assert!(
        text.contains("2026-12-08 15:56 UTC"),
        "текст провайдера доходит до клиента: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sole_path_stops_waiting_after_sole_max_total_secs() {
    // F1: у одиночного пути нет failover, и раньше он мог спать `max_attempts`
    // раз по кулдауну ключей — клиент в IDE видел «вечное ожидание». Теперь
    // фаза до первого содержательного байта ограничена `sole_max_total_secs`:
    // по истечении — честный 504 с названием настройки, а не тишина.
    let (base, mock) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_for_retry(
        &base,
        vec![key("k1", "sk-1", true)],
        RetryConfig {
            max_attempts: 4,
            base_delay_ms: 1,
            max_delay_ms: 1_000,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            sole_max_total_secs: 1,
            ..Default::default()
        },
    );
    // Ключ спит 30 с — без потолка запрос спал бы 4 раза по секунде.
    state.rotation().mark_failure(
        "mock",
        "k1",
        cloud_routers_core::keys::FailureKind::KeyRateLimit,
        Some(std::time::Duration::from_secs(30)),
    );

    let started = std::time::Instant::now();
    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    let elapsed = started.elapsed();

    assert_eq!(
        r.status(),
        StatusCode::GATEWAY_TIMEOUT,
        "потолок ожидания — 504, а не общая 503"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("sole_max_total_secs") && text.contains("1 с"),
        "текст называет настройку и срок: {text}"
    );
    assert!(
        elapsed < std::time::Duration::from_millis(2_500),
        "ожидание обрезано потолком: {elapsed:?}"
    );
    assert_eq!(
        mock.chat_count(),
        0,
        "провайдера даже не спрашивали: ключ спал"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rate_limit_reset_header_sets_retry_after() {
    // E5: срок лимита приходит не только в `Retry-After`, но и в
    // `X-RateLimit-Reset*` (OpenAI/Groq: `6m0s`, `2.5s`). Раньше такие 429
    // спали по своей формуле (60 с), игнорируя названный провайдером срок.
    let (base, mock) = start_mock_with(
        ok_sse_behavior(),
        MockBehavior {
            chat_status: 429,
            chat_content_type: "application/json".into(),
            chat_body: br#"{"error":{"message":"Rate limit reached","type":"rate_limit_error"}}"#
                .to_vec(),
            chat_headers: vec![
                ("x-ratelimit-reset-requests".into(), "6m0s".into()),
                ("x-ratelimit-reset-tokens".into(), "7s".into()),
            ],
            models_body: models_body_json(),
            ..Default::default()
        },
        1,
    )
    .await;
    let (state, dir) = state_for_retry(
        &base,
        vec![key("k1", "sk-1", true)],
        RetryConfig {
            // Одна попытка: 429 по лимиту ключа не повторяется тем же ключом.
            max_attempts: 1,
            base_delay_ms: 1,
            max_delay_ms: 1,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );

    let started = std::time::Instant::now();
    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    let elapsed = started.elapsed();

    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "лимит — 429");
    assert_eq!(
        r.headers()
            .get(axum::http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("7"),
        "срок из X-RateLimit-Reset* доходит до клиента"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "ответ сразу, по названному сроку спит ключ: {elapsed:?}"
    );
    assert_eq!(mock.chat_count(), 1, "повторов не было");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_member_remembered_413_skips_only_big_requests() {
    // E3/B11: 413 у foglare — это «слишком большой контекст», а не сломанный
    // участник. Шлюз запоминает размер: следующий запрос того же размера не
    // тратит попытку на заведомый отказ, а короткий вопрос идёт к участнику
    // снова (один большой контекст не «банит» провайдера).
    let (base_a, mock_a) = start_mock_with(
        ok_sse_behavior(),
        MockBehavior::error(413, r#"{"error":{"message":"payload too large"}}"#),
        1,
    )
    .await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    let big = "x".repeat(64 * 1024);
    let big_request = serde_json::json!({
        "model": "fast",
        "messages": [{"role": "user", "content": big}],
        "stream": true
    });

    let r = post_chat(state.clone(), big_request.clone()).await;
    assert_eq!(r.status(), StatusCode::OK, "первый большой принял b");
    assert_eq!(mock_a.chat_count(), 1, "a получил 413 ровно один раз");
    assert_eq!(mock_b.chat_count(), 1, "b отдал поток");
    assert!(
        state.member_health().cooling("a", "m1").is_none(),
        "413 не карантин"
    );
    assert!(
        state.member_health().rejected_above("a", "m1").is_some(),
        "размер отвергнутого запроса запомнен"
    );

    let r = post_chat(state.clone(), big_request).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        mock_a.chat_count(),
        1,
        "тот же размер: a пропущен без сетевой попытки"
    );
    assert_eq!(mock_b.chat_count(), 2, "большой запрос снова принял b");

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        mock_a.chat_count(),
        2,
        "короткий запрос к a снова идёт: порог не делает его калекой"
    );
    assert_eq!(mock_b.chat_count(), 2, "b больше не нужен");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn busy_status_with_busy_code_is_treated_as_busy_not_server_error() {
    // Живой случай 100milionseek (26.11.2026): тот же смысл приходит и обычным
    // статусом 503 с телом `code=upstream_busy`. Это «занято», а не поломка:
    // повтор тем же ключом и 429 наружу, чтобы клиент ретраил штатно.
    let (base, mock) = start_mock_with(
        ok_sse_behavior(),
        MockBehavior {
            chat_status: 503,
            chat_content_type: "application/json".into(),
            chat_body: concat!(
                r#"{"error":{"code":"upstream_busy","message":"The service is busy right now.","#,
                r#""type":"server_error"}}"#
            )
            .as_bytes()
            .to_vec(),
            models_body: models_body_json(),
            ..Default::default()
        },
        1,
    )
    .await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;

    assert_eq!(r.status(), StatusCode::OK, "повтор отдал поток");
    assert_eq!(
        mock.chat_count(),
        2,
        "503 с busy-кодом повторяется тем же ключом"
    );
    let auths = mock.auths();
    assert_eq!(auths[0], "Bearer sk-1");
    assert_eq!(auths[1], "Bearer sk-1", "ключ не переключается");
    assert!(
        state.rotation().is_available_for("mock", "k1", "m1"),
        "busy не кулдаунит ключ и модель"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn busy_status_on_all_keys_returns_429_not_503() {
    let (base, _mock) = start_mock(MockBehavior {
        chat_status: 503,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"error":{"code":"upstream_busy","message":"The service is busy right now.","type":"server_error"}}"#.to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    // Одна попытка: статус после отказа апстрима, без keep-alive-цикла.
    state
        .update_config(|c| {
            c.retry.max_attempts = 1;
            Ok(())
        })
        .expect("config");

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "наружу 429, а не 503: клиент обязан понять, что это ретраибельно"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("upstream_busy"),
        "код апстрима сохранён: {text}"
    );
    assert!(
        text.contains("rate_limit_error"),
        "тип OpenAI-формы: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn plain_503_without_busy_code_stays_server_error() {
    // Обычный 5xx без busy-кода не должен притворяться «занято»: иначе любая
    // поломка провайдера получила бы 5-секундный кулдаун и бесконечные ретраи.
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 503,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"error":{"message":"upstream exploded","type":"api_error"}}"#.to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    // Одна попытка: проверяем сохранение статуса 5xx, а не серию повторов.
    state
        .update_config(|c| {
            c.retry.max_attempts = 1;
            Ok(())
        })
        .expect("config");

    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    assert_eq!(
        r.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "статус апстрима сохранён"
    );
    let text = body_string(r).await;
    assert!(text.contains("api_error"), "тип остался серверным: {text}");
    assert_eq!(mock.chat_count(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn hard_quota_exhausts_all_keys_without_time_retries() {
    // Эксперт (б): 429 insufficient_quota — это мёртвая квота, а не busy.
    // Каждый ключ проверяется РОВНО один раз, без пауз и backoff.
    let (base, mock) = start_mock(MockBehavior::error(
        429,
        r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota","code":"insufficient_quota"}}"#,
    ))
    .await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
    );
    let started = std::time::Instant::now();
    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "квота не должна ждать временных ретраев: {elapsed:?}"
    );
    assert_eq!(
        r.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "исходный 429 сохранён"
    );
    assert_eq!(
        mock.chat_count(),
        2,
        "по одному обращению на ключ, без повторов во времени"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Интерновское тело голого `429 quota_exceeded` (201 байт, 10.12.2026).
const INTERN_UNHINTED_QUOTA: &str = r#"{"error":{"message":"quota exceeded","type":"quota_exceeded","param":null,"code":"quota_exceeded","trace_id":"t"},"request_id":"r"}"#;

#[tokio::test]
async fn two_unhinted_quota_exceeded_stop_key_cascade_and_preserve_remaining_keys() {
    // ТЗ спеца 10.12.2026 (09): два разных ключа подряд словили неподсказанный
    // `429 quota_exceeded` в одном запросе — перебор останавливаем: k3/k4 в эту
    // секунду не трогаем (волна перегруза апстрима сожгла бы все аккаунты).
    let (base, mock) = start_mock(MockBehavior::error(429, INTERN_UNHINTED_QUOTA)).await;
    let keys = vec![
        key("k1", "sk-1", true),
        key("k2", "sk-2", true),
        key("k3", "sk-3", true),
        key("k4", "sk-4", true),
    ];
    let (state, dir) = state_for_retry(
        &base,
        keys,
        RetryConfig {
            max_attempts: 20,
            base_delay_ms: 1,
            max_delay_ms: 5,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );
    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[]}),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "каскад стопорится, а не спит кулдауны по кругу: {elapsed:?}"
    );
    assert_eq!(
        r.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "исходный 429 сохранён"
    );
    assert_eq!(
        mock.chat_count(),
        2,
        "ровно два ключа получили отказ — перебор остановлен до k3"
    );
    let rot = state.rotation();
    for id in ["k1", "k2"] {
        let cd = rot
            .cooldown_remaining("mock", id)
            .expect("отказавший ключ в кулдауне");
        assert!(
            cd.as_secs() >= 58 && cd.as_secs() <= 60,
            "{id}: ступень 1 мягкой эскалации ~60 с, осталось {cd:?}"
        );
    }
    for id in ["k3", "k4"] {
        assert!(
            rot.cooldown_remaining("mock", id).is_none(),
            "{id}: нетронутый ключ обязан остаться чистым"
        );
    }
    assert_eq!(mock.auths().len(), 2, "обращения были именно к k1 и k2");
    let _ = std::fs::remove_dir_all(&dir);

    // Контроль: отказ только первого ключа не мешает живому второму ответить.
    let (base2, mock2) = start_mock_with(
        ok_sse_behavior(),
        MockBehavior::error(429, INTERN_UNHINTED_QUOTA),
        1,
    )
    .await;
    let (state2, dir2) = state_for_retry(
        &base2,
        vec![
            key("k1", "sk-1", true),
            key("k2", "sk-2", true),
            key("k3", "sk-3", true),
        ],
        RetryConfig {
            max_attempts: 20,
            base_delay_ms: 1,
            max_delay_ms: 5,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );
    let r2 = post_chat(state2, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    assert_eq!(r2.status(), StatusCode::OK, "k2 живой — запрос проходит");
    assert_eq!(mock2.chat_count(), 2, "отказ k1, успех k2");
    let _ = std::fs::remove_dir_all(&dir2);
}

#[tokio::test]
async fn rate_limit_reset_prefers_second_level_bucket_over_subsecond_unused_bucket() {
    // Баг №3 ТЗ спеца: `20ms` от полного соседнего бакета не должен побеждать
    // `6m0s`; `Retry-After: 0` не должен глушить валидный `X-RateLimit-Reset`.
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 429,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"error":{"message":"Rate limit reached","type":"rate_limit_error"}}"#
            .to_vec(),
        chat_headers: vec![
            ("retry-after".into(), "0".into()),
            ("x-ratelimit-reset-requests".into(), "6m0s".into()),
            ("x-ratelimit-reset-tokens".into(), "20ms".into()),
        ],
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for_retry(
        &base,
        vec![key("k1", "sk-1", true)],
        RetryConfig {
            max_attempts: 1,
            base_delay_ms: 1,
            max_delay_ms: 1,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );
    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        r.headers()
            .get(axum::http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("360"),
        "срок — секундной бакет 6m0s, а не 20ms и не ноль"
    );
    assert_eq!(mock.chat_count(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diagnostic_4xx_logs_whitelisted_rate_headers_only_and_never_auth() {
    use axum::http::HeaderMap;
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", "120".parse().unwrap());
    headers.insert("x-ratelimit-reset-requests", "6m0s".parse().unwrap());
    headers.insert("cf-ray", "abc123".parse().unwrap());
    headers.insert("authorization", "Bearer SECRETTOKEN".parse().unwrap());
    headers.insert("x-api-key", "SECRETKEY".parse().unwrap());
    headers.insert("cookie", "session=SECRET".parse().unwrap());
    headers.insert("set-cookie", "id=SECRET".parse().unwrap());
    let line = crate::proxy::format_whitelisted_rate_headers(&headers);
    assert!(
        line.contains("retry-after=120"),
        "виден retry-after: {line}"
    );
    assert!(
        line.contains("x-ratelimit-reset-requests=6m0s"),
        "виден x-ratelimit-*: {line}"
    );
    assert!(line.contains("cf-ray=abc123"), "виден cf-ray: {line}");
    for forbidden in [
        "authorization",
        "x-api-key",
        "cookie",
        "SECRETTOKEN",
        "SECRETKEY",
        "SECRET",
    ] {
        assert!(
            !line
                .to_ascii_lowercase()
                .contains(&forbidden.to_ascii_lowercase()),
            "среда утечки {forbidden}: {line}"
        );
    }
    // Источник срока — отдельный ярлык для лога (без него «21600» не отличить
    // от дефолта шлюза, 10.12.2026).
    assert_eq!(
        crate::proxy::RetrySource::HeaderRetryAfter.label(),
        "header:retry-after"
    );
    assert_eq!(
        crate::proxy::RetrySource::HeaderReset.label(),
        "header:ratelimit-reset"
    );
    assert_eq!(crate::proxy::RetrySource::Body.label(), "body");
    assert_eq!(crate::proxy::RetrySource::None.label(), "none");
}

#[tokio::test]
async fn all_keys_terminal_without_upstream_attempt_returns_skipped_and_does_not_clobber_last() {
    // Баг №1 ТЗ спеца: повторный заход в терминально спящего участника
    // (`attempted` пуст) обязан вернуть `skipped`, а не
    // `exhausted_by(KeysExhausted)`: иначе связка помечает его «испробованным»,
    // перетирает реальную ошибку предыдущего участника синтетикой 402 и
    // накручивает карантин MemberHealth без единого похода в сеть.
    let (base_a, mock_a) = start_mock(MockBehavior::error(
        503,
        r#"{"error":{"message":"upstream busy"}}"#,
    ))
    .await;
    let (base_b, mock_b) = start_mock(MockBehavior::error(429, INTERN_UNHINTED_QUOTA)).await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        1,
    );
    // Участник B терминально исчерпан ДО запроса: три жёстких отказа подряд.
    for _ in 0..3 {
        state.rotation().mark_failure_for(
            "b",
            "kb1",
            cloud_routers_core::FailureKind::QuotaExceededUnhinted,
            None,
            None,
        );
    }
    assert!(
        state.rotation().all_keys_terminal_for(
            "b",
            &state.config().providers[1].keys,
            None,
            Some("m1")
        ),
        "предусловие: B терминален"
    );
    let health_before = state.member_health().snapshot();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[]}),
    )
    .await;
    // A отдал реальный 503; B не спрашивался вовсе — его синтетика не должна
    // заменить ответ предыдущего участника. Тело A несёт его имя: синтетика
    // B была бы про провайдера «b» и закончилась бы иначе.
    assert_eq!(
        r.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "реальная ошибка A сохранена"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("провайдер a") && !text.contains("провайдер b"),
        "тело ошибки A не затёрто: {text}"
    );
    assert_eq!(mock_b.chat_count(), 0, "B не вызывался в сеть");
    assert!(mock_a.chat_count() >= 1, "A вызывался");
    let health_after = state.member_health().snapshot();
    // Единственный допустимый рост — карантин самого A за его реальный 503.
    // Карантина B от повторного захода без апстрима быть не должно.
    assert!(
        health_after
            .iter()
            .all(|c| c.provider_id == "a" && c.model_id == "m1"),
        "карантин не вырос от повторного захода без апстрима: {health_before:?} -> {health_after:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Тело ответа tokenharbor при исчерпанном бесплатном тарифе `:free`
/// (из журнала шлюза, 04.12.2026): квота модели, а не ключа.
const TOKENHARBOR_FREE_QUOTA: &str = r#"{"error":{"message":"Your free allowance for ':free' models is used up. It comes back on 9 Dec 2026 at 11:14 UTC.","code":"free_tier_limit_reached"}}"#;

#[tokio::test]
async fn model_quota_on_first_key_switches_to_second_at_once() {
    // Сценарий владельца: первый ключ исчерпал бесплатный тариф, второй должен
    // подхватить запрос сам — без пауз и ручного рестарта. До фикса тело не
    // распознавалось (Unknown с эскалацией), и запрос «зависал» на кулдаунах.
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(429, TOKENHARBOR_FREE_QUOTA),
        1,
    )
    .await;
    let keys = vec![key("k1", "sk-1", true), key("k2", "sk-2", true)];
    let (state, dir) = state_for(&base, keys.clone());

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[]}),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "клиент не должен видеть 429 провайдера"
    );
    assert_eq!(mock.chat_count(), 2, "ожидались две попытки");
    let auths = mock.auths();
    assert_eq!(auths[0], "Bearer sk-1");
    assert_eq!(auths[1], "Bearer sk-2", "второй ключ взят сразу");

    // Карантин — пары «ключ + модель», а не ключа: m2 на k1 по-прежнему доступна.
    let rotation = state.rotation();
    assert!(!rotation.is_available_for("mock", "k1", "m1"));
    assert!(rotation.is_available_for("mock", "k1", "m2"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn model_quota_on_all_keys_is_terminal_only_for_that_model() {
    let (base, mock) = start_mock(MockBehavior::error(429, TOKENHARBOR_FREE_QUOTA)).await;
    let keys = vec![key("k1", "sk-1", true), key("k2", "sk-2", true)];
    let (state, dir) = state_for(&base, keys.clone());
    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[]}),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "квота модели не должна ждать временных ретраев: {elapsed:?}"
    );
    assert_eq!(
        mock.chat_count(),
        2,
        "по одному обращению на ключ, без повторов во времени"
    );
    assert_eq!(
        r.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "исходный 429 сохранён"
    );
    let rotation = state.rotation();
    assert!(
        rotation.all_keys_terminal_for("mock", &keys, None, Some("m1")),
        "для исчерпанной модели ждать бессмысленно"
    );
    // Ложного «все ключи исчерпаны» для другой модели того же ключа нет.
    assert!(!rotation.all_keys_terminal_for("mock", &keys, None, Some("m2")));
    let _ = std::fs::remove_dir_all(&dir);
}

// Глобальный `provider_until` удалён по вердикту эксперта Q4: два
// transient-отказа теперь дают паузу только внутри текущего запроса, а
// параллельные чаты не наследуют чужую ошибку. Проверять нечего — состояния,
// которое можно было бы прочитать, больше нет; поведение покрыто тестами
// ретраев на уровне отдельного запроса.

// ────────────────────────────── опрос моделей ──────────────────────────────

#[tokio::test]
async fn fetch_models_parses_upstream_and_reports_count() {
    let (base, _mock) = start_mock(MockBehavior {
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    let config = state.config();
    let provider = config.providers[0].clone();

    let models = proxy::fetch_provider_models(&state, &provider, &config)
        .await
        .expect("fetch models");
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "m1");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fetch_models_surfaces_provider_error_verbatim() {
    let (base, _mock) = start_mock(MockBehavior {
        models_status: 403,
        models_body: r#"{"error":"forbidden"}"#.to_string(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    let config = state.config();
    let provider = config.providers[0].clone();

    let err = proxy::fetch_provider_models(&state, &provider, &config)
        .await
        .expect_err("403 должен быть ошибкой");
    assert!(err.contains("403"), "{err}");
    // Молчаливый пустой список означал бы «у провайдера нет моделей».
    assert!(err.contains("Mock"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ping_provider_reports_latency_and_model_count() {
    let (base, _mock) = start_mock(MockBehavior {
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    let config = state.config();
    let provider = config.providers[0].clone();

    let r = proxy::ping_provider(&state, &provider, &config)
        .await
        .expect("ping");
    assert_eq!(r.models_count, 2);
    assert!(!r.via_relay);
    assert!(r.target.starts_with("http://127.0.0.1"), "{}", r.target);
    let _ = std::fs::remove_dir_all(&dir);
}

// ───────────────────────── проверка Gemini-ключей ─────────────────────────

/// Нативный путь `:countTokens` обслуживает тот же mock_router (маршрут
/// добавлен в него): сегмент начинается с буквы — это литерал для axum 0.7,
/// а не параметр (параметр 0.7 — целый сегмент с ведущим `:`).

fn gemini_check_plan(base: &str) -> crate::key_check::CheckPlan {
    crate::key_check::CheckPlan {
        kind: crate::key_check::KeyCheckKind::GeminiCountTokens,
        models: vec!["gemini-2.0-flash".into()],
        via_relay: false,
        proxy: None,
        target_urls: vec![format!("{base}/v1beta/models/gemini-2.0-flash:countTokens")],
    }
}

/// План собирается вручную поверх мок-кода: is_gemini_provider отсёк бы
/// 127.0.0.1 адрес, а задача теста — сеть, заголовки и классификация.
///
/// Отказ «первый ключ — 401, второй — 200» детерминирован fail_first_calls:
/// проверка последовательна, по ключу за раз.
#[tokio::test]
async fn key_check_run_plan_verdicts_each_key_without_losing_any() {
    let ok_behavior = MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"ok":true}"#.to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    };
    let failure_behavior = MockBehavior {
        chat_status: 401,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"error":{"code":401,"message":"API key not valid."}}"#.to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    };
    let (base, mock) = start_mock_with(ok_behavior, failure_behavior, 1).await;
    let (state, dir) = state_for(
        &base,
        vec![
            key("k1", "AQ.Ab8-first", true),
            key("k2", "AQ.Ab8-second", true),
        ],
    );
    let provider = state.config().provider("mock").expect("provider").clone();

    let summary = crate::key_check::run_plan(&state, &provider, gemini_check_plan(&base))
        .await
        .expect("run plan");

    assert!(!summary.via_relay);
    assert_eq!(summary.models, vec!["gemini-2.0-flash".to_string()]);
    assert_eq!(
        summary.results[0].model, "gemini-2.0-flash",
        "модель дублируется в результате"
    );
    assert_eq!(
        summary.results.len(),
        2,
        "оба ключа обязаны попасть в свод: никакой ключ не теряется"
    );
    assert_eq!(summary.results[0].key_id, "k1");
    assert_eq!(
        summary.results[0].verdict,
        crate::key_check::CheckVerdict::Invalid,
        "первый вызов — 401"
    );
    assert_eq!(
        summary.results[1].verdict,
        crate::key_check::CheckVerdict::Valid,
        "второй вызов — 200"
    );
    let first = &summary.results[0];
    assert!(
        !first.masked.contains("AQ.Ab8-first"),
        "секрет целиком наружу не уходит: {}",
        first.masked
    );

    // Проверка — диагностика, а не ротация: is_active не изменился, ретрай
    // ключа не случился (только по одному запросу на ключ).
    assert_eq!(mock.chat_count(), 2, "запросов ровно по одному на ключ");
    let after = state.config();
    let after_provider = after.provider("mock").expect("provider after");
    assert!(
        after_provider.keys.iter().all(|k| k.is_active),
        "run_plan не должен деактивировать ключи: это делает только чат"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Ключ идёт как `x-goog-api-key`, а НЕ как Authorization: секрет не должен
/// уезжать в заголовок чужого стандарта (тот же контракт, что у юзерского
/// рецепта с PowerShell).
#[tokio::test]
async fn key_check_secret_travels_only_in_x_goog_api_key() {
    let (base, mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"totalTokens":1}"#.to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "AQ.Ab8-secret", true)]);
    let provider = state.config().provider("mock").expect("provider").clone();

    crate::key_check::run_plan(&state, &provider, gemini_check_plan(&base))
        .await
        .expect("run plan");

    let headers = mock.header_names().remove(0);
    assert!(
        headers.iter().any(|h| h == "x-goog-api-key"),
        "x-goog-api-key обязателен: {:?}",
        headers
    );
    assert!(
        !headers.iter().any(|h| h == "authorization"),
        "Authorization запрещён: {:?}",
        headers
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ───────────────────────── проверка ключей OpenRouter ─────────────────────────

/// Записи эхо-релея: что дошло (метод, цель, токен) — на каждый запрос.
#[derive(Default)]
struct RelayEcho {
    /// (метод, x-target-url, x-relay-token) каждого запроса.
    hits: Mutex<Vec<(String, String, String)>>,
}

impl RelayEcho {
    fn hits(&self) -> Vec<(String, String, String)> {
        self.hits.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// Эхо-релей: не ходит к цели (сеть до апстрима — не предмет теста), а
/// ЗАПИСЫВАЕТ заголовки релей-протокола и отвечает телом ключ-инфо. Предмет
/// проверки — что run_plan ДОСТАВИЛ x-target-url и x-relay-token слота.
async fn relay_echo(
    State(s): State<Arc<RelayEcho>>,
    method: axum::http::Method,
    headers: HeaderMap,
) -> Response {
    let get = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    s.hits.lock().unwrap_or_else(|p| p.into_inner()).push((
        method.as_str().to_ascii_uppercase(),
        get(crate::upstream::HDR_TARGET_URL),
        get(crate::upstream::HDR_RELAY_TOKEN),
    ));
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        r#"{"data":{"label":"my-key","is_free_tier":true,"usage":0.42,"usage_daily":0.03,"limit":10.0,"limit_remaining":9.97,"limit_reset":"daily","free_model_daily_requests":{"used":12,"limit":50,"remaining":38}}}"#,
    )
        .into_response()
}

/// Поднять эхо-релей на свободном порту, вернуть базовый URL.
async fn relay_echo_serve(echo: Arc<RelayEcho>) -> String {
    let router = Router::<Arc<RelayEcho>>::new()
        .fallback(relay_echo)
        .with_state(echo.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind relay");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://127.0.0.1:{}", addr.port())
}

/// Проверка ключей OpenRouter через релей: GET /key едет к эхо-релею с
/// абсолютной целью и токеном слота, ответ спарсивается, квота — из
/// `free_model_daily_requests` (used 12 / limit 50 / remaining 38).
/// Прямого запроса к openrouter.ai из теста быть не может (127.0.0.1-эхо) —
/// любой уход «напрямую» не дал бы тесту пройти.
#[tokio::test]
async fn openrouter_key_check_travels_through_relay_with_target_headers() {
    let echo = Arc::new(RelayEcho::default());
    let relay_base = relay_echo_serve(echo.clone()).await;

    let (state, dir) = state_for(
        "https://openrouter.ai/api/v1",
        vec![key("k1", "sk-or-1", true)],
    );
    state
        .update_config(|c| {
            c.relays.push(cloud_routers_core::config::RelaySlot {
                id: "vercel".into(),
                kind: "vercel".into(),
                url: Some(relay_base),
                relay_secret: Some("s3cret".into()),
                ..Default::default()
            });
            if let Some(p) = c.provider_mut("mock") {
                p.relay_id = Some("vercel".into());
            }
            Ok(())
        })
        .expect("seed relay");

    let provider = state.config().provider("mock").expect("provider").clone();
    let config = state.config();
    let plan = crate::openrouter_check::build_openrouter_plan(&provider, &config).expect("plan");
    assert!(plan.via_relay, "план обязан идти через релей");

    let summary = crate::key_check::run_plan(&state, &provider, plan)
        .await
        .expect("run plan");

    // Релей-протокол доставлен: метод GET, абсолютная цель {base}/key, токен слота.
    let hits = echo.hits();
    assert_eq!(hits.len(), 1, "один ключ — один запрос: {:?}", hits);
    assert_eq!(hits[0].0, "GET", "OpenRouter-проверка — GET, не POST");
    assert_eq!(
        hits[0].1, "https://openrouter.ai/api/v1/key",
        "цель абсолютная"
    );
    assert_eq!(hits[0].2, "s3cret", "токен — секрет слота провайдера");

    // Ответ спарсился в структурные поля, вердикт валиден.
    let r0 = &summary.results[0];
    assert_eq!(r0.verdict, crate::key_check::CheckVerdict::Valid);
    assert_eq!(r0.model, "key", "маркер ключевой цели");
    let info = r0.openrouter.as_ref().expect("ключ-инфо парсится");
    assert_eq!(info.is_free_tier, Some(true));
    assert_eq!(info.usage_daily, Some(0.03));
    assert_eq!(info.limit, Some(10.0));
    assert_eq!(info.limit_remaining, Some(9.97));
    assert_eq!(info.limit_reset.as_deref(), Some("daily"));
    assert!(
        r0.detail.is_empty(),
        "JSON-тело валидного ответа в detail не нужно: {}",
        r0.detail
    );

    // Сводка квоты: точные данные платформы из ответа, не локальный счёт.
    let fu = summary
        .free_usage
        .as_ref()
        .expect("free_usage только для OpenRouter");
    assert_eq!(fu.provider_id, "mock");
    assert_eq!(fu.used, 12);
    assert_eq!(fu.limit, 50);
    assert_eq!(fu.remaining, 38);
    assert_eq!(fu.ymd, crate::openrouter_check::today_ymd());
    assert!(summary.via_relay);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Релей без секрета — отказ ДО сети с читаемой причиной (не прямой запрос).
#[tokio::test]
async fn openrouter_key_check_rejects_relay_without_secret() {
    let echo = Arc::new(RelayEcho::default());
    let relay_base = relay_echo_serve(echo.clone()).await;

    let (state, dir) = state_for(
        "https://openrouter.ai/api/v1",
        vec![key("k1", "sk-or-1", true)],
    );
    state
        .update_config(|c| {
            c.relays.push(cloud_routers_core::config::RelaySlot {
                id: "cf".into(),
                kind: "cloudflare".into(),
                url: Some(relay_base),
                relay_secret: None,
                ..Default::default()
            });
            if let Some(p) = c.provider_mut("mock") {
                p.relay_id = Some("cf".into());
            }
            Ok(())
        })
        .expect("seed relay");

    let provider = state.config().provider("mock").expect("provider").clone();
    let config = state.config();
    let err = crate::openrouter_check::build_openrouter_plan(&provider, &config)
        .expect_err("секрет релея обязателен");
    assert!(err.contains("секрет"), "{err}");

    // До сети не дошло: эхо-релей не получил ни одного запроса.
    assert!(
        echo.hits().is_empty(),
        "прямой запрос молча не шёл: {:?}",
        echo.hits()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────────────── проверка квоты ключей TokenHarbor ───────────────────────

/// Эхо-апстрим проверки квоты: запоминает (метод, путь, Authorization) и отдаёт
/// заранее заданный статус/тело. Сеть до tokenharbor.ai из теста недопустима —
/// проверяются доставка запроса на origin-эндпоинт и разбор ответа.
struct AllowanceEcho {
    hits: Mutex<Vec<(String, String, String)>>,
    hit_times: Mutex<Vec<tokio::time::Instant>>,
    reply: Mutex<(u16, String)>,
    scripted: Mutex<std::collections::VecDeque<(u16, Option<String>, String)>>,
    /// Искусственная задержка ответа: нужна тестам attach/disconnect, чтобы
    /// серия гарантированно шла в момент второго клика/отписки.
    delay_ms: Mutex<u64>,
}

impl AllowanceEcho {
    fn new(status: u16, body: &str) -> Self {
        AllowanceEcho {
            hits: Mutex::new(Vec::new()),
            hit_times: Mutex::new(Vec::new()),
            reply: Mutex::new((status, body.to_string())),
            scripted: Mutex::new(std::collections::VecDeque::new()),
            delay_ms: Mutex::new(0),
        }
    }

    fn with_delay_ms(self, ms: u64) -> Self {
        *self.delay_ms.lock().unwrap_or_else(|p| p.into_inner()) = ms;
        self
    }

    fn scripted(replies: Vec<(u16, Option<&str>, String)>) -> Self {
        let echo = Self::new(200, "");
        *echo.scripted.lock().unwrap_or_else(|p| p.into_inner()) = replies
            .into_iter()
            .map(|(status, retry_after, body)| (status, retry_after.map(str::to_string), body))
            .collect();
        echo
    }

    /// (метод, путь, Authorization) каждого запроса.
    fn hits(&self) -> Vec<(String, String, String)> {
        self.hits.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn interval_between_requests(&self, first: usize, second: usize) -> std::time::Duration {
        let times = self.hit_times.lock().unwrap_or_else(|p| p.into_inner());
        times[second].duration_since(times[first])
    }
}

async fn allowance_echo(
    State(s): State<Arc<AllowanceEcho>>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let (status, retry_after, body) = {
        let mut scripted = s.scripted.lock().unwrap_or_else(|p| p.into_inner());
        match scripted.pop_front() {
            Some(reply) => reply,
            None => {
                let (status, body) = s.reply.lock().unwrap_or_else(|p| p.into_inner()).clone();
                (status, None, body)
            }
        }
    };
    s.hit_times
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(tokio::time::Instant::now());
    s.hits.lock().unwrap_or_else(|p| p.into_inner()).push((
        method.as_str().to_ascii_uppercase(),
        uri.path().to_string(),
        auth,
    ));
    let delay = *s.delay_ms.lock().unwrap_or_else(|p| p.into_inner());
    if delay > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    }
    let mut response = (
        StatusCode::from_u16(status).expect("статус"),
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response();
    if let Some(retry_after) = retry_after {
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            retry_after.parse().expect("валидный тестовый Retry-After"),
        );
    }
    response
}

/// Поднять эхо-апстрим квоты на свободном порту, вернуть базовый URL.
async fn allowance_echo_serve(echo: Arc<AllowanceEcho>) -> String {
    let router = Router::<Arc<AllowanceEcho>>::new()
        .fallback(allowance_echo)
        .with_state(echo.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind allowance echo");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://127.0.0.1:{}", addr.port())
}

/// Тело живого ответа квоты: окно стартовало, использовано 12% из 100%,
/// остаток 88%; `reset_at` — на 2 дня 5 часов вперёд от «сейчас» теста
/// (статичная дата сделала бы отсчёт недетерминированным).
fn tokenharbor_allowance_body() -> String {
    let reset = chrono::Utc::now() + chrono::Duration::days(2) + chrono::Duration::hours(5);
    let reset = reset.to_rfc3339();
    format!(
        r#"{{"on_plan":false,"plan_name":null,"used_pct":12,"exhausted":false,
            "activated":true,"period_started_at":"{reset}",
            "reset_at":"{reset}","period_ends_at":"{reset}",
            "models":["deepseek-v4.1-flash:free","mimo-v2.6-flash:free"],
            "models_enabled":true}}"#
    )
}

/// 200 с блоком квоты → DTO заполнен: остаток %, исчерпание, время сброса и
/// ГЛАВНОЕ — готовый отсчёт «2 дн …» плюс серверный срез для тиканья в UI.
/// Запрос уходит GET'ом на origin-эндпоинт (не под `/v1`) с ключом в Bearer.
#[tokio::test]
async fn tokenharbor_key_check_fills_allowance_dto() {
    let echo = Arc::new(AllowanceEcho::new(200, &tokenharbor_allowance_body()));
    let base = allowance_echo_serve(echo.clone()).await;

    let (state, dir) = state_for(&base, vec![key("k1", "th-secret-1", true)]);
    let provider = state.config().provider("mock").expect("provider").clone();
    let config = state.config();
    let plan = crate::tokenharbor_check::build_tokenharbor_plan(&provider, &config).expect("план");
    assert_eq!(
        plan.kind,
        crate::key_check::KeyCheckKind::TokenHarborAllowance
    );
    assert!(!plan.via_relay, "без релея проверка идёт напрямую");

    let summary = crate::key_check::run_plan(&state, &provider, plan)
        .await
        .expect("run plan");

    // Доставка: GET на origin-эндпоинт, ключ — Bearer-токеном.
    let hits = echo.hits();
    assert_eq!(hits.len(), 1, "один ключ — один запрос: {hits:?}");
    assert_eq!(hits[0].0, "GET", "квота читается GET'ом");
    assert_eq!(
        hits[0].1, "/api/cli/free-tier",
        "эндпоинт живёт на origin, а не под /v1"
    );
    assert_eq!(hits[0].2, "Bearer th-secret-1", "ключ уходит Bearer'ом");

    // Разбор: вердикт валиден, тело 200 в detail не тащим (структурные поля в DTO).
    let r0 = &summary.results[0];
    assert_eq!(r0.verdict, crate::key_check::CheckVerdict::Valid);
    assert_eq!(r0.model, "allowance", "маркер ключевой цели");
    assert!(
        r0.detail.is_empty(),
        "JSON валидного ответа в detail не нужен: {}",
        r0.detail
    );
    let a = r0
        .allowance
        .as_ref()
        .expect("блок квоты заполняется из ответа");
    assert_eq!(a.used_pct, 12);
    assert_eq!(a.remaining_pct, 88, "остаток = 100 - used_pct");
    assert!(!a.exhausted);
    assert!(a.activated);
    assert!(a.models_enabled);
    assert_eq!(a.models.len(), 2);
    assert!(a.reset_at.is_some(), "время сброса обязано дожить до UI");
    // Серверный срез: по нему UI считает тикающий отсчёт без сдвига часов.
    assert!(
        chrono::DateTime::parse_from_rfc3339(&a.server_now).is_ok(),
        "server_now — ISO8601: {}",
        a.server_now
    );
    // Главная величина для пользователя — отсчёт в днях и часах.
    assert!(
        a.time_left_text.starts_with("2 дн") && a.time_left_text.ends_with('ч'),
        "отсчёт до сброса в днях/часах: {}",
        a.time_left_text
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 401 (ключ отвергнут) → вердикт Invalid, блока квоты нет, тело-причина
/// доживает до UI в detail.
#[tokio::test]
async fn tokenharbor_key_check_401_is_invalid_without_allowance() {
    let echo = Arc::new(AllowanceEcho::new(401, r#"{"error":"unauthorized"}"#));
    let base = allowance_echo_serve(echo.clone()).await;

    let (state, dir) = state_for(&base, vec![key("k1", "bad-key", true)]);
    let provider = state.config().provider("mock").expect("provider").clone();
    let config = state.config();
    let plan = crate::tokenharbor_check::build_tokenharbor_plan(&provider, &config).expect("план");

    let summary = crate::key_check::run_plan(&state, &provider, plan)
        .await
        .expect("run plan");

    let r0 = &summary.results[0];
    assert_eq!(r0.verdict, crate::key_check::CheckVerdict::Invalid);
    assert!(
        r0.allowance.is_none(),
        "при ошибке квоты быть не может: {:?}",
        r0.allowance
    );
    assert!(
        r0.detail.contains("unauthorized"),
        "причина отказа видна текстом: {}",
        r0.detail
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Регрессия (ТЗ спеца 14.12.2026): превентивного интервала НЕТ — успешные
/// запросы идут подряд без паузы; пауза ставится только ПОСЛЕ 429 по
/// серверному сроку. Здесь оба ключа успешны — hits почти одновременно.
#[tokio::test]
async fn tokenharbor_key_check_zero_interval_burst_without_preventive_wait() {
    let echo = Arc::new(AllowanceEcho::new(200, &tokenharbor_allowance_body()));
    let base = allowance_echo_serve(echo.clone()).await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "th-pace-1", true), key("k2", "th-pace-2", true)],
    );
    let provider = state.config().provider("mock").expect("provider").clone();
    let plan =
        crate::tokenharbor_check::build_tokenharbor_plan(&provider, &state.config()).expect("план");
    let started = std::time::Instant::now();
    let summary = crate::key_check::run_plan_with_interval(
        &state,
        &provider,
        plan,
        std::time::Duration::ZERO,
    )
    .await
    .expect("run plan");
    assert_eq!(summary.results.len(), 2);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "без превентивной паузы серия заметно быстрее секунды: {:?}",
        started.elapsed()
    );
    assert!(echo.interval_between_requests(0, 1) < std::time::Duration::from_millis(900));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Состояние с провайдером, который распознаётся как TokenHarbor по host'у
/// (`tokenharbor.ai` в base_url), но реально ходит в локальный эхо-мок:
/// путь `/tokenharbor.ai/v1`, fallback-эхо отвечает на любой путь. Это
/// позволяет прогонять боевой путь `key_check_kind` → координатор → attach.
fn tokenharbor_state_for(base: &str, keys: Vec<AccountKey>) -> (AppState, std::path::PathBuf) {
    state_for(&format!("{base}/tokenharbor.ai/v1"), keys)
}

/// Поднятый TCP-порт, который принимает соединения и МОЛЧИТ (не отвечает):
/// имитация мёртвого SOCKS5/relay-слота, который «слушает, но виснет».
async fn start_hang_listener() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind hang listener");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = count.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), count)
}

/// Single-flight attach: второй ручной клик во время идущей серии не получает
/// ошибку и не запускает второй залп — подключается к текущей серии (replay
/// `series_started{attached:true}` + уже готовые `key_done`), обе подписки
/// получают один финал, upstream видит ровно 1 запрос на ключ.
#[tokio::test]
async fn tokenharbor_quota_check_second_click_attaches_to_running_series() {
    use crate::tokenharbor_check::{CheckStreamEvent as Ev, CheckTrigger};
    let echo = Arc::new(AllowanceEcho::new(200, &tokenharbor_allowance_body()).with_delay_ms(120));
    let base = allowance_echo_serve(echo.clone()).await;
    let (state, dir) = tokenharbor_state_for(
        &base,
        vec![
            key("k1", "th-att-1", true),
            key("k2", "th-att-2", true),
            key("k3", "th-att-3", true),
        ],
    );
    let provider = state.config().provider("mock").expect("provider").clone();
    assert_eq!(
        crate::key_check::key_check_kind(&provider),
        Some(crate::key_check::KeyCheckKind::TokenHarborAllowance)
    );
    let mut first = state
        .quota_checks()
        .start_or_attach(&state, &provider, CheckTrigger::Manual);
    assert!(!first.attached, "первый вызов стартует серию");
    // Дождаться первого key_done — серия точно идёт.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match tokio::time::timeout_at(deadline, first.rx.recv()).await {
            Ok(Ok(ev)) => {
                if matches!(ev, Ev::KeyDone { .. }) {
                    break;
                }
            }
            other => panic!("не дождались key_done: {other:?}"),
        }
    }
    // Второй клик: attach, без ошибки «уже идёт».
    let second = state
        .quota_checks()
        .start_or_attach(&state, &provider, CheckTrigger::Manual);
    assert!(second.attached, "второй клик обязан подключиться к идущей серии");
    assert!(
        matches!(
            &second.replay[0],
            Ev::SeriesStarted {
                total: 3,
                attached: Some(true),
                trigger: Some(CheckTrigger::Manual),
                done: Some(1),
                ..
            }
        ),
        "replay начинается с series_started(attached=true): {:?}",
        second.replay
    );
    assert_eq!(
        second
            .replay
            .iter()
            .filter(|e| matches!(e, Ev::KeyDone { .. }))
            .count(),
        1,
        "replay содержит уже готовый key_done"
    );
    let status = state.quota_checks().status("mock");
    assert!(status.running);
    assert_eq!(status.total, 3);
    assert_eq!(status.done, 1);
    assert_eq!(status.trigger, Some(CheckTrigger::Manual));
    // Обе подписки получают один и тот же финал.
    let summary = crate::tokenharbor_check::await_series(second)
        .await
        .expect("серия");
    assert_eq!(summary.results.len(), 3);
    let mut first_done = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while let Ok(Ok(ev)) = tokio::time::timeout_at(deadline, first.rx.recv()).await {
        if matches!(ev, Ev::SeriesDone { .. }) {
            first_done = true;
            break;
        }
    }
    assert!(first_done, "первая подписка тоже получает series_done");
    assert_eq!(echo.hits().len(), 3, "upstream получил ровно 1 запрос на ключ");
    let status = state.quota_checks().status("mock");
    assert!(!status.running);
    assert!(status.last_finished_at.is_some());
    assert_eq!(status.last_error, None);
    for uid in ["uid-k1", "uid-k2", "uid-k3"] {
        assert!(
            state.rotation().quota_snapshot("mock", uid).is_some(),
            "снимок {uid} записан в KeyRotation.quota"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Отписка (вкладка закрыта / стрим оборван) НЕ отменяет серверную серию:
/// серия дозавершается, все снимки квот записаны, running становится false.
#[tokio::test]
async fn tokenharbor_quota_check_disconnect_does_not_cancel_server_series() {
    use crate::tokenharbor_check::CheckTrigger;
    let echo = Arc::new(AllowanceEcho::new(200, &tokenharbor_allowance_body()).with_delay_ms(80));
    let base = allowance_echo_serve(echo.clone()).await;
    let (state, dir) = tokenharbor_state_for(
        &base,
        vec![
            key("k1", "th-dc-1", true),
            key("k2", "th-dc-2", true),
            key("k3", "th-dc-3", true),
        ],
    );
    let provider = state.config().provider("mock").expect("provider").clone();
    let sub = state
        .quota_checks()
        .start_or_attach(&state, &provider, CheckTrigger::Manual);
    assert!(!sub.attached);
    drop(sub); // подписчик ушёл
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if !state.quota_checks().status("mock").running {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "серия не завершилась после отписки подписчика"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let status = state.quota_checks().status("mock");
    assert!(status.last_finished_at.is_some());
    assert_eq!(status.last_error, None);
    assert_eq!(echo.hits().len(), 3);
    for uid in ["uid-k1", "uid-k2", "uid-k3"] {
        assert!(
            state.rotation().quota_snapshot("mock", uid).is_some(),
            "снимок {uid} обязан записаться ядром"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Фон при активной серии молча пропускается (try_start_background=false),
/// повторных запросов нет; после завершения серии фон снова может стартовать.
#[tokio::test]
async fn tokenharbor_quota_check_background_skips_running_series() {
    use crate::tokenharbor_check::CheckTrigger;
    let echo = Arc::new(AllowanceEcho::new(200, &tokenharbor_allowance_body()).with_delay_ms(100));
    let base = allowance_echo_serve(echo.clone()).await;
    let (state, dir) = tokenharbor_state_for(
        &base,
        vec![key("k1", "th-bg-1", true), key("k2", "th-bg-2", true)],
    );
    let provider = state.config().provider("mock").expect("provider").clone();
    let sub = state
        .quota_checks()
        .start_or_attach(&state, &provider, CheckTrigger::Manual);
    assert!(!sub.attached);
    assert!(
        !state.quota_checks().try_start_background(&state, &provider),
        "фон обязан молча пропустить идущую ручную серию"
    );
    let summary = crate::tokenharbor_check::await_series(sub)
        .await
        .expect("серия");
    assert_eq!(summary.results.len(), 2);
    assert_eq!(echo.hits().len(), 2, "повторных фоновых запросов нет");
    assert!(
        state.quota_checks().try_start_background(&state, &provider),
        "после завершения фон снова запускается"
    );
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if !state.quota_checks().status("mock").running {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "фоновая серия не завершилась");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(echo.hits().len(), 4);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Во время сна после 429 статус серии и `GET /api/config` отвечают мгновенно
/// (running:true, trigger:manual, total/done) — Mutex не держится через сон.
#[tokio::test]
async fn tokenharbor_quota_check_status_nonblocking_during_429_sleep() {
    use crate::tokenharbor_check::{CheckStreamEvent as Ev, CheckTrigger};
    let rate_limited =
        r#"{"error":"rate_limited","message":"try again in 1 s."}"#.to_string();
    let echo = Arc::new(AllowanceEcho::scripted(vec![
        (429, Some("0"), rate_limited),
        (200, None, tokenharbor_allowance_body()),
    ]));
    let base = allowance_echo_serve(echo.clone()).await;
    let (state, dir) = tokenharbor_state_for(&base, vec![key("k1", "th-sleep-1", true)]);
    let provider = state.config().provider("mock").expect("provider").clone();
    let mut sub = state
        .quota_checks()
        .start_or_attach(&state, &provider, CheckTrigger::Manual);
    // Ждём key_retry_wait: серия ушла в сон на 1 с.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match tokio::time::timeout_at(deadline, sub.rx.recv()).await {
            Ok(Ok(ev)) => {
                if matches!(ev, Ev::KeyRetryWait { .. }) {
                    break;
                }
            }
            other => panic!("не дождались key_retry_wait: {other:?}"),
        }
    }
    let started = std::time::Instant::now();
    let status = state.quota_checks().status("mock");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(50),
        "status() мгновенный: {:?}",
        started.elapsed()
    );
    assert!(status.running);
    assert_eq!(status.trigger, Some(CheckTrigger::Manual));
    assert_eq!(status.total, 1);
    assert_eq!(status.done, 0);
    // GET /api/config тоже не ждёт сна серии.
    let app = crate::server::build(state.clone());
    let started = std::time::Instant::now();
    let r = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/config")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("response");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "GET /api/config не ждёт сна 429: {:?}",
        started.elapsed()
    );
    assert_eq!(r.status(), StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body"),
    )
    .expect("json");
    let th = v["providers"]
        .as_array()
        .expect("providers")
        .iter()
        .find(|p| p["id"] == "mock")
        .expect("mock provider");
    assert_eq!(th["quota_check"]["running"], true);
    assert_eq!(th["quota_check"]["trigger"], "manual");
    assert_eq!(th["quota_check"]["total"], 1);
    // Серия дозавершается после сна.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if !state.quota_checks().status("mock").running {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "серия не завершилась после сна");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(state.rotation().quota_snapshot("mock", "uid-k1").is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Мёртвый слот (порт принимает и молчит) дёргается по транспорту ОДИН раз
/// (ключ #1, обрезается общим таймаутом ~12с), остальные ключи серии сразу
/// идут через живой слот; upstream живого слота получает 3 запроса.
#[tokio::test]
async fn tokenharbor_dead_slot_tried_once_then_live_slot_serves_rest() {
    use crate::tokenharbor_check::CheckTrigger;
    let echo = Arc::new(AllowanceEcho::new(200, &tokenharbor_allowance_body()));
    let live = allowance_echo_serve(echo.clone()).await;
    let (hang, hang_conns) = start_hang_listener().await;
    let base_url = format!("{live}/tokenharbor.ai/v1");
    let (state, dir) = state_for_relay_ref(
        &base_url,
        vec![
            key("k1", "th-dead-1", true),
            key("k2", "th-dead-2", true),
            key("k3", "th-dead-3", true),
        ],
        vec![worker_slot("s-dead", &hang), worker_slot("s-live", &live)],
        "chain",
        Some(vec!["s-dead".into(), "s-live".into()]),
        combo_retry(),
    );
    let provider = state.config().provider("mock").expect("provider").clone();
    assert_eq!(
        crate::key_check::key_check_kind(&provider),
        Some(crate::key_check::KeyCheckKind::TokenHarborAllowance)
    );
    let started = std::time::Instant::now();
    let sub = state
        .quota_checks()
        .start_or_attach(&state, &provider, CheckTrigger::Manual);
    let summary = crate::tokenharbor_check::await_series(sub)
        .await
        .expect("серия");
    let elapsed = started.elapsed();
    assert_eq!(summary.results.len(), 3);
    assert!(
        summary
            .results
            .iter()
            .all(|r| r.verdict == crate::key_check::CheckVerdict::Valid),
        "все ключи прочитаны живым слотом: {:?}",
        summary
            .results
            .iter()
            .map(|r| (r.verdict.clone(), r.detail.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        echo.hits().len(),
        3,
        "живой слот получил по запросу на каждый ключ"
    );
    assert_eq!(
        hang_conns.load(Ordering::SeqCst),
        1,
        "мёртвый слот дёрнут ровно один раз за серию"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(16),
        "серия обрезана короткими таймаутами, а не растянута на минуты: {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// HTTP-ответы (401/403/429) означают ЖИВОЙ слот: переключения на резервный
/// слот нет, слот не помечается мёртвым.
#[tokio::test]
async fn tokenharbor_http_errors_do_not_mark_slot_dead() {
    for (status, body) in [
        (401u16, r#"{"error":"unauthorized"}"#),
        (403u16, r#"{"error":"forbidden"}"#),
        (
            429u16,
            r#"{"error":"rate_limited","message":"try again in 0 s."}"#,
        ),
    ] {
        let failing = Arc::new(AllowanceEcho::new(status, body));
        let fail_base = allowance_echo_serve(failing.clone()).await;
        let live_echo = Arc::new(AllowanceEcho::new(200, &tokenharbor_allowance_body()));
        let live = allowance_echo_serve(live_echo.clone()).await;
        let base_url = format!("{live}/tokenharbor.ai/v1");
        let (state, dir) = state_for_relay_ref(
            &base_url,
            vec![
                key("k1", "th-http-1", true),
                key("k2", "th-http-2", true),
            ],
            vec![worker_slot("s-http", &fail_base), worker_slot("s-live", &live)],
            "chain",
            Some(vec!["s-http".into(), "s-live".into()]),
            combo_retry(),
        );
        let provider = state.config().provider("mock").expect("provider").clone();
        let sub = state.quota_checks().start_or_attach(
            &state,
            &provider,
            crate::tokenharbor_check::CheckTrigger::Manual,
        );
        let _ = crate::tokenharbor_check::await_series(sub).await;
        assert!(
            failing.hits().len() >= 1,
            "HTTP {status}: слот обязан получить запрос"
        );
        assert_eq!(
            live_echo.hits().len(),
            0,
            "HTTP {status} — слот живой, переключения на резервный нет"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Все слоты деградированы в route_health: fallback пробует наименее давно
/// упавший слот (без guard), получает ответ и восстанавливает маршрут.
#[tokio::test]
async fn tokenharbor_all_degraded_slots_fallback_attempts_oldest() {
    let echo = Arc::new(AllowanceEcho::new(200, &tokenharbor_allowance_body()));
    let base = allowance_echo_serve(echo.clone()).await;
    let (state, dir) = tokenharbor_state_for(&base, vec![key("k1", "th-degr-1", true)]);
    let provider = state.config().provider("mock").expect("provider").clone();
    let plan =
        crate::tokenharbor_check::build_tokenharbor_plan(&provider, &state.config()).expect("план");
    let route_key = "direct".to_string();
    // Два разных провайдера уронили маршрут → Degraded (SSOT route_health).
    state
        .route_health()
        .note_transport_error(&route_key, "other-a", "транспорт");
    state
        .route_health()
        .note_transport_error(&route_key, "other-b", "транспорт");
    assert!(state.route_health().is_degraded(&route_key));
    let mut sink = RecordingSink { events: Vec::new() };
    let summary = crate::tokenharbor_check::run_paced_plan_events(
        &state,
        &provider,
        plan,
        std::time::Duration::ZERO,
        &mut sink,
        false,
    )
    .await
    .expect("fallback-серия");
    assert_eq!(
        summary.results[0].verdict,
        crate::key_check::CheckVerdict::Valid,
        "fallback обязан попробовать наименее давно упавший слот"
    );
    assert_eq!(echo.hits().len(), 1, "запрос ушёл через деградированный слот");
    assert!(
        !state.route_health().is_degraded(&route_key),
        "успешный ответ восстановил маршрут"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Регрессия живого сбоя: второй ключ получил 429 о частоте САМИХ проверок.
/// Тот же ключ повторяется один раз, а его квота не подменяется valid_limited.
#[tokio::test]
async fn tokenharbor_key_check_retries_rate_limited_key() {
    let rate_limited = r#"{"error":"rate_limited","message":"Too many allowance checks from this address. Once a minute is plenty; try again in 10 s."}"#.to_string();
    let echo = Arc::new(AllowanceEcho::scripted(vec![
        (200, None, tokenharbor_allowance_body()),
        (429, Some("0"), rate_limited),
        (200, None, tokenharbor_allowance_body()),
    ]));
    let base = allowance_echo_serve(echo.clone()).await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "th-retry-1", true), key("k2", "th-retry-2", true)],
    );
    let provider = state.config().provider("mock").expect("provider").clone();
    let plan =
        crate::tokenharbor_check::build_tokenharbor_plan(&provider, &state.config()).expect("план");
    let summary = crate::key_check::run_plan_with_interval(
        &state,
        &provider,
        plan,
        std::time::Duration::from_millis(10),
    )
    .await
    .expect("run plan");

    let authorizations: Vec<String> = echo.hits().into_iter().map(|hit| hit.2).collect();
    assert_eq!(
        authorizations,
        vec![
            "Bearer th-retry-1",
            "Bearer th-retry-2",
            "Bearer th-retry-2"
        ],
        "повторяется только ограниченный второй ключ"
    );
    assert_eq!(summary.results.len(), 2);
    assert_eq!(
        summary.results[1].verdict,
        crate::key_check::CheckVerdict::Valid
    );
    assert!(summary.results[1].allowance.is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Постоянный 429 не запускает бесконечный обстрел: ограниченный ключ unknown,
/// необработанный тоже помечен, но мок его уже не получает.
#[tokio::test]
async fn tokenharbor_key_check_bounds_rate_limit_retries_and_stops_series() {
    let echo = Arc::new(AllowanceEcho::new(
        429,
        r#"{"error":"rate_limited","message":"try again in 0 s"}"#,
    ));
    let base = allowance_echo_serve(echo.clone()).await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "th-stop-1", true), key("k2", "th-stop-2", true)],
    );
    let provider = state.config().provider("mock").expect("provider").clone();
    let plan =
        crate::tokenharbor_check::build_tokenharbor_plan(&provider, &state.config()).expect("план");
    let summary = crate::key_check::run_plan_with_interval(
        &state,
        &provider,
        plan,
        std::time::Duration::from_millis(10),
    )
    .await
    .expect("run plan");

    assert!(
        echo.hits().len() <= 3,
        "повторы ограничены: {:?}",
        echo.hits()
    );
    assert_eq!(summary.results.len(), 2);
    for result in summary.results {
        assert_eq!(result.verdict, crate::key_check::CheckVerdict::Unknown);
        assert!(result.allowance.is_none());
        assert!(
            !result.detail.contains('{'),
            "сырой JSON не показываем: {}",
            result.detail
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ──────────────── NDJSON-стрим проверки TokenHarbor (B2) ────────────────

/// Sink-рекордер событий серии: порядок и payload — как в NDJSON-потоке.
struct RecordingSink {
    events: Vec<crate::tokenharbor_check::CheckStreamEvent>,
}

impl crate::tokenharbor_check::CheckEventSink for RecordingSink {
    fn emit(&mut self, event: crate::tokenharbor_check::CheckStreamEvent) {
        self.events.push(event);
    }
}

/// Порядок событий на живом моке: series_started → key_started →
/// key_retry_wait (429 ⇒ «try again in 0 s» из тела) → key_done → series_done;
/// результат второго ключа приходит key_done'ом ДО конца серии.
#[tokio::test]
async fn tokenharbor_streamed_check_emits_events_in_order() {
    use crate::tokenharbor_check::CheckStreamEvent as Ev;
    let rate_limited =
        r#"{"error":"rate_limited","message":"Too many allowance checks from this address. Once a minute is plenty; try again in 0 s."}"#
            .to_string();
    let echo = Arc::new(AllowanceEcho::scripted(vec![
        (200, None, tokenharbor_allowance_body()),
        (429, Some("0"), rate_limited),
        (200, None, tokenharbor_allowance_body()),
    ]));
    let base = allowance_echo_serve(echo.clone()).await;
    let (state, dir) = state_for(
        &base,
        vec![key("k1", "th-ev-1", true), key("k2", "th-ev-2", true)],
    );
    let provider = state.config().provider("mock").expect("provider").clone();
    let plan =
        crate::tokenharbor_check::build_tokenharbor_plan(&provider, &state.config()).expect("план");
    let mut sink = RecordingSink { events: Vec::new() };
    // Тот же шов, что вызывает админка для NDJSON (`run_paced_plan_events`):
    // мок-URL без `tokenharbor.ai` план через check_provider_keys_streamed
    // не строит — kind определяется по base_url, как в бою.
    let summary = crate::tokenharbor_check::run_paced_plan_events(
        &state,
        &provider,
        plan,
        std::time::Duration::ZERO,
        &mut sink,
        false,
    )
    .await
    .expect("streamed run");

    let names: Vec<&'static str> = sink
        .events
        .iter()
        .map(|event| match event {
            Ev::SeriesStarted { .. } => "series_started",
            Ev::KeyStarted { .. } => "key_started",
            Ev::KeyRetryWait { .. } => "key_retry_wait",
            Ev::KeyDone { .. } => "key_done",
            Ev::SeriesDone { .. } => "series_done",
            Ev::SeriesError { .. } => "series_error",
        })
        .collect();
    assert_eq!(
        names,
        [
            "series_started",
            "key_started",
            "key_done",
            "key_started",
            "key_retry_wait",
            "key_done",
            "series_done"
        ],
        "события идут в контрактовом порядке: {names:?}"
    );
    // key_retry_wait: серверный срок из тела («try again in 0 s») ⇒ 0 с,
    // попытка 1 из 2, ключ — второй.
    match &sink.events[4] {
        Ev::KeyRetryWait {
            uid,
            wait_secs,
            attempt,
            max_retries,
        } => {
            assert_eq!(uid, "uid-k2");
            assert_eq!(*wait_secs, 0);
            assert_eq!(*attempt, 1);
            assert_eq!(
                *max_retries,
                crate::tokenharbor_check::MAX_ALLOWANCE_RETRIES
            );
        }
        _ => unreachable!(),
    }
    // series_done несёт ту же сводку, что вернул обычный путь.
    match &sink.events[6] {
        Ev::SeriesDone { summary: done } => {
            assert_eq!(done.results.len(), summary.results.len());
        }
        _ => unreachable!(),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Отмена чтения = падение future серии (как в unfold админки): Drop
/// TokenHarborSeries снимает ЗАМОК серии (следующая серия стартует сразу,
/// а не «уже идёт»), но серверный not_before СОХРАНЯЕТСЯ — следующая серия
/// спит до него, а не залпом.
#[tokio::test]
async fn tokenharbor_stream_cancel_releases_lock_and_keeps_server_wait() {
    use crate::tokenharbor_check::CheckStreamEvent as Ev;
    let rate_limited =
        r#"{"error":"rate_limited","message":"Too many allowance checks from this address. Once a minute is plenty; try again in 3 s."}"#
            .to_string();
    let echo = Arc::new(AllowanceEcho::scripted(vec![
        (200, None, tokenharbor_allowance_body()),
        (429, Some("0"), rate_limited),
        // Дальше — любой живой ответ: следующая серия его получит после сна.
        (200, None, tokenharbor_allowance_body()),
        (200, None, tokenharbor_allowance_body()),
        (200, None, tokenharbor_allowance_body()),
    ]));
    let base = allowance_echo_serve(echo.clone()).await;
    let (state, dir) = state_for(
        &base,
        vec![
            key("k1", "th-cancel-1", true),
            key("k2", "th-cancel-2", true),
        ],
    );
    let provider = state.config().provider("mock").expect("provider").clone();
    let plan =
        crate::tokenharbor_check::build_tokenharbor_plan(&provider, &state.config()).expect("план");

    // Общий sink первой серии: события видны и после abort таска.
    struct SharedSink(std::sync::Arc<std::sync::Mutex<Vec<Ev>>>);
    impl crate::tokenharbor_check::CheckEventSink for SharedSink {
        fn emit(&mut self, event: Ev) {
            self.0.lock().unwrap_or_else(|p| p.into_inner()).push(event);
        }
    }
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Ev>::new()));
    let task = tokio::spawn({
        let state = state.clone();
        let provider = provider.clone();
        let plan = plan.clone();
        let events = events.clone();
        async move {
            let mut s = SharedSink(events);
            let _ = crate::tokenharbor_check::run_paced_plan_events(
                &state,
                &provider,
                plan,
                std::time::Duration::ZERO,
                &mut s,
                false,
            )
            .await;
        }
    });
    // Ждём, пока серия упрётся в 429 (key_retry_wait): серверный срок поставлен,
    // серия спит в паузе ретрая — именно здесь её «оборвёт» клиент.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let seen = events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|e| matches!(e, Ev::KeyRetryWait { .. }));
        if seen {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "key_retry_wait не пришёл вовремя: {:?}",
            events.lock().unwrap_or_else(|p| p.into_inner()).len()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // «Клиент закрыл чтение»: future серии падает — Drop снимает замок.
    task.abort();
    let _ = task.await;

    // Следующая серия: замок снят (не «уже идёт»), но серверный срок 429
    // (3 с из тела) сохранён — первый запрос уйдёт НЕ раньше, чем через ~2 с
    // от старта второй серии (3 с минус уже истёкшая пауза ретрая).
    let mut sink2 = RecordingSink { events: Vec::new() };
    let started = tokio::time::Instant::now();
    crate::tokenharbor_check::run_paced_plan_events(
        &state,
        &provider,
        plan,
        std::time::Duration::ZERO,
        &mut sink2,
        false,
    )
    .await
    .expect("вторая серия после отмены стартует (замок снят)");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_secs(2),
        "серверный срок после отмены СОХРАНИЛСЯ (серия подождала {elapsed:?})"
    );
    assert!(
        matches!(sink2.events.last(), Some(Ev::SeriesDone { .. })),
        "вторая серия завершилась штатно"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Фаза B: персистентность снимков квот (`quota-snapshots.json`) ──

fn quota_snapshot_fixture(used_pct: u8, observed_secs: u64) -> cloud_routers_core::keys::KeyQuotaSnapshot {
    cloud_routers_core::keys::KeyQuotaSnapshot {
        reset_at: Some(
            std::time::UNIX_EPOCH
                + std::time::Duration::from_secs(observed_secs + 86_400),
        ),
        exhausted: false,
        models_enabled: true,
        used_pct: Some(used_pct),
        observed_at: std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(observed_secs),
    }
}

/// Round-trip: снимки в `KeyRotation.quota` → `quota-snapshots.json` (отдельный
/// runtime-файл, gateway.json не тронут, .tmp не остаётся) → новый AppState
/// поднимает снимки с диска тем же `observed_at` (warm-start).
#[tokio::test]
async fn quota_snapshots_persist_and_warm_start_roundtrip() {
    let (state, dir) = tokenharbor_state_for(
        "http://127.0.0.1:9",
        vec![key("k1", "th-warm-1", true), key("k2", "th-warm-2", true)],
    );
    let gateway_before =
        std::fs::read(cloud_routers_core::store::config_path(&dir)).expect("gateway.json до");
    let s1 = quota_snapshot_fixture(30, 1_900_000_000);
    let s2 = quota_snapshot_fixture(70, 1_900_000_100);
    state.rotation().record_key_quota("mock", "uid-k1", s1.clone());
    state.rotation().record_key_quota("mock", "uid-k2", s2.clone());
    crate::tokenharbor_check::save_quota_snapshots(&state).expect("save snapshots");

    let path = crate::tokenharbor_check::quota_snapshots_path(&dir);
    assert!(path.exists(), "файл снимков создан: {}", path.display());
    let raw = std::fs::read_to_string(&path).expect("read snapshots");
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("snapshots json");
    assert_eq!(parsed["version"], 1, "версия формата в файле");
    assert_eq!(
        parsed["snapshots"].as_array().map(|a| a.len()),
        Some(2),
        "две записи по ключам: {raw}"
    );
    let gateway_after =
        std::fs::read(cloud_routers_core::store::config_path(&dir)).expect("gateway.json после");
    assert_eq!(
        gateway_before, gateway_after,
        "снимки не пишутся в gateway.json (SSOT конфига не тронут)"
    );
    let leftovers: Vec<String> = std::fs::read_dir(&dir)
        .expect("read dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp") || name.contains(".tmp."))
        .collect();
    assert!(leftovers.is_empty(), "атомарная запись не оставляет .tmp: {leftovers:?}");

    // Новый процесс на том же каталоге: warm-start читает файл при старте.
    let fresh = AppState::new(&dir).expect("fresh state");
    assert_eq!(
        fresh.rotation().quota_snapshot("mock", "uid-k1"),
        Some(s1),
        "снимок k1 восстановлен с тем же observed_at"
    );
    assert_eq!(
        fresh.rotation().quota_snapshot("mock", "uid-k2"),
        Some(s2),
        "снимок k2 восстановлен"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Загрузка отбрасывает записи удалённых провайдеров/ключей; битый JSON и
/// чужая версия формата не валят старт — снимков просто нет.
#[tokio::test]
async fn quota_snapshots_load_filters_deleted_keys_and_tolerates_broken_file() {
    let (state, dir) = tokenharbor_state_for(
        "http://127.0.0.1:9",
        vec![key("k1", "th-filter-1", true), key("k2", "th-filter-2", true)],
    );
    state
        .rotation()
        .record_key_quota("mock", "uid-k1", quota_snapshot_fixture(10, 1_900_000_000));
    state
        .rotation()
        .record_key_quota("mock", "uid-k2", quota_snapshot_fixture(20, 1_900_000_010));
    crate::tokenharbor_check::save_quota_snapshots(&state).expect("save snapshots");
    let path = crate::tokenharbor_check::quota_snapshots_path(&dir);

    // Дописываем в файл записи несуществующих ключа и провайдера.
    let mut parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
    let template = parsed["snapshots"][0].clone();
    for (pid, uid) in [("mock", "uid-ghost"), ("vanished", "uid-k1")] {
        let mut entry = template.clone();
        entry["provider_id"] = serde_json::Value::String(pid.into());
        entry["key_uid"] = serde_json::Value::String(uid.into());
        parsed["snapshots"]
            .as_array_mut()
            .expect("array")
            .push(entry);
    }
    std::fs::write(&path, serde_json::to_string_pretty(&parsed).expect("to json"))
        .expect("write patched");

    let fresh = AppState::new(&dir).expect("fresh state");
    assert!(fresh.rotation().quota_snapshot("mock", "uid-k1").is_some(), "живой ключ восстановлен");
    assert_eq!(
        fresh.rotation().quota_snapshot("mock", "uid-ghost"),
        None,
        "неизвестный key_uid отброшен"
    );
    assert_eq!(
        fresh.rotation().quota_snapshot("vanished", "uid-k1"),
        None,
        "неизвестный provider_id отброшен"
    );

    // Битый JSON → старт без паники, снимков нет.
    std::fs::write(&path, "{not a json").expect("write broken");
    let broken = AppState::new(&dir).expect("state on broken file");
    assert_eq!(broken.rotation().quota_snapshot("mock", "uid-k1"), None);

    // Чужая версия формата → warn и пусто.
    std::fs::write(&path, r#"{"version":999,"snapshots":[]}"#).expect("write bad version");
    let foreign = AppState::new(&dir).expect("state on foreign version");
    assert_eq!(foreign.rotation().quota_snapshot("mock", "uid-k1"), None);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Завершение серверной серии само сбрасывает снимки на диск: после
/// `await_series` файл `quota-snapshots.json` уже содержит все ключи серии.
#[tokio::test]
async fn quota_check_series_finish_writes_snapshots_file() {
    let echo = Arc::new(AllowanceEcho::new(200, &tokenharbor_allowance_body()));
    let base = allowance_echo_serve(echo.clone()).await;
    let (state, dir) = tokenharbor_state_for(
        &base,
        vec![key("k1", "th-save-1", true), key("k2", "th-save-2", true)],
    );
    let provider = state.config().provider("mock").expect("provider").clone();
    let sub = state.quota_checks().start_or_attach(
        &state,
        &provider,
        crate::tokenharbor_check::CheckTrigger::Manual,
    );
    let summary = crate::tokenharbor_check::await_series(sub)
        .await
        .expect("серия");
    assert_eq!(summary.results.len(), 2);
    let path = crate::tokenharbor_check::quota_snapshots_path(&dir);
    let raw = std::fs::read_to_string(&path).expect("снимки записаны после серии");
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("json");
    assert_eq!(parsed["version"], 1);
    assert_eq!(
        parsed["snapshots"].as_array().map(|a| a.len()),
        Some(2),
        "в файле снимки обоих ключей: {raw}"
    );
    let fresh = AppState::new(&dir).expect("fresh state");
    for uid in ["uid-k1", "uid-k2"] {
        assert!(
            fresh.rotation().quota_snapshot("mock", uid).is_some(),
            "warm-start видит снимок {uid}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ──────────────── остаток free-запросов ключей SandBase ────────────────

/// 200 с историей за сутки → DTO: used = `total`, лимит Bronze 200, остаток,
/// сброс в ближайшую полночь UTC и серверный срез для тикающего отсчёта.
#[tokio::test]
async fn sandbase_key_check_reads_history_total_and_builds_quota() {
    let body = r#"{"items":[],"total":37,"page":1,"page_size":1}"#;
    let echo = Arc::new(AllowanceEcho::new(200, body));
    let base = allowance_echo_serve(echo.clone()).await;

    let (state, dir) = state_for(&base, vec![key("k1", "sb-secret-1", true)]);
    // Каталог должен содержать free-модель: по ней строится фильтр истории.
    state
        .update_config(|c| {
            if let Some(p) = c.provider_mut("mock") {
                p.models.push(DiscoveredModel {
                    id: "deepseek/x:free".into(),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .expect("seed free model");

    let provider = state.config().provider("mock").expect("provider").clone();
    let config = state.config();
    let plan = crate::sandbase_check::build_sandbase_plan(&provider, &config).expect("план");
    assert_eq!(plan.kind, crate::key_check::KeyCheckKind::SandBaseFreeQuota);
    assert_eq!(plan.models, vec!["deepseek/x:free".to_string()]);

    let summary = crate::key_check::run_plan(&state, &provider, plan)
        .await
        .expect("run plan");

    // Доставка: GET на /v1/account/history (база теста без /v1 — дописан), Bearer.
    let hits = echo.hits();
    assert_eq!(hits.len(), 1, "один ключ — один запрос: {hits:?}");
    assert_eq!(hits[0].0, "GET");
    assert_eq!(hits[0].1, "/v1/account/history");
    assert_eq!(hits[0].2, "Bearer sb-secret-1");

    let r0 = &summary.results[0];
    assert_eq!(r0.verdict, crate::key_check::CheckVerdict::Valid);
    assert_eq!(r0.model, "deepseek/x:free");
    assert!(
        r0.detail.is_empty(),
        "тело 200 в detail не тащим: {}",
        r0.detail
    );
    let q = r0
        .sandbase_quota
        .as_ref()
        .expect("остаток заполняется из total");
    assert_eq!(q.used, 37);
    assert_eq!(q.limit, crate::sandbase_check::DEFAULT_FREE_DAILY_LIMIT);
    assert_eq!(q.remaining, 163);
    assert!(q.limit_known);
    assert!(!q.exhausted);
    assert_eq!(q.models, vec!["deepseek/x:free".to_string()]);
    assert!(
        q.reset_at.ends_with("T00:00:00Z"),
        "сброс — полночь UTC: {}",
        q.reset_at
    );
    assert!(
        chrono::DateTime::parse_from_rfc3339(&q.server_now).is_ok(),
        "server_now — ISO8601: {}",
        q.server_now
    );
    assert!(
        !q.time_left_text.is_empty() && q.time_left_text != "сброс просрочен",
        "отсчёт до сброса: {}",
        q.time_left_text
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 401 (ключ отвергнут) → Invalid, остатка нет, причина — в detail.
#[tokio::test]
async fn sandbase_key_check_401_is_invalid_without_quota() {
    let echo = Arc::new(AllowanceEcho::new(401, r#"{"error":"invalid API key"}"#));
    let base = allowance_echo_serve(echo.clone()).await;

    let (state, dir) = state_for(&base, vec![key("k1", "bad-key", true)]);
    state
        .update_config(|c| {
            if let Some(p) = c.provider_mut("mock") {
                p.models.push(DiscoveredModel {
                    id: "deepseek/x:free".into(),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .expect("seed free model");

    let provider = state.config().provider("mock").expect("provider").clone();
    let config = state.config();
    let plan = crate::sandbase_check::build_sandbase_plan(&provider, &config).expect("план");
    let summary = crate::key_check::run_plan(&state, &provider, plan)
        .await
        .expect("run plan");

    let r0 = &summary.results[0];
    assert_eq!(r0.verdict, crate::key_check::CheckVerdict::Invalid);
    assert!(
        r0.sandbase_quota.is_none(),
        "при ошибке остатка быть не может: {:?}",
        r0.sandbase_quota
    );
    assert!(
        r0.detail.contains("invalid API key"),
        "причина отказа видна текстом: {}",
        r0.detail
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ──────────────────────────── дамп тел запрос/ответ ────────────────────────────

/// Все записи дампа каталога как JSON-объекты (части после ротации — тоже).
fn dump_records(dir: &std::path::Path) -> Vec<serde_json::Value> {
    let mut files: Vec<_> = std::fs::read_dir(dir.join("logs"))
        .expect("каталог logs должен существовать")
        .map(|e| e.expect("entry").path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().starts_with("dump_"))
                .unwrap_or(false)
        })
        .collect();
    files.sort();
    let mut out = Vec::new();
    for f in files {
        let text = std::fs::read_to_string(&f).expect("дамп читается");
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            out.push(serde_json::from_str(line).expect("каждая строка — валидный JSON"));
        }
    }
    out
}

#[tokio::test]
async fn body_dump_writes_request_and_response_pair() {
    // Нестримовый ответ: пара req/resp байт-в-байт, секрет ключа — не в файле.
    let reply = br#"{"id":"c1","choices":[{"message":{"content":"ok"}}]}"#.to_vec();
    let (base, _mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: reply.clone(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-secret-value-1", true)]);

    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[{"role":"user","content":"привет"}],"temperature":0.7})).await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;

    let recs = dump_records(&dir);
    assert_eq!(recs.len(), 2, "ровно пара req/resp: {:?}", recs);
    assert_eq!(recs[0]["dir"], "req");
    assert_eq!(
        recs[0]["model"], "mock/m1",
        "в дампе — имя, которое просил клиент"
    );
    assert_eq!(recs[0]["provider"], "mock");
    assert_eq!(recs[0]["key"], "k1", "id ключа пишется, сам секрет — нет");
    assert_eq!(recs[0]["stream"], false);
    assert_eq!(recs[0]["status"], serde_json::Value::Null);
    let dumped_url = recs[0]["url"].as_str().expect("url — строка");
    assert!(
        dumped_url.starts_with(&base),
        "URL указывает на мок: {dumped_url}"
    );
    assert!(
        !dumped_url.contains('?'),
        "query (место секретов у части провайдеров) не пишется"
    );
    let upstream_body: serde_json::Value =
        serde_json::from_str(recs[0]["body"].as_str().expect("тело — строка"))
            .expect("тело запроса — JSON");
    assert_eq!(
        upstream_body["model"], "m1",
        "апстрим получает переписанный id модели"
    );
    assert_eq!(upstream_body["temperature"], 0.7);
    assert_eq!(recs[1]["dir"], "resp");
    assert_eq!(recs[1]["status"], 200);
    assert_eq!(recs[1]["stream"], false);
    assert_eq!(recs[1]["completed"], true);
    assert_eq!(
        recs[1]["body"],
        String::from_utf8_lossy(&reply).as_ref(),
        "тело ответа байт-в-байт"
    );

    for entry in std::fs::read_dir(dir.join("logs")).expect("logs") {
        let text = std::fs::read_to_string(entry.expect("e").path()).expect("read");
        assert!(
            !text.contains("sk-secret-value-1"),
            "секрет ключа утёк в дамп"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn body_dump_captures_streamed_response() {
    // SSE: дамп пишется по завершении потока, тело — вся SSE-последовательность.
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"При\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"вет\"}}]}\n\n",
        "data: [DONE]\n\n"
    )
    .as_bytes()
    .to_vec();
    let (base, _mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: sse.clone(),
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(
        state,
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let body = body_string(r).await;
    assert!(body.contains("[DONE]"), "поток дочитан до конца: {body}");

    let recs = dump_records(&dir);
    assert_eq!(recs.len(), 2, "пара req/resp и для стрима: {:?}", recs);
    assert_eq!(recs[0]["stream"], true, "stream=true от запроса клиента");
    assert_eq!(recs[1]["dir"], "resp");
    assert_eq!(recs[1]["stream"], true);
    assert_eq!(
        recs[1]["completed"], true,
        "поток дочитан — дамп помечен как полный"
    );
    assert_eq!(
        recs[1]["body"],
        String::from_utf8_lossy(&sse).as_ref(),
        "тело потока сохранено целиком"
    );
    // Длительность — факт, а не гарантия: локальный мок отвечает быстрее
    // миллисекунды, и честное значение здесь 0. Проверяем, что поле записано.
    assert!(
        recs[1]["dur_ms"].is_u64(),
        "dur_ms обязан быть в записи: {:?}",
        recs[1]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ───────────────────── проверка доступности моделей (P3.2) ─────────────────────

use crate::model_check::{check_models, ModelVerdict};

/// Не-чат модели классифицируются по имени и НЕ уходят в сеть: база указывает
/// на заведомо мёртвый порт, поэтому любой сетевой вызов провалил бы тест.
#[tokio::test]
async fn model_check_skips_non_chat_models_without_network() {
    let (state, dir) = state_for("http://127.0.0.1:9", vec![key("k1", "s1", true)]);
    let config = state.config();
    let provider = config.providers[0].clone();
    let results = check_models(
        &state,
        &provider,
        &config,
        &["text-embedding-3-large".into(), "whisper-1".into()],
    )
    .await
    .expect("проверка не должна требовать ключ/сеть для не-чат моделей");
    assert_eq!(results.len(), 2);
    assert!(
        results
            .iter()
            .all(|r| r.verdict == ModelVerdict::NotChatModel && r.status.is_none()),
        "обе модели обязаны быть not_chat_model без HTTP: {:?}",
        results
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Чат-модель реально пробуется: `max_tokens: 16`, `stream: false`, Bearer.
#[tokio::test]
async fn model_check_probes_chat_model_with_minimal_request() {
    let (base, mock) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for(&base, vec![key("k1", "s1", true)]);
    let config = state.config();
    let provider = config.providers[0].clone();
    let results = check_models(
        &state,
        &provider,
        &config,
        &["m1".into(), "text-embedding-3-small".into()],
    )
    .await
    .expect("проверка");
    assert_eq!(results[0].verdict, ModelVerdict::Ok);
    assert_eq!(results[0].status, Some(200));
    assert_eq!(results[1].verdict, ModelVerdict::NotChatModel);
    assert_eq!(
        mock.chat_count(),
        1,
        "embedding-модель не должна ходить в сеть"
    );
    assert_eq!(mock.models(), vec!["m1".to_string()]);
    assert_eq!(mock.auths(), vec!["Bearer s1".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Явный текст апстрима «model is not a chat model» превращает 400 в
/// `not_chat_model`, а не в «сломана».
#[tokio::test]
async fn model_check_maps_explicit_not_chat_body() {
    let (base, _mock) = start_mock(MockBehavior::error(
        400,
        r#"{"error":{"message":"model is not a chat model"}}"#,
    ))
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "s1", true)]);
    let config = state.config();
    let provider = config.providers[0].clone();
    let results = check_models(&state, &provider, &config, &["m1".into()])
        .await
        .expect("проверка");
    assert_eq!(results[0].verdict, ModelVerdict::NotChatModel);
    assert_eq!(results[0].status, Some(400));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Обычная ошибка апстрима — честный `upstream_error` со статусом, без
/// подмены вердикта на «не чат-модель».
#[tokio::test]
async fn model_check_reports_failure_with_status() {
    let (base, _mock) = start_mock(MockBehavior::error(
        500,
        r#"{"error":{"message":"upstream overloaded"}}"#,
    ))
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "s1", true)]);
    let config = state.config();
    let provider = config.providers[0].clone();
    let results = check_models(&state, &provider, &config, &["m1".into()])
        .await
        .expect("проверка");
    assert_eq!(results[0].verdict, ModelVerdict::UpstreamError);
    assert_eq!(results[0].status, Some(500));
    assert!(
        results[0]
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("overloaded")),
        "деталь обязана содержать текст апстрима: {:?}",
        results[0]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── ТЗ спеца 19.12.2026, этап 5: форма запроса ───────────────

#[tokio::test]
async fn combo_member_tools_grammar_rejection_is_remembered_per_schema() {
    // `400 guided_decoding` — свойство СХЕМЫ tools, а не участника: карантина
    // нет, но следующий запрос с той же схемой этот участник пропускает без
    // сетевой попытки. Запрос без tools идёт к нему снова (признаки
    // ортогональны — ТЗ спеца 19.12.2026, этапы 2 и 4).
    let (base_a, mock_a) = start_mock_with(
        ok_sse_behavior(),
        MockBehavior::error(
            400,
            r#"{"error":{"message":"guided_decoding failed: grammar is over the limit","code":"guided_decoding"}}"#,
        ),
        1,
    )
    .await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let with_tools = serde_json::json!({
        "model": "fast",
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true,
        "tools": [{"type": "function", "function": {"name": "lookup", "parameters": {"type": "object", "properties": {}}}}],
        "tool_choice": "auto"
    });

    // 1) Первый запрос: `a` отверг грамматику, ответил `b`.
    let r = post_chat(state.clone(), with_tools.clone()).await;
    assert_eq!(r.status(), StatusCode::OK, "ответ дал второй участник");
    let _ = body_string(r).await;
    assert_eq!(mock_a.chat_count(), 1);
    assert_eq!(mock_b.chat_count(), 1);
    assert!(
        state.member_health().cooling("a", "m1").is_none(),
        "грамматика tools — не карантин участника"
    );

    // 2) Тот же запрос: `a` пропущен без сетевой попытки.
    let r = post_chat(state.clone(), with_tools).await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(
        mock_a.chat_count(),
        1,
        "схема tools запомнена — в `a` второй раз не ходим"
    );
    assert_eq!(mock_b.chat_count(), 2);

    // 3) Без tools — `a` снова пригоден.
    let r = post_chat(
        state.clone(),
        serde_json::json!({
            "model": "fast",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(mock_a.chat_count(), 2, "без tools участник снова пробуется");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_member_image_rejection_skips_only_image_requests() {
    // `400 does not support images` — свойство формы запроса: запоминаем
    // признак «не принимает картинки», текстовые запросы идут к участнику
    // как обычно (ТЗ спеца 19.12.2026, этап 4).
    let (base_a, mock_a) = start_mock_with(
        ok_sse_behavior(),
        MockBehavior::error(
            400,
            r#"{"error":{"message":"This model does not support images"}}"#,
        ),
        1,
    )
    .await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );

    let with_image = serde_json::json!({
        "model": "fast",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "what is this"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]}],
        "stream": true
    });

    let r = post_chat(state.clone(), with_image.clone()).await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "картинку принял второй участник"
    );
    let _ = body_string(r).await;
    assert_eq!(mock_a.chat_count(), 1);
    assert_eq!(mock_b.chat_count(), 1);

    // Тот же запрос с картинкой: `a` пропущен без попытки.
    let r = post_chat(state.clone(), with_image).await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(
        mock_a.chat_count(),
        1,
        "признак «не принимает картинки» запомнен"
    );
    assert_eq!(mock_b.chat_count(), 2);

    // Текстовый запрос — `a` снова пригоден.
    let r = post_chat(
        state.clone(),
        serde_json::json!({
            "model": "fast",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(mock_a.chat_count(), 2, "без картинок участник пробуется");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_catalog_text_only_member_is_skipped_for_images_without_attempt() {
    // Каталог `GET /models` сообщил `supports_images=false` — запрос с
    // картинкой пропускает участника СРАЗУ, без сетевой попытки и без
    // карантина; картинки при этом не вырезаются, ответ даёт следующий.
    let (base_a, mock_a) = start_mock(ok_sse_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo_with_supports(&base_a, Some(false), Some(&base_b), Some(true));

    let with_image = serde_json::json!({
        "model": "fast",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "what is this"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]}],
        "stream": true
    });
    let r = post_chat(state.clone(), with_image).await;
    assert_eq!(
        r.status(),
        StatusCode::OK,
        "картинку принял второй участник"
    );
    let _ = body_string(r).await;
    assert_eq!(
        mock_a.chat_count(),
        0,
        "текстовая по каталогу пропущена без сетевой попытки"
    );
    assert_eq!(mock_b.chat_count(), 1);
    assert!(
        state.member_health().cooling("a", "m1").is_none(),
        "модальность — не поломка, карантина нет"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_catalog_text_only_member_still_serves_text_requests() {
    // Текстовый запрос в ту же связку не затрагивается: идёт к первому
    // участнику как обычно.
    let (base_a, mock_a) = start_mock(ok_sse_behavior()).await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo_with_supports(&base_a, Some(false), Some(&base_b), Some(true));

    let r = post_chat(
        state.clone(),
        serde_json::json!({
            "model": "fast",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(mock_a.chat_count(), 1, "текстовый запрос идёт в первого");
    assert_eq!(mock_b.chat_count(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_catalog_text_only_sole_member_still_hits_upstream_for_real_error() {
    // Единственный участник с `supports_images=false` и запрос с картинкой:
    // пропускать некого — идём в апстрим и отдаём его РЕАЛЬНУЮ ошибку, а не
    // синтетику «переходим к следующему».
    let (base_a, mock_a) = start_mock(MockBehavior::error(
        404,
        r#"{"error":{"message":"No endpoints found that support image input"}}"#,
    ))
    .await;
    let (state, dir) = state_combo_with_supports(&base_a, Some(false), None, None);

    let r = post_chat(
        state.clone(),
        serde_json::json!({
            "model": "fast",
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
            ]}],
            "stream": true
        }),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::NOT_FOUND,
        "последний/единственный участник обязан вернуть реальный 404"
    );
    let text = body_string(r).await;
    assert!(
        text.contains("support image input"),
        "ошибка апстрима должна сохраниться: {text}"
    );
    assert_eq!(
        mock_a.chat_count(),
        1,
        "единственный участник получил запрос"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_catalog_unknown_member_is_tried_then_remembered_after_real_404() {
    // Каталог молчит (`None`): первая попытка с картинкой идёт в участника
    // как раньше, реальный 404 запоминается `RequestCompatibility`, и только
    // затем следующие запросы с картинкой его пропускают.
    let (base_a, mock_a) = start_mock_with(
        ok_sse_behavior(),
        MockBehavior::error(
            404,
            r#"{"error":{"message":"No endpoints found that support image input"}}"#,
        ),
        1,
    )
    .await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    let (state, dir) = state_combo_with_supports(&base_a, None, Some(&base_b), Some(true));

    let with_image = serde_json::json!({
        "model": "fast",
        "messages": [{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]}],
        "stream": true
    });
    let r = post_chat(state.clone(), with_image.clone()).await;
    assert_eq!(r.status(), StatusCode::OK, "ответил второй участник");
    let _ = body_string(r).await;
    assert_eq!(
        mock_a.chat_count(),
        1,
        "неизвестная модальность — проба как раньше"
    );
    assert_eq!(mock_b.chat_count(), 1);

    let r = post_chat(state.clone(), with_image).await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(
        mock_a.chat_count(),
        1,
        "после реального 404 участник пропущен по памяти"
    );
    assert_eq!(mock_b.chat_count(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn combo_exhausted_keys_are_skipped_by_rotation_without_error_spam() {
    // SSOT кулдаунов — `KeyRotation` (ТЗ спеца 19.12.2026, этап 3): после
    // `429 insufficient_quota` ключ спит 6 ч, и следующий запрос пропускает
    // участника ДО сетевой попытки. В журнале — WARN, а не ERROR «все ключи
    // исчерпаны/мертвы»: это штатное состояние, а не поломка.
    let (base_a, mock_a) = start_mock(MockBehavior::error(
        429,
        r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota","code":"insufficient_quota"}}"#,
    ))
    .await;
    let (base_b, mock_b) = start_mock(ok_sse_behavior()).await;
    // Две попытки на участника: первая ловит 429 и ставит ключ в 6-часовой
    // кулдаун, вторая доходит до `all_keys_terminal_for` и отдаёт Neutral —
    // как в бою (`max_attempts` = 20). С одной попыткой цикл обрывался на
    // «лимит попыток 1/1», и участник уходил в 15-секундный карантин
    // `MemberHealth` вместо SSOT-кулдауна `KeyRotation`.
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        2,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "ответ дал второй участник");
    let _ = body_string(r).await;
    assert_eq!(
        mock_a.chat_count(),
        1,
        "первый участник получил 429 один раз"
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(
        mock_a.chat_count(),
        1,
        "ключ в 6-часовом кулдауне — к апстриму не ходим"
    );
    assert_eq!(mock_b.chat_count(), 2);

    let events = state.events().since(0);
    assert!(
        events
            .iter()
            .any(|e| e.level == "warn" && e.message.contains("все ключи в кулдауне")),
        "журнал честно объясняет пропуск: {:?}",
        events.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
    assert!(
        !events
            .iter()
            .any(|e| e.level == "error" && e.message.contains("все ключи")),
        "штатный кулдаун не должен кричать ERROR: {:?}",
        events.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sole_transient_with_retry_after_waits_instead_of_immediate_retry() {
    // Баг №3 ТЗ спеца 19.12.2026: на одиночном пути первый `ProviderTransient`
    // повторялся через 0 мс, а `Retry-After` апстрима терялся. Теперь явный
    // срок — нижняя граница паузы даже при первой ошибке.
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior {
            chat_status: 429,
            chat_content_type: "application/json".into(),
            chat_body: br#"{"error":{"message":"upstream overloaded","code":"upstream_busy"}}"#
                .to_vec(),
            chat_headers: vec![("retry-after".into(), "1".into())],
            models_body: models_body_json(),
            ..Default::default()
        },
        1,
    )
    .await;
    let (state, dir) = state_for_retry(
        &base,
        vec![key("k1", "sk-1", true)],
        RetryConfig {
            // Три попытки: пауза по `Retry-After` сама расходует одну
            // (цикл считает ожидание попыткой), поэтому при `2` повтор
            // не начинался вовсе — «лимит попыток 2/2» отдавал 429.
            max_attempts: 3,
            base_delay_ms: 1,
            max_delay_ms: 5_000,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );

    let started = std::time::Instant::now();
    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    let elapsed = started.elapsed();
    assert_eq!(r.status(), StatusCode::OK, "повтор после паузы удался");
    let _ = body_string(r).await;
    assert_eq!(mock.chat_count(), 2, "ровно один повтор");
    assert!(
        elapsed >= std::time::Duration::from_millis(900),
        "Retry-After: 1 с — нижняя граница паузы, а не 0 мс: {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn metrics_reports_keys_exhausted_from_key_rotation() {
    // Дашборд обязан видеть «ключи исчерпаны» и после отказа от 30-минутного
    // таймера `MemberHealth`: источник — `KeyRotation` (`probe_member_keys`),
    // остаток — точный (6 ч), `source: "key_rotation"` (ТЗ спеца 19.12.2026,
    // этап 3).
    let (base_a, _mock_a) = start_mock(MockBehavior::error(
        429,
        r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota","code":"insufficient_quota"}}"#,
    ))
    .await;
    let (base_b, _mock_b) = start_mock(ok_sse_behavior()).await;
    // Две попытки — как в бою: участник обязан уйти в SSOT-кулдаун
    // `KeyRotation` (Neutral), а не в 15-секундный карантин `MemberHealth`,
    // иначе синтез `keys_exhausted` дедуплицируется карантином.
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        2,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;

    let app = crate::server::build(state.clone());
    let r = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/metrics")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("response");
    assert_eq!(r.status(), StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body"),
    )
    .expect("json");

    let members = v["members"].as_array().expect("members — массив");
    let entry = members
        .iter()
        .find(|m| m["provider_id"] == "a" && m["model_id"] == "m1")
        .unwrap_or_else(|| panic!("нет записи keys_exhausted для a/m1: {members:?}"));
    assert_eq!(entry["class"], "keys_exhausted");
    assert_eq!(entry["source"], "key_rotation");
    assert_eq!(entry["terminal"], true);
    assert!(
        entry["remaining_sec"].as_u64().expect("remaining_sec") > 60,
        "остаток берётся из KeyRotation (6 ч), а не из 30-минутного таймера: {entry:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ───────────────────── комбо релеев: failover и здоровье ─────────────────────

fn worker_slot(id: &str, base: &str) -> RelaySlot {
    RelaySlot {
        id: id.into(),
        kind: cloud_routers_core::config::RELAY_KIND_VERCEL.into(),
        url: Some(base.into()),
        relay_secret: Some("secret".into()),
        ..Default::default()
    }
}

fn combo_retry() -> RetryConfig {
    RetryConfig {
        max_attempts: 1,
        base_delay_ms: 1,
        max_delay_ms: 5,
        jitter_percent: 0,
        probe_hard_cap_secs: 5,
        ..Default::default()
    }
}

fn state_for_relay_ref(
    base_url: &str,
    keys: Vec<AccountKey>,
    relays: Vec<RelaySlot>,
    relay_ref: &str,
    combo_members: Option<Vec<String>>,
    retry: RetryConfig,
) -> (AppState, std::path::PathBuf) {
    let (state, dir) = state_for_retry(base_url, keys, retry);
    state
        .update_config(|cfg| {
            cfg.relays = relays;
            if let Some(members) = combo_members {
                cfg.relay_combos
                    .push(cloud_routers_core::config::RelayComboConfig {
                        name: relay_ref.to_string(),
                        members,
                    });
            }
            cfg.providers[0].relay_id = Some(relay_ref.to_string());
            Ok(())
        })
        .expect("relay config");
    (state, dir)
}

fn relaydown_body() -> &'static str {
    r#"{"error":{"code":"403","message":"Forbidden","id":"fra1::1797746848-H6NCurTMUyqusXve8zr02PDuekxPfkja"}}"#
}

#[tokio::test]
async fn relay_combo_relaydown_fails_over_and_bypasses_degraded_slot() {
    let (base1, mock1) = start_mock(MockBehavior::error(403, relaydown_body())).await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let keys = vec![key("k1", "sk-1", true)];
    let (state, dir) = state_for_relay_ref(
        &base2,
        keys.clone(),
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert_eq!(mock1.chat_count(), 1);
    assert_eq!(mock2.chat_count(), 1);
    assert!(state.config().providers[0].keys[0].is_active, "ключ жив");
    assert!(state.route_health().is_degraded("relay:s1"));
    let s = state.metrics().series("mock", "m1");
    assert_eq!(s.attempts, 1, "промежуточный слот не пишет Fail-метрику");
    assert_eq!(s.fails, 0);

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(mock1.chat_count(), 1, "деградированный слот пропущен сразу");
    assert_eq!(mock2.chat_count(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_combo_worker_token_401_fails_over_without_killing_key() {
    let (base1, mock1) = start_mock(MockBehavior::error(
        401,
        r#"{"error":{"message":"missing or invalid x-relay-token"}}"#,
    ))
    .await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(mock1.chat_count(), 1);
    assert_eq!(mock2.chat_count(), 1);
    assert!(state.config().providers[0].keys[0].is_active);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_combo_mixed_worker_then_proxy_sends_no_relay_headers() {
    let (base1, _mock1) = start_mock(MockBehavior::error(403, relaydown_body())).await;
    let (base2, _mock2) = start_mock(ok_chat_behavior()).await;
    let (proxy_addr, observed) = start_http_proxy().await;
    let proxy_slot = RelaySlot {
        id: "px".into(),
        kind: cloud_routers_core::config::RELAY_KIND_PROXY.into(),
        proxy_type: Some(cloud_routers_core::config::PROXY_TYPE_HTTP.into()),
        host: Some(proxy_addr.ip().to_string()),
        port: Some(proxy_addr.port()),
        ..Default::default()
    };
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![worker_slot("s1", &base1), proxy_slot],
        "chain",
        Some(vec!["s1".into(), "px".into()]),
        combo_retry(),
    );
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let names = observed
        .header_names
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert_eq!(names.len(), 1);
    assert!(!names[0].iter().any(|h| h == "x-relay-token" || h == "x-target-url"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_combo_transport_and_cdn_blocks_fail_over() {
    let (hole, _count) = start_black_hole().await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![worker_slot("s1", &hole), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(mock2.chat_count(), 1);
    assert!(state.config().providers[0].keys[0].is_active);
    let _ = std::fs::remove_dir_all(&dir);

    let (cdn, mock_cdn) = start_mock(MockBehavior::error(
        403,
        "<html><title>Just a moment...</title><body>cf-browser-verification</body></html>",
    ))
    .await;
    let (ok_base, mock_ok) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &ok_base,
        vec![key("k2", "sk-2", true)],
        vec![worker_slot("s1", &cdn), worker_slot("s2", &ok_base)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    let cdn_status = r.status();
    let cdn_body = body_string(r).await;
    assert_eq!(cdn_status, StatusCode::OK, "{cdn_body}");
    assert_eq!(mock_cdn.chat_count(), 1);
    assert_eq!(mock_ok.chat_count(), 1);
    assert!(state.config().providers[0].keys[0].is_active);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_combo_ordinary_provider_errors_do_not_switch_slots() {
    for (status, body) in [
        (401u16, r#"{"error":{"message":"invalid_api_key"}}"#),
        (429, r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#),
        (500, r#"{"error":{"message":"internal error"}}"#),
    ] {
        let (base1, mock1) = start_mock(MockBehavior::error(status, body)).await;
        let (base2, mock2) = start_mock(ok_chat_behavior()).await;
        let (state, dir) = state_for_relay_ref(
            &base2,
            vec![key("k1", "sk-1", true)],
            vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
            "chain",
            Some(vec!["s1".into(), "s2".into()]),
            combo_retry(),
        );
        let r = post_chat(
            state.clone(),
            serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
        )
        .await;
        assert_ne!(r.status(), StatusCode::OK, "status {status} сохранён");
        assert_eq!(mock1.chat_count(), 1, "слот 1 спрошен");
        assert_eq!(mock2.chat_count(), 0, "обычная ошибка не переключает слот");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn relay_combo_exhaustion_keeps_key_and_lists_slots() {
    let (base1, mock1) = start_mock(MockBehavior::error(403, relaydown_body())).await;
    let (base2, mock2) = start_mock(MockBehavior::error(403, relaydown_body())).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    let status = r.status();
    let text = body_string(r).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{text}");
    assert!(text.contains("s1") && text.contains("s2"), "{text}");
    assert_eq!(mock1.chat_count(), 1);
    assert_eq!(mock2.chat_count(), 1);
    assert!(state.config().providers[0].keys[0].is_active, "ключ не выключен");
    assert!(state.config().providers[0].keys[1].is_active, "другой ключ не трогали");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_combo_survives_single_degraded_slot_inside_provider_combo() {
    // Провайдер-участник связки с комбо релеев [s1(Degraded), s2(Healthy)]
    // не пропускается целиком: wrapper сам обойдёт слоты и возьмёт s2.
    let (base1, mock1) = start_mock(ok_chat_behavior()).await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    state
        .update_config(|cfg| {
            cfg.combos.push(ComboConfig {
                name: "fast".into(),
                members: vec![ComboMember {
                    provider_id: "mock".into(),
                    model_id: "m1".into(),
                    key_ids: None,
                }],
                retry: None,
                ..Default::default()
            });
            Ok(())
        })
        .expect("combo");
    state
        .route_health()
        .note_relay_platform_down("relay:s1", "mock", "platform 403");
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(mock1.chat_count(), 0, "деградированный слот не пробуется");
    assert_eq!(mock2.chat_count(), 1);
    assert!(
        state.route_health().is_degraded("relay:s1"),
        "успех s2 не лечит s1"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_combo_aux_paths_use_second_slot() {
    let (hole, _count) = start_black_hole().await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "AQ.Ab8-first", true)],
        vec![worker_slot("s1", &hole), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    let config = state.config();
    let provider = config.providers[0].clone();
    let models = proxy::fetch_provider_models(&state, &provider, &config)
        .await
        .expect("models через второй слот");
    assert_eq!(models.len(), 2);
    assert_eq!(mock2.chat_count(), 0, "models шли не через chat");

    let summary = crate::key_check::run_plan(&state, &provider, gemini_check_plan(&base2))
        .await
        .expect("key check через второй слот");
    assert_eq!(summary.results.len(), 1);
    assert_eq!(mock2.chat_count(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_combo_drain_stops_before_second_slot() {
    let mut fail = MockBehavior::error(403, relaydown_body());
    fail.chat_delay_ms = 300;
    let (base1, mock1) = start_mock(fail).await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    let request_state = state.clone();
    let request = tokio::spawn(async move {
        post_chat(
            request_state,
            serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
        )
        .await
    });
    for _ in 0..200 {
        if mock1.chat_count() > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(mock1.chat_count() > 0);
    let _inflight = state.start_drain();
    let r = request.await.expect("request");
    state.cancel_drain();
    assert_ne!(r.status(), StatusCode::OK);
    assert_eq!(mock2.chat_count(), 0, "при drain второй слот не стартует");
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── дедлайн попытки и честный failover (23.12.2026) ───────────────

#[tokio::test]
async fn relay_combo_expired_degraded_slot_gets_half_open_probe_and_recovers() {
    // Слот был Degraded с истёкшей паузой: route_user_combo обязан смотреть
    // probe_permit (half-open разрешён), а не is_degraded (вечный 503).
    let (base1, mock1) = start_mock(ok_chat_behavior()).await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    add_fast_combo_single_mock_with_budget(&state, 5);
    state
        .route_health()
        .note_relay_platform_down("relay:s1", "mock", "platform 403");
    assert!(state.route_health().is_degraded("relay:s1"));
    state
        .route_health()
        .expire_degraded_for_test("relay:s1");

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert_eq!(mock1.chat_count(), 1, "half-open проба дошла до слота 1");
    assert_eq!(mock2.chat_count(), 0);
    assert!(
        !state.route_health().is_degraded("relay:s1"),
        "успешная проба обязана снять Degraded"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

pub(crate) fn all_event_messages(state: &AppState) -> String {
    state
        .events()
        .since(0)
        .iter()
        .map(|e| e.message.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

fn add_fast_combo_single_mock_with_budget(state: &AppState, max_total_secs: u64) {
    state
        .update_config(|cfg| {
            cfg.retry.max_total_secs = max_total_secs;
            cfg.combos.push(ComboConfig {
                name: "fast".into(),
                members: vec![ComboMember {
                    provider_id: "mock".into(),
                    model_id: "m1".into(),
                    key_ids: None,
                }],
                retry: None,
                ..Default::default()
            });
            Ok(())
        })
        .expect("combo fast");
}

#[tokio::test]
async fn relay_combo_hung_slot_uses_attempt_cap_and_stops_at_budget() {
    // ТЗ №3: для ComboMember попытка — min(остаток, 60 с), без деления
    // 120/4=30 с. При малом бюджете 12 с зависший слот 1 забирает весь
    // остаток честно и завершает запрос 504, не дублируя запрос на слоте 2.
    let mut first = ok_chat_behavior();
    first.chat_delay_ms = 30_000;
    let mut second = ok_chat_behavior();
    second.chat_body = br#"{"id":"s2","choices":[{"message":{"content":"from-s2"}}]}"#.to_vec();
    let (base1, mock1) = start_mock(first).await;
    let (base2, mock2) = start_mock(second).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    add_fast_combo_single_mock_with_budget(&state, 12);

    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":false}),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(r.status(), StatusCode::GATEWAY_TIMEOUT);
    let text = body_string(r).await;
    assert!(text.contains("request_timeout"), "{text}");
    assert!(
        elapsed < std::time::Duration::from_secs(15),
        "попытка ограничена бюджетом, а не 180 с: {elapsed:?}"
    );
    assert_eq!(mock1.chat_count(), 1, "первый слот спрошен один раз");
    assert_eq!(mock2.chat_count(), 0, "после исчерпания бюджета слот 2 не вызывается");
    let logs = all_event_messages(&state);
    assert!(logs.contains("[комбо «chain»]"), "в логе имя комбо релеев: {logs}");
    assert!(
        !logs.contains("[комбо «s1»]"),
        "имя слота не подменяет имя комбо: {logs}"
    );
    assert!(
        !logs.contains("переходим к следующему слоту «s2»"),
        "нельзя писать переход, который не состоится: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_combo_nonstream_200_hung_body_times_out_without_success_log() {
    // Заголовки 200 пришли, но тело молчит до дедлайна попытки: клиенту ещё
    // ничего не отдано. По ТЗ №3 при бюджете 12 с слот 1 забирает весь
    // остаток; запрос обязан завершиться 504 без ложного HTTP 200 и без
    // вызова слота 2 на исчерпанном бюджете.
    let mut first = ok_chat_behavior();
    first.chat_hang_ms = 30_000;
    let mut second = ok_chat_behavior();
    second.chat_body = br#"{"id":"s2","choices":[{"message":{"content":"from-s2"}}]}"#.to_vec();
    let (base1, mock1) = start_mock(first).await;
    let (base2, mock2) = start_mock(second).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    add_fast_combo_single_mock_with_budget(&state, 12);

    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":false}),
    )
    .await;
    let elapsed = started.elapsed();
    let status = r.status();
    let text = body_string(r).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{text}");
    assert!(text.contains("request_timeout"), "{text}");
    assert!(
        elapsed < std::time::Duration::from_secs(15),
        "чтение зависшего тела ограничено attempt_deadline: {elapsed:?}"
    );
    assert_eq!(mock1.chat_count(), 1);
    assert_eq!(mock2.chat_count(), 0, "бюджет исчерпан — слот 2 не вызывается");

    let logs = all_event_messages(&state);
    assert!(
        logs.contains("чтение тела ответа 2xx")
            || logs.contains("ошибка чтения ответа"),
        "журнал называет фазу таймаута/чтения: {logs}"
    );
    let success_logs = logs.matches("ответ fast от провайдера «mock» ключ k1 (HTTP 200)").count();
    assert_eq!(success_logs, 0, "зависший слот не пишет HTTP 200: {logs}");
    let s = state.metrics().series("mock", "m1");
    assert_eq!(s.attempts, 1);
    assert_eq!(s.fails, 1, "провал цепочки фиксируется один раз");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_combo_502_hung_body_is_cut_by_attempt_deadline() {
    // HTTP 502: заголовки пришли, тело молчит. Чтение тела ошибки обязано
    // прерваться дедлайном попытки, а классификация — идти по статусу/заголовкам.
    let (base1, mock1) = start_mock(MockBehavior {
        chat_status: 502,
        chat_content_type: "application/json".into(),
        chat_body: br#"{"error":{"message":"upstream fetch failed"}}"#.to_vec(),
        chat_hang_ms: 30_000,
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    add_fast_combo_single_mock_with_budget(&state, 3);

    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":false}),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    assert!(
        elapsed < std::time::Duration::from_secs(6),
        "502 не должен висеть 180 с на чтении тела: {elapsed:?}"
    );
    assert_eq!(mock1.chat_count(), 1);
    assert_eq!(mock2.chat_count(), 0, "обычная ошибка 502 не переключает слот");
    let logs = all_event_messages(&state);
    assert!(
        logs.contains("не удалось прочитать тело ответа HTTP 502")
            && logs.contains("классифицируем по статусу и заголовкам"),
        "WARN о прерванном чтении тела 502: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_combo_all_slots_silent_stops_at_budget_with_single_fail_metric() {
    // Все слоты молчат: клиент получает 504 в пределах бюджета, следующие
    // слоты не вызываются, в логе перечислены пропущенные слоты и остаток 0 с,
    // метрика Fail пишется ровно один раз (отложенная), дамп не ждёт 180 с.
    let mut first = ok_chat_behavior();
    first.chat_delay_ms = 30_000;
    let (base1, mock1) = start_mock(first).await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    add_fast_combo_single_mock_with_budget(&state, 2);

    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":false}),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(r.status(), StatusCode::GATEWAY_TIMEOUT);
    let text = body_string(r).await;
    assert!(text.contains("request_timeout"), "{text}");
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "бюджет 2 с обязан остановить запрос: {elapsed:?}"
    );
    assert_eq!(mock1.chat_count(), 1);
    assert_eq!(mock2.chat_count(), 0, "после исчерпания бюджета слот 2 не вызывается");

    let logs = all_event_messages(&state);
    assert!(
        logs.contains("слоты «s2» не вызываются")
            && logs.contains("осталось бюджета 0 с"),
        "лог перечисляет пропущенные слоты и остаток: {logs}"
    );
    assert!(
        !logs.contains("переходим к следующему слоту «s2»"),
        "нельзя писать переход, который не состоится: {logs}"
    );
    let s = state.metrics().series("mock", "m1");
    assert_eq!(s.attempts, 1);
    assert_eq!(s.fails, 1, "отложенный Fail записывается ровно один раз");

    let recs = dump_records(&dir);
    let resp = recs
        .iter()
        .find(|r| r["dir"] == "resp")
        .expect("дамп ответа/ошибки");
    assert_eq!(resp["status"], 0);
    let dur = resp["dur_ms"].as_u64().expect("dur_ms");
    assert!(
        (1500..=4000).contains(&dur),
        "дамп обязан зафиксировать ~бюджет, а не 180 с: {dur} мс"
    );
    assert!(
        resp["body"].as_str().unwrap_or("").contains("таймаут фазы"),
        "дамп хранит причину таймаута: {:?}",
        resp["body"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn user_combo_budget_exhaustion_does_not_log_false_transition() {
    // Участник 1/3 съел весь бюджет таймаутом. Нельзя печатать «переход к
    // следующему» до проверки дедлайна: журнал обязан перечислить пропущенных
    // участников 2/3–3/3 и сказать, что они не вызывались.
    let mut first = ok_chat_behavior();
    first.chat_delay_ms = 30_000;
    let (base_a, mock_a) = start_mock(first).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (base_c, mock_c) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    let base_c_url = base_c.clone();
    state
        .update_config(|cfg| {
            cfg.retry.max_total_secs = 2;
            cfg.retry.max_attempts = 1;
            cfg.providers.push(ProviderConfig {
                id: "c".into(),
                name: "C".into(),
                base_url: base_c_url,
                is_enabled: true,
                relay_id: None,
                keys: vec![key("kc1", "sk-c1", true)],
                models: vec![DiscoveredModel {
                    id: "m1".into(),
                    ..Default::default()
                }],
                visible_models: vec!["m1".into()],
                ..Default::default()
            });
            let combo = cfg
                .combos
                .iter_mut()
                .find(|c| c.name == "fast")
                .ok_or_else(|| "нет комбо fast".to_string())?;
            combo.members = vec![
                ComboMember {
                    provider_id: "a".into(),
                    model_id: "m1".into(),
                    key_ids: None,
                },
                ComboMember {
                    provider_id: "b".into(),
                    model_id: "m1".into(),
                    key_ids: None,
                },
                ComboMember {
                    provider_id: "c".into(),
                    model_id: "m1".into(),
                    key_ids: None,
                },
            ];
            Ok(())
        })
        .expect("третий участник");

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::GATEWAY_TIMEOUT);
    let _ = body_string(r).await;
    assert_eq!(mock_a.chat_count(), 1);
    assert_eq!(mock_b.chat_count(), 0, "участник 2/3 не вызывается");
    assert_eq!(mock_c.chat_count(), 0, "участник 3/3 не вызывается");

    let logs = all_event_messages(&state);
    assert!(
        logs.contains("участники 2/3–3/3 не вызываются")
            && logs.contains("бюджет failover 2 с исчерпан"),
        "журнал честно перечисляет пропущенных участников: {logs}"
    );
    assert!(
        !logs.contains("переход к следующему"),
        "ложный переход до проверки дедлайна запрещён: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_combo_skips_broken_slot_without_url_and_serves_healthy() {
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let broken = RelaySlot {
        id: "bad".into(),
        kind: cloud_routers_core::config::RELAY_KIND_VERCEL.into(),
        url: None,
        relay_secret: Some("secret".into()),
        ..Default::default()
    };
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![broken, worker_slot("good", &base2)],
        "chain",
        Some(vec!["bad".into(), "good".into()]),
        combo_retry(),
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert_eq!(mock2.chat_count(), 1, "здоровый слот обслужен");
    let logs = all_event_messages(&state);
    assert!(
        logs.contains("слот «bad» пропущен")
            && logs.contains("негодная конфигурация")
            && logs.contains("URL релея не задан"),
        "WARN о битом слоте с причиной: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_combo_fast_slot_failure_passes_remaining_budget_to_next_slot() {
    let (hole, _count) = start_black_hole().await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![worker_slot("s1", &hole), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    add_fast_combo_single_mock_with_budget(&state, 4);

    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":false}),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "быстрый отказ слота 1 не съедает бюджет: {elapsed:?}"
    );
    assert_eq!(mock2.chat_count(), 1);
    let logs = all_event_messages(&state);
    assert!(
        logs.contains("переходим к следующему слоту «s2» (осталось бюджета"),
        "переход с остатком бюджета: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_sse_stream_continues_past_combo_budget_after_first_frame() {
    // Бюджет ограничивает только фазу до первого содержательного кадра.
    // Живой SSE после коммита не обрывается: поток идёт дольше max_total_secs.
    let mut frames = String::new();
    for i in 0..12 {
        frames.push_str(&format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"tok{i}\"}}}}]}}\n\n"
        ));
    }
    frames.push_str("data: [DONE]\n\n");
    let sse = frames.as_bytes().to_vec();
    let (base, _mock) = start_mock(MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: sse,
        // ~630 байт по 48 байт = ~14 кусков × 150 мс ≈ 2.1 с.
        chat_chunk_delay_ms: 150,
        models_body: models_body_json(),
        ..Default::default()
    })
    .await;
    let (state, dir) = state_combo(
        &base,
        vec![key("ka1", "sk-a1", true)],
        None,
        Vec::new(),
        None,
        None,
    );
    state
        .update_config(|cfg| {
            cfg.retry.max_total_secs = 1;
            Ok(())
        })
        .expect("бюджет 1 с");

    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"fast","messages":[],"stream":true}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let body = body_string(r).await;
    let elapsed = started.elapsed();
    assert!(
        body.contains("tok11") && body.contains("[DONE]"),
        "поток обязан дойти до конца: {body}"
    );
    assert!(
        elapsed > std::time::Duration::from_millis(1200),
        "поток шёл дольше бюджета 1 с и не был оборван: {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn max_total_secs_zero_and_sole_without_relay_combo_keep_behavior() {
    // max_total_secs=0 — без дедлайна: медленный участник связки успевает ответить.
    let mut slow = ok_chat_behavior();
    slow.chat_delay_ms = 800;
    let (base_a, mock_a) = start_mock(slow).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    state
        .update_config(|cfg| {
            cfg.retry.max_total_secs = 0;
            Ok(())
        })
        .expect("без дедлайна");
    let r = post_chat(state, serde_json::json!({"model":"fast","messages":[]})).await;
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert_eq!(mock_a.chat_count(), 1);
    assert_eq!(mock_b.chat_count(), 0);
    let _ = std::fs::remove_dir_all(&dir);

    // Одиночный путь без комбо релеев не режется ни max_total_secs, ни новым
    // жёстким потолком попытки: медленный ответ (1.5 с) обязан дойти.
    let mut sole_slow = ok_chat_behavior();
    sole_slow.chat_delay_ms = 1500;
    let (base, mock) = start_mock(sole_slow).await;
    let (state, dir) = state_for_retry(
        &base,
        vec![key("k1", "sk-1", true)],
        RetryConfig {
            max_attempts: 1,
            max_total_secs: 1,
            sole_max_total_secs: 600,
            base_delay_ms: 1,
            max_delay_ms: 5,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );
    let started = std::time::Instant::now();
    let r = post_chat(state, serde_json::json!({"model":"mock/m1","messages":[]})).await;
    let elapsed = started.elapsed();
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert_eq!(mock.chat_count(), 1);
    assert!(
        elapsed >= std::time::Duration::from_millis(1200)
            && elapsed < std::time::Duration::from_secs(5),
        "Sole ждёт в пределах sole_max_total_secs, а не max_total_secs: {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}


// ─────── неоднозначная доставка, Google TPM и ключи (ТЗ №2/№3, 23.12.2026) ───────

fn body_read_error_behavior() -> MockBehavior {
    MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: b"{}".to_vec(),
        chat_body_error: true,
        models_body: models_body_json(),
        ..Default::default()
    }
}

#[tokio::test]
async fn ambiguous_read_failure_switches_to_other_key_without_global_cooldown() {
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        body_read_error_behavior(),
        1,
    )
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true), key("k2", "sk-2", true)]);

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert_eq!(mock.chat_count(), 2, "k1 оборвался, k2 обслужил запрос");
    let auths = mock.auths();
    assert_eq!(auths, vec!["Bearer sk-1", "Bearer sk-2"]);
    assert!(
        state.rotation().is_available_for("mock", "k1", "m1"),
        "неоднозначный обрыв не должен вешать глобальный кулдаун на k1"
    );
    let logs = all_event_messages(&state);
    assert!(
        logs.contains("доставка неоднозначна") && logs.contains("переключаемся на другой ключ"),
        "лог объясняет локальную смену ключа: {logs}"
    );
    assert!(
        !logs.contains("исчерпан общий бюджет failover связки"),
        "нельзя врать про общий бюджет: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ambiguous_read_failure_one_key_retries_once_and_stops() {
    let (base, mock) = start_mock(body_read_error_behavior()).await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_ne!(r.status(), StatusCode::OK);
    assert_eq!(
        mock.chat_count(),
        2,
        "без запасного ключа разрешена ровно одна повторная попытка"
    );
    let logs = all_event_messages(&state);
    assert!(
        logs.contains("запасного ключа нет — делаем единственную повторную попытку на следующем слоте (возможен 429)"),
        "WARN об единственном повторе: {logs}"
    );
    assert!(
        state.rotation().is_available_for("mock", "k1", "m1"),
        "ключ не наказан глобально"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ambiguous_read_failures_exclude_keys_and_reach_fifth_live_key() {
    let (base, mock) = start_mock_with(ok_chat_behavior(), body_read_error_behavior(), 4).await;
    let keys = vec![
        key("k1", "sk-1", true),
        key("k2", "sk-2", true),
        key("k3", "sk-3", true),
        key("k4", "sk-4", true),
        key("k5", "sk-5", true),
    ];
    let (state, dir) = state_for_retry(
        &base,
        keys,
        RetryConfig {
            max_attempts: 10,
            base_delay_ms: 1,
            max_delay_ms: 5,
            jitter_percent: 0,
            probe_hard_cap_secs: 5,
            ..Default::default()
        },
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert_eq!(mock.chat_count(), 5, "k1..k4 оборвались, k5 ответил");
    assert_eq!(
        mock.auths(),
        vec![
            "Bearer sk-1",
            "Bearer sk-2",
            "Bearer sk-3",
            "Bearer sk-4",
            "Bearer sk-5"
        ],
        "неоднозначные ключи не повторяются, выбирается следующий живой"
    );
    for id in ["k1", "k2", "k3", "k4", "k5"] {
        assert!(
            state.rotation().is_available_for("mock", id, "m1"),
            "{id}: локальное исключение не должно становиться глобальным кулдауном"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn google_per_minute_429_sets_short_cooldown_and_switches_to_next_key() {
    let google_body = r#"[{"error":{"code":429,"message":"You exceeded your current quota, please check your plan and billing details. Please retry in 10.910317686s.","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"GenerateContentInputTokensPerModelPerMinute-FreeTier","quotaMetric":"generativelanguage.googleapis.com/generate_content_input_tokens_per_minute_free_tier"}]},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"10s"}]}}]"#;
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(429, google_body),
        1,
    )
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true), key("k2", "sk-2", true)]);

    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert_eq!(mock.chat_count(), 2, "k1 получил 429, k2 ответил");
    assert_eq!(mock.auths(), vec!["Bearer sk-1", "Bearer sk-2"]);
    let cooldown = state
        .rotation()
        .cooldown_remaining("mock", "k1")
        .expect("k1 на коротком кулдауне KeyRateLimit");
    assert!(
        cooldown.as_secs() >= 10 && cooldown.as_secs() <= 12,
        "PerMinute TPM: ceil(10.91s) ≈ 11 с, а не 21600: {cooldown:?}"
    );
    assert!(
        state.rotation().is_available_for("mock", "k2", "m1"),
        "k2 остался доступен"
    );
    let logs = all_event_messages(&state);
    assert!(
        logs.contains("quota_id=GenerateContentInputTokensPerModelPerMinute-FreeTier"),
        "диагностика 4xx печатает quota_id: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn safe_channel_failures_keep_same_key_across_relay_slots() {
    // Транспорт до HTTP: тот же ключ k1 безопасен на следующем слоте.
    let (hole, _count) = start_black_hole().await;
    let (ok_base, ok_mock) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &ok_base,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
        vec![worker_slot("s1", &hole), worker_slot("s2", &ok_base)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert_eq!(ok_mock.chat_count(), 1);
    assert_eq!(ok_mock.auths(), vec!["Bearer sk-1"]);
    let _ = std::fs::remove_dir_all(&dir);

    // RelayDown (403 платформы релея) — тот же ключ.
    let (base1, mock1) = start_mock(MockBehavior::error(403, relaydown_body())).await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert_eq!(mock1.chat_count(), 1);
    assert_eq!(mock2.auths(), vec!["Bearer sk-1"]);
    let _ = std::fs::remove_dir_all(&dir);

    // CdnBlocked (HTML Cloudflare) — тот же ключ.
    let (cdn, cdn_mock) = start_mock(MockBehavior::error(
        403,
        "<html><title>Just a moment...</title><body>cf-browser-verification</body></html>",
    ))
    .await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
        vec![worker_slot("s1", &cdn), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":false}),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert_eq!(cdn_mock.chat_count(), 1);
    assert_eq!(mock2.auths(), vec!["Bearer sk-1"]);
    let _ = std::fs::remove_dir_all(&dir);
}

fn set_sole_budget(state: &AppState, secs: u64) {
    state
        .update_config(|cfg| {
            cfg.retry.sole_max_total_secs = secs;
            Ok(())
        })
        .expect("sole budget");
}

#[tokio::test]
async fn relay_timeout_ambiguous_two_keys_uses_k2_without_global_cooldown() {
    let mut first = ok_chat_behavior();
    first.chat_delay_ms = 30_000;
    let (base1, mock1) = start_mock(first).await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true), key("k2", "sk-2", true)],
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    // stream:true внутри relay-цепочки: 11 с делятся с MIN_ATTEMPT_TIMEOUT=10 с
    // → слот 1 ждёт 10 с, слоту 2 остаётся ~1 с (он отвечает сразу).
    set_sole_budget(&state, 11);

    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert!(elapsed < std::time::Duration::from_secs(15), "{elapsed:?}");
    assert_eq!(mock1.chat_count(), 1);
    assert_eq!(mock2.chat_count(), 1);
    assert_eq!(
        mock2.auths(),
        vec!["Bearer sk-2"],
        "после неоднозначного таймаута k1 слот 2 обязан взять k2"
    );
    assert!(
        state.rotation().is_available_for("mock", "k1", "m1"),
        "k1 не в глобальном кулдауне"
    );
    let logs = all_event_messages(&state);
    assert!(
        logs.contains("исчерпан лимит времени одной попытки (доставка неоднозначна)"),
        "честная причина таймаута: {logs}"
    );
    assert!(
        !logs.contains("исчерпан общий бюджет failover связки"),
        "лог не врёт про общий бюджет: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_timeout_ambiguous_one_key_allows_single_retry_on_next_slot() {
    let mut first = ok_chat_behavior();
    first.chat_delay_ms = 30_000;
    let (base1, mock1) = start_mock(first).await;
    let (base2, mock2) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base2,
        vec![key("k1", "sk-1", true)],
        vec![worker_slot("s1", &base1), worker_slot("s2", &base2)],
        "chain",
        Some(vec!["s1".into(), "s2".into()]),
        combo_retry(),
    );
    set_sole_budget(&state, 11);

    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(r.status(), StatusCode::OK, "{}", body_string(r).await);
    assert!(elapsed < std::time::Duration::from_secs(15), "{elapsed:?}");
    assert_eq!(mock1.chat_count(), 1);
    assert_eq!(mock2.chat_count(), 1);
    assert_eq!(
        mock2.auths(),
        vec!["Bearer sk-1"],
        "запасного ключа нет — повтор разрешён тем же k1"
    );
    let logs = all_event_messages(&state);
    assert!(
        logs.contains("запасного ключа нет — делаем единственную повторную попытку на следующем слоте (возможен 429)"),
        "явный WARN об единственном повторе: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn relay_timeout_ambiguous_one_key_stops_after_single_retry() {
    let mut first = ok_chat_behavior();
    first.chat_delay_ms = 30_000;
    let mut second = ok_chat_behavior();
    second.chat_delay_ms = 30_000;
    let (base1, mock1) = start_mock(first).await;
    let (base2, mock2) = start_mock(second).await;
    let (base3, mock3) = start_mock(ok_chat_behavior()).await;
    let (base4, mock4) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for_relay_ref(
        &base4,
        vec![key("k1", "sk-1", true)],
        vec![
            worker_slot("s1", &base1),
            worker_slot("s2", &base2),
            worker_slot("s3", &base3),
            worker_slot("s4", &base4),
        ],
        "chain",
        Some(vec!["s1".into(), "s2".into(), "s3".into(), "s4".into()]),
        combo_retry(),
    );
    set_sole_budget(&state, 11);

    let started = std::time::Instant::now();
    let r = post_chat(
        state.clone(),
        serde_json::json!({"model":"mock/m1","messages":[],"stream":true}),
    )
    .await;
    let elapsed = started.elapsed();
    let status = r.status();
    let text = body_string(r).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{text}");
    assert!(text.contains("request_timeout"), "{text}");
    assert!(elapsed < std::time::Duration::from_secs(16), "{elapsed:?}");
    assert_eq!(mock1.chat_count(), 1);
    assert_eq!(mock2.chat_count(), 1, "разрешён ровно 1 повтор");
    assert_eq!(mock3.chat_count(), 0, "после 1 повтора s3 не вызывается");
    assert_eq!(mock4.chat_count(), 0, "после 1 повтора s4 не вызывается");
    let logs = all_event_messages(&state);
    assert_eq!(
        logs.matches("запасного ключа нет — делаем единственную повторную попытку на следующем слоте (возможен 429)").count(),
        1,
        "WARN о повторе один раз: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}


// ─────── формы реальных пользовательских комбо на мок-апстримах (23.12.2026) ───────
//
// Тесты ниже не используют реальные ключи и сеть: структура провайдеров,
// моделей и участников повторяет фактические комбо из gateway.json, а роли
// «упавшего/живого» апстрима играют локальные моки.

fn shape_json_ok(content: &str) -> MockBehavior {
    let body = format!(
        r#"{{"id":"shape-json","choices":[{{"message":{{"content":"{content}"}}}}]}}"#
    );
    MockBehavior {
        chat_status: 200,
        chat_content_type: "application/json".into(),
        chat_body: body.into_bytes(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

fn shape_sse_ok(content: &str) -> MockBehavior {
    let body = format!(
        "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{content}\"}}}}]}}\n\ndata: [DONE]\n\n"
    );
    MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: body.into_bytes(),
        models_body: models_body_json(),
        ..Default::default()
    }
}

fn google_per_minute_shape_429(quota_id: &str) -> MockBehavior {
    let body = format!(
        r#"[{{"error":{{"code":429,"message":"You exceeded your current quota. Please retry in 10.910317686s.","status":"RESOURCE_EXHAUSTED","details":[{{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{{"quotaId":"{quota_id}"}}]}},{{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"10s"}}]}}}}]"#
    );
    MockBehavior::error(429, &body)
}

fn shape_transient_503() -> MockBehavior {
    MockBehavior::error(
        503,
        r#"{"error":{"message":"temporarily unavailable","type":"server_error"}}"#,
    )
}

fn shape_rate_limit_429() -> MockBehavior {
    let mut behavior = MockBehavior::error(
        429,
        r#"{"error":{"message":"rate limit exceeded","type":"rate_limit_error"}}"#,
    );
    behavior.chat_headers.push(("retry-after".into(), "1".into()));
    behavior
}

/// Состояние шлюза с произвольной формой комбо: провайдеры, их модели и число
/// фиктивных ключей; все base_url указывают на один модель-зависимый мок.
fn state_combo_shape(
    combo_name: &str,
    providers: Vec<(&str, Vec<&str>, usize)>,
    members: Vec<(&str, &str)>,
    base_url: &str,
) -> (AppState, std::path::PathBuf) {
    let dir = tmp_dir(&format!("shape_{combo_name}"));
    let mut cfg = GatewayConfig::default();
    cfg.retry = combo_retry();
    for (provider_id, models, key_count) in providers {
        let keys = (1..=key_count)
            .map(|i| {
                key(
                    &format!("{provider_id}-k{i}"),
                    &format!("sk-{provider_id}-{i}"),
                    true,
                )
            })
            .collect();
        cfg.providers.push(ProviderConfig {
            id: provider_id.into(),
            name: provider_id.into(),
            base_url: base_url.to_string(),
            is_enabled: true,
            relay_id: None,
            keys,
            models: models
                .iter()
                .map(|model| DiscoveredModel {
                    id: (*model).into(),
                    ..Default::default()
                })
                .collect(),
            visible_models: models.iter().map(|model| (*model).to_string()).collect(),
            ..Default::default()
        });
    }
    cfg.combos.push(ComboConfig {
        name: combo_name.into(),
        members: members
            .into_iter()
            .map(|(provider_id, model_id)| ComboMember {
                provider_id: provider_id.into(),
                model_id: model_id.into(),
                key_ids: None,
            })
            .collect(),
        retry: None,
    });
    std::fs::create_dir_all(&dir).expect("mkdir");
    cloud_routers_core::save_config(&dir, &cfg).expect("save config");
    (AppState::new(&dir).expect("state"), dir)
}

#[tokio::test]
async fn consult_combo_shape_rotates_google_keys_and_models_after_per_minute_429() {
    // Фактическая форма consult: google + три модели. Реальные ключи не нужны:
    // мок различает модели и отдаёт Google-429 PerMinute на первых двух, а на
    // третьей — SSE-ответ. Три фиктивных ключа заменяют рабочий пул google:
    // после 429 на модели 1 ключ уходит на короткий кулдаун, а следующий
    // участник обязан взять следующий живой ключ и дойти до рабочей модели.
    let (base, mock) = start_mock(ok_chat_behavior()).await;
    mock.set_model_behavior(
        "models/gemini-4-helium",
        google_per_minute_shape_429("GenerateContentInputTokensPerModelPerMinute-FreeTier"),
    );
    mock.set_model_behavior(
        "models/gemini-4-hydrogen",
        google_per_minute_shape_429("GenerateContentInputTokensPerModelPerMinute-FreeTier"),
    );
    mock.set_model_behavior(
        "models/gemini-3.8-flash",
        shape_sse_ok("answer-from-google-flash"),
    );
    let (state, dir) = state_combo_shape(
        "consult",
        vec![(
            "google",
            vec![
                "models/gemini-4-helium",
                "models/gemini-4-hydrogen",
                "models/gemini-3.8-flash",
            ],
            3,
        )],
        vec![
            ("google", "models/gemini-4-helium"),
            ("google", "models/gemini-4-hydrogen"),
            ("google", "models/gemini-3.8-flash"),
        ],
        &base,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({
            "model": "consult",
            "messages": [{"role":"user","content":"проверка consult"}],
            "stream": true
        }),
    )
    .await;
    let status = r.status();
    let body = body_string(r).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("answer-from-google-flash") && body.contains("[DONE]"),
        "SSE обязан дойти до конца: {body}"
    );
    assert_eq!(
        mock.models(),
        vec![
            "models/gemini-4-helium",
            "models/gemini-4-hydrogen",
            "models/gemini-3.8-flash",
        ],
        "порядок участников consult сохранён"
    );
    assert_eq!(
        mock.auths(),
        vec![
            "Bearer sk-google-1",
            "Bearer sk-google-2",
            "Bearer sk-google-3",
        ],
        "после 429 ключи google ротируются, а не блокируются все разом"
    );
    let logs = all_event_messages(&state);
    assert!(
        logs.contains("quota_id=GenerateContentInputTokensPerModelPerMinute-FreeTier"),
        "в диагностике 429 виден quota_id: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn garbage_shit_combo_shape_falls_through_to_last_runcrate_model() {
    // Фактическая форма garbage-shit-combo: 8 участников из 7 провайдеров.
    // Первые семь отвечают 429/503 (включая первую модель runcrate), последняя
    // модель runcrate обязана обслужить запрос.
    let (base, mock) = start_mock(ok_chat_behavior()).await;
    mock.set_model_behavior("~z-ai/glm-latest:free", shape_rate_limit_429());
    mock.set_model_behavior("deepseek/deepseek-v4.1-flash:free", shape_transient_503());
    mock.set_model_behavior("deepseek-v4.1-flash", shape_rate_limit_429());
    mock.set_model_behavior("deepseek-v4.1-flash-free", shape_transient_503());
    mock.set_model_behavior("deepseek-v4-1-flash-1017", shape_rate_limit_429());
    mock.set_model_behavior("deepseek-ai/DeepSeek-V4.1-Flash-1017", shape_transient_503());
    mock.set_model_behavior(
        "zai-org/GLM-5.3-Flash",
        shape_json_ok("answer-from-runcrate-glm"),
    );
    // foglare в реальном конфиге использует то же upstream-имя модели, что zro;
    // мок различает только upstream-id, поэтому foglare получает отдельный
    // мок-апстрим с 503 и проверяется отдельным счётчиком.
    let (foglare_base, foglare_mock) = start_mock(shape_transient_503()).await;
    let (state, dir) = state_combo_shape(
        "garbage-shit-combo",
        vec![
            ("openrouter", vec!["~z-ai/glm-latest:free"], 1),
            ("sandbase", vec!["deepseek/deepseek-v4.1-flash:free"], 1),
            ("zro", vec!["deepseek-v4.1-flash"], 1),
            ("100milionseek", vec!["deepseek-v4.1-flash-free"], 1),
            ("coarena", vec!["deepseek-v4-1-flash-1017"], 1),
            ("foglare", vec!["deepseek-v4.1-flash"], 1),
            (
                "runcrate",
                vec![
                    "deepseek-ai/DeepSeek-V4.1-Flash-1017",
                    "zai-org/GLM-5.3-Flash",
                ],
                1,
            ),
        ],
        vec![
            ("openrouter", "~z-ai/glm-latest:free"),
            ("sandbase", "deepseek/deepseek-v4.1-flash:free"),
            ("zro", "deepseek-v4.1-flash"),
            ("100milionseek", "deepseek-v4.1-flash-free"),
            ("coarena", "deepseek-v4-1-flash-1017"),
            ("foglare", "deepseek-v4.1-flash"),
            ("runcrate", "deepseek-ai/DeepSeek-V4.1-Flash-1017"),
            ("runcrate", "zai-org/GLM-5.3-Flash"),
        ],
        &base,
    );
    // foglare должен ходить на свой мок-апстрим с 503, иначе его модель
    // совпадает с zro и получила бы модельный ответ zro.
    state
        .update_config(|cfg| {
            let provider = cfg
                .provider_mut("foglare")
                .ok_or_else(|| "нет foglare".to_string())?;
            provider.base_url = foglare_base.clone();
            Ok(())
        })
        .expect("foglare base");

    let r = post_chat(
        state.clone(),
        serde_json::json!({
            "model": "garbage-shit-combo",
            "messages": [{"role":"user","content":"проверка garbage"}],
            "stream": false
        }),
    )
    .await;
    let status = r.status();
    let body = body_string(r).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("answer-from-runcrate-glm"), "{body}");
    assert_eq!(
        mock.models(),
        vec![
            "~z-ai/glm-latest:free".to_string(),
            "deepseek/deepseek-v4.1-flash:free".to_string(),
            "deepseek-v4.1-flash".to_string(),
            "deepseek-v4.1-flash-free".to_string(),
            "deepseek-v4-1-flash-1017".to_string(),
            "deepseek-ai/DeepSeek-V4.1-Flash-1017".to_string(),
            "zai-org/GLM-5.3-Flash".to_string(),
        ],
        "порядок участников garbage-shit-combo сохранён"
    );
    assert_eq!(foglare_mock.models(), vec!["deepseek-v4.1-flash"]);
    assert_eq!(
        mock.chat_count() + foglare_mock.chat_count(),
        8,
        "все 8 участников garbage-shit-combo получили шанс"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn top_lead_tier_shape_falls_through_to_tokenharbor_in_stream() {
    // Фактическая форма top-lead-tier: 7 участников из 7 провайдеров.
    // Первые шесть отдают 429/503, последний tokenharbor отвечает SSE.
    let (base, mock) = start_mock(ok_chat_behavior()).await;
    mock.set_model_behavior(
        "deepseek/deepseek-v4.1-flash-1214-free",
        shape_rate_limit_429(),
    );
    mock.set_model_behavior("deepseek-v4.1-flash", shape_transient_503());
    mock.set_model_behavior("glm-5.3-flash-free", shape_rate_limit_429());
    mock.set_model_behavior("~z-ai/glm-latest:free", shape_transient_503());
    mock.set_model_behavior("deepseek/deepseek-v4.1-flash-1017:free", shape_rate_limit_429());
    mock.set_model_behavior("deepseek/deepseek-v4.1-flash:free", shape_transient_503());
    mock.set_model_behavior(
        "deepseek-v4.1-flash:free",
        shape_sse_ok("answer-from-tokenharbor"),
    );
    let (state, dir) = state_combo_shape(
        "top-lead-tier",
        vec![
            (
                "tokenrouter-com",
                vec!["deepseek/deepseek-v4.1-flash-1214-free"],
                1,
            ),
            ("inferaft", vec!["deepseek-v4.1-flash"], 1),
            ("bynara", vec!["glm-5.3-flash-free"], 1),
            ("openrouter", vec!["~z-ai/glm-latest:free"], 1),
            (
                "infron",
                vec!["deepseek/deepseek-v4.1-flash-1017:free"],
                1,
            ),
            ("sandbase", vec!["deepseek/deepseek-v4.1-flash:free"], 1),
            ("tokenharbor", vec!["deepseek-v4.1-flash:free"], 1),
        ],
        vec![
            ("tokenrouter-com", "deepseek/deepseek-v4.1-flash-1214-free"),
            ("inferaft", "deepseek-v4.1-flash"),
            ("bynara", "glm-5.3-flash-free"),
            ("openrouter", "~z-ai/glm-latest:free"),
            ("infron", "deepseek/deepseek-v4.1-flash-1017:free"),
            ("sandbase", "deepseek/deepseek-v4.1-flash:free"),
            ("tokenharbor", "deepseek-v4.1-flash:free"),
        ],
        &base,
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({
            "model": "top-lead-tier",
            "messages": [{"role":"user","content":"проверка top-lead"}],
            "stream": true
        }),
    )
    .await;
    let status = r.status();
    let body = body_string(r).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("answer-from-tokenharbor") && body.contains("[DONE]"),
        "SSE от последнего участника обязан дойти до конца: {body}"
    );
    assert_eq!(
        mock.models(),
        vec![
            "deepseek/deepseek-v4.1-flash-1214-free".to_string(),
            "deepseek-v4.1-flash".to_string(),
            "glm-5.3-flash-free".to_string(),
            "~z-ai/glm-latest:free".to_string(),
            "deepseek/deepseek-v4.1-flash-1017:free".to_string(),
            "deepseek/deepseek-v4.1-flash:free".to_string(),
            "deepseek-v4.1-flash:free".to_string(),
        ],
        "порядок 7 участников top-lead-tier сохранён"
    );
    let _ = std::fs::remove_dir_all(&dir);
}


#[tokio::test]
async fn combo_relays_shape_switches_slots_and_serves_last_vercel_in_stream() {
    // Фактическая форма relay-комбо combo-relays: 4 слота
    // (авг протон варп → платный → cloudflare → vercel). Проверяем, что
    // transport/RelayDown/CdnBlocked безопасно переключают слоты с тем же
    // ключом, а последний слот отдаёт живой SSE до [DONE].
    let (hole, hole_count) = start_black_hole().await;
    let (relaydown, mock_relaydown) = start_mock(MockBehavior::error(403, relaydown_body())).await;
    let (cdn, mock_cdn) = start_mock(MockBehavior::error(
        403,
        "<html><title>Just a moment...</title><body>cf-browser-verification</body></html>",
    ))
    .await;
    let (vercel, mock_vercel) = start_mock(shape_sse_ok("answer-from-vercel")).await;
    let names = vec![
        "авг протон варп".to_string(),
        "платный".to_string(),
        "cloudflare".to_string(),
        "vercel".to_string(),
    ];
    let (state, dir) = state_for_relay_ref(
        &vercel,
        vec![key("tk1", "sk-tk1", true)],
        vec![
            worker_slot("авг протон варп", &hole),
            worker_slot("платный", &relaydown),
            worker_slot("cloudflare", &cdn),
            worker_slot("vercel", &vercel),
        ],
        "combo-relays",
        Some(names),
        combo_retry(),
    );

    let r = post_chat(
        state.clone(),
        serde_json::json!({
            "model": "mock/m1",
            "messages": [{"role":"user","content":"проверка combo-relays"}],
            "stream": true
        }),
    )
    .await;
    let status = r.status();
    let body = body_string(r).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("answer-from-vercel") && body.contains("[DONE]"),
        "SSE последнего слота обязан дойти до конца: {body}"
    );
    assert_eq!(hole_count.load(Ordering::SeqCst), 1, "первый слот получил одну попытку");
    assert_eq!(mock_relaydown.chat_count(), 1, "второй слот получил одну попытку");
    assert_eq!(mock_cdn.chat_count(), 1, "третий слот получил одну попытку");
    assert_eq!(mock_vercel.chat_count(), 1, "четвёртый слот обслужил запрос");
    assert_eq!(
        mock_vercel.auths(),
        vec!["Bearer sk-tk1"],
        "безопасные отказы слота сохраняют исходный ключ"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── Источники запросов (`UsageDay.clients`) ───────────────

fn add_client(state: &AppState, name: &str) -> (String, String) {
    let uid = cloud_routers_core::new_client_uid();
    let secret = cloud_routers_core::new_client_key();
    state
        .update_config(|c| {
            c.clients.push(cloud_routers_core::ClientConfig {
                uid: uid.clone(),
                name: name.to_string(),
                key: secret.clone(),
                created_at_unix: 1,
            });
            Ok(())
        })
        .expect("клиент добавлен");
    (uid, secret)
}

fn client_totals(state: &AppState, uid: &str) -> (u64, u64) {
    let snap = state.usage().snapshot();
    let day = crate::usage_store::today_utc();
    let t = snap
        .days
        .get(&day)
        .and_then(|d| d.clients.get(uid))
        .cloned()
        .unwrap_or_default();
    (t.ok, t.failed)
}

async fn post_chat_signed(state: AppState, key: &str, body: serde_json::Value) -> Response {
    let Some(guard) = state.try_begin_proxy_request() else {
        return proxy::draining_response();
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        axum::http::HeaderValue::from_str(&format!("Bearer {key}")).expect("заголовок"),
    );
    let response = proxy::chat_completions(
        axum::extract::State(state),
        headers,
        axum::body::Bytes::from(serde_json::to_vec(&body).expect("serialize")),
    )
    .await;
    proxy::attach_inflight(response, guard)
}

fn chat_body() -> serde_json::Value {
    serde_json::json!({
        "model":"mock/m1",
        "messages":[{"role":"user","content":"hi"}],
        "stream":false
    })
}

#[tokio::test]
async fn client_requests_attributed_and_unsigned_go_to_unknown() {
    let (base, _mock) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    let (uid, secret) = add_client(&state, "ZCode");

    let r = post_chat_signed(state.clone(), &secret, chat_body()).await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(client_totals(&state, &uid), (1, 0), "подписанный запрос = ok");

    let r = post_chat(state.clone(), chat_body()).await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(
        client_totals(&state, cloud_routers_core::usage::UNKNOWN_CLIENT_UID),
        (1, 0),
        "без подписи — отдельный счёт «Без подписи»"
    );
    assert_eq!(client_totals(&state, &uid), (1, 0), "чужой счёт не изменился");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn client_retry_then_success_counts_single_ok() {
    let (base, mock) = start_mock_with(
        ok_chat_behavior(),
        MockBehavior::error(
            503,
            r#"{"error":{"message":"temporarily unavailable","type":"server_error"}}"#,
        ),
        1,
    )
    .await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    let (uid, secret) = add_client(&state, "ZCode");

    let r = post_chat_signed(state.clone(), &secret, chat_body()).await;
    assert_eq!(r.status(), StatusCode::OK);
    let _ = body_string(r).await;
    assert_eq!(mock.chat_count(), 2, "апстрим получил ретрай");
    assert_eq!(
        client_totals(&state, &uid),
        (1, 0),
        "ретрай не раздувает и не портит счёт источника"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn client_stream_ok_and_error_are_split() {
    let sse = MockBehavior {
        chat_status: 200,
        chat_content_type: "text/event-stream".into(),
        chat_body: b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n"
            .to_vec(),
        models_body: models_body_json(),
        ..Default::default()
    };
    let (base, _mock) = start_mock(sse).await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    let (uid, secret) = add_client(&state, "King Orch");
    let body = serde_json::json!({
        "model":"mock/m1",
        "messages":[{"role":"user","content":"hi"}],
        "stream":true
    });
    let r = post_chat_signed(state.clone(), &secret, body).await;
    assert_eq!(r.status(), StatusCode::OK);
    let text = body_string(r).await;
    assert!(text.contains("[DONE]"), "{text}");
    assert_eq!(client_totals(&state, &uid), (1, 0), "целый SSE = ok");
    let _ = std::fs::remove_dir_all(&dir);

    // Поток, оборвавшийся чтением тела: ответ доставлен с ошибкой → failed.
    let (base2, _mock2) = start_mock(body_read_error_behavior()).await;
    let (state2, dir2) = state_for(&base2, vec![key("k1", "sk-1", true)]);
    let (uid2, secret2) = add_client(&state2, "King Orch");
    let r2 = post_chat_signed(state2.clone(), &secret2, chat_body()).await;
    // Тело может быть уже нечитаемым (ошибка) или не-success — оба исхода failed.
    let _ = axum::body::to_bytes(r2.into_body(), usize::MAX).await;
    assert_eq!(client_totals(&state2, &uid2), (0, 1), "обрыв потока = failed");
    let _ = std::fs::remove_dir_all(&dir2);
}

#[tokio::test]
async fn client_early_error_counts_failed_and_models_is_not_counted() {
    let (base, _mock) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_for(&base, vec![key("k1", "sk-1", true)]);
    let (uid, secret) = add_client(&state, "fleet-harness");

    let unknown = serde_json::json!({
        "model":"mock/no-such-model",
        "messages":[{"role":"user","content":"hi"}],
        "stream":false
    });
    let r = post_chat_signed(state.clone(), &secret, unknown).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let _ = body_string(r).await;
    assert_eq!(client_totals(&state, &uid), (0, 1), "ранний 404 = failed");

    // /v1/models — не запрос чата и в счёт источников не входит.
    let app = crate::server::build(state.clone());
    let r = app
        .oneshot(
            axum::http::Request::builder()
                .method(axum::http::Method::GET)
                .uri("/v1/models")
                .body(axum::body::Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        client_totals(&state, &uid),
        (0, 1),
        "/v1/models не добавляет входящих запросов"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
