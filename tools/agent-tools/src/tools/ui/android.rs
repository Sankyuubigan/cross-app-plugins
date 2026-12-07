//! Драйвер `android`: всё через ADB, окно эмулятора можно перекрыть.
//!
//! `targets` — устройства, `tree` — компактные интерактивные узлы UiAutomator,
//! `click/swipe/type/key` — команды внутрь Android, `screenshot` — `screencap`,
//! `logs` — `logcat`. Windows-мышь, клавиатура и фокус не участвуют.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};

use super::{is_png, ok, screenshot_path, write_file, Args, UiError};

const DEFAULT_SERIAL: &str = "127.0.0.1:16384";

pub fn dispatch(args: &Args) -> Result<Value, UiError> {
    let adb = find_adb()?;
    match args.action.as_str() {
        "targets" => targets(&adb),
        "tree" => tree(&adb, args),
        "click" => click(&adb, args),
        "swipe" => swipe(&adb, args),
        "type" => type_text(&adb, args),
        "key" => key(&adb, args),
        "screenshot" => screenshot(&adb, args),
        "logs" => logs(&adb, args),
        other => Err(UiError::input(format!(
            "android: неизвестное действие '{other}'"
        ))),
    }
}

/// Найти adb: env → ANDROID_HOME/SDK → PATH → типовые пути MuMuPlayer 12.
fn find_adb() -> Result<PathBuf, UiError> {
    if let Some(path) = std::env::var_os("AGENT_ADB_EXE") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(UiError::input(format!(
            "AGENT_ADB_EXE указывает на несуществующий файл: {}",
            path.display()
        )));
    }
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(root) = std::env::var_os(var) {
            let path = PathBuf::from(root).join("platform-tools").join("adb.exe");
            if path.is_file() {
                return Ok(path);
            }
        }
    }
    if probe("adb") {
        return Ok(PathBuf::from("adb"));
    }
    let candidates = [
        r"C:\Program Files\Netease\MuMuPlayer-12.0\shell\adb.exe",
        r"D:\Program Files\Netease\MuMuPlayer-12.0\shell\adb.exe",
        r"C:\Program Files\Netease\MuMuPlayer-12.0\nx_main\adb.exe",
    ];
    for candidate in candidates {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Ok(path);
        }
    }
    Err(UiError::input(
        "adb не найден: задай AGENT_ADB_EXE, ANDROID_HOME/platform-tools или добавь adb в PATH",
    ))
}

fn probe(program: &str) -> bool {
    let mut cmd = Command::new(program);
    cmd.arg("version");
    no_window(&mut cmd);
    cmd.output().map(|o| o.status.success()).unwrap_or(false)
}

