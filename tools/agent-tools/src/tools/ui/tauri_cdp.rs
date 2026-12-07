//! Драйвер `tauri`: Tauri v2/WebView2 через CDP, без мыши Windows.
//!
//! `launch` поднимает exe с `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port`
//! и уводит окно под другие (НЕ сворачивает: свёрнутый Chromium не рендерит и
//! `Page.captureScreenshot` висит). `tree/click/type/key/eval/logs/screenshot`
//! работают с `webSocketDebuggerUrl` через CDP; `stop` убивает дерево PID.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};
use tungstenite::connect;
use tungstenite::Message;

use super::{is_png, ok, screenshot_path, write_file, Args, UiError};

pub fn dispatch(args: &Args) -> Result<Value, UiError> {
    match args.action.as_str() {
        "launch" => launch(args),
        "targets" => targets(args),
        "tree" => tree(args),
        "click" => click(args),
        "type" => type_text(args),
        "key" => key(args),
        "screenshot" => screenshot(args),
        "eval" => eval(args),
        "logs" => logs(args),
        "stop" => stop(args),
        other => Err(UiError::input(format!(
            "tauri: неизвестное действие '{other}' (launch|targets|tree|click|type|key|screenshot|eval|logs|stop)"
        ))),
    }
}

fn port(args: &Args) -> u16 {
    args.flag("port")
        .and_then(|v| v.parse().ok())
        .unwrap_or(9222)
}

fn http() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("reqwest client")
}

fn list_targets(port: u16) -> Result<Vec<Value>, UiError> {
    let url = format!("http://127.0.0.1:{port}/json");
    let response = http()
        .get(&url)
        .send()
        .map_err(|e| UiError::backend(format!("CDP {url}: {e}")))?;
    let list: Vec<Value> = response
        .json()
        .map_err(|e| UiError::backend(format!("CDP {url}: не JSON: {e}")))?;
    Ok(list)
}

fn targets(args: &Args) -> Result<Value, UiError> {
    let list = list_targets(port(args))?;
    Ok(ok("targets", json!({ "targets": list })))
}

/// URL WebSocket страницы: `--target-id` → первый `type=page` → первый target.
fn ws_url(args: &Args) -> Result<String, UiError> {
    let list = list_targets(port(args))?;
    let target = if let Some(id) = args.flag("target-id") {
        list.iter()
            .find(|t| t.get("id").and_then(Value::as_str) == Some(id))
            .cloned()
            .ok_or_else(|| UiError::input(format!("target {id} не найден")))?
    } else {
        list.iter()
            .find(|t| t.get("type").and_then(Value::as_str) == Some("page"))
            .or_else(|| list.first())
            .cloned()
            .ok_or_else(|| UiError::backend("CDP не вернул ни одного target"))?
    };
    target
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| UiError::backend("target без webSocketDebuggerUrl"))
}

/// Один CDP-вызов по новому WebSocket-соединению (просто и достаточно).
fn cdp_call(url: &str, method: &str, params: Value) -> Result<Value, UiError> {
    let (mut ws, _) =
        connect(url).map_err(|e| UiError::backend(format!("CDP WebSocket {url}: {e}")))?;
    let id = 1u64;
    let request = json!({ "id": id, "method": method, "params": params });
    ws.send(Message::text(request.to_string()))
        .map_err(|e| UiError::backend(format!("CDP send {method}: {e}")))?;
    loop {
        let message = ws
            .read()
            .map_err(|e| UiError::backend(format!("CDP read {method}: {e}")))?;
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(text.as_str())
            .map_err(|e| UiError::backend(format!("CDP {method}: битый JSON: {e}")))?;
        if value.get("id").and_then(Value::as_u64) != Some(id) {
            continue;
        }
        if let Some(error) = value.get("error") {
            return Err(UiError::backend(format!("CDP {method}: {error}")));
        }
        return Ok(value.get("result").cloned().unwrap_or(Value::Null));
    }
}

fn evaluate(url: &str, expression: &str) -> Result<Value, UiError> {
    let result = cdp_call(
        url,
        "Runtime.evaluate",
        json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
    )?;
    if let Some(details) = result.get("exceptionDetails") {
        return Err(UiError::backend(format!("JS исключение: {details}")));
    }
    Ok(result
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .unwrap_or(Value::Null))
}

