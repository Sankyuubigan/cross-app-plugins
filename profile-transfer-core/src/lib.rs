//! T1 (PRP Android-gateway): L1-ядро переноса профиля ПК↔Android.
//!
//! Крейт НЕ знает ни про Tauri, ни про King Orch, ни про LLM. Умеет только:
//! 1. зашифровать/расшифровать профиль паролем (файловый экспорт, Argon2id);
//! 2. одноразово выдать профиль по LAN через временный HTTP-сервер;
//! 3. прочитать QR-ссылку и забрать профиль, перебирая LAN IP по 1 секунде.
//!
//! В QR НИКОГДА нет ключей провайдеров — только адреса, порт, nonce и
//! одноразовый ключ сессии K (03-ответ специалиста, способ №2).

use argon2::Argon2;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chacha20poly1305::{aead::Aead, ChaCha20Poly1305, KeyInit, Nonce};
use rand::RngCore;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const MAGIC: &[u8; 8] = b"KOPT001\0";
/// Таймаут на один LAN IP при переборе из QR (03-ответ: 1 сек).
pub const IP_TIMEOUT: Duration = Duration::from_secs(1);
/// TTL выдачи по умолчанию (03-ответ: 2 минуты).
pub const DEFAULT_TTL_SEC: u64 = 120;
/// Схема QR-ссылки King Orch (поведение по умолчанию, обратная совместимость).
pub const KINGORCH_SCHEME: &str = "kingorch";
/// Нейтральная схема для ProxyHydra: не привязана к бренду King Orch.
pub const NEUTRAL_SCHEME: &str = "localpair";
/// Синоним [`NEUTRAL_SCHEME`] для вызывающего кода ProxyHydra.
pub const PROXY_HYDRA_SCHEME: &str = NEUTRAL_SCHEME;

#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("неверный формат зашифрованного профиля")]
    BadFormat,
    #[error("не удалось расшифровать профиль (неверный пароль или повреждённые данные)")]
    Decrypt,
    #[error("крипто-ошибка: {0}")]
    Crypto(String),
    #[error("ошибка QR: {0}")]
    Qr(String),
    #[error("ошибка сети: {0}")]
    Network(String),
    #[error("сервер выдачи вернул HTTP {0}")]
    HttpStatus(u16),
    #[error("профиль по этой ссылке уже выдан или срок жизни истёк")]
    Gone,
    #[error("неверная QR-ссылка: {0}")]
    BadUri(String),
    #[error("недопустимая схема URI «{0}»: нужна непустая строка только из [a-z0-9]")]
    BadScheme(String),
    #[error("не удалось запустить сервер: {0}")]
    Setup(String),
}

/// Выход `start_lan_handoff`: всё нужное для показа QR и отмены.
///
/// Рантайм сервера живёт ВНУТРИ сессии: `Drop` (или вызов [`PairingSession::cancel`])
/// гасит сервер. `cancel_handle` — явная отмена без ожидания TTL.
pub struct PairingSession {
    /// Ссылка `<scheme>://pair?...` для QR (без ключей провайдеров).
    pub qr_uri: String,
    /// PIN для визуального подтверждения на втором устройстве (не секрет).
    pub pin: String,
    /// Отмена выдачи: гасит сервер и делает QR мёртвым.
    pub cancel_handle: Option<tokio::sync::oneshot::Sender<()>>,
    /// Адрес, на котором реально поднят сервер (после bind на порт 0).
    pub bound_addr: SocketAddr,
    /// Владелец серверной задачи. Не `mem::forget`: Drop останавливает рантайм.
    runtime: Option<tokio::runtime::Runtime>,
}

impl PairingSession {
    /// Погасить выдачу немедленно (QR становится мёртвым).
    pub fn cancel(mut self) {
        if let Some(tx) = self.cancel_handle.take() {
            let _ = tx.send(());
        }
        shutdown_runtime(self.runtime.take());
    }
}

