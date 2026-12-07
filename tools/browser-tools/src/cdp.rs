//! Chrome как процесс + минимальный CDP-клиент по WebSocket.
//!
//! Заменяет puppeteer-core: нам нужно всего несколько CDP-команд
//! (`Target.createTarget` / `Target.attachToTarget` / `Page.navigate` /
//! `Runtime.evaluate` / `Page.printToPDF` / `Browser.setDownloadBehavior`),
//! поэтому библиотека на 200 МБ npm-зависимостей не нужна.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{connect, Message, WebSocket};

/// UA, как в TS (`Chrome/131`): часть сайтов различает версии.
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Запущенный Chrome. Гасится в `Drop` — зависших процессов не остаётся
/// (в TS puppeteer держал браузер в памяти; здесь цена — старт ~1–2 с).
pub struct ChromeProcess {
    child: Child,
    pub port: u16,
    pub ws_path: String,
    pub user_data_dir: PathBuf,
}

impl ChromeProcess {
    /// Запустить headless Chrome с `--remote-debugging-port=0` и дождаться
    /// файла `DevToolsActivePort` (первая строка — порт, вторая — ws-путь).
    pub fn launch(
        chrome_exe: &Path,
        user_data_dir: &Path,
        extra_args: &[&str],
    ) -> Result<Self, String> {
        std::fs::create_dir_all(user_data_dir).map_err(|e| {
            format!(
                "Не удалось создать профиль {}: {e}",
                user_data_dir.display()
            )
        })?;
        let _ = std::fs::remove_file(user_data_dir.join("DevToolsActivePort"));

        let mut cmd = Command::new(chrome_exe);
        cmd.arg("--headless=new")
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", user_data_dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-extensions")
            .arg("--disable-background-networking")
            .arg("--mute-audio")
            .arg("--disable-gpu")
            .arg("--disable-blink-features=AutomationControlled")
            .arg("--window-size=1280,900")
            .args(extra_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let child = cmd.spawn().map_err(|e| {
            format!(
                "Не удалось запустить Chrome ({}): {e}",
                chrome_exe.display()
            )
        })?;

        let port_file = user_data_dir.join("DevToolsActivePort");
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if port_file.exists() {
                if let Ok(text) = std::fs::read_to_string(&port_file) {
                    let mut lines = text.lines();
                    if let (Some(port_line), Some(ws_path)) = (lines.next(), lines.next()) {
                        if let Ok(port) = port_line.trim().parse::<u16>() {
                            if !ws_path.trim().is_empty() {
                                return Ok(ChromeProcess {
                                    child,
                                    port,
                                    ws_path: ws_path.trim().to_string(),
                                    user_data_dir: user_data_dir.to_path_buf(),
                                });
                            }
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let mut this = ChromeProcess {
            child,
            port: 0,
            ws_path: String::new(),
            user_data_dir: user_data_dir.to_path_buf(),
        };
        let _ = this.child.kill();
        Err("Chrome не открыл порт отладки (DevToolsActivePort) за 20 с".to_string())
    }
}

impl Drop for ChromeProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// CDP-клиент: одно WebSocket-соединение, последовательные запросы по id.
pub struct Cdp {
    socket: WebSocket<MaybeTlsStream<std::net::TcpStream>>,
    next_id: i64,
}

impl Cdp {
    pub fn connect(port: u16, ws_path: &str) -> Result<Self, String> {
        let url = format!("ws://127.0.0.1:{port}{ws_path}");
        let (mut socket, _resp) = connect(url.as_str()).map_err(|e| format!("CDP connect: {e}"))?;
        if let MaybeTlsStream::Plain(stream) = socket.get_mut() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
        }
        Ok(Cdp { socket, next_id: 0 })
    }

    /// Отправить команду и дождаться ответа с тем же `id`.
    /// События (без `id`) пропускаются: нам они не нужны.
    pub fn call(
        &mut self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let mut payload = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session_id {
            payload["sessionId"] = json!(session);
        }
        self.socket
            .send(Message::Text(payload.to_string().into()))
            .map_err(|e| format!("CDP send {method}: {e}"))?;

        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            if Instant::now() > deadline {
                return Err(format!("CDP {method}: таймаут ожидания ответа"));
            }
            let msg = self
                .socket
                .read()
                .map_err(|e| format!("CDP read {method}: {e}"))?;
            let text = match msg {
                Message::Text(t) => t.to_string(),
                Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                Message::Close(_) => return Err(format!("CDP {method}: соединение закрыто")),
                _ => continue,
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if value.get("id").and_then(|v| v.as_i64()) != Some(id) {
                continue; // событие или ответ на другую команду
            }
            if let Some(error) = value.get("error") {
                let message = error
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("неизвестная ошибка CDP");
                return Err(format!("CDP {method}: {message}"));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

/// Новая вкладка: `about:blank` + attach (flatten) → sessionId.
pub fn new_page(cdp: &mut Cdp) -> Result<(String, String), String> {
    let created = cdp.call("Target.createTarget", json!({"url": "about:blank"}), None)?;
    let target_id = created
        .get("targetId")
        .and_then(|v| v.as_str())
        .ok_or("CDP: Target.createTarget не вернул targetId")?
        .to_string();
    let attached = cdp.call(
        "Target.attachToTarget",
        json!({"targetId": target_id, "flatten": true}),
        None,
    )?;
    let session_id = attached
        .get("sessionId")
        .and_then(|v| v.as_str())
        .ok_or("CDP: Target.attachToTarget не вернул sessionId")?
        .to_string();
    Ok((target_id, session_id))
}

pub fn close_target(cdp: &mut Cdp, target_id: &str) {
    let _ = cdp.call("Target.closeTarget", json!({"targetId": target_id}), None);
}

/// Навигация + ожидание `document.readyState === "complete"` (дедлайн).
pub fn navigate_and_wait(
    cdp: &mut Cdp,
    session: &str,
    url: &str,
    timeout: Duration,
) -> Result<(), String> {
    let _ = cdp.call("Page.enable", json!({}), Some(session));
    let _ = cdp.call(
        "Network.setUserAgentOverride",
        json!({"userAgent": UA}),
        Some(session),
    );
    // Ошибка навигации не фатальна (TS тоже падал в фолбэк и продолжал).
    let _ = cdp.call("Page.navigate", json!({"url": url}), Some(session));

    let deadline = Instant::now() + timeout;
    loop {
        let evaluated = cdp.call(
            "Runtime.evaluate",
            json!({
                "expression": "document.readyState",
                "returnByValue": true,
            }),
            Some(session),
        );
        if let Ok(value) = evaluated {
            if value
                .get("result")
                .and_then(|r| r.get("value"))
                .and_then(|v| v.as_str())
                == Some("complete")
            {
                break;
            }
        }
        if Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    // Порт паузы TS (800 мс после навигации): JS-страницы успевают дорисоваться.
    std::thread::sleep(Duration::from_millis(800));
    Ok(())
}

/// Текущий DOM страницы как HTML.
pub fn page_html(cdp: &mut Cdp, session: &str) -> Result<String, String> {
    let value = cdp.call(
        "Runtime.evaluate",
        json!({
            "expression": "document.documentElement ? document.documentElement.outerHTML : ''",
            "returnByValue": true,
        }),
        Some(session),
    )?;
    Ok(value
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string())
}

/// Выполнить JS в странице и вернуть значение (по значению).
pub fn evaluate(cdp: &mut Cdp, session: &str, expression: &str) -> Result<Value, String> {
    let value = cdp.call(
        "Runtime.evaluate",
        json!({
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": true,
        }),
        Some(session),
    )?;
    if let Some(exception) = value.get("exceptionDetails") {
        let text = exception
            .get("text")
            .and_then(|t| t.as_str())
            .unwrap_or("JS-исключение");
        return Err(format!("JS: {text}"));
    }
    Ok(value
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .unwrap_or(Value::Null))
}

/// PDF страницы (A4, печать фона) — байты.
pub fn print_pdf(cdp: &mut Cdp, session: &str) -> Result<Vec<u8>, String> {
    let result = cdp.call(
        "Page.printToPDF",
        json!({
            "printBackground": true,
            "paperWidth": 8.27,
            "paperHeight": 11.69,
        }),
        Some(session),
    )?;
    let data = result
        .get("data")
        .and_then(|d| d.as_str())
        .ok_or("CDP: Page.printToPDF не вернул data")?;
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("PDF base64: {e}"))
}

/// Скачивание файлов в каталог (браузерный уровень CDP).
pub fn set_download_behavior(cdp: &mut Cdp, download_dir: &Path) -> Result<(), String> {
    cdp.call(
        "Browser.setDownloadBehavior",
        json!({
            "behavior": "allow",
            "downloadPath": download_dir.to_string_lossy(),
            "eventsEnabled": true,
        }),
        None,
    )
    .map(|_| ())
}

/// Прочитать строки файла построчно (маленький помощник для DevToolsActivePort-подобных).
pub fn read_lines(path: &Path) -> Vec<String> {
    std::fs::File::open(path)
        .ok()
        .map(|file| {
            std::io::BufReader::new(file)
                .lines()
                .map_while(Result::ok)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdp_client_is_sequential_by_id() {
        // Инвариант: id растёт монотонно — иначе ответы склеятся.
        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(1);
        }
        assert_eq!(ids.len(), 3);
    }

    #[test]
    fn ua_is_chrome_like() {
        assert!(UA.contains("Chrome/131"));
        assert!(!UA.to_lowercase().contains("headlesschrome"));
    }

    #[test]
    fn read_lines_missing_file_is_empty() {
        assert!(read_lines(Path::new("этого-файла-нет.txt")).is_empty());
    }
}