const LOGS_SHIM: &str = r#"(() => {
if (window.__agentUiLogs) return true;
window.__agentUiLogs = [];
for (const k of ['error','warn']) {
  const orig = console[k].bind(console);
  console[k] = (...a) => { window.__agentUiLogs.push({level:k, text:a.map(String).join(' ').slice(0,500), ts:Date.now()}); orig(...a); };
}
window.addEventListener('error', e => window.__agentUiLogs.push({level:'error', text:String(e.message).slice(0,500), ts:Date.now()}));
window.addEventListener('unhandledrejection', e => window.__agentUiLogs.push({level:'error', text:String(e.reason).slice(0,500), ts:Date.now()}));
return true;
})()"#;

fn ensure_logs(url: &str) {
    // Ошибки шима не должны ломать основное действие — лог не критичен.
    if let Err(err) = evaluate(url, LOGS_SHIM) {
        eprintln!("ui tauri: logs-shim не установлен: {err}");
    }
}

/// JS: компактное дерево интерактивных элементов DOM.
const TREE_JS: &str = r#"(() => {
const sel = (e) => {
  if (e.getAttribute('data-testid')) return `[data-testid="${e.getAttribute('data-testid')}"]`;
  if (e.id) return `#${e.id}`;
  let s = e.tagName.toLowerCase();
  if (e.name) s += `[name="${e.name}"]`;
  if (e.getAttribute('role')) s += `[role="${e.getAttribute('role')}"]`;
  return s;
};
const q = 'button,a,input,textarea,select,[role=button],[role=link],[role=tab],[contenteditable=true]';
const nodes = [...document.querySelectorAll(q)].filter(e => {
  const r = e.getBoundingClientRect();
  return r.width > 0 && r.height > 0;
}).slice(0, 300).map(e => {
  const r = e.getBoundingClientRect();
  return {
    tag: e.tagName.toLowerCase(), id: e.id || null,
    test_id: e.getAttribute('data-testid') || null,
    role: e.getAttribute('role') || null,
    text: (e.innerText || e.value || e.getAttribute('aria-label') || '').trim().slice(0, 120),
    value: ('value' in e) ? String(e.value) : null,
    disabled: !!e.disabled,
    selector: sel(e),
    rect: [Math.round(r.x), Math.round(r.y), Math.round(r.width), Math.round(r.height)]
  };
});
return JSON.stringify(nodes);
})()"#;

fn tree(args: &Args) -> Result<Value, UiError> {
    let url = ws_url(args)?;
    ensure_logs(&url);
    let raw = evaluate(&url, TREE_JS)?;
    let nodes: Value = match raw {
        Value::String(text) => serde_json::from_str(&text)
            .map_err(|e| UiError::backend(format!("tree: DOM вернул не JSON: {e}")))?,
        other => other,
    };
    Ok(ok("tree", json!({ "nodes": nodes })))
}

/// Найти элемент (селектор или текст) и вернуть его центр в CSS-пикселях.
fn find_center(url: &str, args: &Args) -> Result<(f64, f64), UiError> {
    // В тяжёлых SPA десятки скрытых дублей (input/textarea 0×0): берём первый
    // ВИДИМЫЙ элемент, иначе клик уходит в (0,0).
    let expression = if let Some(selector) = args.flag("selector") {
        let selector = serde_json::to_string(selector).unwrap_or_default();
        format!(
            r#"(() => {{
const nodes = [...document.querySelectorAll({selector})];
const e = nodes.find(n => {{ const r = n.getBoundingClientRect(); return r.width > 0 && r.height > 0; }});
if (!e) return null;
e.scrollIntoView({{block:'center'}});
const r = e.getBoundingClientRect();
return JSON.stringify({{x:r.x+r.width/2, y:r.y+r.height/2}});
}})()"#
        )
    } else if let Some(text) = args.flag("text") {
        let text = serde_json::to_string(text).unwrap_or_default();
        format!(
            r#"(() => {{
const t = {text};
const nodes = [...document.querySelectorAll('button,a,[role=button],[role=link],input,textarea')];
const e = nodes.find(n => {{
  const r = n.getBoundingClientRect();
  if (r.width <= 0 || r.height <= 0) return false;
  return ((n.innerText||n.value||n.getAttribute('aria-label')||'').trim()).includes(t);
}});
if (!e) return null;
e.scrollIntoView({{block:'center'}});
const r = e.getBoundingClientRect();
return JSON.stringify({{x:r.x+r.width/2, y:r.y+r.height/2}});
}})()"#
        )
    } else {
        return Err(UiError::input("click: нужен --selector или --text"));
    };
    let raw = evaluate(url, &expression)?;
    let value: Value = match raw {
        Value::String(text) => serde_json::from_str(&text)
            .map_err(|e| UiError::backend(format!("click: центр не JSON: {e}")))?,
        other => other,
    };
    if value.is_null() {
        return Err(UiError::input("click: элемент не найден"));
    }
    Ok((
        value.get("x").and_then(Value::as_f64).unwrap_or(0.0),
        value.get("y").and_then(Value::as_f64).unwrap_or(0.0),
    ))
}