/// Запустить adb, вернуть stdout как строку (stderr — в ошибку при ненулевом коде).
fn adb_run(adb: &PathBuf, serial: Option<&str>, tail: &[&str]) -> Result<String, UiError> {
    let mut cmd = Command::new(adb);
    if let Some(serial) = serial {
        cmd.args(["-s", serial]);
    }
    cmd.args(tail);
    no_window(&mut cmd);
    let output = cmd
        .output()
        .map_err(|e| UiError::backend(format!("запуск adb: {e}")))?;
    if !output.status.success() {
        return Err(UiError::backend(format!(
            "adb {}: exit {:?}\n{}",
            tail.join(" "),
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

fn devices(adb: &PathBuf) -> Result<Vec<String>, UiError> {
    let text = adb_run(adb, None, &["devices"])?;
    let list: Vec<String> = text
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let serial = parts.next()?;
            let state = parts.next()?;
            (state == "device").then(|| serial.to_string())
        })
        .collect();
    Ok(list)
}

/// Серийник: `--serial` → единственное устройство → авто-connect MuMu.
fn serial(adb: &PathBuf, args: &Args) -> Result<String, UiError> {
    if let Some(s) = args.flag("serial").filter(|v| !v.trim().is_empty()) {
        return Ok(s.to_string());
    }
    let list = devices(adb)?;
    if list.len() == 1 {
        return Ok(list[0].clone());
    }
    if list.is_empty() {
        // MuMuPlayer 12 по умолчанию слушает 16384; connect идемпотентен.
        let _ = adb_run(adb, None, &["connect", DEFAULT_SERIAL]);
        let list = devices(adb)?;
        if list.len() == 1 {
            return Ok(list[0].clone());
        }
    }
    let hint = if list.is_empty() {
        "нет устройств (запусти эмулятор или укажи --serial)".to_string()
    } else {
        format!("несколько устройств ({}), укажи --serial", list.join(", "))
    };
    Err(UiError::input(format!("adb: {hint}")))
}

fn targets(adb: &PathBuf) -> Result<Value, UiError> {
    let text = adb_run(adb, None, &["devices", "-l"])?;
    let list: Vec<String> = text
        .lines()
        .skip(1)
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_string())
        .collect();
    Ok(ok(
        "targets",
        json!({ "targets": list, "adb": adb.display().to_string() }),
    ))
}

fn tree(adb: &PathBuf, args: &Args) -> Result<Value, UiError> {
    let serial = serial(adb, args)?;
    let xml = dump_ui(adb, &serial)?;
    let nodes = parse_nodes(&xml);
    let interactive: Vec<Value> = nodes
        .into_iter()
        .filter(is_interactive)
        .map(|n| {
            Value::Object(
                n.attrs
                    .into_iter()
                    .map(|(k, v)| (k, Value::String(v)))
                    .collect(),
            )
        })
        .collect();
    Ok(ok(
        "tree",
        json!({ "serial": serial, "nodes": interactive }),
    ))
}

fn dump_ui(adb: &PathBuf, serial: &str) -> Result<String, UiError> {
    // Основной путь: dump в /dev/tty (без файла на устройстве).
    if let Ok(text) = adb_run(
        adb,
        Some(serial),
        &["exec-out", "uiautomator", "dump", "/dev/tty"],
    ) {
        if text.contains("<hierarchy") {
            return Ok(text);
        }
    }
    // Fallback для прошивок, которые не умеют /dev/tty.
    adb_run(
        adb,
        Some(serial),
        &["shell", "uiautomator", "dump", "/sdcard/ui.xml"],
    )?;
    adb_run(adb, Some(serial), &["exec-out", "cat", "/sdcard/ui.xml"])
}

fn click(adb: &PathBuf, args: &Args) -> Result<Value, UiError> {
    let serial = serial(adb, args)?;
    let (x, y) = if let (Some(x), Some(y)) = (int_flag(args, "x"), int_flag(args, "y")) {
        (x, y)
    } else {
        let xml = dump_ui(adb, &serial)?;
        let nodes = parse_nodes(&xml);
        let node = nodes
            .iter()
            .find(|n| matches_node(n, args))
            .ok_or_else(|| UiError::input("click: узел не найден (--id/--text/--desc)"))?;
        node_center(node).ok_or_else(|| UiError::internal("click: у узла нет bounds"))?
    };
    adb_run(
        adb,
        Some(&serial),
        &["shell", "input", "tap", &x.to_string(), &y.to_string()],
    )?;
    Ok(ok("click", json!({ "serial": serial, "x": x, "y": y })))
}

fn swipe(adb: &PathBuf, args: &Args) -> Result<Value, UiError> {
    let serial = serial(adb, args)?;
    let x1 = int_flag(args, "x1")
        .or_else(|| int_flag(args, "x"))
        .unwrap_or(0);
    let y1 = int_flag(args, "y1")
        .or_else(|| int_flag(args, "y"))
        .unwrap_or(0);
    let x2 = int_flag(args, "x2").ok_or_else(|| UiError::input("swipe: нужен --x2"))?;
    let y2 = int_flag(args, "y2").ok_or_else(|| UiError::input("swipe: нужен --y2"))?;
    let ms = args
        .flag("ms")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(300);
    adb_run(
        adb,
        Some(&serial),
        &[
            "shell",
            "input",
            "swipe",
            &x1.to_string(),
            &y1.to_string(),
            &x2.to_string(),
            &y2.to_string(),
            &ms.to_string(),
        ],
    )?;
    Ok(ok(
        "swipe",
        json!({ "serial": serial, "from": [x1, y1], "to": [x2, y2], "ms": ms }),
    ))
}

fn type_text(adb: &PathBuf, args: &Args) -> Result<Value, UiError> {
    let serial = serial(adb, args)?;
    let text = args.require("text")?.to_string();
    if text.is_ascii() {
        let escaped = text.replace(' ', "%s");
        adb_run(adb, Some(&serial), &["shell", "input", "text", &escaped])?;
        return Ok(ok(
            "type",
            json!({ "serial": serial, "mode": "input_text" }),
        ));
    }
    // Кириллица/Unicode: раскладку Windows НЕ переключаем — шлём broadcast
    // установленной ADBKeyboard. Нет её — честная ошибка с подсказкой.
    let imes = adb_run(adb, Some(&serial), &["shell", "ime", "list", "-s"])?;
    if !imes.to_lowercase().contains("adbkeyboard") {
        return Err(UiError::input(
            "type: для Unicode нужен ADBKeyboard (com.android.adbkeyboard); установи APK на эмулятор. Раскладка Windows не переключается.",
        ));
    }
    let out = adb_run(
        adb,
        Some(&serial),
        &[
            "shell",
            "am",
            "broadcast",
            "-a",
            "ADB_INPUT_TEXT",
            "--es",
            "msg",
            &text,
        ],
    )?;
    Ok(ok(
        "type",
        json!({ "serial": serial, "mode": "adbkeyboard", "output": out.trim() }),
    ))
}

fn key(adb: &PathBuf, args: &Args) -> Result<Value, UiError> {
    let serial = serial(adb, args)?;
    let name = args.require("key")?.to_ascii_uppercase();
    let code = match name.as_str() {
        "BACK" => "4",
        "HOME" => "3",
        "ENTER" => "66",
        "TAB" => "61",
        "DEL" | "DELETE" => "67",
        "MENU" => "82",
        "ESCAPE" | "ESC" => "111",
        "SPACE" => "62",
        "UP" => "19",
        "DOWN" => "20",
        "LEFT" => "21",
        "RIGHT" => "22",
        other => {
            return Err(UiError::input(format!(
                "key: неизвестный ключ '{other}' (BACK|HOME|ENTER|TAB|DEL|MENU|ESC|SPACE|UP|DOWN|LEFT|RIGHT)"
            )))
        }
    };
    adb_run(adb, Some(&serial), &["shell", "input", "keyevent", code])?;
    Ok(ok("key", json!({ "serial": serial, "key": name })))
}

fn screenshot(adb: &PathBuf, args: &Args) -> Result<Value, UiError> {
    let serial = serial(adb, args)?;
    let mut cmd = Command::new(adb);
    cmd.args(["-s", &serial, "exec-out", "screencap", "-p"]);
    no_window(&mut cmd);
    let output = cmd
        .output()
        .map_err(|e| UiError::backend(format!("adb screencap: {e}")))?;
    if !output.status.success() {
        return Err(UiError::backend(format!(
            "adb screencap: exit {:?}",
            output.status.code()
        )));
    }
    if !is_png(&output.stdout) {
        return Err(UiError::backend(
            "screencap вернул не PNG (устройство ответило текстом?)",
        ));
    }
    let path = screenshot_path(args);
    write_file(&path, &output.stdout)?;
    Ok(ok(
        "screenshot",
        json!({ "serial": serial, "image": path.display().to_string(), "bytes": output.stdout.len() }),
    ))
}

fn logs(adb: &PathBuf, args: &Args) -> Result<Value, UiError> {
    let serial = serial(adb, args)?;
    let lines = args.flag("lines").unwrap_or("100");
    let text = adb_run(adb, Some(&serial), &["logcat", "-d", "-t", lines])?;
    Ok(ok("logs", json!({ "serial": serial, "lines": text })))
}

fn int_flag(args: &Args, name: &str) -> Option<i32> {
    args.flag(name).and_then(|v| v.parse::<i32>().ok())
}

/// Узел UiAutomator: атрибуты + bounds в пикселях.
#[derive(Debug, Clone, Default)]
struct Node {
    attrs: BTreeMap<String, String>,
}

impl Node {
    fn get(&self, key: &str) -> &str {
        self.attrs.get(key).map(String::as_str).unwrap_or("")
    }
}

fn parse_nodes(xml: &str) -> Vec<Node> {
    let mut nodes = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<node") {
        rest = &rest[start + 5..];
        let Some(end) = tag_end(rest) else { break };
        let tag = &rest[..end];
        nodes.push(Node {
            attrs: parse_attrs(tag),
        });
        rest = &rest[end + 1..];
    }
    nodes
}

/// Конец тега `>` вне кавычек.
fn tag_end(text: &str) -> Option<usize> {
    let mut quote = false;
    for (i, ch) in text.char_indices() {
        match ch {
            '"' => quote = !quote,
            '>' if !quote => return Some(i),
            _ => {}
        }
    }
    None
}

fn parse_attrs(tag: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let bytes = tag.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] as char).is_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && !(bytes[i] as char).is_whitespace()
        {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        let name = &tag[name_start..i];
        i += 1;
        while i < bytes.len() && (bytes[i] as char).is_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            continue;
        }
        i += 1;
        let value_start = i;
        while i < bytes.len() && bytes[i] != b'"' {
            i += 1;
        }
        let value = unescape(&tag[value_start..i]);
        out.insert(name.to_string(), value);
        i += 1;
    }
    out
}

