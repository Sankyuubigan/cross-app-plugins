//! Живые проверки гардов (trace/204) и ротация TR (порт `warp_ops.rs`/
//! `reserve.rs` ProxyHydra). Чистые решения — в `proxy_channels_core::guard`.

use std::collections::HashMap;
use std::time::Duration;

use proxy_channels_core::channels::api_port;
use proxy_channels_core::guard::{
    guard_kind_ok, probe_healthy, reserve_kind_ok, tr_candidates, tr_delay_path, GuardAction,
    PmasqueGuardTracker, ProbeOutcome, TraceGuardTracker, PROBES_PER_ROUND, TR_CANDIDATES_LIMIT,
    TR_DELAY_TIMEOUT_MS, TR_PROVIDERS, TR_SETTLE_PAUSE_MS,
};
use proxy_channels_core::metrics_contract::CHANNEL_PROBE_URL;
use proxy_channels_core::mihomo_api::{api_get, api_get_err, api_put, ApiError};
use proxy_channels_core::warp_core::parse_trace;
use serde_json::{json, Value};

use crate::state::{now_unix, DaemonState};

pub const TRACE_URL: &str = "https://www.cloudflare.com/cdn-cgi/trace";
/// Рекомендуемый шаг фонового обхода гардов (демон не держит свой планировщик:
/// проверки идут по запросу `/api/guards/check` / `/api/guards/:id/check`).
pub const GUARD_ROUND_SECS: u64 = 60;
const TRACE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Default)]
pub struct GuardRuntime {
    pub trace: TraceGuardTracker,
    pub pmasque: PmasqueGuardTracker,
    pub last_check: u64,
    pub last_action: String,
    pub last_node: Option<String>,
    pub last_warp: String,
    pub last_loc: String,
    pub exit_cc: String,
    pub last_restart_error: String,
}

fn proxy_client(port: u16, timeout: Duration) -> Result<reqwest::blocking::Client, String> {
    let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{}", port))
        .map_err(|e| format!("прокси 127.0.0.1:{} не задан: {}", port, e))?;
    reqwest::blocking::Client::builder()
        .timeout(timeout)
        .proxy(proxy)
        .build()
        .map_err(|e| format!("HTTP-клиент не создан: {}", e))
}

fn trace_probe(port: u16) -> Result<(String, String), String> {
    let client = proxy_client(port, TRACE_TIMEOUT)?;
    let text = client
        .get(TRACE_URL)
        .send()
        .map_err(|e| format!("trace через {}: {}", port, e))?
        .text()
        .map_err(|e| format!("trace-ответ не прочитан: {}", e))?;
    parse_trace(&text)
}

fn probe_204(port: u16) -> bool {
    let Ok(client) = proxy_client(port, PROBE_TIMEOUT) else {
        return false;
    };
    match client.get(CHANNEL_PROBE_URL).send() {
        Ok(r) => r.status().as_u16() == 204,
        Err(_) => false,
    }
}

/// Ротация ноды-такси TR: живые ноды провайдеров → PUT /proxies/TR →
/// пауза 8с → delay-проба WARP. Первая удачная остаётся текущей.
pub fn rotate_tr_node(api_port_num: u16, secret: Option<&str>) -> Result<Option<String>, String> {
    let mut provider_responses = Vec::new();
    for prov in TR_PROVIDERS {
        let path = format!("/providers/proxies/{}", prov);
        let v = api_get(api_port_num, secret, &path, Duration::from_secs(10))
            .map_err(|e| format!("провайдер {} не прочитан: {}", prov, e))?;
        provider_responses.push(v);
    }
    let candidates = tr_candidates(&provider_responses);
    if candidates.len() > TR_CANDIDATES_LIMIT {
        log::warn!("[TR] кандидатов больше лимита: {}", candidates.len());
    }
    for name in candidates {
        api_put(
            api_port_num,
            secret,
            "/proxies/TR",
            json!({ "name": name }),
        )?;
        std::thread::sleep(Duration::from_millis(TR_SETTLE_PAUSE_MS));
        let delay_path = tr_delay_path(TRACE_URL);
        let timeout = Duration::from_millis(TR_DELAY_TIMEOUT_MS as u64 + 7000);
        match api_get_err(api_port_num, secret, &delay_path, timeout) {
            Ok(_) => return Ok(Some(name)),
            Err(ApiError::Timeout(_)) => continue,
            Err(_) => continue,
        }
    }
    Ok(None)
}

fn record_stability(state: &DaemonState, id: &str, ok: bool, err: &str, exit_node: &str) {
    let ts = now_unix();
    if let Ok(mut store) = state.stability.lock() {
        store.record_probe_at(id, ok, err, ts, "", exit_node);
    }
    if let Err(e) = state.save_stability() {
        log::warn!("[Стабильность] не сохранена после пробы «{}»: {}", id, e);
    }
}

