//! HTTP API демона: строгая Bearer-аутентификация + Host/Origin (CSRF/DNS
//! rebinding), только loopback.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post, put};
use axum::Router;
use proxy_channels_core::state::tokens_equal;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::state::DaemonState;

pub fn router(state: Arc<DaemonState>) -> Router {
    Router::new()
        .route("/dashboard", get(dashboard))
        .route("/api/health", get(health))
        .route("/api/state", get(get_state))
        .route("/api/channels", get(get_channels))
        .route("/api/channels/create", post(create_channel))
        .route("/api/channels/:id/port", put(set_port))
        .route("/api/channels/:id/start", post(start_channel))
        .route("/api/channels/:id/stop", post(stop_channel))
        .route("/api/channels/:id/members", put(set_members))
        .route("/api/channels/reload", post(reload_registry))
        .route("/api/channels/:id/rename", put(rename_channel))
        .route("/api/channels/:id", axum::routing::delete(delete_channel))
        .route("/api/channels/:id/bind_config", put(bind_config))
        .route("/api/channels/:id/intercept", put(set_intercept))
        .route("/api/channels/:id/pac", put(set_pac))
        // Статический 2-сегментный путь: пустой id в пути невыразим, а desktop-UI
        // выключает PAC именно через `channel_set_pac { id: "" }`.
        .route("/api/channels/pac", put(set_pac_body))
        .route("/api/channels/:id/test", post(test_one))
        .route("/api/channels/test_all", post(test_all))
        .route("/api/channels/:id/fix_system", post(fix_system))
        .route("/api/paid/:id/create", post(paid_create))
        .route("/api/paid/:id/replace", post(paid_replace))
        .route("/api/paid/:id/refresh", post(paid_refresh))
        .route("/api/endpoints", get(endpoints))
        .route("/api/drain", get(drain_status).post(drain_start))
        .route("/api/drain/cancel", post(drain_cancel))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route("/api/update/rollback", post(update_rollback))
        .route("/api/stability", get(stability_all))
        .route(
            "/api/stability/:id",
            get(stability_one).delete(stability_reset),
        )
        .route("/api/stability/:id/probe", post(stability_probe))
        .route("/api/stability/:id/udp_probe", post(stability_udp_probe))
        .route("/api/node_stability", get(node_stability_all))
        .route(
            "/api/node_stability/:id",
            get(node_stability_one).delete(node_stability_reset),
        )
        .route(
            "/api/node_stability/:id/refresh",
            post(node_stability_refresh),
        )
        .route(
            "/api/paid/:id/countries",
            get(paid_countries_list).put(paid_countries_select),
        )
        .route("/api/paid/:id/countries/probe", post(paid_countries_probe))
        .route("/api/guards", get(guards_list))
        .route("/api/guards/check", post(guard_check_all))
        .route("/api/guards/:id/check", post(guard_check))
        .route("/api/awg/status", get(awg_status))
        .route("/api/awg/register", post(awg_register))
        .route("/api/awg/scan", post(awg_scan))
        .route("/api/shutdown", post(shutdown))
        .layer(middleware::from_fn_with_state(Arc::clone(&state), auth_mw))
        .with_state(state)
}

fn host_allowed(headers: &HeaderMap, port: u16) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        // HTTP/1.1 без Host отвергаем; axum-тесты задают Host явно.
        return false;
    };
    let host = host.trim().to_ascii_lowercase();
    let allowed = [
        format!("127.0.0.1:{}", port),
        format!("localhost:{}", port),
        format!("[::1]:{}", port),
    ];
    if !allowed.iter().any(|a| a == &host) {
        return false;
    }
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let origin = origin.trim().to_ascii_lowercase();
        let ok = allowed.iter().any(|a| origin == format!("http://{}", a));
        if !ok {
            return false;
        }
    }
    true
}

fn bearer_ok(headers: &HeaderMap, token: &str) -> bool {
    let Some(raw) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(got) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    tokens_equal(got.trim(), token)
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({"ok": false, "error": msg.into()}))).into_response()
}

async fn auth_mw(
    State(state): State<Arc<DaemonState>>,
    headers: HeaderMap,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    if path == "/dashboard" {
        return next.run(req).await;
    }
    if path.starts_with("/api/") {
        if !host_allowed(&headers, state.port) {
            return err(StatusCode::FORBIDDEN, "Host/Origin не разрешён");
        }
        if !bearer_ok(&headers, &state.token) {
            return err(StatusCode::UNAUTHORIZED, "требуется Bearer-токен");
        }
    }
    // Drain-гейт: во время drain новые рабочие запросы получают 503;
    // управление drain/состоянием/настройками/откатом остаётся доступным.
    let drain_exempt = matches!(
        path.as_str(),
        "/api/health"
            | "/api/state"
            | "/api/drain"
            | "/api/drain/cancel"
            | "/api/settings"
            | "/api/update/rollback"
            | "/api/shutdown"
    );
    if path.starts_with("/api/") && !drain_exempt {
        let Some(_guard) = state.drain.try_begin() else {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "демон в drain (идёт обновление) — повтори после завершения",
            );
        };
        return next.run(req).await;
    }
    next.run(req).await
}

/// Блокирующая работа (сеть/процессы/сон) уходит с tokio-потока.
async fn blocking<T, F>(state: Arc<DaemonState>, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&DaemonState) -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(move || f(&state))
        .await
        .map_err(|e| format!("внутренняя ошибка задачи: {}", e))?
}

/// Ошибка «нет такого канала в реестре» → 404.
///
/// Решение (зафиксировано осознанно): 404 отдаётся ТОЛЬКО для отсутствующей
/// сущности реестра — её сообщения строятся канонической формой
/// `канал «{id}» не найден` (см. `ops.rs`/`state.rs`/`test_stand.rs`).
/// Остальные «не найден» (нет бинаря mihomo/aether, нет MATCH-правила
/// в профиле, пустая подписка) — это провал операции, а не «чужой id»,
/// поэтому 400: UI не должен путать «канала нет» с «движок не найден».
fn is_channel_missing(e: &str) -> bool {
    e.starts_with("канал «") && e.contains("» не найден")
}

