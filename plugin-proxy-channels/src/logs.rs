//! Единый кольцевой буфер логов фасада + маскирование секретов.
//!
//! Буфер живёт в памяти процесса (`VecDeque` под мьютексом) и наполняется:
//!  - установленным глобальным `log::Log` (Rust-логи фасада и его зависимостей);
//!  - явными `push(...)` из кодовых путей команд (старт/стоп/импорт/VPN).
//!
//! Маскирование выполняется **на входе** (`push`): в буфере секретов нет
//! вообще, поэтому `logs_tail` не может их отдать даже при будущих правках
//! форматирования. Kotlin-логи (`android.util.Log`) в буфер не попадают:
//! для этого нужен JNI-хук на стороне android-модуля (вне путей этой задачи).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

/// Ёмкость кольца. Старые записи вытесняются.
pub const RING_CAPACITY: usize = 500;
/// Сколько по умолчанию отдаёт `logs_tail` и предел одного сообщения.
pub const DEFAULT_LIMIT: usize = 200;
const MAX_MESSAGE_CHARS: usize = 2000;

#[derive(Clone, Debug, Serialize)]
pub struct LogLine {
    pub ts_ms: u64,
    pub level: String,
    pub target: String,
    pub message: String,
}

fn ring() -> &'static Mutex<VecDeque<LogLine>> {
    static RING: OnceLock<Mutex<VecDeque<LogLine>>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(VecDeque::with_capacity(RING_CAPACITY)))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn truncate(text: &str) -> String {
    if text.chars().count() <= MAX_MESSAGE_CHARS {
        return text.to_string();
    }
    let cut: String = text.chars().take(MAX_MESSAGE_CHARS).collect();
    format!("{}… (обрезано)", cut)
}

/// Положить строку в кольцо. Секреты маскируются до записи.
pub fn push(level: &str, target: &str, message: &str) {
    let line = LogLine {
        ts_ms: now_ms(),
        level: level.to_string(),
        target: target.to_string(),
        message: truncate(&mask_secrets(message)),
    };
    let mut buf = match ring().lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            // Мьютекс отравлен паникой в другом потоке — кольцо всё ещё годно,
            // но факт надо оставить в системном логе.
            log::error!("кольцевой буфер логов отравлен: {}", poisoned);
            poisoned.into_inner()
        }
    };
    while buf.len() >= RING_CAPACITY {
        buf.pop_front();
    }
    buf.push_back(line);
}

/// Последние `limit` строк (по возрастанию времени). `limit == 0` → `DEFAULT_LIMIT`.
pub fn tail(limit: usize) -> Vec<LogLine> {
    let want = if limit == 0 {
        DEFAULT_LIMIT
    } else {
        limit.min(RING_CAPACITY)
    };
    let buf = match ring().lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            log::error!("кольцевой буфер логов отравлен: {}", poisoned);
            poisoned.into_inner()
        }
    };
    let skip = buf.len().saturating_sub(want);
    buf.iter().skip(skip).cloned().collect()
}

/// Очистить кольцо. Возвращает число удалённых строк.
pub fn clear() -> usize {
    let mut buf = match ring().lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            log::error!("кольцевой буфер логов отравлен: {}", poisoned);
            poisoned.into_inner()
        }
    };
    let n = buf.len();
    buf.clear();
    n
}

// ============================ log::Log ============================

struct RingLogger;

impl log::Log for RingLogger {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        let message = format!("{}", record.args());
        push(record.level().as_str(), record.target(), &message);
        // Дублируем в stderr, чтобы ничего не терялось там, где его видно
        // (консоль Windows-демона/логкат Android).
        eprintln!(
            "[{}] {}: {}",
            record.level(),
            record.target(),
            mask_secrets(&message)
        );
    }

    fn flush(&self) {}
}

static LOGGER: RingLogger = RingLogger;
static LOGGER_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Установить глобальный логгер фасада (best-effort).
///
/// `log` допускает только один логгер на процесс: если хост уже установил
/// свой, мы не отбираем его молча — факт фиксируется в кольце, а `push(...)`
/// из кодовых путей продолжает работать.
pub fn install_logger() {
    if LOGGER_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    match log::set_logger(&LOGGER) {
        Ok(()) => {
            if log::max_level() == log::LevelFilter::Off {
                log::set_max_level(log::LevelFilter::Info);
            }
            push(
                "INFO",
                "proxy-channels",
                "логгер фасада установлен: кольцевой буфер активен",
            );
        }
        Err(e) => push(
            "WARN",
            "proxy-channels",
            &format!(
                "глобальный логгер уже установлен хостом ({}); Rust-логи других крейтов в кольцо не попадут",
                e
            ),
        ),
    }
}