impl Drop for PairingSession {
    fn drop(&mut self) {
        if let Some(tx) = self.cancel_handle.take() {
            let _ = tx.send(());
        }
        shutdown_runtime(self.runtime.take());
    }
}

/// Погасить рантайм сервера безопасно из ЛЮБОГО контекста.
///
/// `Runtime::drop` внутри async-контекста паникует: tokio не может дождаться
/// завершения воркеров, не заблокировав поток, а блокировать его в async
/// запрещено («Cannot drop a runtime in a context where blocking is not
/// allowed», `tokio/src/runtime/blocking/shutdown.rs`). Сессия выдаётся из
/// async-команды Tauri и гасится там же (повторный экспорт), поэтому дроп
/// обязан быть контекст-независимым:
/// - внутри рантайма (в т.ч. поток `spawn_blocking`) — `shutdown_background`
///   (единственный безопасный вариант: задачи снимаются, сокет закрывается);
/// - вне рантайма — обычный дроп, он честно дожидается воркеров.
///
/// Ошибка здесь была бы тихой и опасной: паника в async-команде оставляет
/// IPC-вызов без ответа (UI висит), хотя сервер уже поднят.
fn shutdown_runtime(runtime: Option<tokio::runtime::Runtime>) {
    let Some(runtime) = runtime else { return };
    if tokio::runtime::Handle::try_current().is_ok() {
        runtime.shutdown_background();
    } else {
        drop(runtime);
    }
}

fn derive_key(password: &str, salt: &[u8]) -> Result<[u8; 32], TransferError> {
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|e| TransferError::Crypto(format!("Argon2id: {}", e)))?;
    Ok(key)
}

/// Шифрование профиля паролем: Argon2id → 32 байта → ChaCha20Poly1305.
/// Формат: `MAGIC | salt(16) | nonce(12) | ciphertext+tag`.
pub fn export_encrypted(data: &[u8], password: &str) -> Result<Vec<u8>, TransferError> {
    let mut salt = [0u8; SALT_LEN];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    let mut rng = rand::rng();
    rng.fill_bytes(&mut salt);
    rng.fill_bytes(&mut nonce_bytes);
    let key = derive_key(password, &salt)?;
    let cipher =
        ChaCha20Poly1305::new_from_slice(&key).map_err(|e| TransferError::Crypto(e.to_string()))?;
    let ciphertext = cipher
        .encrypt(&Nonce::from(nonce_bytes), data)
        .map_err(|e| TransferError::Crypto(e.to_string()))?;
    let mut out = Vec::with_capacity(MAGIC.len() + SALT_LEN + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Расшифровка. Любая порча/неверный пароль — Err, никогда не plaintext.
pub fn import_encrypted(bytes: &[u8], password: &str) -> Result<Vec<u8>, TransferError> {
    let head = MAGIC.len() + SALT_LEN + NONCE_LEN;
    if bytes.len() < head + 16 || &bytes[..MAGIC.len()] != MAGIC {
        return Err(TransferError::BadFormat);
    }
    let salt = &bytes[MAGIC.len()..MAGIC.len() + SALT_LEN];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    nonce_bytes.copy_from_slice(&bytes[MAGIC.len() + SALT_LEN..head]);
    let key = derive_key(password, salt)?;
    let cipher =
        ChaCha20Poly1305::new_from_slice(&key).map_err(|e| TransferError::Crypto(e.to_string()))?;
    cipher
        .decrypt(&Nonce::from(nonce_bytes), &bytes[head..])
        .map_err(|_| TransferError::Decrypt)
}

/// Шифрование для LAN-выдачи одноразовым ключом K из QR (без пароля).
/// Формат: `MAGIC | nonce(12) | ciphertext+tag`, ключ = K (32 случайных байта).
fn seal_with_key(data: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, TransferError> {
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let cipher =
        ChaCha20Poly1305::new_from_slice(key).map_err(|e| TransferError::Crypto(e.to_string()))?;
    let ct = cipher
        .encrypt(&Nonce::from(nonce_bytes), data)
        .map_err(|e| TransferError::Crypto(e.to_string()))?;
    let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + ct.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ct);
    Ok(out)
}

fn open_with_key(bytes: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, TransferError> {
    let head = MAGIC.len() + NONCE_LEN;
    if bytes.len() < head + 16 || &bytes[..MAGIC.len()] != MAGIC {
        return Err(TransferError::BadFormat);
    }
    let mut nonce_bytes = [0u8; NONCE_LEN];
    nonce_bytes.copy_from_slice(&bytes[MAGIC.len()..head]);
    let cipher =
        ChaCha20Poly1305::new_from_slice(key).map_err(|e| TransferError::Crypto(e.to_string()))?;
    cipher
        .decrypt(&Nonce::from(nonce_bytes), &bytes[head..])
        .map_err(|_| TransferError::Decrypt)
}

/// Локальные IPv4 для QR: приоритет 192.168.*, затем 10.* (03-ответ).
///
/// std-only: основной адрес берётся UDP-трюком (connect без отправки пакетов —
/// ядро выбирает интерфейс маршрута), дополнительные — резолвом hostname.
pub fn lan_ips() -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = Vec::new();
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                ips.push(addr.ip());
            }
        }
    }
    for name in hostname_candidates(
        std::env::var("HOSTNAME").ok(),
        std::env::var("COMPUTERNAME").ok(),
    ) {
        if let Ok(addrs) = (name.as_str(), 0u16).to_socket_addrs() {
            ips.extend(addrs.map(|a| a.ip()));
        }
    }
    ips.retain(|ip| ip.is_ipv4() && !ip.is_unspecified() && !ip.is_loopback());
    ips.sort_by_key(|ip| {
        let s = ip.to_string();
        if s.starts_with("192.168.") {
            0
        } else if s.starts_with("10.") {
            1
        } else {
            2
        }
    });
    ips.dedup();
    ips
}