fn unescape(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn is_interactive(node: &Node) -> bool {
    node.get("clickable") == "true"
        || node.get("long-clickable") == "true"
        || node.get("checkable") == "true"
        || !node.get("text").is_empty()
        || !node.get("content-desc").is_empty()
        || node.get("class").contains("EditText")
}

fn matches_node(node: &Node, args: &Args) -> bool {
    let hit = |key: &str, field: &str| {
        args.flag(key)
            .map(|v| node.get(field).contains(v))
            .unwrap_or(false)
    };
    (args.flag("id").is_some() && hit("id", "resource-id"))
        || (args.flag("text").is_some() && hit("text", "text"))
        || (args.flag("desc").is_some() && hit("desc", "content-desc"))
}

fn node_center(node: &Node) -> Option<(i32, i32)> {
    let bounds = node.get("bounds");
    let inner = bounds.strip_prefix('[')?.strip_suffix(']')?;
    let mut parts = inner.split("][");
    let left_top = parts.next()?;
    let right_bottom = parts.next()?;
    let mut lt = left_top.split(',');
    let x1: i32 = lt.next()?.trim().parse().ok()?;
    let y1: i32 = lt.next()?.trim().parse().ok()?;
    let mut rb = right_bottom.split(',');
    let x2: i32 = rb.next()?.trim().parse().ok()?;
    let y2: i32 = rb.next()?.trim().parse().ok()?;
    Some(((x1 + x2) / 2, (y1 + y2) / 2))
}

/// Таймаут ADB-команд, чтобы зависший эмулятор не держал агента.
#[allow(dead_code)]
const ADB_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_uiautomator_xml_into_interactive_nodes() {
        let xml = r#"<?xml version='1.0'?><hierarchy rotation="0">
            <node index="0" text="" resource-id="android:id/root" class="android.widget.FrameLayout" clickable="false" bounds="[0,0][1080,1920]">
              <node index="1" text="Войти" resource-id="com.app:id/login" class="android.widget.Button" clickable="true" bounds="[100,200][500,300]" content-desc="" />
            </node></hierarchy>"#;
        let nodes = parse_nodes(xml);
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[1].get("text"), "Войти");
        assert_eq!(node_center(&nodes[1]), Some((300, 250)));
        let interactive: Vec<_> = nodes.into_iter().filter(is_interactive).collect();
        assert_eq!(interactive.len(), 1);
        assert_eq!(interactive[0].get("resource-id"), "com.app:id/login");
    }

    #[test]
    fn attr_parser_handles_quotes_and_entities() {
        let attrs = parse_attrs(r#" text="a &amp; b" content-desc="x&quot;y" clickable="true""#);
        assert_eq!(attrs.get("text").unwrap(), "a & b");
        assert_eq!(attrs.get("content-desc").unwrap(), "x\"y");
    }
}