// ============================ Маскирование ============================

const SECRET_KEY_PARTS: &[&str] = &[
    "token",
    "tokens",
    "password",
    "passwd",
    "pass",
    "pwd",
    "secret",
    "secrets",
    "apikey",
    "key",
    "auth",
    "authorization",
    "uuid",
    "cookie",
    "cookies",
    "session",
    "credential",
    "credentials",
    "sub",
    "subscription",
    "sid",
    "signature",
    "sig",
    "hash",
    "bearer",
];

/// Замаскировать секреты в строке: query-строки URL, userinfo URL, значения
/// секретных ключей (`token=`, `"password":`), заголовки `Bearer`/`Basic`,
/// `happ://`-полезную нагрузку и длинные base64-блобы.
pub fn mask_secrets(text: &str) -> String {
    let urls = mask_urls(text);
    let auths = mask_auth_schemes(&urls);
    let kv = mask_key_values(&auths);
    mask_long_blobs(&kv)
}

fn is_scheme_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.'
}

fn is_url_delim(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'<' | b'>' | b')' | b']' | b'}' | b',' | b';' | b'|'
    )
}

fn mask_urls(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(rel) = text[search..].find("://") {
        let sep = search + rel;
        let mut start = sep;
        while start > cursor && is_scheme_char(bytes[start - 1]) {
            start -= 1;
        }
        if start == sep {
            // «://» без схемы — не URL, просто копируем дальше.
            search = sep + 3;
            continue;
        }
        let mut end = sep + 3;
        while end < text.len() && !is_url_delim(bytes[end]) {
            end += 1;
        }
        out.push_str(&text[cursor..start]);
        out.push_str(&mask_single_url(&text[start..end]));
        cursor = end;
        search = end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn mask_single_url(url: &str) -> String {
    let Some(pos) = url.find("://") else {
        return url.to_string();
    };
    let scheme = &url[..pos];
    let rest = &url[pos + 3..];
    if scheme.eq_ignore_ascii_case("happ") {
        // happ:// несёт крипто-полезную нагрузку целиком.
        return format!("{}://***", scheme);
    }

    let auth_end = rest
        .find(|c| c == '/' || c == '?' || c == '#')
        .unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let tail = &rest[auth_end..];

    let host = match authority.rfind('@') {
        Some(at) => format!("***@{}", &authority[at + 1..]),
        None => authority.to_string(),
    };

    let qpos = tail.find(|c| c == '?' || c == '#');
    let (path, has_query) = match qpos {
        Some(p) => (&tail[..p], true),
        None => (tail, false),
    };

    let mut out = format!("{}://{}", scheme, host);
    for (idx, seg) in path.split('/').enumerate() {
        if idx > 0 {
            out.push('/');
        }
        if is_token_segment(seg) {
            out.push_str("***");
        } else {
            out.push_str(seg);
        }
    }
    if has_query {
        out.push_str("?<masked>");
    }
    out
}

/// Сегмент пути, похожий на секрет: длинный, из алфавита токенов и с цифрой
/// или заглавными (UUID подписки, base64url-идентификатор).
fn is_token_segment(seg: &str) -> bool {
    if seg.len() < 16 {
        return false;
    }
    let token_chars = seg
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'=' | b'%'));
    if !token_chars {
        return false;
    }
    if seg.len() >= 32 {
        return true;
    }
    seg.bytes().any(|b| b.is_ascii_digit()) || seg.bytes().any(|b| b.is_ascii_uppercase())
}