/// Кандидаты в имя хоста для резолва LAN-адресов: `HOSTNAME` (Unix), затем
/// `COMPUTERNAME` (Windows). На Windows `HOSTNAME` обычно не задан, поэтому
/// без второго кандидата имя хоста не резолвилось и оставался только
/// UDP-трюк. Пустые значения игнорируются; если нет ни одной переменной —
/// прежнее поведение (`localhost`).
fn hostname_candidates(hostname: Option<String>, computername: Option<String>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for raw in [hostname, computername].into_iter().flatten() {
        let name = raw.trim().to_string();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        names.push("localhost".to_string());
    }
    names
}

/// Проверка схемы URI: непустая, только `[a-z0-9]`.
///
/// Схема попадает и в сборку QR-ссылки, и в префикс разбора, поэтому
/// проверяется в одном месте — до сборки/разбора. `://`, пробелы, верхний
/// регистр и любые разделители отклоняются конструктивно.
fn validate_scheme(scheme: &str) -> Result<(), TransferError> {
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return Err(TransferError::BadScheme(scheme.to_string()));
    }
    Ok(())
}

fn urlenc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn urldec(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn build_runtime() -> Result<tokio::runtime::Runtime, TransferError> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("profile-handoff")
        .enable_all()
        .build()
        .map_err(|e| TransferError::Setup(format!("tokio runtime: {}", e)))
}

/// Поднять временный axum-сервер на `0.0.0.0:0`, вернуть QR-ссылку со схемой
/// `kingorch` (обратная совместимость King Orch).
/// Сервер отдаёт данные РОВНО один раз (atomic swap), затем гаснет по TTL/отмене.
pub fn start_lan_handoff(data: Vec<u8>, ttl_sec: u64) -> Result<PairingSession, TransferError> {
    start_lan_handoff_with_scheme(data, ttl_sec, KINGORCH_SCHEME)
}

