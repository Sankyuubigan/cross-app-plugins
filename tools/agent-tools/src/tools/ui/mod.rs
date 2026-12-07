//! `ui` — фоновое тестирование GUI без системного ввода.
//!
//! Один CLI-контракт на четыре стека:
//!   agent-tools ui <android|tauri|godot|gpui> <action> [--flag value ...]
//!
//! Правило Zero-Hijack: драйверы НИКОГДА не двигают курсор, не нажимают
//! системные клавиши, не перехватывают фокус и не снимают рабочий стол.
//! Android — ADB/UiAutomator, Tauri — CDP внутрь WebView2, GPUI — локальный
//! test-bridge приложения, Godot — headless/offscreen. Скриншоты пишутся в
//! `temp/ui_shots/<driver>_<ts>.png` и готовы для `agent-tools vision`.
//!
//! Вывод — JSON в stdout; ошибки — понятный stderr и ненулевой exit:
//! 2 — ввод, 3 — бэкенд/таймаут, 4 — внутренняя ошибка.

pub mod android;
pub mod godot;
pub mod gpui;
pub mod tauri_cdp;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::exit::Exit;

/// Ошибка драйвера: код возврата + человеческое объяснение.
#[derive(Debug, Clone)]
pub struct UiError {
    pub exit: Exit,
    pub message: String,
}

impl UiError {
    pub fn input(message: impl Into<String>) -> Self {
        Self {
            exit: Exit::Input,
            message: message.into(),
        }
    }
    pub fn backend(message: impl Into<String>) -> Self {
        Self {
            exit: Exit::Network,
            message: message.into(),
        }
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            exit: Exit::Internal,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for UiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Разобранный вызов: драйвер, действие, флаги.
#[derive(Debug, Clone)]
pub struct Args {
    pub driver: String,
    pub action: String,
    pub flags: BTreeMap<String, String>,
}

impl Args {
    pub fn flag(&self, name: &str) -> Option<&str> {
        self.flags.get(name).map(String::as_str)
    }
    pub fn require(&self, name: &str) -> Result<&str, UiError> {
        self.flag(name)
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| UiError::input(format!("нужен --{name}")))
    }
}

/// Точка входа `agent-tools ui ...` (argv — полный, с именем бинаря).
pub fn run(argv: Vec<String>) -> Exit {
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Exit::Ok;
    }
    let parsed = match parse(&argv) {
        Ok(a) => a,
        Err(err) => return fail(err),
    };
    let result = match parsed.driver.as_str() {
        "android" => android::dispatch(&parsed),
        "tauri" => tauri_cdp::dispatch(&parsed),
        "godot" => godot::dispatch(&parsed),
        "gpui" => gpui::dispatch(&parsed),
        other => Err(UiError::input(format!(
            "неизвестный драйвер '{other}': нужен android|tauri|godot|gpui"
        ))),
    };
    match result {
        Ok(value) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
            Exit::Ok
        }
        Err(err) => fail(err),
    }
}

fn fail(err: UiError) -> Exit {
    eprintln!("ui: {err}");
    err.exit
}

fn parse(argv: &[String]) -> Result<Args, UiError> {
    let driver = argv
        .get(2)
        .filter(|s| !s.starts_with('-'))
        .ok_or_else(|| UiError::input("нужен драйвер: android|tauri|godot|gpui"))?;
    let action = argv
        .get(3)
        .filter(|s| !s.starts_with('-'))
        .ok_or_else(|| UiError::input("нужно действие"))?;
    let mut flags = BTreeMap::new();
    let mut i = 4;
    while i < argv.len() {
        let token = &argv[i];
        if !token.starts_with("--") {
            return Err(UiError::input(format!(
                "лишний аргумент '{token}' (флаги — только --name value)"
            )));
        }
        let (name, inline) = match token[2..].split_once('=') {
            Some((n, v)) => (n.to_string(), Some(v.to_string())),
            None => (token[2..].to_string(), None),
        };
        let value = match inline {
            Some(v) => v,
            None => {
                i += 1;
                argv.get(i)
                    .cloned()
                    .ok_or_else(|| UiError::input(format!("--{name}: нет значения")))?
            }
        };
        flags.insert(name, value);
        i += 1;
    }
    Ok(Args {
        driver: driver.clone(),
        action: action.clone(),
        flags,
    })
}