fn mask_auth_schemes(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    loop {
        let mut found: Option<(usize, usize)> = None;
        for kw in ["bearer ", "basic "] {
            let Some(rel) = lower[search..].find(kw) else {
                continue;
            };
            let pos = search + rel;
            let boundary_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
            if !boundary_ok {
                continue;
            }
            match found {
                Some((best, _)) if best <= pos => {}
                _ => found = Some((pos, kw.len())),
            }
        }
        let Some((pos, kw_len)) = found else { break };
        let mut val_start = pos + kw_len;
        while val_start < text.len() && bytes[val_start] == b' ' {
            val_start += 1;
        }
        let mut val_end = val_start;
        while val_end < text.len() && !is_value_delim(bytes[val_end]) {
            val_end += 1;
        }
        if val_end > val_start {
            out.push_str(&text[cursor..val_start]);
            out.push_str("***");
            cursor = val_end;
        }
        search = val_end.max(pos + kw_len);
    }
    out.push_str(&text[cursor..]);
    out
}

fn mask_key_values(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i < text.len() {
        let ch = bytes[i];
        let is_sep = ch == b'='
            || (ch == b':'
                && !(i + 2 < bytes.len() && bytes[i + 1] == b'/' && bytes[i + 2] == b'/'));
        if !is_sep {
            i += 1;
            continue;
        }
        // ключ слева от разделителя
        let mut k_end = i;
        while k_end > cursor && bytes[k_end - 1] == b' ' {
            k_end -= 1;
        }
        // Ключ в JSON/кавычках: `"token":"..."` — кавычка стоит вплотную к разделителю.
        if k_end > cursor && (bytes[k_end - 1] == b'"' || bytes[k_end - 1] == b'\'') {
            k_end -= 1;
        }
        let mut k_start = k_end;
        while k_start > cursor && is_key_byte(bytes[k_start - 1]) {
            k_start -= 1;
        }
        let key = text[k_start..k_end].trim_matches('"').trim_matches('\'');
        if !key.is_empty() && is_secret_key(key) {
            let mut val_start = i + 1;
            while val_start < text.len() && bytes[val_start] == b' ' {
                val_start += 1;
            }
            let mut val_end = val_start;
            let quote = if val_start < text.len()
                && (bytes[val_start] == b'"' || bytes[val_start] == b'\'')
            {
                Some(bytes[val_start])
            } else {
                None
            };
            match quote {
                Some(q) => {
                    val_start += 1;
                    val_end = val_start;
                    while val_end < text.len() && bytes[val_end] != q && bytes[val_end] != b'\n' {
                        val_end += 1;
                    }
                }
                None => {
                    while val_end < text.len() && !is_value_delim(bytes[val_end]) {
                        val_end += 1;
                    }
                }
            }
            if val_end > val_start {
                out.push_str(&text[cursor..val_start]);
                out.push_str("***");
                cursor = val_end;
                i = val_end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[cursor..]);
    out
}

fn is_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn is_value_delim(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\n' | b'\r' | b',' | b';' | b')' | b']' | b'}' | b'&' | b'|' | b'"' | b'\''
            | b'<' | b'>'
    )
}

fn is_secret_key(key: &str) -> bool {
    let lowered = key.to_ascii_lowercase();
    let mut normalized = String::with_capacity(lowered.len());
    for ch in lowered.chars() {
        // camelCase («apiKey») → api_key
        if ch.is_ascii_uppercase() {
            normalized.push('_');
        }
        normalized.push(ch.to_ascii_lowercase());
    }
    normalized
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .any(|part| SECRET_KEY_PARTS.contains(&part))
}

fn is_b64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')
}

