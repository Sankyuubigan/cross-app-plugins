//! Транспортный слой REST API mihomo (чистый порт из ProxyHydra):
//! классификация типов прокси, разбор MATCH-группы/секрета из YAML,
//! blocking HTTP-обёртки с типизированной ошибкой. Порт/секрет передаются
//! вызывающим (в демоне — на ячейку), глобалов и AppData здесь нет.

use serde_json::{json, Value};
use std::fmt;
use std::time::Duration;

/// Ошибка запроса к локальному REST ядра. Timeout/504 отличаем от
/// Http 401/500/Transport — «в группе нет живых нод» vs «ядро сломалось».
#[derive(Debug, Clone)]
pub enum ApiError {
    Timeout(String),
    Http { status: u16, body: String },
    Transport(String),
    Parse(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Timeout(s) => write!(f, "{}", s),
            ApiError::Http { status, body } => write!(f, "HTTP {} — {}", status, body),
            ApiError::Transport(s) => write!(f, "{}", s),
            ApiError::Parse(s) => write!(f, "{}", s),
        }
    }
}

/// Группы, которые можно выбирать как «страну/авто» (по type ядра, не по именам).
pub fn is_selectable_group(t: &str) -> bool {
    matches!(t, "Selector" | "URLTest" | "Fallback" | "LoadBalance")
}

/// Встроенные политики mihomo — не физические ноды.
pub fn is_builtin_policy(t: &str) -> bool {
    matches!(t, "Direct" | "Reject" | "RejectDrop" | "Compatible" | "Pass" | "Relay")
}

/// Всё, что не является физической нодой (группа или builtin-политика).
pub fn is_non_node_type(t: &str) -> bool {
    is_selectable_group(t) || is_builtin_policy(t)
}

/// Percent-encoding одного сегмента пути (имена групп кириллические/эмодзи).
pub fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Имя группы из ПОСЛЕДНЕГО `MATCH,<группа>`. `Ok(None)` — правила нет.
pub fn match_group(text: &str) -> Result<Option<String>, String> {
    let root: serde_yaml::Mapping = serde_yaml::from_str(text)
        .map_err(|e| format!("paid.yaml не разбирается как YAML: {}", e))?;
    let Some(serde_yaml::Value::Sequence(rules)) =
        root.get(serde_yaml::Value::String("rules".into()))
    else {
        return Ok(None);
    };
    let mut found = None;
    for rule in rules {
        let Some(s) = rule.as_str() else { continue };
        if let Some(rest) = s.trim().strip_prefix("MATCH,") {
            let group = rest.trim();
            if !group.is_empty() {
                found = Some(group.to_string());
            }
        }
    }
    Ok(found)
}

/// `secret` из YAML — если профиль его требует, REST без заголовка отвечает 401.
pub fn secret_from_yaml(text: &str) -> Option<String> {
    let root: serde_yaml::Mapping = serde_yaml::from_str(text).ok()?;
    let s = root
        .get(serde_yaml::Value::String("secret".into()))?
        .as_str()?
        .trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn client(timeout: Duration) -> Result<reqwest::blocking::Client, ApiError> {
    reqwest::blocking::Client::builder()
        .timeout(timeout)
        // Локальный REST не должен уходить через системный/наш прокси.
        .no_proxy()
        .build()
        .map_err(|e| ApiError::Transport(format!("HTTP-клиент для mihomo: {}", e)))
}

fn auth(secret: Option<&str>, req: reqwest::blocking::RequestBuilder) -> reqwest::blocking::RequestBuilder {
    match secret {
        Some(s) if !s.is_empty() => req.bearer_auth(s),
        _ => req,
    }
}

/// GET к REST ядра (порт+секрет вызывающего) с типизированной ошибкой.
pub fn api_get_err(
    api_port: u16,
    secret: Option<&str>,
    path: &str,
    timeout: Duration,
) -> Result<Value, ApiError> {
    let url = format!("http://127.0.0.1:{}{}", api_port, path);
    let req = client(timeout)?.get(&url);
    let resp = auth(secret, req).send().map_err(|e| {
        if e.is_timeout() {
            ApiError::Timeout(format!("GET {}: таймаут: {}", path, e))
        } else {
            ApiError::Transport(format!("GET {}: {}", path, e))
        }
    })?;
    let status = resp.status();
    let code = status.as_u16();
    let text = resp.text().map_err(|e| {
        if e.is_timeout() {
            ApiError::Timeout(format!("GET {}: таймаут тела: {}", path, e))
        } else {
            ApiError::Transport(format!("GET {}: тело ответа: {}", path, e))
        }
    })?;
    if !status.is_success() {
        let short: String = text.chars().take(200).collect();
        if code == 408 || code == 504 {
            return Err(ApiError::Timeout(format!(
                "GET {}: HTTP {} — {}",
                path, code, short
            )));
        }
        return Err(ApiError::Http {
            status: code,
            body: short,
        });
    }
    serde_json::from_str(&text)
        .map_err(|e| ApiError::Parse(format!("GET {}: не JSON: {}", path, e)))
}

/// Строковая обёртка для мест, которым достаточно текста ошибки.
pub fn api_get(api_port: u16, secret: Option<&str>, path: &str, timeout: Duration) -> Result<Value, String> {
    api_get_err(api_port, secret, path, timeout).map_err(|e| e.to_string())
}

pub fn api_put(
    api_port: u16,
    secret: Option<&str>,
    path: &str,
    body: Value,
) -> Result<(), String> {
    let url = format!("http://127.0.0.1:{}{}", api_port, path);
    let req = client(Duration::from_secs(5))
        .map_err(|e| e.to_string())?
        .put(&url)
        .json(&body);
    let resp = auth(secret, req)
        .send()
        .map_err(|e| format!("PUT {}: {}", path, e))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().unwrap_or_default();
        let short: String = text.chars().take(200).collect();
        return Err(format!(
            "PUT {}: HTTP {} — {}",
            path,
            status.as_u16(),
            short
        ));
    }
    Ok(())
}