/// То же, но схема QR-ссылки задаётся вызывающим (`kingorch`, `localpair`, …).
/// Схема валидируется ДО подъёма сервера: невалидная ссылка не родится.
pub fn start_lan_handoff_with_scheme(
    data: Vec<u8>,
    ttl_sec: u64,
    scheme: &str,
) -> Result<PairingSession, TransferError> {
    validate_scheme(scheme)?;
    use axum::extract::Path;
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::Router;

    let runtime = build_runtime()?;

    let mut id_bytes = [0u8; NONCE_LEN];
    let mut key_bytes = [0u8; 32];
    let mut rng = rand::rng();
    rng.fill_bytes(&mut id_bytes);
    rng.fill_bytes(&mut key_bytes);
    let nonce_id = URL_SAFE_NO_PAD.encode(id_bytes);
    let key_b64 = URL_SAFE_NO_PAD.encode(key_bytes);
    let sealed = Arc::new(seal_with_key(&data, &key_bytes)?);

    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<SocketAddr, String>>();

    let server_id = nonce_id.clone();
    runtime.spawn(async move {
        let issued = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let app = Router::new().route(
            "/pair/:nonce",
            get({
                let issued = issued.clone();
                let sealed = sealed.clone();
                move |Path(path): Path<String>| {
                    let issued = issued.clone();
                    let sealed = sealed.clone();
                    let nonce_id = server_id.clone();
                    async move {
                        if path != nonce_id
                            || issued.swap(true, std::sync::atomic::Ordering::SeqCst)
                        {
                            return (StatusCode::NOT_FOUND, Vec::new());
                        }
                        (StatusCode::OK, sealed.as_ref().clone())
                    }
                }
            }),
        );
        let listener = match tokio::net::TcpListener::bind("0.0.0.0:0").await {
            Ok(l) => l,
            Err(e) => {
                let _ = ready_tx.send(Err(e.to_string()));
                return;
            }
        };
        let addr = match listener.local_addr() {
            Ok(a) => a,
            Err(e) => {
                let _ = ready_tx.send(Err(e.to_string()));
                return;
            }
        };
        let _ = ready_tx.send(Ok(addr));
        let shutdown = async move {
            tokio::select! {
                _ = cancel_rx => {},
                _ = tokio::time::sleep(Duration::from_secs(ttl_sec)) => {},
            }
        };
        if let Err(e) = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await
        {
            log::warn!("profile-transfer: сервер выдачи завершился с ошибкой: {e}");
        }
    });

    let bound_addr = ready_rx
        .recv_timeout(Duration::from_secs(3))
        .map_err(|e| TransferError::Setup(format!("сервер не стартовал: {}", e)))?
        .map_err(TransferError::Setup)?;

    let pin: String = id_bytes[..4]
        .iter()
        .map(|b| (b'0' + (b % 10)) as char)
        .collect();
    let ips = lan_ips();
    let qr_uri = build_pair_uri(scheme, &ips, bound_addr.port(), &nonce_id, &key_b64)?;
    Ok(PairingSession {
        qr_uri,
        pin,
        cancel_handle: Some(cancel_tx),
        bound_addr,
        runtime: Some(runtime),
    })
}

fn build_pair_uri(
    scheme: &str,
    ips: &[IpAddr],
    port: u16,
    id: &str,
    key_b64: &str,
) -> Result<String, TransferError> {
    validate_scheme(scheme)?;
    let ip_list = ips
        .iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    Ok(format!(
        "{}://pair?ips={}&port={}&id={}&k={}",
        scheme,
        urlenc(&ip_list),
        port,
        urlenc(id),
        urlenc(key_b64),
    ))
}

/// Разобранная QR-ссылка: кандидаты адресов, порт, nonce и одноразовый ключ.
#[derive(Debug, Clone)]
pub struct PairUri {
    pub ips: Vec<IpAddr>,
    pub port: u16,
    pub id: String,
    pub key: [u8; 32],
}

/// Разбор QR-ссылки со схемой `kingorch` (обратная совместимость).
/// Ключей провайдеров здесь быть не может по формату.
pub fn parse_pair_uri(uri: &str) -> Result<PairUri, TransferError> {
    parse_pair_uri_with_scheme(uri, KINGORCH_SCHEME)
}