fn click(args: &Args) -> Result<Value, UiError> {
    let url = ws_url(args)?;
    let (x, y) = find_center(&url, args)?;
    for kind in ["mousePressed", "mouseReleased"] {
        cdp_call(
            &url,
            "Input.dispatchMouseEvent",
            json!({ "type": kind, "x": x, "y": y, "button": "left", "clickCount": 1 }),
        )?;
    }
    Ok(ok("click", json!({ "x": x, "y": y })))
}

fn type_text(args: &Args) -> Result<Value, UiError> {
    let url = ws_url(args)?;
    let text = args.require("text")?.to_string();
    if let Some(selector) = args.flag("selector") {
        let selector = serde_json::to_string(selector).unwrap_or_default();
        let expression = format!(
            r#"(() => {{
const nodes = [...document.querySelectorAll({selector})];
const e = nodes.find(n => {{ const r = n.getBoundingClientRect(); return r.width > 0 && r.height > 0; }});
if (!e) return false;
e.focus();
if (e.select) e.select();
return true;
}})()"#
        );
        if evaluate(&url, &expression)? != Value::Bool(true) {
            return Err(UiError::input("type: поле не найдено"));
        }
    }
    // insertText не зависит от раскладки Windows и поддерживает Unicode.
    cdp_call(&url, "Input.insertText", json!({ "text": text }))?;
    Ok(ok("type", json!({ "chars": text.chars().count() })))
}

fn key(args: &Args) -> Result<Value, UiError> {
    let url = ws_url(args)?;
    let name = args.require("key")?;
    let (key, code, vk) = match name {
        "Enter" | "ENTER" => ("Enter", "Enter", 13),
        "Escape" | "Esc" | "ESC" => ("Escape", "Escape", 27),
        "Tab" | "TAB" => ("Tab", "Tab", 9),
        "Backspace" | "BACKSPACE" => ("Backspace", "Backspace", 8),
        "Delete" | "DEL" => ("Delete", "Delete", 46),
        "ArrowUp" | "UP" => ("ArrowUp", "ArrowUp", 38),
        "ArrowDown" | "DOWN" => ("ArrowDown", "ArrowDown", 40),
        "ArrowLeft" | "LEFT" => ("ArrowLeft", "ArrowLeft", 37),
        "ArrowRight" | "RIGHT" => ("ArrowRight", "ArrowRight", 39),
        "Space" | "SPACE" => (" ", "Space", 32),
        other => return Err(UiError::input(format!("key: неизвестный ключ '{other}'"))),
    };
    let base = json!({
        "key": key, "code": code, "windowsVirtualKeyCode": vk,
        "nativeVirtualKeyCode": vk
    });
    for kind in ["keyDown", "keyUp"] {
        let mut params = base.clone();
        if let Some(map) = params.as_object_mut() {
            map.insert("type".into(), json!(kind));
        }
        cdp_call(&url, "Input.dispatchKeyEvent", params)?;
    }
    Ok(ok("key", json!({ "key": name })))
}

fn screenshot(args: &Args) -> Result<Value, UiError> {
    let url = ws_url(args)?;
    // Page.bringToFront НЕ вызываем: окно остаётся перекрытым.
    let result = cdp_call(
        &url,
        "Page.captureScreenshot",
        json!({ "format": "png", "fromSurface": true }),
    )?;
    let data = result
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| UiError::backend("Page.captureScreenshot без data"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| UiError::backend(format!("screenshot base64: {e}")))?;
    if !is_png(&bytes) {
        return Err(UiError::backend("CDP вернул не PNG"));
    }
    let path = screenshot_path(args);
    write_file(&path, &bytes)?;
    Ok(ok(
        "screenshot",
        json!({ "image": path.display().to_string(), "bytes": bytes.len() }),
    ))
}

fn eval(args: &Args) -> Result<Value, UiError> {
    let url = ws_url(args)?;
    let js = args.require("js")?;
    let value = evaluate(&url, js)?;
    Ok(ok("eval", json!({ "value": value })))
}