/// Развернуть выбор группы до (selected_entry, leaf_node) по свежему /proxies.
/// Защита от циклов — `visited` + глубина 5.
pub fn resolve_exit_in(proxies: &Value, match_group: &str) -> (String, String) {
    let selected = proxies
        .get(match_group)
        .and_then(|g| g.get("now"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if selected.is_empty() {
        return (String::new(), String::new());
    }
    let mut node = selected.clone();
    let mut visited: Vec<String> = Vec::new();
    for _ in 0..5 {
        if visited.iter().any(|x| x == &node) {
            break;
        }
        visited.push(node.clone());
        let Some(p) = proxies.get(&node) else { break };
        let typ = p.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if is_non_node_type(typ) {
            let Some(next) = p.get("now").and_then(|v| v.as_str()) else { break };
            if next.is_empty() || next == node {
                break;
            }
            node = next.to_string();
        } else {
            break;
        }
    }
    (selected, node)
}

/// JSON-политика группы: список имён `all`.
pub fn group_all<'a>(proxies: &'a Value, name: &str) -> Vec<&'a str> {
    proxies
        .get(name)
        .and_then(|g| g.get("all"))
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default()
}

/// JSON-представление ошибки для ответов API.
pub fn error_json(e: &ApiError) -> Value {
    json!({"error": e.to_string()})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_group_and_builtin_types() {
        for t in ["Selector", "URLTest", "Fallback", "LoadBalance"] {
            assert!(is_selectable_group(t), "{}", t);
            assert!(is_non_node_type(t), "{}", t);
        }
        for t in ["Direct", "Reject", "RejectDrop", "Compatible", "Pass", "Relay"] {
            assert!(!is_selectable_group(t), "{}", t);
            assert!(is_builtin_policy(t), "{}", t);
            assert!(is_non_node_type(t), "{}", t);
        }
        for t in ["Vless", "Vmess", "Trojan", "Shadowsocks", "Hysteria2", "Tuic"] {
            assert!(!is_non_node_type(t), "{}", t);
        }
    }

    #[test]
    fn enc_encodes_emoji_group_name() {
        assert_eq!(enc("🌍 VPN"), "%F0%9F%8C%8D%20VPN");
        assert_eq!(enc("A-z_0.9~"), "A-z_0.9~");
    }

    #[test]
    fn match_group_takes_last_match_and_secret_is_read() {
        let yaml = "secret: s3cr3t\nrules:\n  - DOMAIN,a.com,🌍 VPN\n  - MATCH,🌍 VPN\n";
        assert_eq!(match_group(yaml).unwrap().as_deref(), Some("🌍 VPN"));
        assert_eq!(secret_from_yaml(yaml).as_deref(), Some("s3cr3t"));
        assert!(secret_from_yaml("mixed-port: 7897\n").is_none());
        assert!(match_group("rules:\n  - DOMAIN,a.com,DIRECT\n").unwrap().is_none());
        assert!(match_group("mixed-port: 7897\n").unwrap().is_none());
        assert!(match_group("rules: [::").unwrap_err().contains("paid.yaml"));
    }

    #[test]
    fn resolve_exit_walks_groups_and_stops_on_cycle() {
        let proxies = json!({
            "MATCH": {"type": "Selector", "now": "AUTO", "all": ["AUTO", "EE ⭐️"]},
            "AUTO": {"type": "URLTest", "now": "EE ⭐️", "all": ["EE ⭐️", "node-1"]},
            "EE ⭐️": {"type": "Fallback", "now": "node-2", "all": ["node-2"]},
            "node-2": {"type": "Vless"}
        });
        assert_eq!(
            resolve_exit_in(&proxies, "MATCH"),
            ("AUTO".to_string(), "node-2".to_string())
        );
        let cyclic = json!({
            "M": {"type": "Selector", "now": "A"},
            "A": {"type": "Fallback", "now": "B", "all": ["B"]},
            "B": {"type": "Fallback", "now": "A", "all": ["A"]}
        });
        let (sel, leaf) = resolve_exit_in(&cyclic, "M");
        assert_eq!(sel, "A");
        assert_eq!(leaf, "A");
    }
}
