//! Warpscout (AWG): чистые аргументы запуска, разбор скан-конфига и хвост
//! лога. Реальные процессы спавнит daemon (runtime-копия, таймауты).

use std::path::Path;
use std::time::Duration;

pub const WARPS_EXE: &str = "warpscout.exe";
pub const REGISTER_TIMEOUT: Duration = Duration::from_secs(120);
pub const SCAN_TIMEOUT: Duration = Duration::from_secs(300);
pub const SAVED_ENDPOINTS_LIMIT: usize = 30;
pub const LOG_TAIL: usize = 4000;

/// Аргументы прямой регистрации: `register -a <account_file>`.
pub fn register_args(account_file: &str) -> Vec<String> {
    vec![
        "register".into(),
        "-a".into(),
        account_file.into(),
    ]
}

/// Аргументы резервной регистрации через socks aether:
/// `-x` ОТКЛЮЧАЕТ встроенный WARP-туннель fallback warpscout.
pub fn register_via_proxy_args(account_file: &str, socks: &str) -> Vec<String> {
    let mut a = register_args(account_file);
    a.push("-x".into());
    a.push(socks.into());
    a
}

/// Аргументы скана эндпоинтов (двухфазный: find-junk + проверка живости).
pub fn scan_args(out_conf: &str) -> Vec<String> {
    vec![
        "scan".into(),
        "-a".into(),
        "-conf".into(),
        out_conf.into(),
        "-conf-type".into(),
        "mihomo".into(),
    ]
}

/// Хвост лога для честной ошибки (последние LOG_TAIL байт).
pub fn log_tail(path: &Path) -> String {
    match std::fs::read(path) {
        Ok(bytes) => {
            let start = bytes.len().saturating_sub(LOG_TAIL);
            String::from_utf8_lossy(&bytes[start..]).to_string()
        }
        Err(_) => String::from("(лог пуст)"),
    }
}

/// `server:`/`port:` пары из mihomo-конфига warpscout (последовательное
/// сопоставление: server открывает кандидата, ближайший port закрывает).
pub fn extract_endpoints_from_conf(text: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let mut pending_server: Option<String> = None;
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("server:") {
            let v = rest.trim().trim_matches('"').to_string();
            if !v.is_empty() {
                pending_server = Some(v);
            }
            continue;
        }
        if let Some(rest) = t.strip_prefix("port:") {
            let v = rest.trim().trim_matches('"').to_string();
            if let Some(s) = pending_server.take() {
                if v.parse::<u16>().is_ok() && !out.contains(&format!("{}:{}", s, v)) {
                    out.push(format!("{}:{}", s, v));
                }
            }
        }
    }
    Ok(out)
}

/// Ограничить список сохранённых эндпоинтов лимитом.
pub fn cap_endpoints(eps: Vec<String>) -> Vec<String> {
    eps.into_iter().take(SAVED_ENDPOINTS_LIMIT).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_contract() {
        assert_eq!(register_args("a.json"), vec!["register", "-a", "a.json"]);
        assert_eq!(
            register_via_proxy_args("a.json", "socks5://127.0.0.1:10819"),
            vec!["register", "-a", "a.json", "-x", "socks5://127.0.0.1:10819"]
        );
        assert_eq!(
            scan_args("out.yaml"),
            vec!["scan", "-a", "-conf", "out.yaml", "-conf-type", "mihomo"]
        );
    }

    #[test]
    fn extracts_server_port_pairs_and_dedupes() {
        let text = "\
proxies:
  - name: a
    server: 203.0.113.10
    port: 2408
  - name: b
    server: \"198.51.100.7\"
    port: \"500\"
  - name: dup
    server: 203.0.113.10
    port: 2408
  - name: badport
    server: 203.0.113.11
    port: nope
";
        let eps = extract_endpoints_from_conf(text).unwrap();
        assert_eq!(eps, vec!["203.0.113.10:2408", "198.51.100.7:500"]);
    }

    #[test]
    fn cap_respects_saved_limit() {
        let eps: Vec<String> = (0..40).map(|i| format!("h{}:1", i)).collect();
        assert_eq!(cap_endpoints(eps).len(), SAVED_ENDPOINTS_LIMIT);
    }

    #[test]
    fn log_tail_missing_file_is_honest() {
        assert_eq!(log_tail(Path::new("__no_such_log__")), "(лог пуст)");
    }
}