/// Разбор QR-ссылки с ожидаемой схемой. Ссылка с чужой схемой отклоняется:
/// `kingorch://…` не примется при `expected_scheme = "localpair"` и наоборот.
pub fn parse_pair_uri_with_scheme(
    uri: &str,
    expected_scheme: &str,
) -> Result<PairUri, TransferError> {
    validate_scheme(expected_scheme)?;
    let prefix = format!("{}://pair?", expected_scheme);
    let rest = uri
        .strip_prefix(&prefix)
        .ok_or_else(|| TransferError::BadUri(format!("нет схемы {}://pair", expected_scheme)))?;
    let mut ips = Vec::new();
    let mut port = None;
    let mut id = None;
    let mut key = None;
    for part in rest.split('&') {
        let mut kv = part.splitn(2, '=');
        let k = kv.next().unwrap_or("");
        let v = kv.next().unwrap_or("");
        match k {
            "ips" => {
                for raw in urldec(v).split(',') {
                    if let Ok(ip) = raw.trim().parse::<IpAddr>() {
                        ips.push(ip);
                    }
                }
            }
            "port" => port = urldec(v).parse::<u16>().ok(),
            "id" => id = Some(urldec(v)),
            "k" => key = URL_SAFE_NO_PAD.decode(urldec(v)).ok(),
            _ => {}
        }
    }
    let port = port.ok_or_else(|| TransferError::BadUri("нет port".into()))?;
    let id = id
        .filter(|s| !s.is_empty())
        .ok_or_else(|| TransferError::BadUri("нет id".into()))?;
    let key_vec = key.ok_or_else(|| TransferError::BadUri("нет k".into()))?;
    if ips.is_empty() {
        return Err(TransferError::BadUri("нет ips".into()));
    }
    let key: [u8; 32] = key_vec
        .try_into()
        .map_err(|_| TransferError::BadUri("k не 32 байта".into()))?;
    Ok(PairUri { ips, port, id, key })
}

/// Забрать профиль по QR: каждый IP с таймаутом 1с, затем расшифровать K.
///
/// Работает из любого контекста (в т.ч. из async-команды Tauri): рантайм
/// создаётся в отдельном потоке, а не внутри вызывающего — вложенный рантайм
/// невозможен конструктивно.
pub fn fetch_lan_handoff(qr_uri: &str) -> Result<Vec<u8>, TransferError> {
    fetch_lan_handoff_with_scheme(qr_uri, KINGORCH_SCHEME)
}

/// То же, но ссылка разбирается с ожидаемой схемой (`localpair` для ProxyHydra).
pub fn fetch_lan_handoff_with_scheme(
    qr_uri: &str,
    scheme: &str,
) -> Result<Vec<u8>, TransferError> {
    let uri = qr_uri.to_string();
    let scheme = scheme.to_string();
    std::thread::spawn(move || fetch_blocking(&uri, &scheme))
        .join()
        .map_err(|_| TransferError::Network("поток загрузки профиля упал".into()))?
}

fn fetch_blocking(qr_uri: &str, scheme: &str) -> Result<Vec<u8>, TransferError> {
    let parsed = parse_pair_uri_with_scheme(qr_uri, scheme)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| TransferError::Setup(format!("tokio runtime: {}", e)))?;
    runtime.block_on(async move {
        let client = reqwest::Client::builder()
            .connect_timeout(IP_TIMEOUT)
            .timeout(IP_TIMEOUT)
            .build()
            .map_err(|e| TransferError::Network(e.to_string()))?;
        for ip in &parsed.ips {
            let url = format!("http://{}:{}/pair/{}", ip, parsed.port, parsed.id);
            let resp = match client.get(&url).send().await {
                Ok(r) => r,
                Err(_) => continue,
            };
            let status = resp.status();
            if status == reqwest::StatusCode::OK {
                let bytes = resp
                    .bytes()
                    .await
                    .map_err(|e| TransferError::Network(e.to_string()))?;
                return open_with_key(&bytes, &parsed.key);
            }
            if status == reqwest::StatusCode::NOT_FOUND {
                return Err(TransferError::Gone);
            }
            return Err(TransferError::HttpStatus(status.as_u16()));
        }
        Err(TransferError::Network(
            "ни один LAN IP из QR не ответил".into(),
        ))
    })
}