fn print_help() {
    println!(
        "agent-tools ui — фоновое GUI-тестирование (Zero-Hijack)\n\n\
         USAGE: agent-tools ui <driver> <action> [--flag value ...]\n\n\
         android: targets | tree | click | swipe | type | key | screenshot | logs\n\
           --serial --id --text --desc --x --y --x2 --y2 --ms --key --out --lines\n\
         tauri:   launch | targets | tree | click | type | key | screenshot | eval | logs | stop\n\
           --exe --port --cwd --args --target-id --selector --text --key --js --out --pid\n\
         godot:   check (--script обязателен) | script | screenshot\n\
           --path --scene --script --frames --out\n\
         gpui:    launch | tree | action | screenshot | stop\n\
           --exe --port --cwd --args --payload --name --text --selector --out --pid\n\n\
         Скриншоты по умолчанию: temp/ui_shots/<driver>_<ts>.png"
    );
}

/// Каталог для скриншотов: `temp/ui_shots` от текущего каталога.
pub fn shots_dir() -> PathBuf {
    PathBuf::from("temp").join("ui_shots")
}

pub fn unix_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Куда сохранить скриншот: `--out` или `temp/ui_shots/<driver>_<ts>.png`.
pub fn screenshot_path(args: &Args) -> PathBuf {
    if let Some(out) = args.flag("out").filter(|v| !v.trim().is_empty()) {
        return PathBuf::from(out);
    }
    shots_dir().join(format!("{}_{}.png", args.driver, unix_ts()))
}

/// Записать файл, создав родительские каталоги.
pub fn write_file(path: &Path, bytes: &[u8]) -> Result<(), UiError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| UiError::internal(format!("создать {}: {e}", parent.display())))?;
    }
    std::fs::write(path, bytes)
        .map_err(|e| UiError::internal(format!("записать {}: {e}", path.display())))
}

/// PNG-сигнатура: проверяем, что бэкенд отдал картинку, а не текст ошибки.
pub fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, b'P', b'N', b'G'])
}

/// Строковое поле JSON-ответа с понятной ошибкой.
pub fn json_str<'a>(value: &'a Value, key: &str) -> Result<&'a str, UiError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| UiError::backend(format!("в ответе нет строки '{key}'")))
}

/// Собрать JSON-ответ единого вида.
pub fn ok(action: &str, extra: Value) -> Value {
    let mut obj = json!({ "ok": true, "action": action });
    if let (Some(map), Some(extra)) = (obj.as_object_mut(), extra.as_object()) {
        for (k, v) in extra {
            map.insert(k.clone(), v.clone());
        }
    }
    obj
}

/// Достать значение из `--payload` (JSON) или вернуть пустой объект.
pub fn payload(args: &Args) -> Result<Value, UiError> {
    match args.flag("payload") {
        Some(text) => serde_json::from_str(text)
            .map_err(|e| UiError::input(format!("--payload не JSON: {e}"))),
        None => Ok(Value::Object(Default::default())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_requires_driver_and_action() {
        assert!(parse(&argv(&["agent-tools", "ui"])).is_err());
        assert!(parse(&argv(&["agent-tools", "ui", "android"])).is_err());
    }

    #[test]
    fn parse_reads_flags_and_inline_values() {
        let a = parse(&argv(&[
            "agent-tools",
            "ui",
            "android",
            "click",
            "--text",
            "Войти",
            "--serial=127.0.0.1:16384",
        ]))
        .unwrap();
        assert_eq!(a.driver, "android");
        assert_eq!(a.action, "click");
        assert_eq!(a.flag("text"), Some("Войти"));
        assert_eq!(a.flag("serial"), Some("127.0.0.1:16384"));
    }

    #[test]
    fn parse_rejects_loose_positional() {
        assert!(parse(&argv(&["agent-tools", "ui", "godot", "check", "extra"])).is_err());
    }

    #[test]
    fn default_screenshot_path_is_png_under_temp() {
        let a = parse(&argv(&["agent-tools", "ui", "gpui", "screenshot"])).unwrap();
        let path = screenshot_path(&a);
        assert!(path.to_string_lossy().contains("ui_shots"));
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("png"));
    }
}