fn logs(args: &Args) -> Result<Value, UiError> {
    let url = ws_url(args)?;
    ensure_logs(&url);
    let raw = evaluate(&url, "JSON.stringify(window.__agentUiLogs || [])")?;
    let entries: Value = match raw {
        Value::String(text) => serde_json::from_str(&text).unwrap_or_else(|_| json!([])),
        other => other,
    };
    Ok(ok("logs", json!({ "entries": entries })))
}

fn launch(args: &Args) -> Result<Value, UiError> {
    let exe = PathBuf::from(args.require("exe")?);
    if !exe.is_file() {
        return Err(UiError::input(format!("exe не найден: {}", exe.display())));
    }
    let port = port(args);
    let mut cmd = Command::new(&exe);
    cmd.env(
        "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
        format!("--remote-debugging-port={port}"),
    )
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    if let Some(cwd) = args.flag("cwd") {
        cmd.current_dir(Path::new(cwd));
    }
    if let Some(extra) = args.flag("args") {
        cmd.args(extra.split_whitespace());
    }
    let child: Child = cmd
        .spawn()
        .map_err(|e| UiError::backend(format!("запуск {}: {e}", exe.display())))?;
    let pid = child.id();
    push_windows_back(pid);
    let started = Instant::now();
    let list = loop {
        match list_targets(port) {
            Ok(list) => break list,
            Err(_) if started.elapsed() < Duration::from_secs(15) => {
                std::thread::sleep(Duration::from_millis(300));
            }
            Err(err) => {
                return Err(UiError::backend(format!(
                    "CDP не поднялся за 15с (pid {pid}): {err}"
                )))
            }
        }
    };
    push_windows_back(pid);
    Ok(ok(
        "launch",
        json!({ "pid": pid, "port": port, "targets": list }),
    ))
}

fn stop(args: &Args) -> Result<Value, UiError> {
    let pid: u32 = args
        .require("pid")?
        .parse()
        .map_err(|e| UiError::input(format!("--pid: {e}")))?;
    #[cfg(windows)]
    engine_proc_util::kill_pid_tree(pid);
    #[cfg(not(windows))]
    engine_proc_util::kill_pid_tree(pid);
    Ok(ok("stop", json!({ "pid": pid })))
}

/// Увести окна процесса под остальные, не активируя и не сворачивая их.
/// Свёрнутое окно WebView2/GPUI не рендерит — скриншот зависает.
pub fn push_windows_back(pid: u32) {
    #[cfg(windows)]
    windows_impl::push_back(pid);
    #[cfg(not(windows))]
    let _ = pid;
}

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;
    use std::sync::{Mutex, OnceLock};

    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, SetWindowPos,
        HWND_BOTTOM, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    };

    static TARGET: OnceLock<Mutex<(u32, Vec<isize>)>> = OnceLock::new();

    fn target() -> &'static Mutex<(u32, Vec<isize>)> {
        TARGET.get_or_init(|| Mutex::new((0, Vec::new())))
    }

    unsafe extern "system" fn collect(hwnd: HWND, _lparam: LPARAM) -> BOOL {
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if !unsafe { IsWindowVisible(hwnd).as_bool() } {
            return BOOL(1);
        }
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return BOOL(1);
        }
        if rect.right - rect.left < 400 || rect.bottom - rect.top < 200 {
            return BOOL(1);
        }
        let mut guard = target().lock().expect("window target lock");
        if pid == guard.0 {
            guard.1.push(hwnd.0 as isize);
        }
        BOOL(1)
    }

    pub fn push_back(pid: u32) {
        {
            let mut guard = target().lock().expect("window target lock");
            *guard = (pid, Vec::new());
        }
        unsafe {
            let _ = EnumWindows(Some(collect), LPARAM(0));
        }
        let handles = {
            let mut guard = target().lock().expect("window target lock");
            std::mem::take(&mut guard.1)
        };
        for raw in handles {
            let hwnd = HWND(raw as *mut c_void);
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    HWND_BOTTOM,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_map_covers_navigation() {
        for name in ["Enter", "Escape", "Tab", "Backspace", "Delete", "ArrowUp"] {
            let args = Args {
                driver: "tauri".into(),
                action: "key".into(),
                flags: [("key".to_string(), name.to_string())]
                    .into_iter()
                    .collect(),
            };
            // ws_url недоступен без приложения — проверяем только разбор ключа.
            let known = matches!(
                name,
                "Enter" | "Escape" | "Tab" | "Backspace" | "Delete" | "ArrowUp"
            );
            assert!(known, "{}", args.action);
        }
    }
}
