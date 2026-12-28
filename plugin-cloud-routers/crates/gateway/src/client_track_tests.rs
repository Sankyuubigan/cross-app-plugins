//! Тесты P10–P11 (спец B37, Блок 4): честный счётчик `clients` и кэш
//! неподдерживаемых параметров. Имена тестов — из ТЗ спеца (п. 6).
//!
//! Разбор кадров гоняется теми же боевыми функциями, что и наблюдатель
//! (`observe::inspect_frame` + `observe::sync_client_flag`), без асинхронного
//! потока: предикат исхода — SSOT, копия разошлась бы с продом.

use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use futures_util::task::noop_waker;
use http_body::Body as HttpBody;

use crate::client_track::{finish_response, ClientRequestGuard, ClientStreamFlag};
use crate::metrics::Metrics;
use crate::observe::{inspect_frame, sync_client_flag, Observed, ObserveCtx, ObserveSink};
use crate::protocol::OpenAiProtocol;
use crate::usage_store::UsageStore;

fn tmp_usage(tag: &str) -> (std::path::PathBuf, Arc<UsageStore>) {
    let dir = std::env::temp_dir().join(format!(
        "cr-client-track-tests-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("tmp");
    (dir.clone(), UsageStore::load(&dir))
}

fn totals_for(store: &Arc<UsageStore>, uid: &str) -> (u64, u64) {
    let snap = store.snapshot();
    let day = crate::usage_store::today_utc();
    let t = snap
        .days
        .get(&day)
        .and_then(|d| d.clients.get(uid))
        .cloned()
        .unwrap_or_default();
    (t.ok, t.failed)
}

/// Прогнать кадры потока через боевой разбор наблюдателя — ровно то, что
/// делает `AttemptObserver::drain_frames` на каждый кадр.
fn run_stream(frames: &[&[u8]]) -> (Observed, ClientStreamFlag) {
    let flag = ClientStreamFlag::new();
    let mut state = Observed::default();
    let mut first: Option<Instant> = None;
    for frame in frames {
        inspect_frame(frame, &mut state, &mut first, &OpenAiProtocol);
        sync_client_flag(&state, Some(&flag));
    }
    (state, flag)
}

fn response_ok(body: &'static str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .body(Body::from(body))
        .expect("ответ")
}

/// Дочитать буферизованное тело до EOF, как это делает гипер.
fn poll_to_end(response: Response) {
    let mut body = response.into_body();
    let waker = noop_waker();
    loop {
        let mut cx = Context::from_waker(&waker);
        match std::pin::Pin::new(&mut body).poll_frame(&mut cx) {
            Poll::Ready(Some(Ok(_))) => {}
            Poll::Ready(Some(Err(e))) => panic!("кадр тела не должен падать: {e}"),
            Poll::Ready(None) => break,
            Poll::Pending => panic!("готовое тело не должно уходить в Pending"),
        }
    }
}

/// Контекст наблюдателя буферизованной попытки (как в `proxy.rs`).
fn buffered_ctx(usage: Arc<UsageStore>, flag: &ClientStreamFlag) -> ObserveCtx {
    ObserveCtx {
        sink: Arc::new(ObserveSink::new(Arc::new(Metrics::new()), usage)),
        provider: "p".into(),
        model: "m".into(),
        key_uid: "k".into(),
        limit_hit_unix: Arc::new(AtomicU64::new(0)),
        started: Instant::now(),
        initial_ttft_ms: None,
        wait_ms: 0,
        inspectable: true,
        adapter: Arc::new(OpenAiProtocol),
        client_flag: Some(flag.clone()),
    }
}

#[test]
fn stream_dropped_after_done_with_content_counts_ok() {
    let (dir, store) = tmp_usage("done-ok");
    let (state, flag) = run_stream(&[
        "data: {\"choices\":[{\"delta\":{\"content\":\"Привет\"}}]}\n\n".as_bytes(),
        b"data: [DONE]\n\n",
    ]);
    assert!(state.saw_content && state.saw_stream_end && !state.error_frame);
    assert!(flag.is_ok_on_drop(), "[DONE] с контентом и без ошибок — успех");
    let wrapped = finish_response(
        response_ok("..."),
        flag,
        ClientRequestGuard::new(store.clone(), "cli_x"),
    );
    // Гипер снял тело после [DONE], до EOF: раньше Drop безусловно писал
    // `failed` и честный запрос считался отказом.
    drop(wrapped);
    assert_eq!(totals_for(&store, "cli_x"), (1, 0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stream_dropped_before_done_counts_failed() {
    let (dir, store) = tmp_usage("before-done");
    let (state, flag) = run_stream(&["data: {\"choices\":[{\"delta\":{\"content\":\"Привет\"}}]}\n\n".as_bytes()]);
    assert!(state.saw_content && !state.saw_stream_end);
    assert!(!flag.is_ok_on_drop(), "метка конца не пришла — обрыв");
    let wrapped = finish_response(
        response_ok("..."),
        flag,
        ClientRequestGuard::new(store.clone(), "cli_x"),
    );
    drop(wrapped);
    assert_eq!(totals_for(&store, "cli_x"), (0, 1));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn empty_done_without_content_counts_failed() {
    let (dir, store) = tmp_usage("empty-done");
    let (state, flag) = run_stream(&[
        b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":null}]}\n\n",
        b"data: [DONE]\n\n",
    ]);
    assert!(
        state.saw_stream_end && !state.saw_content,
        "метка конца пришла, но контента не было"
    );
    assert!(
        !flag.is_ok_on_drop(),
        "пустой [DONE] без контента успехом не считается"
    );
    let wrapped = finish_response(
        response_ok("..."),
        flag,
        ClientRequestGuard::new(store.clone(), "cli_x"),
    );
    drop(wrapped);
    assert_eq!(totals_for(&store, "cli_x"), (0, 1));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn error_frame_after_content_counts_failed() {
    let (dir, store) = tmp_usage("error-after-content");
    let (state, flag) = run_stream(&[
        "data: {\"choices\":[{\"delta\":{\"content\":\"Привет\"}}]}\n\n".as_bytes(),
        "data: {\"error\":{\"message\":\"модель упала\",\"code\":\"upstream_busy\"}}\n\n".as_bytes(),
        // Ошибка сильнее метки конца: [DONE] после error-кадра не спасает.
        b"data: [DONE]\n\n",
    ]);
    assert!(state.error_frame && state.saw_content);
    assert!(flag.is_failed(), "error-кадр отмечает отказ немедленно");
    assert!(!flag.is_ok_on_drop(), "отказ sticky и не перебивается [DONE]");
    let wrapped = finish_response(
        response_ok("..."),
        flag,
        ClientRequestGuard::new(store.clone(), "cli_x"),
    );
    drop(wrapped);
    assert_eq!(totals_for(&store, "cli_x"), (0, 1));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn buffered_retry_first_200_error_then_200_ok_counts_ok() {
    let (dir, store) = tmp_usage("buffered-retry");
    let client_flag = ClientStreamFlag::new();
    // Попытка 1: 200 с error-телом (живой sandbase-случай). Исход известен
    // сразу, но ответ клиенту НЕ ушёл — перебор ключа/участника. Отмечается
    // только ЛОКАЛЬНЫЙ флаг попытки (D1b).
    let attempt1 = ClientStreamFlag::new();
    buffered_ctx(store.clone(), &attempt1).record_buffered_with_type(
        "application/json",
        r#"{"error":{"message":"boom","type":"invalid_request_error"}}"#.as_bytes(),
    );
    assert!(attempt1.is_failed(), "ошибка в теле 200 — отказ попытки");
    // Переноса НЕТ: промежуточная попытка не имеет права портить флаг запроса.
    assert!(!client_flag.is_failed());
    // Попытка 2: здоровое тело. Перенос — только в точке возврата ответа
    // клиенту (`Passthrough::Ready` с `body_hint`).
    let attempt2 = ClientStreamFlag::new();
    buffered_ctx(store.clone(), &attempt2).record_buffered_with_type(
        "application/json",
        r#"{"choices":[{"message":{"content":"ок"}}],"usage":{"completion_tokens":1,"prompt_tokens":2}}"#.as_bytes(),
    );
    if attempt2.is_failed() {
        client_flag.mark_failed();
    }
    let wrapped = finish_response(
        response_ok("{}"),
        client_flag,
        ClientRequestGuard::new(store.clone(), "cli_x"),
    );
    poll_to_end(wrapped);
    assert_eq!(
        totals_for(&store, "cli_x"),
        (1, 0),
        "ретрай с 200-ошибкой, а затем успех — запрос успешен"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unsupported_param_learned_and_stripped_on_next_request() {
    let cache = crate::param_cache::ParamCapabilityCache::new();
    let detail = "Validation: Unsupported parameter(s): `enable_thinking`, `reasoning`";
    let learned = cache.learn_from_detail("p", "m", detail);
    assert_eq!(
        learned,
        vec!["enable_thinking".to_string(), "reasoning".to_string()]
    );
    // Следующий запрос: известные поля срезаются ДО отправки.
    let payload = serde_json::json!({
        "model": "m",
        "messages": [],
        "enable_thinking": false,
        "reasoning": {},
    });
    let known = cache.known_for("p", "m", &[]);
    let (cleaned, removed) =
        crate::param_cache::strip_known_unsupported(&payload, &known).expect("поля сняты");
    let mut removed = removed;
    removed.sort();
    assert_eq!(
        removed,
        vec!["enable_thinking".to_string(), "reasoning".to_string()]
    );
    assert!(cleaned.get("enable_thinking").is_none());
    assert!(cleaned.get("reasoning").is_none());
    assert!(cleaned.get("model").is_some());
    // Статический список конфига провайдера входит в тот же набор.
    let known_cfg = cache.known_for("p", "m", &["thinking".to_string()]);
    assert!(known_cfg.contains("thinking") && known_cfg.contains("reasoning"));
    // Чужая пара не задета.
    assert!(cache.known_for("p", "other", &[]).is_empty());
}