fn restart_channel(state: &DaemonState, id: &str) -> Result<Value, String> {
    state.restart_channel(id)
}

fn check_trace(state: &DaemonState, id: &str, kind: &str, port: u16) -> Result<Value, String> {
    let outcome = match trace_probe(port) {
        Ok((warp, loc)) => {
            if let Ok(mut map) = state.guards.lock() {
                let rt = map.entry(id.to_string()).or_default();
                rt.last_warp = warp.clone();
                rt.last_loc = loc.clone();
            }
            match probe_healthy(kind, &warp, &loc) {
                Ok(_) => ProbeOutcome::Healthy { warp, loc },
                Err(e) => ProbeOutcome::Failed(e),
            }
        }
        Err(e) => ProbeOutcome::Failed(e),
    };
    let healthy = matches!(outcome, ProbeOutcome::Healthy { .. });
    let err_text = match &outcome {
        ProbeOutcome::Healthy { .. } => String::new(),
        ProbeOutcome::Failed(e) => e.clone(),
    };
    record_stability(state, id, healthy, &err_text, "");

    let (action, fails) = {
        let mut map = state.guards.lock().map_err(|_| "guards lock poisoned".to_string())?;
        let rt = map.entry(id.to_string()).or_default();
        let action = rt.trace.observe(kind, &outcome);
        rt.last_check = now_unix();
        rt.last_action = match &action {
            GuardAction::Healthy => "healthy",
            GuardAction::Wait => "wait",
            GuardAction::RotateTr => "rotate_tr",
            GuardAction::Restart => "restart",
        }
        .to_string();
        (action, rt.trace.fails)
    };

    match action {
        GuardAction::Healthy | GuardAction::Wait => Ok(json!({
            "ok": true,
            "id": id,
            "kind": kind,
            "healthy": healthy,
            "action": if healthy { "healthy" } else { "wait" },
            "fails": fails,
            "error": if err_text.is_empty() { Value::Null } else { json!(err_text) },
            "checked_at": now_unix(),
        })),
        GuardAction::RotateTr | GuardAction::Restart => {
            let api_port_num = api_port(port);
            let secret = state.channel_secret(id, kind);
            let mut rotated_to: Option<String> = None;
            let mut rotation_error: Option<String> = None;
            let mut was_rotated = false;
            if action == GuardAction::RotateTr {
                log::info!("[WARP] три неудачи trace — ротирую ноду-такси TR");
                match rotate_tr_node(api_port_num, secret.as_deref()) {
                    Ok(Some(node)) => {
                        was_rotated = true;
                        rotated_to = Some(node);
                        if let Ok(mut map) = state.guards.lock() {
                            let rt = map.entry(id.to_string()).or_default();
                            rt.trace.reset_fails();
                            rt.last_action = "rotate_tr".into();
                            rt.last_node = rotated_to.clone();
                        }
                    }
                    Ok(None) => {
                        rotation_error = Some("ни одна живая нода не подняла MASQUE".into());
                    }
                    Err(e) => {
                        rotation_error = Some(format!("ротация не удалась: {}", e));
                    }
                }
            }
            let mut restart_ok: Option<bool> = None;
            let mut restart_error: Option<String> = None;
            if !was_rotated {
                match restart_channel(state, id) {
                    Ok(_) => {
                        restart_ok = Some(true);
                        if let Ok(mut map) = state.guards.lock() {
                            let rt = map.entry(id.to_string()).or_default();
                            rt.trace.reset_fails();
                            rt.last_action = "restart".into();
                            rt.last_restart_error.clear();
                        }
                    }
                    Err(e) => {
                        restart_ok = Some(false);
                        restart_error = Some(e.clone());
                        if let Ok(mut map) = state.guards.lock() {
                            let rt = map.entry(id.to_string()).or_default();
                            rt.last_action = "restart_failed".into();
                            rt.last_restart_error = e.clone();
                        }
                    }
                }
            }
            Ok(json!({
                "ok": true,
                "id": id,
                "kind": kind,
                "healthy": false,
                "action": if was_rotated { "rotate_tr" } else { "restart" },
                "fails": fails,
                "error": err_text,
                "rotated_to": rotated_to,
                "rotation_error": rotation_error,
                "restart_ok": restart_ok,
                "restart_error": restart_error,
                "checked_at": now_unix(),
            }))
        }
    }
}