fn mask_long_blobs(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        if is_b64_byte(bytes[i]) {
            let start = i;
            while i < text.len() && is_b64_byte(bytes[i]) {
                i += 1;
            }
            let token = &text[start..i];
            if token.len() >= 40 {
                out.push_str("***");
            } else {
                out.push_str(token);
            }
        } else {
            let len = utf8_len(bytes[i]);
            let end = (i + len).min(text.len());
            out.push_str(&text[i..end]);
            i = end;
        }
    }
    out
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first < 0xE0 {
        2
    } else if first < 0xF0 {
        3
    } else {
        4
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Кольцо — глобальный static, поэтому тесты, которые его чистят и
    /// наполняют, обязаны идти по очереди (иначе флак при параллельном запуске).
    static RING_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_ring() -> std::sync::MutexGuard<'static, ()> {
        match RING_TEST_LOCK.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    #[test]
    fn masks_query_string_and_userinfo() {
        let src = "fetch https://sub.example.com/api/v1/sub?token=abc123&flag=1 done";
        let got = mask_secrets(src);
        assert!(got.contains("https://sub.example.com/api/v1/sub?<masked>"), "{}", got);
        assert!(!got.contains("abc123"), "{}", got);
        assert!(got.ends_with(" done"), "{}", got);

        let vless = "node vless://11111111-2222-3333-4444-555555555555@host.example:443?security=reality&pbk=Q9x8b7c6d5e4f3a2b1 done";
        let got = mask_secrets(vless);
        assert!(got.contains("vless://***@host.example:443?<masked>"), "{}", got);
        assert!(!got.contains("11111111"), "{}", got);
        assert!(!got.contains("Q9x8b7c6d5e4f3a2b1"), "{}", got);
    }

    #[test]
    fn masks_happ_payload_completely() {
        let got = mask_secrets("open happ://crypt5/AbCdEfGh1234567890IjKlMnOpQrStUvWxYz");
        assert_eq!(got, "open happ://***");
    }

    #[test]
    fn masks_password_in_key_value_pairs() {
        let got = mask_secrets("login password=hunter2 socks user=klim pass=topsecret");
        assert!(got.contains("password=***"), "{}", got);
        assert!(got.contains("pass=***"), "{}", got);
        assert!(!got.contains("hunter2"), "{}", got);
        assert!(!got.contains("topsecret"), "{}", got);
        assert!(got.contains("user=klim"), "{}", got);
    }

    #[test]
    fn masks_json_secrets_and_keeps_plain_fields() {
        let got = mask_secrets(r#"{"token":"abc123","port":8080,"name":"paid"}"#);
        assert!(got.contains(r#""token":"***""#), "{}", got);
        assert!(!got.contains("abc123"), "{}", got);
        assert!(got.contains(r#""port":8080"#), "{}", got);
        assert!(got.contains(r#""name":"paid""#), "{}", got);
    }

    #[test]
    fn masks_bearer_and_basic_headers() {
        let got = mask_secrets("Authorization: Bearer eyJhbGciOiJIUzI1NiJ9body payload");
        assert!(!got.contains("eyJhbGciOiJIUzI1NiJ9body"), "{}", got);
        assert!(got.contains("***"), "{}", got);

        let got2 = mask_secrets("proxy basic dXNlcjpwYXNz");
        assert!(!got2.contains("dXNlcjpwYXNz"), "{}", got2);
    }

    #[test]
    fn masks_long_base64_blob() {
        let blob = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKiss";
        let got = mask_secrets(&format!("sub payload {}", blob));
        assert_eq!(got, "sub payload ***");
    }

    #[test]
    fn masks_token_like_url_path_and_keeps_short_path() {
        let got = mask_secrets("GET https://panel.example.com/sub/AbCdEf1234567890Xy/status");
        assert!(got.contains("https://panel.example.com/sub/***/status"), "{}", got);
        assert!(!got.contains("AbCdEf1234567890Xy"), "{}", got);

        let plain = "GET https://api.example.com/v1/status";
        assert_eq!(mask_secrets(plain), plain);
    }

    #[test]
    fn keeps_ordinary_log_text_untouched() {
        let src = "канал paid запущен на порту 7901, профиль применён";
        assert_eq!(mask_secrets(src), src);
    }

    #[test]
    fn ring_buffer_masks_on_push_and_respects_limit() {
        let _guard = lock_ring();
        clear();
        push("INFO", "test", "token=supersecret загружен");
        let lines = tail(10);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].message.contains("token=***"), "{}", lines[0].message);
        assert!(!lines[0].message.contains("supersecret"));
        clear();
    }

    #[test]
    fn ring_buffer_evicts_old_lines() {
        let _guard = lock_ring();
        clear();
        for i in 0..(RING_CAPACITY + 7) {
            push("INFO", "test", &format!("строка {}", i));
        }
        let lines = tail(RING_CAPACITY);
        assert_eq!(lines.len(), RING_CAPACITY);
        assert_eq!(lines[0].message, "строка 7");
        assert_eq!(
            lines[RING_CAPACITY - 1].message,
            format!("строка {}", RING_CAPACITY + 6)
        );
        assert_eq!(clear(), RING_CAPACITY);
        assert!(tail(10).is_empty());
    }
}
