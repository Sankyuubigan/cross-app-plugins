//! Драйвер `gpui`: локальный test-bridge внутри процесса приложения.
//!
//! Приложение с фичей `test-bridge` поднимает HTTP на `GPUI_TEST_PORT` и не
//! активирует окно (`GPUI_NO_ACTIVATE=1`): драйвер читает состояние, шлёт
//! действия и снимает ТОЛЬКО свой HWND через `PrintWindow`, не трогая рабочий
//! стол. Скриншот приходит BMP — конвертируем в PNG для `vision`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{is_png, ok, screenshot_path, write_file, Args, UiError};

const DEFAULT_PORT: u16 = 9737;

pub fn dispatch(args: &Args) -> Result<Value, UiError> {
    match args.action.as_str() {
        "launch" => launch(args),
        "tree" => tree(args),
        "action" => action(args),
        "screenshot" => screenshot(args),
        "stop" => stop(args),
        other => Err(UiError::input(format!(
            "gpui: неизвестное действие '{other}' (launch|tree|action|screenshot|stop)"
        ))),
    }
}

fn port(args: &Args) -> u16 {
    args.flag("port")
        .and_then(|v| v.parse().ok())
        .or_else(|| {
            std::env::var("GPUI_TEST_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(DEFAULT_PORT)
}

fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("reqwest client")
}

fn state(port: u16) -> Result<Value, UiError> {
    let url = format!("http://127.0.0.1:{port}/test/state");
    let response = client()
        .get(&url)
        .send()
        .map_err(|e| UiError::backend(format!("test-bridge {url}: {e}")))?;
    response
        .json()
        .map_err(|e| UiError::backend(format!("test-bridge {url}: не JSON: {e}")))
}

fn tree(args: &Args) -> Result<Value, UiError> {
    let state = state(port(args))?;
    Ok(ok("tree", json!({ "state": state })))
}

/// Технические флаги драйвера — не аргументы действия.
const INFRA_FLAGS: &[&str] = &[
    "exe", "port", "cwd", "args", "out", "pid", "name", "payload", "timeout",
];

fn action(args: &Args) -> Result<Value, UiError> {
    let name = args.require("name")?.to_string();
    let mut payload: serde_json::Map<String, Value> = match args.flag("payload") {
        Some(text) => serde_json::from_str(text)
            .map_err(|e| UiError::input(format!("--payload не JSON: {e}")))?,
        None => serde_json::Map::new(),
    };
    for (key, value) in &args.flags {
        if INFRA_FLAGS.contains(&key.as_str()) {
            continue;
        }
        payload.insert(key.clone(), json!(value));
    }
    let body = json!({ "name": name, "args": payload });
    let url = format!("http://127.0.0.1:{}/test/action", port(args));
    let response = client()
        .post(&url)
        .json(&body)
        .send()
        .map_err(|e| UiError::backend(format!("test-bridge {url}: {e}")))?;
    let status = response.status();
    let value: Value = response
        .json()
        .map_err(|e| UiError::backend(format!("test-bridge {url}: не JSON ({status}): {e}")))?;
    if !status.is_success() {
        return Err(UiError::backend(format!(
            "test-bridge {url}: HTTP {status}: {value}"
        )));
    }
    Ok(ok("action", json!({ "result": value })))
}

fn screenshot(args: &Args) -> Result<Value, UiError> {
    let port = port(args);
    let url = format!("http://127.0.0.1:{port}/test/screenshot");
    let response = client()
        .get(&url)
        .send()
        .map_err(|e| UiError::backend(format!("test-bridge {url}: {e}")))?;
    if !response.status().is_success() {
        return Err(UiError::backend(format!(
            "test-bridge {url}: HTTP {}",
            response.status()
        )));
    }
    let bytes = response
        .bytes()
        .map_err(|e| UiError::backend(format!("test-bridge {url}: тело: {e}")))?;
    let path = screenshot_path(args);
    let (bytes, format) = if is_png(&bytes) {
        (bytes.to_vec(), "png")
    } else if is_bmp(&bytes) {
        let image = image::load_from_memory(&bytes)
            .map_err(|e| UiError::backend(format!("BMP от test-bridge: {e}")))?;
        write_png(&path, &image)?;
        let size = std::fs::metadata(&path)
            .map(|m| m.len() as usize)
            .unwrap_or(0);
        return Ok(ok(
            "screenshot",
            json!({ "image": path.display().to_string(), "bytes": size, "source": "bmp" }),
        ));
    } else {
        return Err(UiError::backend(
            "test-bridge вернул не PNG и не BMP (скриншот не снят)",
        ));
    };
    write_file(&path, &bytes)?;
    Ok(ok(
        "screenshot",
        json!({ "image": path.display().to_string(), "bytes": bytes.len(), "source": format }),
    ))
}

fn is_bmp(bytes: &[u8]) -> bool {
    bytes.starts_with(b"BM")
}

fn write_png(path: &Path, image: &image::DynamicImage) -> Result<(), UiError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| UiError::internal(format!("создать {}: {e}", parent.display())))?;
    }
    image
        .save_with_format(path, image::ImageFormat::Png)
        .map_err(|e| UiError::internal(format!("записать {}: {e}", path.display())))
}

fn launch(args: &Args) -> Result<Value, UiError> {
    let exe = PathBuf::from(args.require("exe")?);
    if !exe.is_file() {
        return Err(UiError::input(format!("exe не найден: {}", exe.display())));
    }
    let port = port(args);
    let mut cmd = Command::new(&exe);
    cmd.env("GPUI_TEST_PORT", port.to_string())
        .env("GPUI_NO_ACTIVATE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(cwd) = args.flag("cwd") {
        cmd.current_dir(cwd);
    }
    if let Some(extra) = args.flag("args") {
        cmd.args(extra.split_whitespace());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW (консоль, не окно приложения)
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| UiError::backend(format!("запуск {}: {e}", exe.display())))?;
    let pid = child.id();
    let started = Instant::now();
    let state = loop {
        match state(port) {
            Ok(value) => break value,
            Err(err) if started.elapsed() < Duration::from_secs(15) => {
                let _ = err;
                std::thread::sleep(Duration::from_millis(300));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(UiError::backend(format!(
                    "test-bridge не поднялся за 15с (pid {pid}, порт {port}): {err}"
                )));
            }
        }
    };
    super::tauri_cdp::push_windows_back(pid);
    Ok(ok(
        "launch",
        json!({ "pid": pid, "port": port, "state": state }),
    ))
}

fn stop(args: &Args) -> Result<Value, UiError> {
    let pid: u32 = args
        .require("pid")?
        .parse()
        .map_err(|e| UiError::input(format!("--pid: {e}")))?;
    engine_proc_util::kill_pid_tree(pid);
    Ok(ok("stop", json!({ "pid": pid })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bmp_signature_is_detected() {
        assert!(is_bmp(b"BM\x00\x00"));
        assert!(!is_bmp(b"\x89PNG"));
        assert!(!is_bmp(b""));
    }

    #[test]
    fn infra_flags_are_not_action_args() {
        let mut flags = std::collections::BTreeMap::new();
        flags.insert("port".to_string(), "9737".to_string());
        flags.insert("tab".to_string(), "Check".to_string());
        let args = Args {
            driver: "gpui".into(),
            action: "action".into(),
            flags,
        };
        assert_eq!(args.flag("tab"), Some("Check"));
        assert!(INFRA_FLAGS.contains(&"port"));
    }
}