fn check_pmasque(state: &DaemonState, id: &str, kind: &str, port: u16) -> Result<Value, String> {
    let mut probes = Vec::with_capacity(PROBES_PER_ROUND);
    for i in 0..PROBES_PER_ROUND {
        if i > 0 {
            std::thread::sleep(Duration::from_secs(2));
        }
        let ok = probe_204(port);
        probes.push(ok);
        if !ok {
            break;
        }
    }
    let healthy = proxy_channels_core::guard::pmasque_round_healthy(&probes);
    let err = if healthy {
        String::new()
    } else {
        String::from("204-проба не прошла")
    };
    record_stability(state, id, healthy, &err, "");
    let exit_cc = String::new();
    let (needs_restart, fail_rounds) = {
        let mut map = state.guards.lock().map_err(|_| "guards lock poisoned".to_string())?;
        let rt = map.entry(id.to_string()).or_default();
        let needs = rt.pmasque.observe_round(healthy);
        rt.last_check = now_unix();
        rt.last_action = if healthy {
            "healthy".into()
        } else if needs {
            "restart".into()
        } else {
            "wait".into()
        };
        rt.exit_cc = exit_cc.clone();
        (needs, rt.pmasque.fail_rounds)
    };
    let mut restart_ok: Option<bool> = None;
    let mut restart_error: Option<String> = None;
    if needs_restart {
        log::info!("[WG] три раунда без 204 — перезапускаю канал «{}»", id);
        match restart_channel(state, id) {
            Ok(_) => {
                restart_ok = Some(true);
                if let Ok(mut map) = state.guards.lock() {
                    let rt = map.entry(id.to_string()).or_default();
                    rt.pmasque.on_restart();
                    rt.last_action = "restart".into();
                    rt.last_restart_error.clear();
                }
            }
            Err(e) => {
                restart_ok = Some(false);
                restart_error = Some(e.clone());
                if let Ok(mut map) = state.guards.lock() {
                    let rt = map.entry(id.to_string()).or_default();
                    rt.last_action = "restart_failed".into();
                    rt.last_restart_error = e.clone();
                }
            }
        }
    }
    Ok(json!({
        "ok": true,
        "id": id,
        "kind": kind,
        "healthy": healthy,
        "probes": probes,
        "action": if needs_restart { "restart" } else if healthy { "healthy" } else { "wait" },
        "fail_rounds": fail_rounds,
        "error": if err.is_empty() { Value::Null } else { json!(err) },
        "restart_ok": restart_ok,
        "restart_error": restart_error,
        "checked_at": now_unix(),
    }))
}

/// Один раунд проверки гарда канала (вызывать через spawn_blocking: сеть/сон).
pub fn check_channel(state: &DaemonState, id: &str) -> Result<Value, String> {
    let (kind, port, _config) = state
        .channel_meta(id)
        .ok_or_else(|| format!("канал «{}» не найден", id))?;
    if !state.is_mihomo_running(id) {
        return Err(format!("канал «{}» не запущен — проверка невозможна", id));
    }
    if guard_kind_ok(&kind) {
        check_trace(state, id, &kind, port)
    } else if reserve_kind_ok(&kind) {
        check_pmasque(state, id, &kind, port)
    } else {
        Err(format!(
            "kind «{}» не поддерживает trace/reserve-гард",
            kind
        ))
    }
}

/// Публичный статус гардов по реестру (без секретов).
pub fn list_json(state: &DaemonState) -> Value {
    let reg = state.registry.lock().map(|r| r.clone()).unwrap_or_default();
    let guards = state
        .guards
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| HashMap::new());
    let mut out = serde_json::Map::new();
    for (id, inst) in &reg.instances {
        let kind = inst.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        if !guard_kind_ok(kind) && !reserve_kind_ok(kind) {
            continue;
        }
        let rt = guards.get(id).cloned().unwrap_or_default();
        let is_trace = guard_kind_ok(kind);
        out.insert(
            id.clone(),
            json!({
                "kind": kind,
                "supported": true,
                "mode": if is_trace { "trace" } else { "reserve_204" },
                "running": state.is_mihomo_running(id),
                "fails": if is_trace { rt.trace.fails } else { rt.pmasque.fail_rounds as u64 },
                "ok": if rt.last_check == 0 {
                    Value::Null
                } else {
                    json!(if is_trace { rt.trace.last_ok } else { rt.pmasque.ok })
                },
                "last_error": if is_trace { rt.trace.last_error } else { rt.pmasque.last_error },
                "last_warp": if is_trace { rt.last_warp } else { String::new() },
                "last_loc": if is_trace { rt.last_loc } else { String::new() },
                "restarts": rt.pmasque.restarts,
                "last_check": rt.last_check,
                "last_action": rt.last_action,
                "last_node": rt.last_node,
                "last_restart_error": rt.last_restart_error,
            }),
        );
    }
    json!({
        "ok": true,
        "guards": out,
        "fail_limit": proxy_channels_core::guard::GUARD_FAIL_LIMIT,
        "probe_interval_secs": GUARD_ROUND_SECS,
    })
}