/// SVG-картинка QR (для UI), через крейт `qrcode` (feature svg).
pub fn qr_svg(qr_uri: &str) -> Result<String, TransferError> {
    use qrcode::render::svg;
    use qrcode::QrCode;
    let code = QrCode::new(qr_uri.as_bytes()).map_err(|e| TransferError::Qr(e.to_string()))?;
    Ok(code.render::<svg::Color>().build())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROFILE: &[u8] =
        br#"{"providers":[{"name":"openrouter","api_key":"sk-test-SECRET123"}]}"#;

    #[test]
    fn export_import_roundtrip() {
        let sealed = export_encrypted(PROFILE, "пароль-42").unwrap();
        assert_ne!(&sealed[..], PROFILE);
        let opened = import_encrypted(&sealed, "пароль-42").unwrap();
        assert_eq!(opened, PROFILE);
    }

    #[test]
    fn wrong_password_is_err() {
        let sealed = export_encrypted(PROFILE, "верный").unwrap();
        match import_encrypted(&sealed, "неверный") {
            Err(TransferError::Decrypt) => {}
            other => panic!("ожидался Decrypt, получено {:?}", other.err()),
        }
    }

    #[test]
    fn corrupted_bytes_are_err() {
        let mut sealed = export_encrypted(PROFILE, "пароль").unwrap();
        let last = sealed.len() - 1;
        sealed[last] ^= 0xFF;
        assert!(matches!(
            import_encrypted(&sealed, "пароль"),
            Err(TransferError::Decrypt)
        ));
        assert!(matches!(
            import_encrypted(b"short", "пароль"),
            Err(TransferError::BadFormat)
        ));
    }

    #[test]
    fn uri_roundtrip_and_rejects_garbage() {
        let key = [7u8; 32];
        let key_b64 = URL_SAFE_NO_PAD.encode(key);
        let uri = build_pair_uri(
            KINGORCH_SCHEME,
            &[IpAddr::from([192, 168, 1, 237])],
            45454,
            "abcDEF",
            &key_b64,
        )
        .unwrap();
        let parsed = parse_pair_uri(&uri).unwrap();
        assert_eq!(parsed.ips, vec![IpAddr::from([192, 168, 1, 237])]);
        assert_eq!(parsed.port, 45454);
        assert_eq!(parsed.id, "abcDEF");
        assert_eq!(parsed.key, key);

        assert!(matches!(
            parse_pair_uri("https://evil"),
            Err(TransferError::BadUri(_))
        ));
        assert!(matches!(
            parse_pair_uri("kingorch://pair?port=1&id=x&k=y"),
            Err(TransferError::BadUri(_))
        ));
    }

    #[test]
    fn qr_uri_is_short_and_has_no_provider_keys() {
        let session = start_lan_handoff(PROFILE.to_vec(), 30).unwrap();
        assert!(
            session.qr_uri.len() < 512,
            "QR длиннее 512: {}",
            session.qr_uri.len()
        );
        assert!(!session.qr_uri.contains("sk-test"));
        assert!(!session.qr_uri.contains("SECRET123"));
        assert!(session.qr_uri.starts_with("kingorch://pair?"));
        assert_eq!(session.pin.len(), 4);
        let svg = qr_svg(&session.qr_uri).unwrap();
        assert!(svg.contains("<svg"));
    }

    #[test]
    fn handoff_is_one_shot_and_returns_data() {
        let session = start_lan_handoff(PROFILE.to_vec(), 30).unwrap();
        let parsed = parse_pair_uri(&session.qr_uri).unwrap();
        let local = build_pair_uri(
            KINGORCH_SCHEME,
            &[IpAddr::from([127, 0, 0, 1])],
            parsed.port,
            &parsed.id,
            &URL_SAFE_NO_PAD.encode(parsed.key),
        )
        .unwrap();
        let data = fetch_lan_handoff(&local).unwrap();
        assert_eq!(data, PROFILE);
        // Второй GET — сервер уже выдал данные, ссылка мёртва.
        assert!(matches!(
            fetch_lan_handoff(&local),
            Err(TransferError::Gone)
        ));
    }

    #[test]
    fn expired_ttl_is_err() {
        let session = start_lan_handoff(PROFILE.to_vec(), 1).unwrap();
        let parsed = parse_pair_uri(&session.qr_uri).unwrap();
        let local = build_pair_uri(
            KINGORCH_SCHEME,
            &[IpAddr::from([127, 0, 0, 1])],
            parsed.port,
            &parsed.id,
            &URL_SAFE_NO_PAD.encode(parsed.key),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(2200));
        assert!(fetch_lan_handoff(&local).is_err());
    }

    #[test]
    fn scheme_roundtrip_for_both_schemes() {
        for scheme in [NEUTRAL_SCHEME, KINGORCH_SCHEME] {
            let session = start_lan_handoff_with_scheme(PROFILE.to_vec(), 30, scheme).unwrap();
            assert!(
                session.qr_uri.starts_with(&format!("{}://pair?", scheme)),
                "ссылка не той схемы: {}",
                session.qr_uri
            );
            assert!(!session.qr_uri.contains("sk-test"));
            assert!(!session.qr_uri.contains("SECRET123"));
            let parsed = parse_pair_uri_with_scheme(&session.qr_uri, scheme).unwrap();
            assert_eq!(parsed.port, session.bound_addr.port());
            assert_eq!(parsed.key.len(), 32);
            assert!(!parsed.id.is_empty());
            assert!(!parsed.ips.is_empty());
        }
    }

    #[test]
    fn foreign_scheme_is_rejected() {
        // localpair-ссылка не принимается как kingorch и наоборот.
        let neutral = start_lan_handoff_with_scheme(PROFILE.to_vec(), 30, NEUTRAL_SCHEME).unwrap();
        assert!(matches!(
            parse_pair_uri(&neutral.qr_uri),
            Err(TransferError::BadUri(_))
        ));
        assert!(matches!(
            parse_pair_uri_with_scheme(&neutral.qr_uri, KINGORCH_SCHEME),
            Err(TransferError::BadUri(_))
        ));

        let legacy = start_lan_handoff(PROFILE.to_vec(), 30).unwrap();
        assert!(matches!(
            parse_pair_uri_with_scheme(&legacy.qr_uri, NEUTRAL_SCHEME),
            Err(TransferError::BadUri(_))
        ));
        // Старый путь по-прежнему разбирает kingorch-ссылку.
        assert!(parse_pair_uri(&legacy.qr_uri).is_ok());
    }

    #[test]
    fn invalid_scheme_is_rejected() {
        let bad_schemes = [
            "",
            "local pair",
            "localpair://",
            "LOCALPAIR",
            "local-pair",
            "local_pair",
            "localpair?x",
            " localpair",
        ];
        for bad in bad_schemes {
            assert!(
                matches!(validate_scheme(bad), Err(TransferError::BadScheme(_))),
                "схема {:?} должна быть отклонена",
                bad
            );
            assert!(matches!(
                start_lan_handoff_with_scheme(PROFILE.to_vec(), 30, bad),
                Err(TransferError::BadScheme(_))
            ));
            assert!(matches!(
                parse_pair_uri_with_scheme("localpair://pair?port=1&id=x&k=y", bad),
                Err(TransferError::BadScheme(_))
            ));
            assert!(matches!(
                build_pair_uri(
                    bad,
                    &[IpAddr::from([127, 0, 0, 1])],
                    1,
                    "id",
                    "k"
                ),
                Err(TransferError::BadScheme(_))
            ));
        }
    }

    #[test]
    fn neutral_scheme_handoff_fetches_end_to_end() {
        let session = start_lan_handoff_with_scheme(PROFILE.to_vec(), 30, NEUTRAL_SCHEME).unwrap();
        let parsed = parse_pair_uri_with_scheme(&session.qr_uri, NEUTRAL_SCHEME).unwrap();
        let local = build_pair_uri(
            NEUTRAL_SCHEME,
            &[IpAddr::from([127, 0, 0, 1])],
            parsed.port,
            &parsed.id,
            &URL_SAFE_NO_PAD.encode(parsed.key),
        )
        .unwrap();
        // Старый kingorch-путь такую ссылку не возьмёт (и не сожжёт one-shot).
        assert!(matches!(
            fetch_lan_handoff(&local),
            Err(TransferError::BadUri(_))
        ));
        let data = fetch_lan_handoff_with_scheme(&local, NEUTRAL_SCHEME).unwrap();
        assert_eq!(data, PROFILE);
        // One-shot остаётся one-shot и для нейтральной схемы.
        assert!(matches!(
            fetch_lan_handoff_with_scheme(&local, NEUTRAL_SCHEME),
            Err(TransferError::Gone)
        ));
    }

    #[test]
    fn hostname_candidates_prefers_hostname_then_computername() {
        assert_eq!(
            hostname_candidates(Some("unix-host".into()), Some("WIN-PC".into())),
            vec!["unix-host".to_string(), "WIN-PC".to_string()]
        );
        assert_eq!(
            hostname_candidates(None, Some("WIN-PC".into())),
            vec!["WIN-PC".to_string()]
        );
        assert_eq!(
            hostname_candidates(Some("   ".into()), Some("WIN-PC".into())),
            vec!["WIN-PC".to_string()]
        );
        assert_eq!(
            hostname_candidates(Some("same".into()), Some("same".into())),
            vec!["same".to_string()]
        );
        assert_eq!(
            hostname_candidates(None, None),
            vec!["localhost".to_string()]
        );
    }

    #[test]
    fn lan_ips_returns_only_usable_ipv4() {
        for ip in lan_ips() {
            assert!(ip.is_ipv4(), "не IPv4: {}", ip);
            assert!(!ip.is_loopback(), "loopback в QR: {}", ip);
            assert!(!ip.is_unspecified(), "0.0.0.0 в QR: {}", ip);
        }
    }

    #[test]
    fn crate_has_no_tauri_dependency() {
        let manifest = include_str!("../Cargo.toml");
        assert!(
            !manifest.contains("tauri"),
            "L1-крейт обязан быть без Tauri"
        );
    }

    /// Регресс 05.12.2026: повторный экспорт гасит прошлую сессию ИЗ async-
    /// команды Tauri. `Runtime::drop` там паникует («Cannot drop a runtime in
    /// a context where blocking is not allowed»), IPC остаётся без ответа, а
    /// сервер уже поднят — UI висит. Проба воспроизводит ровно этот путь.
    #[test]
    fn session_cancel_from_async_context_does_not_panic() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let first = start_lan_handoff(PROFILE.to_vec(), 30).unwrap();
            // Гашение из async-контекста — именно здесь падал прежний код.
            first.cancel();
            // И обычный drop тоже обязан быть безопасен из async.
            let second = start_lan_handoff(PROFILE.to_vec(), 30).unwrap();
            drop(second);
        });
    }

    /// Погашенная сессия обязана реально перестать слушать порт: если бы
    /// `shutdown_background` оставлял сокет живым, «мёртвый QR» оставался бы
    /// рабочим и второй экспорт давал бы две валидные ссылки.
    ///
    /// Проверяется именно TCP-подключение, а не `fetch_lan_handoff`: живой
    /// сервер ответил бы данными, и тест прошёл бы по ложной причине.
    #[test]
    fn cancelled_session_port_is_closed() {
        let session = start_lan_handoff(PROFILE.to_vec(), 30).unwrap();
        let port = session.bound_addr.port();
        session.cancel();

        // Задачи снимаются воркерами асинхронно — ждём закрытия до 3 с.
        let mut still_open = true;
        for _ in 0..30 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
                still_open = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!still_open, "порт {} остался открытым после cancel", port);
    }
}