fn map_state_err(e: String) -> Response {
    if is_channel_missing(&e) {
        err(StatusCode::NOT_FOUND, e)
    } else {
        err(StatusCode::BAD_REQUEST, e)
    }
}

async fn health(State(state): State<Arc<DaemonState>>) -> Response {
    let channels = state
        .registry
        .lock()
        .map(|r| r.instances.len())
        .unwrap_or(0);
    Json(json!({
        "ok": true,
        "version": proxy_channels_core::VERSION,
        "pid": std::process::id(),
        "channels": channels,
        "port": state.port,
    }))
    .into_response()
}

async fn get_state(State(state): State<Arc<DaemonState>>) -> Response {
    Json(state.public_state()).into_response()
}

async fn get_channels(State(state): State<Arc<DaemonState>>) -> Response {
    let st = state.public_state();
    Json(json!({
        "ok": true,
        "instances": st.get("instances").cloned().unwrap_or_else(|| json!({})),
        "combo": st.get("combo").cloned().unwrap_or(Value::Null),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct PortBody {
    port: u16,
}

async fn set_port(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<PortBody>,
) -> Response {
    let result = (|| -> Result<Value, String> {
        let mut reg = state
            .registry
            .lock()
            .map_err(|_| "registry lock poisoned".to_string())?;
        if !reg.instances.contains_key(&id) {
            return Err(format!("канал «{}» не найден", id));
        }
        crate::ports_check::validate_daemon_port(&reg, &id, body.port)?;
        if let Some(inst) = reg.instances.get_mut(&id) {
            inst["port"] = json!(body.port);
        }
        drop(reg);
        state.save_registry()?;
        Ok(json!({"ok": true, "id": id, "port": body.port}))
    })();
    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize)]
struct CreateBody {
    id: String,
    kind: String,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    config: Option<Value>,
}

async fn create_channel(
    State(state): State<Arc<DaemonState>>,
    Json(body): Json<CreateBody>,
) -> Response {
    match state.create_channel(&body.id, &body.kind, body.port, body.name, body.config) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn start_channel(State(state): State<Arc<DaemonState>>, Path(id): Path<String>) -> Response {
    let kind = state.registry.lock().ok().and_then(|r| r.kind_of(&id));
    match kind.as_deref() {
        Some(proxy_channels_core::channels::COMBO) => match state.start_combo(&id) {
            Ok(v) => Json(v).into_response(),
            Err(e) => {
                *state.last_error.lock().unwrap() = Some(e.clone());
                err(StatusCode::BAD_REQUEST, e)
            }
        },
        Some(k) => {
            let desc = proxy_channels_core::channels::descriptor(k);
            if k == proxy_channels_core::channels::PSIPHON {
                let id2 = id.clone();
                match blocking(Arc::clone(&state), move |st| st.start_psiphon(&id2)).await {
                    Ok(v) => Json(v).into_response(),
                    Err(e) => {
                        *state.last_error.lock().unwrap() = Some(e.clone());
                        err(StatusCode::BAD_REQUEST, e)
                    }
                }
            } else if desc.map(|d| d.has_mihomo_api).unwrap_or(false) {
                match state.start_mihomo_instance(&id) {
                    Ok(v) => Json(v).into_response(),
                    Err(e) => {
                        *state.last_error.lock().unwrap() = Some(e.clone());
                        err(StatusCode::BAD_REQUEST, e)
                    }
                }
            } else {
                err(
                    StatusCode::NOT_IMPLEMENTED,
                    format!(
                        "запуск kind={} в демоне ещё не перенесён из ProxyHydra (combo/mihomo-инстансы работают)",
                        k
                    ),
                )
            }
        }
        None => err(StatusCode::NOT_FOUND, format!("канал «{}» не найден", id)),
    }
}

async fn stop_channel(State(state): State<Arc<DaemonState>>, Path(id): Path<String>) -> Response {
    let kind = state.registry.lock().ok().and_then(|r| r.kind_of(&id));
    match kind.as_deref() {
        Some(proxy_channels_core::channels::COMBO) => match state.stop_combo(&id) {
            Ok(v) => Json(v).into_response(),
            Err(e) => err(StatusCode::BAD_REQUEST, e),
        },
        Some(k) => {
            let desc = proxy_channels_core::channels::descriptor(k);
            if k == proxy_channels_core::channels::PSIPHON {
                match state.stop_psiphon(&id) {
                    Ok(v) => Json(v).into_response(),
                    Err(e) => err(StatusCode::BAD_REQUEST, e),
                }
            } else if desc.map(|d| d.has_mihomo_api).unwrap_or(false) {
                match state.stop_mihomo_instance(&id) {
                    Ok(v) => Json(v).into_response(),
                    Err(e) => err(StatusCode::BAD_REQUEST, e),
                }
            } else {
                err(
                    StatusCode::NOT_IMPLEMENTED,
                    format!("остановка kind={} в демоне ещё не перенесена из ProxyHydra", k),
                )
            }
        }
        None => err(StatusCode::NOT_FOUND, format!("канал «{}» не найден", id)),
    }
}

#[derive(Deserialize)]
struct MembersBody {
    members: Vec<String>,
}

async fn set_members(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<MembersBody>,
) -> Response {
    let result = (|| -> Result<Value, String> {
        let mut reg = state
            .registry
            .lock()
            .map_err(|_| "registry lock poisoned".to_string())?;
        let kind = reg.instances.get(&id).and_then(|i| i.get("kind")).and_then(|v| v.as_str()).unwrap_or("").to_string();
        if kind != proxy_channels_core::channels::COMBO {
            return Err(format!("канал «{}» не combo", id));
        }
        let cfg = json!({"members": body.members});
        let members = reg.validate_combo_config(Some(&id), &cfg)?;
        if members.is_empty() {
            return Err("комбо: список участников пуст".into());
        }
        if let Some(inst) = reg.instances.get_mut(&id) {
            inst["config"] = json!({"members": members});
        }
        drop(reg);
        state.save_registry()?;
        // Гард `combo` отпускаем до set_members: он берёт policy/last_active
        // локи ComboServer — не держим чужие локи вложенно.
        let srv = state.combo.lock().ok().and_then(|g| g.clone());
        if let Some(srv) = srv {
            srv.set_members(members.clone());
        }
        Ok(json!({"ok": true, "id": id, "members": members}))
    })();
    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn endpoints(State(state): State<Arc<DaemonState>>) -> Response {
    Json(state.endpoints()).into_response()
}

// ---- drain / settings / update rollback ----

#[derive(Deserialize)]
struct DrainQuery {
    #[serde(default)]
    wait_ms: Option<u64>,
}

async fn drain_status(State(state): State<Arc<DaemonState>>) -> Response {
    Json(json!({
        "ok": true,
        "draining": state.drain.is_draining(),
        "inflight": state.drain.inflight(),
        "wait_ms_max": 60000,
    }))
    .into_response()
}

async fn drain_start(
    State(state): State<Arc<DaemonState>>,
    Query(q): Query<DrainQuery>,
) -> Response {
    state.drain.start_drain();
    let wait = Duration::from_millis(q.wait_ms.unwrap_or(0).min(60_000));
    let idle = if wait.is_zero() {
        state.drain.inflight() == 0
    } else {
        let st = Arc::clone(&state);
        tokio::task::spawn_blocking(move || st.drain.wait_idle(wait))
            .await
            .unwrap_or(false)
    };
    Json(json!({
        "ok": true,
        "draining": state.drain.is_draining(),
        "idle": idle,
        "inflight": state.drain.inflight(),
    }))
    .into_response()
}

async fn drain_cancel(State(state): State<Arc<DaemonState>>) -> Response {
    state.drain.cancel_drain();
    Json(json!({
        "ok": true,
        "draining": state.drain.is_draining(),
        "inflight": state.drain.inflight(),
    }))
    .into_response()
}

async fn get_settings(State(state): State<Arc<DaemonState>>) -> Response {
    Json(state.settings_value()).into_response()
}

#[derive(Deserialize)]
struct SettingsBody {
    #[serde(default)]
    auto_update: Option<bool>,
}

async fn put_settings(
    State(state): State<Arc<DaemonState>>,
    Json(body): Json<SettingsBody>,
) -> Response {
    let Some(enabled) = body.auto_update else {
        return err(
            StatusCode::BAD_REQUEST,
            "нужно поле auto_update (bool) — иных настроек демон не знает",
        );
    };
    match state.set_auto_update(enabled) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Deserialize)]
struct RollbackBody {
    #[serde(alias = "name")]
    file: String,
}

async fn update_rollback(
    State(state): State<Arc<DaemonState>>,
    Json(body): Json<RollbackBody>,
) -> Response {
    match state.rollback_state_file(&body.file) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

// ---- stability ----

async fn stability_all(State(state): State<Arc<DaemonState>>) -> Response {
    Json(state.stability_all()).into_response()
}

async fn stability_one(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Response {
    match state.stability_one(&id) {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

async fn stability_reset(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Response {
    match state.stability_reset(&id) {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

#[derive(Deserialize)]
struct ProbeBody {
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    err: Option<String>,
    #[serde(default)]
    exit_group: Option<String>,
    #[serde(default)]
    exit_node: Option<String>,
    #[serde(default)]
    ts: Option<u64>,
}

async fn stability_probe(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<ProbeBody>,
) -> Response {
    match state.stability_record_probe(
        &id,
        body.ok,
        body.status,
        body.err,
        body.exit_group,
        body.exit_node,
        body.ts,
    ) {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

#[derive(Deserialize)]
struct UdpProbeBody {
    ok: bool,
    #[serde(default)]
    err: Option<String>,
    #[serde(default)]
    ts: Option<u64>,
}

async fn stability_udp_probe(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<UdpProbeBody>,
) -> Response {
    match state.stability_record_udp(&id, body.ok, body.err, body.ts) {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

// ---- node_stability ----

async fn node_stability_all(State(state): State<Arc<DaemonState>>) -> Response {
    let ids: Vec<String> = state
        .registry
        .lock()
        .map(|r| r.instances.keys().cloned().collect())
        .unwrap_or_default();
    let mut instances = serde_json::Map::new();
    for id in ids {
        if let Ok(v) = state.node_stability_one(&id) {
            instances.insert(id, v);
        }
    }
    Json(json!({"ok": true, "instances": instances})).into_response()
}

async fn node_stability_one(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Response {
    match state.node_stability_one(&id) {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

async fn node_stability_reset(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Response {
    match state.node_stability_reset(&id) {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

async fn node_stability_refresh(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Response {
    match blocking(Arc::clone(&state), move |st| st.refresh_node_stability(&id)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

// ---- paid countries ----

async fn paid_countries_list(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Response {
    match blocking(Arc::clone(&state), move |st| st.paid_countries_list(&id)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

#[derive(Deserialize)]
struct CountryBody {
    #[serde(alias = "country", alias = "node")]
    name: String,
}

async fn paid_countries_select(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<CountryBody>,
) -> Response {
    let name = body.name;
    match blocking(Arc::clone(&state), move |st| {
        st.paid_countries_select(&id, &name)
    })
    .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

async fn paid_countries_probe(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<CountryBody>,
) -> Response {
    let name = body.name;
    match blocking(Arc::clone(&state), move |st| {
        st.paid_countries_probe(&id, &name)
    })
    .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

// ---- guards ----

async fn guards_list(State(state): State<Arc<DaemonState>>) -> Response {
    Json(crate::guards::list_json(&state)).into_response()
}

async fn guard_check(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Response {
    match blocking(Arc::clone(&state), move |st| {
        crate::guards::check_channel(st, &id)
    })
    .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

/// Один раунд гардов по всем живым поддерживаемым каналам (шаг — 60с,
/// вызывается внешним планировщиком/UI; демон потоков сам не заводит).
async fn guard_check_all(State(state): State<Arc<DaemonState>>) -> Response {
    let ids: Vec<String> = state
        .registry
        .lock()
        .map(|r| r.instances.keys().cloned().collect())
        .unwrap_or_default();
    match blocking(Arc::clone(&state), move |st| {
        let mut results = serde_json::Map::new();
        for id in ids {
            let Some((kind, _, _)) = st.channel_meta(&id) else {
                continue;
            };
            let supported = proxy_channels_core::guard::guard_kind_ok(&kind)
                || proxy_channels_core::guard::reserve_kind_ok(&kind);
            if !supported {
                continue;
            }
            if !st.is_mihomo_running(&id) {
                results.insert(
                    id.clone(),
                    json!({"ok": false, "id": id, "error": "канал не запущен"}),
                );
                continue;
            }
            match crate::guards::check_channel(st, &id) {
                Ok(v) => {
                    results.insert(id, v);
                }
                Err(e) => {
                    results.insert(id.clone(), json!({"ok": false, "id": id, "error": e}));
                }
            }
        }
        let checked = results.len();
        Ok(json!({"ok": true, "checked": checked, "results": results}))
    })
    .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

// ---- AWG (warpscout) ----

async fn awg_status(State(state): State<Arc<DaemonState>>) -> Response {
    let mut v = state.awg_status();
    if let Some(obj) = v.as_object_mut() {
        obj.insert("ok".into(), json!(true));
    }
    Json(v).into_response()
}

struct AwgBusyGuard(Arc<DaemonState>);

impl Drop for AwgBusyGuard {
    fn drop(&mut self) {
        self.0.awg_busy.store(false, Ordering::SeqCst);
    }
}

fn try_awg_busy(state: &Arc<DaemonState>) -> Option<AwgBusyGuard> {
    if state
        .awg_busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        Some(AwgBusyGuard(Arc::clone(state)))
    } else {
        None
    }
}

fn parse_force(body: &Bytes) -> Result<bool, String> {
    if body.is_empty() {
        return Ok(false);
    }
    let v: Value =
        serde_json::from_slice(body).map_err(|e| format!("тело запроса не JSON: {}", e))?;
    match v.get("force") {
        None => Ok(false),
        Some(f) => f
            .as_bool()
            .ok_or_else(|| "поле force должно быть bool".to_string()),
    }
}

async fn awg_register(
    State(state): State<Arc<DaemonState>>,
    body: Bytes,
) -> Response {
    let force = match parse_force(&body) {
        Ok(f) => f,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    let Some(_busy) = try_awg_busy(&state) else {
        return err(StatusCode::CONFLICT, "операция AWG уже выполняется");
    };
    let dir = state.data_dir.clone();
    match blocking(Arc::clone(&state), move |_st| crate::awg::register(&dir, force)).await {
        Ok(v) => {
            let mut v = v;
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ok".into(), json!(true));
            }
            Json(v).into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn awg_scan(State(state): State<Arc<DaemonState>>) -> Response {
    let Some(_busy) = try_awg_busy(&state) else {
        return err(StatusCode::CONFLICT, "операция AWG уже выполняется");
    };
    let dir = state.data_dir.clone();
    match blocking(Arc::clone(&state), move |_st| crate::awg::scan(&dir)).await {
        Ok(v) => {
            let mut v = v;
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ok".into(), json!(true));
            }
            Json(v).into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

async fn shutdown(State(state): State<Arc<DaemonState>>) -> Response {
    let _ = state.stop_all_mihomo();
    let _ = state.stop_combo("combo");
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        std::process::exit(0);
    });
    Json(json!({"ok": true, "draining": true})).into_response()
}

#[derive(Deserialize)]
struct DashboardQuery {
    #[allow(dead_code)]
    token: Option<String>,
}

async fn dashboard(Query(_q): Query<DashboardQuery>) -> axum::response::Html<&'static str> {
    axum::response::Html(DASHBOARD_HTML)
}

const DASHBOARD_HTML: &str = r#"<!doctype html>
<html lang="ru"><head><meta charset="utf-8"><title>Hydra Channels</title>
<meta name="viewport" content="width=device-width,initial-scale=1">
<style>body{font:14px system-ui;margin:24px;max-width:900px}input,button{padding:6px 10px;margin:2px}
pre{background:#111;color:#ddd;padding:12px;overflow:auto;border-radius:8px}</style></head>
<body><h1>Hydra Channels — dashboard</h1>
<p>Локальный демон каналов. Токен — из <code>%LOCALAPPDATA%\proxy-channels\control.token</code>.</p>
<input id="t" type="password" placeholder="Bearer-токен" size="64">
<button onclick="load()">Обновить</button>
<pre id="out">—</pre>
<script>
async function api(path, method){
  const token=document.getElementById('t').value.trim();
  const r=await fetch(path,{method:method||'GET',headers:{'Authorization':'Bearer '+token}});
  const text=await r.text();
  if(!r.ok) throw new Error(r.status+' '+text);
  return JSON.parse(text);
}
async function load(){
  try{
    const [state,ep]=await Promise.all([api('/api/state'),api('/api/endpoints')]);
    document.getElementById('out').textContent=JSON.stringify({state,endpoints:ep},null,2);
  }catch(e){document.getElementById('out').textContent=String(e);}
}
async function act(id,what){
  try{ const body=what==='start'||what==='stop'?undefined:undefined;
    const r=await api('/api/channels/'+encodeURIComponent(id)+'/'+what,'POST');
    document.getElementById('out').textContent=JSON.stringify(r,null,2);
  }catch(e){document.getElementById('out').textContent=String(e);}
}
</script></body></html>"#;

// ---------- Роуты Тикета 6 (тонкий клиент ProxyHydra) ----------

/// `POST /api/channels/reload` — перечитать channels.json и связанные
/// json-store файлы с диска (после миграции данных — без рестарта демона).
/// Битый файл — честная ошибка 500, не молчаливый отказ.
async fn reload_registry(State(state): State<Arc<DaemonState>>) -> Response {
    match blocking(state, |st| st.reload_registry()).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct RenameBody {
    name: String,
}

async fn rename_channel(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<RenameBody>,
) -> Response {
    match blocking(state, move |st| st.rename_channel(&id, &body.name)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

async fn delete_channel(State(state): State<Arc<DaemonState>>, Path(id): Path<String>) -> Response {
    match blocking(state, move |st| st.delete_channel(&id)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

#[derive(Deserialize)]
struct BindConfigBody {
    key: String,
    value: Value,
}

async fn bind_config(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<BindConfigBody>,
) -> Response {
    match blocking(state, move |st| st.bind_config(&id, &body.key, body.value)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

#[derive(Deserialize)]
struct InterceptBody {
    on: bool,
}

async fn set_intercept(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<InterceptBody>,
) -> Response {
    match blocking(state, move |st| st.set_intercept(&id, body.on)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

async fn set_pac(State(state): State<Arc<DaemonState>>, Path(id): Path<String>) -> Response {
    match blocking(state, move |st| st.set_pac(&id)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

#[derive(Deserialize)]
struct PacBody {
    id: String,
}

/// `PUT /api/channels/pac` с телом `{"id": "..."}`: `""` — выключить PAC
/// (`pac_instance = ""`), непустой id — включить (та же валидация, что у
/// `PUT /api/channels/:id/pac`). Ответ — той же формы.
async fn set_pac_body(
    State(state): State<Arc<DaemonState>>,
    Json(body): Json<PacBody>,
) -> Response {
    match blocking(state, move |st| st.set_pac(&body.id)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

async fn test_one(State(state): State<Arc<DaemonState>>, Path(id): Path<String>) -> Response {
    match blocking(state, move |st| st.test_channel(&id)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

async fn test_all(State(state): State<Arc<DaemonState>>) -> Response {
    match blocking(state, |st| st.test_all()).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn fix_system(State(state): State<Arc<DaemonState>>, Path(id): Path<String>) -> Response {
    match blocking(state, move |st| st.fix_system(&id)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

async fn paid_create(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    match blocking(state, move |st| st.paid_create(&id, &body)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

async fn paid_replace(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    match blocking(state, move |st| st.paid_replace(&id, &body)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

async fn paid_refresh(State(state): State<Arc<DaemonState>>, Path(id): Path<String>) -> Response {
    match blocking(state, move |st| st.paid_refresh(&id)).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_state_err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use std::path::PathBuf;
    use tower::ServiceExt;

    fn test_state() -> Arc<DaemonState> {
        let dir: PathBuf = std::env::temp_dir().join(format!(
            "hydra-daemon-test-{}-{}",
            std::process::id(),
            proxy_channels_core::state::generate_token().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // Избегаем живой миграции из LOCALAPPDATA в тестах: data_dir свой.
        let token = "a".repeat(64);
        std::fs::write(dir.join("control.token"), &token).unwrap();
        // Не мигрируем живой LOCALAPPDATA в тестовый каталог.
        std::fs::write(dir.join(".migrated-from-dpi-gui"), "schema=2\n").unwrap();
        DaemonState::new(dir, 20141).unwrap()
    }

    async fn body_json(resp: Response) -> Value {
        use http_body_util::BodyExt;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    fn req_json(method: &str, uri: &str, auth: Option<&str>, host: &str, body: &str) -> Request<Body> {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", host)
            .header("content-type", "application/json");
        if let Some(a) = auth {
            b = b.header("authorization", a);
        }
        b.body(Body::from(body.to_string())).unwrap()
    }

    fn req(method: &str, uri: &str, auth: Option<&str>, host: &str) -> Request<Body> {
        let mut b = Request::builder().method(method).uri(uri).header("host", host);
        if let Some(a) = auth {
            b = b.header("authorization", a);
        }
        b.body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn api_requires_bearer_and_local_host() {
        let st = test_state();
        let app = router(st.clone());
        let token = format!("Bearer {}", st.token);

        let r = app
            .clone()
            .oneshot(req("GET", "/api/health", None, "127.0.0.1:20141"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        let r = app
            .clone()
            .oneshot(req("GET", "/api/health", Some(&token), "evil.example:20141"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);

        let mut bad_origin = req("GET", "/api/health", Some(&token), "127.0.0.1:20141");
        bad_origin
            .headers_mut()
            .insert("origin", "http://evil.example".parse().unwrap());
        let r = app.clone().oneshot(bad_origin).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);

        let r = app
            .oneshot(req("GET", "/api/health", Some(&token), "127.0.0.1:20141"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[tokio::test]
    async fn dashboard_is_public_static_page() {
        let st = test_state();
        let app = router(st.clone());
        let r = app
            .oneshot(req("GET", "/dashboard", None, "127.0.0.1:20141"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    fn add_instance(st: &Arc<DaemonState>, id: &str, kind: &str, port: u16) {
        let mut reg = st.registry.lock().unwrap();
        reg.instances
            .insert(id.to_string(), json!({"kind": kind, "port": port, "config": {}}));
    }

    #[tokio::test]
    async fn stability_probe_persists_with_bak_and_resets() {
        let st = test_state();
        add_instance(&st, "paid", "paid", 6546);
        let app = router(st.clone());
        let token = format!("Bearer {}", st.token);
        let host = "127.0.0.1:20141";

        let r = app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/stability/paid/probe",
                Some(&token),
                host,
                r#"{"status":204,"exit_node":"n1","ts":1000}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["probe_ok"], true);
        assert_eq!(v["stability"]["id"], "paid");
        assert_eq!(v["stability"]["kind"], "paid");

        // Вторая запись создаёт .bak с прежней рабочей версией.
        let r = app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/stability/paid/probe",
                Some(&token),
                host,
                r#"{"status":500,"err":"boom","ts":1060}"#,
            ))
            .await
            .unwrap();
        let v = body_json(r).await;
        assert_eq!(v["probe_ok"], false);
        assert_eq!(v["probe_error"], "boom");
        assert!(st.data_dir.join("stability.json").is_file());
        assert!(st.data_dir.join("stability.json.bak").is_file());

        let r = app
            .clone()
            .oneshot(req("GET", "/api/stability/paid", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = app
            .clone()
            .oneshot(req("DELETE", "/api/stability/paid", Some(&token), host))
            .await
            .unwrap();
        let v = body_json(r).await;
        assert_eq!(v["cleared"], true);

        // udp-проба не для paid — честный 400.
        let r = app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/stability/paid/udp_probe",
                Some(&token),
                host,
                r#"{"ok":true}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);

        let r = app
            .oneshot(req_json(
                "POST",
                "/api/stability/missing/probe",
                Some(&token),
                host,
                r#"{"ok":true}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[tokio::test]
    async fn drain_blocks_work_endpoints_and_cancel_reenables() {
        let st = test_state();
        let app = router(st.clone());
        let token = format!("Bearer {}", st.token);
        let host = "127.0.0.1:20141";

        let r = app
            .clone()
            .oneshot(req("POST", "/api/drain", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["draining"], true);
        assert_eq!(v["idle"], true);

        // health/state доступны во время drain, рабочий API — 503.
        let r = app
            .clone()
            .oneshot(req("GET", "/api/state", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(body_json(r).await["draining"], true);

        let r = app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/channels/create",
                Some(&token),
                host,
                r#"{"id":"x","kind":"paid"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);

        let r = app
            .clone()
            .oneshot(req("POST", "/api/drain/cancel", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(body_json(r).await["draining"], false);

        // После отмены рабочий API снова отвечает (невалидный kind = 400, не 503).
        let r = app
            .oneshot(req_json(
                "POST",
                "/api/channels/create",
                Some(&token),
                host,
                r#"{"id":"x","kind":"nope"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[tokio::test]
    async fn settings_auto_update_and_bak_rollback_with_whitelist() {
        let st = test_state();
        let app = router(st.clone());
        let token = format!("Bearer {}", st.token);
        let host = "127.0.0.1:20141";

        let r = app
            .clone()
            .oneshot(req_json(
                "PUT",
                "/api/settings",
                Some(&token),
                host,
                r#"{"auto_update":true}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(body_json(r).await["auto_update"], true);

        let r = app
            .clone()
            .oneshot(req_json(
                "PUT",
                "/api/settings",
                Some(&token),
                host,
                r#"{"auto_update":false}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(st.data_dir.join("settings.json.bak").is_file());

        let r = app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/update/rollback",
                Some(&token),
                host,
                r#"{"file":"settings.json"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(body_json(r).await["rolled_back"], true);

        let r = app
            .clone()
            .oneshot(req("GET", "/api/settings", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(body_json(r).await["auto_update"], true);

        let r = app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/update/rollback",
                Some(&token),
                host,
                r#"{"file":"../evil.json"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    #[tokio::test]
    async fn psiphon_and_country_endpoints_fail_honestly_without_live_core() {
        let st = test_state();
        add_instance(&st, "psiphon", "psiphon", 7902);
        add_instance(&st, "paid", "paid", 6546);
        add_instance(&st, "warp", "warp", 7905);
        add_instance(&st, "wg", "wg", 7906);
        let app = router(st.clone());
        let token = format!("Bearer {}", st.token);
        let host = "127.0.0.1:20141";

        // psiphon больше НЕ 501: без WARP-учётки — честная 400.
        let r = app
            .clone()
            .oneshot(req("POST", "/api/channels/psiphon/start", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let v = body_json(r).await;
        assert!(
            v["error"].as_str().unwrap_or("").contains("WARP"),
            "{}",
            v
        );

        let r = app
            .clone()
            .oneshot(req("GET", "/api/paid/paid/countries", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(body_json(r).await["error"]
            .as_str()
            .unwrap_or("")
            .contains("не запущен"));

        let r = app
            .clone()
            .oneshot(req_json(
                "PUT",
                "/api/paid/paid/countries",
                Some(&token),
                host,
                r#"{"name":"EE"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);

        let r = app
            .clone()
            .oneshot(req(
                "POST",
                "/api/node_stability/paid/refresh",
                Some(&token),
                host,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert!(body_json(r).await["error"]
            .as_str()
            .unwrap_or("")
            .contains("не запущен"));

        let r = app
            .clone()
            .oneshot(req("GET", "/api/node_stability/warp", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(body_json(r).await["nodes"], 0);

        let r = app
            .clone()
            .oneshot(req("DELETE", "/api/node_stability/warp", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(body_json(r).await["cleared"], true);

        let r = app
            .clone()
            .oneshot(req("GET", "/api/guards", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["guards"]["warp"]["mode"], "trace");
        assert_eq!(v["guards"]["wg"]["mode"], "reserve_204");
        assert_eq!(v["guards"]["warp"]["running"], false);
        assert!(v["guards"].get("paid").is_none());

        // Проверка незапущенного канала — честная ошибка, без сетевых проб.
        let r = app
            .clone()
            .oneshot(req("POST", "/api/guards/warp/check", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);

        let r = app
            .clone()
            .oneshot(req("POST", "/api/guards/check", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["checked"], 3);
        assert_eq!(v["results"]["warp"]["ok"], false);
        assert_eq!(v["results"]["wg"]["error"], "канал не запущен");
        assert_eq!(v["results"]["psiphon"]["ok"], false);

        let r = app
            .clone()
            .oneshot(req("GET", "/api/awg/status", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["has_account"], false);
        assert!(v.get("private_key").is_none());
        assert!(v.get("token").is_none());
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    // ---------- Тикет 6: новые роуты (rename/delete/bind/intercept/pac/test/paid/fix_system/reload) ----------

    /// Все новые роуты — под auth_mw: без Bearer — 401, с чужим Host — 403.
    #[tokio::test]
    async fn ticket6_routes_require_bearer_and_local_host() {
        let st = test_state();
        let app = router(st.clone());
        let host = "127.0.0.1:20141";
        let cases: &[(&str, &str, Option<&str>)] = &[
            ("POST", "/api/channels/reload", None),
            ("PUT", "/api/channels/x/rename", Some(r#"{"name":"n"}"#)),
            ("DELETE", "/api/channels/x", None),
            ("PUT", "/api/channels/x/bind_config", Some(r#"{"key":"k","value":1}"#)),
            ("PUT", "/api/channels/x/intercept", Some(r#"{"on":true}"#)),
            ("PUT", "/api/channels/x/pac", None),
            ("POST", "/api/channels/x/test", None),
            ("POST", "/api/channels/test_all", None),
            ("POST", "/api/channels/x/fix_system", None),
            ("POST", "/api/paid/x/create", Some("{}")),
            ("POST", "/api/paid/x/replace", Some("{}")),
            ("POST", "/api/paid/x/refresh", None),
        ];
        for (method, uri, body) in cases {
            let r = match body {
                Some(b) => app
                    .clone()
                    .oneshot(req_json(method, uri, None, host, b))
                    .await
                    .unwrap(),
                None => app.clone().oneshot(req(method, uri, None, host)).await.unwrap(),
            };
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{} {} без токена", method, uri);
        }
        let token = format!("Bearer {}", st.token);
        let r = app
            .oneshot(req("POST", "/api/channels/reload", Some(&token), "evil.example"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// rename/delete: успех, сохранение в channels.json, гварды, 404 на чужой id.
    #[tokio::test]
    async fn ticket6_rename_delete_roundtrip_and_404() {
        let st = test_state();
        let app = router(st.clone());
        let token = format!("Bearer {}", st.token);
        let host = "127.0.0.1:20141";
        for (id, kind) in [("p1", "paid"), ("w1", "warp")] {
            let r = app
                .clone()
                .oneshot(req_json(
                    "POST",
                    "/api/channels/create",
                    Some(&token),
                    host,
                    &format!(r#"{{"id":"{}","kind":"{}","name":"{}"}}"#, id, kind, id),
                ))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "create {}", id);
        }
        // rename — ок, имя в ответе и на диске
        let r = app
            .clone()
            .oneshot(req_json("PUT", "/api/channels/p1/rename", Some(&token), host, r#"{"name":"новое имя"}"#))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["ok"], true);
        assert_eq!(v["id"], "p1");
        assert_eq!(v["name"], "новое имя");
        let disk = std::fs::read_to_string(st.data_dir.join("channels.json")).unwrap();
        assert!(disk.contains("новое имя"), "rename не сохранился в channels.json");
        // занятое имя — 400
        let r = app
            .clone()
            .oneshot(req_json("PUT", "/api/channels/w1/rename", Some(&token), host, r#"{"name":"новое имя"}"#))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        // пустое имя — 400
        let r = app
            .clone()
            .oneshot(req_json("PUT", "/api/channels/w1/rename", Some(&token), host, r#"{"name":"   "}"#))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        // чужой id — 404
        let r = app
            .clone()
            .oneshot(req_json("PUT", "/api/channels/ghost/rename", Some(&token), host, r#"{"name":"x"}"#))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        // delete — ок, повторный delete — 404
        let r = app
            .clone()
            .oneshot(req("DELETE", "/api/channels/p1", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(body_json(r).await["id"], "p1");
        let disk = std::fs::read_to_string(st.data_dir.join("channels.json")).unwrap();
        assert!(!disk.contains("\"p1\""), "delete не сохранился в channels.json");
        let r = app
            .clone()
            .oneshot(req("DELETE", "/api/channels/p1", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// bind_config / intercept / pac: успех, валидация, 404 на чужой id.
    #[tokio::test]
    async fn ticket6_bind_intercept_pac_validation() {
        let st = test_state();
        let app = router(st.clone());
        let token = format!("Bearer {}", st.token);
        let host = "127.0.0.1:20141";
        for (id, kind, port) in [("p1", "paid", 7941u16), ("p2", "paid", 7942), ("d1", "dpi", 7943)] {
            let body = if kind == "paid" {
                format!(r#"{{"id":"{}","kind":"{}","name":"{}","port":{}}}"#, id, kind, id, port)
            } else {
                format!(r#"{{"id":"{}","kind":"{}","name":"{}"}}"#, id, kind, id)
            };
            let r = app
                .clone()
                .oneshot(req_json(
                    "POST",
                    "/api/channels/create",
                    Some(&token),
                    host,
                    &body,
                ))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
        // bind_config: ключ попадает в config и в channels.json
        let r = app
            .clone()
            .oneshot(req_json(
                "PUT",
                "/api/channels/p1/bind_config",
                Some(&token),
                host,
                r#"{"key":"config_yaml","value":"port: 1234\n"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["ok"], true);
        assert_eq!(v["key"], "config_yaml");
        let disk = std::fs::read_to_string(st.data_dir.join("channels.json")).unwrap();
        assert!(disk.contains("config_yaml"));
        // пустой ключ — 400
        let r = app
            .clone()
            .oneshot(req_json("PUT", "/api/channels/p1/bind_config", Some(&token), host, r#"{"key":" ","value":1}"#))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        // чужой id — 404
        let r = app
            .clone()
            .oneshot(req_json("PUT", "/api/channels/ghost/bind_config", Some(&token), host, r#"{"key":"k","value":1}"#))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        // intercept: включение — ок, флаг в реестре
        let r = app
            .clone()
            .oneshot(req_json("PUT", "/api/channels/p1/intercept", Some(&token), host, r#"{"on":true}"#))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        // как в оригинале (dpi_gui set_intercept): НЕсконфигурированный, но
        // существующий канал тоже принимает перехват
        let r = app
            .clone()
            .oneshot(req_json("PUT", "/api/channels/p2/intercept", Some(&token), host, r#"{"on":true}"#))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = app
            .clone()
            .oneshot(req_json("PUT", "/api/channels/ghost/intercept", Some(&token), host, r#"{"on":true}"#))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        // pac: DPI не поддерживает — 400; НЕсконфигурированный paid (p2) — 200
        // (как в оригинале dpi_gui set_pac: только supports_pac + существование)
        let r = app
            .clone()
            .oneshot(req("PUT", "/api/channels/d1/pac", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let r = app
            .clone()
            .oneshot(req("PUT", "/api/channels/p2/pac", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["ok"], true);
        assert_eq!(v["pac_instance"], "p2");
        // чужой id — 404
        let r = app
            .clone()
            .oneshot(req("PUT", "/api/channels/ghost/pac", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        // сконфигурированный p1 тоже назначается
        let r = app
            .clone()
            .oneshot(req("PUT", "/api/channels/p1/pac", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = app
            .clone()
            .oneshot(req("GET", "/api/state", Some(&token), host))
            .await
            .unwrap();
        let v = body_json(r).await;
        assert_eq!(v["pac_instance"], "p1");
        // pac-канал не удаляется молча — гвард delete
        let r = app
            .clone()
            .oneshot(req("DELETE", "/api/channels/p1", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// `PUT /api/channels/pac` (тело `{"id":"..."}`): пустой id — штатный
    /// путь desktop-UI «выключить PAC» (`channel_set_pac { id: "" }`),
    /// непустой — включить; без Bearer — 401.
    #[tokio::test]
    async fn ticket6_pac_body_route_sets_and_clears() {
        let st = test_state();
        let app = router(st.clone());
        let token = format!("Bearer {}", st.token);
        let host = "127.0.0.1:20141";
        let r = app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/channels/create",
                Some(&token),
                host,
                r#"{"id":"p1","kind":"paid","name":"p1"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = app
            .clone()
            .oneshot(req_json(
                "PUT",
                "/api/channels/p1/bind_config",
                Some(&token),
                host,
                r#"{"key":"config_yaml","value":"port: 1234\n"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        // включить через телo-роут
        let r = app
            .clone()
            .oneshot(req_json(
                "PUT",
                "/api/channels/pac",
                Some(&token),
                host,
                r#"{"id":"p1"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["ok"], true);
        assert_eq!(v["pac_instance"], "p1");
        assert_eq!(v["state"]["pac_instance"], "p1");
        // выключить: пустой id сбрасывает pac_instance в ""
        let r = app
            .clone()
            .oneshot(req_json(
                "PUT",
                "/api/channels/pac",
                Some(&token),
                host,
                r#"{"id":""}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["ok"], true);
        assert_eq!(v["pac_instance"], "");
        let r = app
            .clone()
            .oneshot(req("GET", "/api/state", Some(&token), host))
            .await
            .unwrap();
        let v = body_json(r).await;
        assert_eq!(v["pac_instance"], "");
        // сброс сохранён на диск (channels.json)
        let disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(st.data_dir.join("channels.json")).unwrap())
                .unwrap();
        assert_eq!(disk["pac_instance"], "");
        // после сброса pac-канал снова удаляется без гварда
        let r = app
            .clone()
            .oneshot(req("DELETE", "/api/channels/p1", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        // без Bearer — 401
        let r = app
            .clone()
            .oneshot(req_json("PUT", "/api/channels/pac", None, host, r#"{"id":""}"#))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// reload: подхватывает внешне перенесённый channels.json, идемпотентен,
    /// битый файл — честная 500 с сообщением, не падение.
    #[tokio::test]
    async fn ticket6_reload_registry_from_disk() {
        let st = test_state();
        let app = router(st.clone());
        let token = format!("Bearer {}", st.token);
        let host = "127.0.0.1:20141";
        // Внешняя «миграция»: кладём channels.json с новым каналом мимо API.
        let migrated = serde_json::json!({
            "version": 2,
            "instances": {
                "m1": {
                    "kind": "warp",
                    "name": "мигрированный",
                    "port": 7911,
                    "config": {}
                }
            },
            "order": ["m1"],
            "pac_instance": ""
        });
        std::fs::write(
            st.data_dir.join("channels.json"),
            serde_json::to_string_pretty(&migrated).unwrap(),
        )
        .unwrap();
        let r = app
            .clone()
            .oneshot(req("POST", "/api/channels/reload", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["ok"], true);
        assert_eq!(v["state"]["order"].as_array().unwrap().len(), 1);
        // идемпотентность: повторный reload — тот же результат
        let r = app
            .clone()
            .oneshot(req("POST", "/api/channels/reload", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        // битый файл — честная ошибка, не молчание и не паника
        std::fs::write(st.data_dir.join("channels.json"), "{ не json").unwrap();
        let r = app
            .clone()
            .oneshot(req("POST", "/api/channels/reload", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let v = body_json(r).await;
        assert!(v["error"].as_str().unwrap_or("").contains("channels.json"));
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// test/test_all/fix_system/paid: 404 на чужой id, честные ошибки без
    /// живого движка (никаких фейковых «успехов»).
    #[tokio::test]
    async fn ticket6_test_fix_paid_fail_honestly() {
        let st = test_state();
        let app = router(st.clone());
        let token = format!("Bearer {}", st.token);
        let host = "127.0.0.1:20141";
        let r = app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/channels/create",
                Some(&token),
                host,
                r#"{"id":"d1","kind":"dpi","name":"d1"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        // test: чужой id — 404
        let r = app
            .clone()
            .oneshot(req("POST", "/api/channels/ghost/test", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        // test: DPI-канал — честная ошибка «не тестируется через mihomo»
        let r = app
            .clone()
            .oneshot(req("POST", "/api/channels/d1/test", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let v = body_json(r).await;
        assert!(v["error"].as_str().unwrap_or("").contains("DPI"));
        // test_all: DPI пропускается, пустой реестр — пустой результат
        let r = app
            .clone()
            .oneshot(req("POST", "/api/channels/test_all", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v = body_json(r).await;
        assert_eq!(v["ok"], true);
        assert_eq!(v["total"], 0);
        // fix_system: чужой id — 404
        let r = app
            .clone()
            .oneshot(req("POST", "/api/channels/ghost/fix_system", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        // paid create: happ:// — честная ошибка «не поддерживается»
        let r = app
            .clone()
            .oneshot(req_json(
                "POST",
                "/api/paid/hp/create",
                Some(&token),
                host,
                r#"{"input":"happ://abc"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let v = body_json(r).await;
        assert!(v["error"].as_str().unwrap_or("").contains("happ"));
        // paid refresh: чужой id — 404
        let r = app
            .clone()
            .oneshot(req("POST", "/api/paid/ghost/refresh", Some(&token), host))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&st.data_dir);
    }

    /// 404 — ТОЛЬКО для отсутствующей сущности реестра (каноническое сообщение
    /// `канал «{id}» не найден`). Провалы операций («mihomo не найден»,
    /// «MATCH-правило не найдено», пустая подписка) — 400, иначе UI примет их
    /// за «чужой id» канала.
    #[test]
    fn state_err_maps_404_only_for_missing_channel() {
        assert!(is_channel_missing("канал «ghost» не найден"));
        assert!(!is_channel_missing(
            "mihomo не найден в C:\\bin (задай config.engine_path)"
        ));
        assert!(!is_channel_missing(
            "в профиле канала не найдено MATCH-правило — группа не определена"
        ));
        assert!(!is_channel_missing("в подписке не найдено ни одного узла"));
        assert!(!is_channel_missing("системных проблем не найдено"));
        assert_eq!(
            map_state_err("канал «ghost» не найден".into()).status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            map_state_err("aether.exe не найден".into()).status(),
            StatusCode::BAD_REQUEST
        );
    }
}
