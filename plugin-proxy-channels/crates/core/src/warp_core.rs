//! Чистые функции WARP MASQUE (keygen, парсеры ответов reg/trace, время) —
//! без AppData/файлов/tauri. Учётка и токен — личные данные юзера, хранятся
//! вне ядра; здесь только форматы контракта usque.

use base64::engine::general_purpose::STANDARD as B64;
use base64::engine::Engine as _;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::pkcs8::EncodePublicKey;
use serde_json::Value;

/// Анонимная учётка WARP MASQUE (личное юзера — в AppData, в репо/бандл
/// не едет). Все ключи — base64 DER-форматов контракта usque.
/// Без `Debug`: несёт приватный ключ и токен API.
#[derive(Clone)]
pub struct WarpAccount {
    /// base64(SEC1 ECPrivateKey DER) — начинается с «MHcCAQEE».
    pub private_key: String,
    /// base64(PKIX SPKI DER) TLS-публичного ключа пира CF — начинается с «MFkwEwYH».
    pub peer_public_key: String,
    /// IPv4 endpoint СТРОГО из ответа PATCH (например 162.159.198.2).
    pub server: String,
    /// tunnel v4 (например 172.16.0.2).
    pub ip: String,
    /// tunnel v6 (например 2606:4700:110:…/128); может отсутствовать.
    pub ipv6: String,
    pub device_id: String,
    /// Токен авторизации API — секрет, в статусах/логах НЕ отдаётся.
    pub token: String,
    pub source: String, // "register"
}

// Debug с редакцией секретов: случайный `dbg!`/лог не должен сливать ключ и токен.
impl std::fmt::Debug for WarpAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WarpAccount")
            .field("private_key", &"<redacted>")
            .field("peer_public_key", &self.peer_public_key)
            .field("server", &self.server)
            .field("ip", &self.ip)
            .field("ipv6", &self.ipv6)
            .field("device_id", &self.device_id)
            .field("token", &"<redacted>")
            .field("source", &self.source)
            .finish()
    }
}

/// Разбор JSON-учётки WARP (`warp_account.json`): ТОЛЬКО v2 (`tunnel_type ==
/// "masque"`). v1 (wireguard wgcf) и любой чужой файл — честный None.
pub fn warp_account_from_json(v: &Value) -> Option<WarpAccount> {
    if v.get("tunnel_type")?.as_str()? != "masque" {
        return None;
    }
    let mk = |k: &str| -> Option<String> {
        let s = v.get(k)?.as_str()?;
        if s.is_empty() && k != "ipv6" {
            return None;
        }
        Some(s.to_string())
    };
    Some(WarpAccount {
        private_key: mk("private_key")?,
        peer_public_key: mk("peer_public_key")?,
        server: mk("server")?,
        ip: mk("ip")?,
        ipv6: v.get("ipv6").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        device_id: mk("device_id")?,
        token: mk("token")?,
        source: v
            .get("source")
            .and_then(|x| x.as_str())
            .unwrap_or("register")
            .to_string(),
    })
}

/// Прочитать и разобрать учётку WARP из файла. Ошибка честная и без секретов.
pub fn load_warp_account_from(path: &std::path::Path) -> Result<WarpAccount, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("не прочитать {}: {}", path.display(), e))?;
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| format!("{} не JSON: {}", path.display(), e))?;
    warp_account_from_json(&v).ok_or_else(|| {
        format!(
            "{}: нет masque-учётки (нужен tunnel_type=masque; v1/wgcf не поддерживается)",
            path.display()
        )
    })
}

/// Порт MASQUE-эндпоинта (TCP:443 — транспорт спеца; другого нет).
pub const MASQUE_PORT: u16 = 443;

/// Случайные n байт в base64 (одноразовый «WG-плейсхолдер» POST-запроса).
pub fn random_b64(n: usize) -> Result<String, String> {
    let mut buf = vec![0u8; n];
    getrandom::getrandom(&mut buf).map_err(|e| format!("OS-рандом недоступен: {}", e))?;
    Ok(B64.encode(buf))
}

/// Случайные n байт в hex (2n символов) — serial_number в POST (usque: 16 hex).
pub fn random_hex(n: usize) -> Result<String, String> {
    let mut buf = vec![0u8; n];
    getrandom::getrandom(&mut buf).map_err(|e| format!("OS-рандом недоступен: {}", e))?;
    Ok(buf.iter().map(|b| format!("{:02x}", b)).collect())
}

/// Пара ключей MASQUE (ECDSA P-256): приватный = base64(SEC1 ECPrivateKey
/// DER), публичный = base64(PKIX SPKI DER) — ровно форматы usque/warp-reg.
/// Приватный НИКОГДА не уходит на сервер — в PATCH уходит только публичный.
pub fn gen_masque_keypair() -> Result<(String, String), String> {
    for _ in 0..8 {
        let mut seed = [0u8; 32];
        getrandom::getrandom(&mut seed)
            .map_err(|e| format!("OS-рандом недоступен: {}", e))?;
        // Вероятность невалидного скаляра ~2^-224, но не паникуем — retry.
        if let Ok(sk) = p256::SecretKey::from_slice(&seed) {
            // SEC1 ECPrivateKey собираем по фиксированному шаблону P-256
            // (121 Б, байт-в-байт как TraditionalOpenSSL в живом смоуке —
            // POST/PATCH 200). Инherentный SecretKey::to_sec1_der() не годится:
            // он пишет parameters: None (кривобезый DER 109 Б), а Go-парсер
            // mihomo (x509.ParseECPrivateKey) требует OID кривой.
            let scalar = sk.to_bytes();                          // 32 Б — OCTET STRING
            let point = sk.public_key().to_encoded_point(false); // 04||X||Y — 65 Б
            let mut der = Vec::with_capacity(121);
            // SEQUENCE(0x77) { INTEGER 1, OCTET STRING(0x20) scalar,
            //   [0] OID prime256v1 (1.2.840.10045.3.1.7),
            //   [1] BIT STRING(0x42) = 0x00 + точка }
            der.extend_from_slice(&[0x30, 0x77, 0x02, 0x01, 0x01, 0x04, 0x20]);
            der.extend_from_slice(scalar.as_slice());
            der.extend_from_slice(&[
                0xA0, 0x0A, 0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07, 0xA1,
                0x44, 0x03, 0x42, 0x00,
            ]);
            der.extend_from_slice(point.as_bytes());
            let pub_der = sk
                .public_key()
                .to_public_key_der()
                .map_err(|e| format!("SPKI DER публичного ключа не собран: {}", e))?;
            return Ok((
                B64.encode(&der),
                B64.encode(pub_der.as_bytes()),
            ));
        }
    }
    Err(String::from(
        "P-256 keygen: 8 попыток подряд дали невалидный скаляр — сдаёмся честно",
    ))
}

/// ISO-время UTC «2026-11-20T12:34:56.000Z» для поля tos. Z-формат принят
/// сервером (live-проверка 20.11.26, POST 200). Без внешних крейтов —
/// алгоритм Хиннанта.
pub fn iso_utc_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let sod = secs % 86400;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.000Z",
        y,
        m,
        d,
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

// ---------- Парсеры (чистые, тестируемые) ----------

/// PEM → чистый base64: срезает строки-заголовки/подвалы «-----…-----» и
/// переводы строк/пробелы (формат поля config.peers[0].public_key PATCH).
pub fn strip_pem(raw: &str) -> String {
    raw.lines()
        .map(|l| l.trim())
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("")
}

/// endpoint.v4 из PATCH приходит с суффиксом «:0» («162.159.198.2:0», контракт
/// usque — он срезает ровно 2 последних символа). Срезаем честно: только
/// суффикс «:0», иначе — ошибка, чтобы не подставить битый endpoint.
pub fn strip_v4_port0(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    match t.strip_suffix(":0") {
        Some(base) if !base.trim().is_empty() => Ok(base.trim().to_string()),
        _ => Err(format!(
            "endpoint.v4 «{}»: ожидался суффикс «:0» (контракт PATCH /reg)",
            raw
        )),
    }
}

/// Парс ответа POST /v0a4471/reg: нужны только id и token (ключи приходят в
/// PATCH, туннельный config — тоже).
pub fn parse_reg_post(text: &str) -> Result<(String, String), String> {
    let v: Value =
        serde_json::from_str(text).map_err(|e| format!("Ответ POST /reg не JSON: {}", e))?;
    let device_id = v
        .get("id")
        .and_then(|x| x.as_str())
        .ok_or("В ответе POST /reg нет id устройства")?
        .to_string();
    let token = v
        .get("token")
        .and_then(|x| x.as_str())
        .ok_or("В ответе POST /reg нет token")?
        .to_string();
    Ok((device_id, token))
}

/// Парс ответа PATCH /reg/{id} (DeviceUpdate_200_Response): id, config.peers[0]
/// {public_key PEM, endpoint.v4}, config.interface.addresses.{v4,v6}.
/// private_key/token подставляет клиент — сервер их не знает/не возвращает.
pub fn parse_patch_response(
    text: &str,
    private_key: &str,
    token: &str,
) -> Result<WarpAccount, String> {
    let v: Value =
        serde_json::from_str(text).map_err(|e| format!("Ответ PATCH /reg не JSON: {}", e))?;
    let device_id = v
        .get("id")
        .and_then(|x| x.as_str())
        .ok_or("В ответе PATCH нет id устройства")?
        .to_string();
    let cfg = v.get("config").ok_or("В ответе PATCH нет config")?;
    let peer = cfg
        .get("peers")
        .and_then(|p| p.as_array())
        .and_then(|a| a.first())
        .ok_or("В ответе PATCH нет config.peers[0]")?;
    let ep = peer
        .get("endpoint")
        .ok_or("В ответе PATCH нет peers[0].endpoint")?;
    let v4 = ep
        .get("v4")
        .and_then(|x| x.as_str())
        .ok_or("В ответе PATCH нет peers[0].endpoint.v4")?;
    let server = strip_v4_port0(v4)?;
    let pub_raw = peer
        .get("public_key")
        .and_then(|x| x.as_str())
        .ok_or("В ответе PATCH нет peers[0].public_key")?;
    let peer_public_key = strip_pem(pub_raw);
    if peer_public_key.is_empty() {
        return Err("peers[0].public_key пуст после снятия PEM-обёртки".into());
    }
    let addrs = cfg
        .get("interface")
        .and_then(|i| i.get("addresses"))
        .ok_or("В ответе PATCH нет config.interface.addresses")?;
    let ip_raw = addrs
        .get("v4")
        .and_then(|x| x.as_str())
        .ok_or("В ответе PATCH нет addresses.v4")?;
    let ip = ip_raw
        .split('/')
        .next()
        .unwrap_or(ip_raw)
        .trim()
        .to_string();
    if ip.is_empty() {
        return Err("addresses.v4 пуст".into());
    }
    let ipv6 = addrs
        .get("v6")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    Ok(WarpAccount {
        private_key: private_key.to_string(),
        peer_public_key,
        server,
        ip,
        ipv6,
        device_id,
        token: token.to_string(),
        source: String::from("register"),
    })
}

/// Парс ответа https://www.cloudflare.com/cdn-cgi/trace (health-check, спец
/// п.3): warp=on|off — «запрос ушёл через туннель» (защита от ложного успеха
/// DIRECT'ом), loc=XX — честная страна выхода.
pub fn parse_trace(text: &str) -> Result<(String, String), String> {
    let mut warp = String::new();
    let mut loc = String::new();
    for l in text.lines() {
        if let Some(v) = l.strip_prefix("warp=") {
            warp = v.trim().to_string();
        } else if let Some(v) = l.strip_prefix("loc=") {
            loc = v.trim().to_string();
        }
    }
    if warp.is_empty() {
        return Err("В trace-ответе нет warp=".into());
    }
    Ok((warp, loc))
}

#[cfg(test)]
mod warp_core_tests {
    use super::*;

    /// Фикстура ответа POST /v0a4471/reg (контракт usque AccountData).
    fn post_fixture() -> String {
        String::from(
            r#"{
  "id": "67bc622f-0000-0000-0000-000000000000",
  "token": "9e8d7c6b-1111-2222-3333-444444444444",
  "account": { "license": "abc" },
  "config": { "client_id": "U4An" }
}"#,
        )
    }

    /// Фикстура ответа PATCH /reg/{id}: endpoint.v4 с «:0», PEM-публичный
    /// ключ, адреса туннеля (формы — как в живом ответе 20.11.26).
    fn patch_fixture() -> String {
        String::from(
            r#"{
  "id": "67bc622f-0000-0000-0000-000000000000",
  "account": { "license": "abc" },
  "config": {
    "interface": { "addresses": { "v4": "172.16.0.2/32", "v6": "2606:4700:110:804e:3f62:6b6a:e9:7e9f/128" } },
    "peers": [
      {
        "public_key": "-----BEGIN PUBLIC KEY-----\nMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE\nAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\n-----END PUBLIC KEY-----\n",
        "endpoint": { "v4": "162.159.198.2:0", "v6": "[2606:4700:a0::1]:0" }
      }
    ]
  }
}"#,
        )
    }

    #[test]
    fn reg_post_parses_id_and_token() {
        let (id, token) = parse_reg_post(&post_fixture()).expect("парс POST должен пройти");
        assert_eq!(id, "67bc622f-0000-0000-0000-000000000000");
        assert_eq!(token, "9e8d7c6b-1111-2222-3333-444444444444");
        for broken in [r#"{"id":"x"}"#.to_string(), r#"{"token":"t"}"#.to_string(), String::from("не-json")] {
            assert!(parse_reg_post(&broken).is_err(), "должна быть честная ошибка");
        }
    }

    #[test]
    fn patch_response_parses_full_contract() {
        let a = parse_patch_response(&patch_fixture(), "priv-b64", "tok-b64")
            .expect("парс PATCH должен пройти");
        assert_eq!(a.private_key, "priv-b64");
        assert_eq!(a.token, "tok-b64");
        assert_eq!(a.server, "162.159.198.2"); // «:0» срезан
        assert_eq!(a.ip, "172.16.0.2"); // /32 срезан
        assert_eq!(a.ipv6, "2606:4700:110:804e:3f62:6b6a:e9:7e9f/128");
        assert_eq!(
            a.peer_public_key,
            "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
        );
        assert_eq!(a.device_id, "67bc622f-0000-0000-0000-000000000000");
        assert_eq!(a.source, "register");
    }

    #[test]
    fn patch_response_missing_fields_are_honest() {
        for broken in [
            r#"{"id":"x"}"#,
            r#"{"id":"x","config":{}}"#,
            r#"{"id":"x","config":{"peers":[]}}"#,
            r#"{"id":"x","config":{"peers":[{"public_key":"p","endpoint":{"v6":"[::1]:0"}}]}}"#,
            r#"{"id":"x","config":{"peers":[{"endpoint":{"v4":"162.159.198.2"}}]}}"#,
            r#"{"id":"x","config":{"peers":[{"public_key":"   ","endpoint":{"v4":"1.2.3.4:0"}}]}}"#,
            r#"{"id":"x","config":{"peers":[{"public_key":"p","endpoint":{"v4":"162.159.198.2"}}],"interface":{"addresses":{"v4":"1.2.3.4"}}}}"#,
            r#"{"id":"x","config":{"peers":[{"public_key":"p","endpoint":{"v4":"1.2.3.4:0"}}],"interface":{"addresses":{"v4":"  "}}}}"#,
            "не-json-вообще",
        ] {
            let err = parse_patch_response(broken, "priv", "tok")
                .expect_err("должна быть честная ошибка");
            assert!(!err.is_empty());
        }
    }

    #[test]
    fn strip_pem_removes_headers_and_newlines() {
        let pem = "-----BEGIN PUBLIC KEY-----\nAAA\nBBB=\n-----END PUBLIC KEY-----\n";
        assert_eq!(strip_pem(pem), "AAABBB=");
        assert_eq!(strip_pem("  plain-b64  "), "plain-b64");
    }

    #[test]
    fn v4_port0_is_stripped_honestly() {
        assert_eq!(strip_v4_port0("162.159.198.2:0").expect("ок"), "162.159.198.2");
        let err = strip_v4_port0("162.159.198.2").expect_err("без :0 — честная ошибка");
        assert!(err.contains(":0"));
        assert!(strip_v4_port0(":0").is_err());
    }

    #[test]
    fn masque_keypair_has_usque_der_shapes() {
        let (priv_b64, pub_b64) = gen_masque_keypair().expect("keygen должен пройти");
        let priv_bytes = B64.decode(&priv_b64).expect("приватный — валидный base64");
        let pub_bytes = B64.decode(&pub_b64).expect("публичный — валидный base64");
        // SEC1 ECPrivateKey P-256: 121 байт, заголовок «MHcCAQEE».
        assert_eq!(priv_bytes.len(), 121);
        assert!(priv_b64.starts_with("MHcCAQEE"), "priv: {}", &priv_b64[..12]);
        // PKIX SPKI P-256: 91 байт, заголовок «MFkwEwYH» (как в live-ответе).
        assert_eq!(pub_bytes.len(), 91);
        assert!(pub_b64.starts_with("MFkwEwYH"), "pub: {}", &pub_b64[..12]);
    }

    #[test]
    fn random_helpers_have_right_shapes() {
        let b = random_b64(32).expect("b64");
        assert_eq!(B64.decode(&b).expect("декод").len(), 32);
        let h = random_hex(8).expect("hex");
        assert_eq!(h.len(), 16);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn trace_parses_warp_and_loc() {
        let (warp, loc) = parse_trace("fl=123\nh=www.cloudflare.com\nwarp=on\ngateway=warp\nloc=DE\ncolo=FRA").expect("trace должен парситься");
        assert_eq!(warp, "on");
        assert_eq!(loc, "DE");
        let err = parse_trace("fl=123\nloc=US").expect_err("без warp= — честная ошибка");
        assert!(err.contains("warp="));
    }

    #[test]
    fn iso_utc_now_has_wgcf_shape() {
        let s = iso_utc_now();
        assert_eq!(s.len(), 24);
        assert!(s.starts_with("20"), "год: {}", s);
        assert!(s.contains('T'));
        assert!(s.ends_with(".000Z"));
    }

    #[test]
    fn account_json_requires_masque_v2_and_fields() {
        let v2 = serde_json::json!({
            "tunnel_type": "masque",
            "private_key": "k",
            "peer_public_key": "p",
            "server": "162.159.198.2",
            "ip": "172.16.0.2",
            "ipv6": "",
            "device_id": "d",
            "token": "t",
            "source": "register"
        });
        let a = warp_account_from_json(&v2).expect("v2 masque должна парситься");
        assert_eq!(a.server, "162.159.198.2");
        assert_eq!(a.ipv6, "");
        let mut no_v6 = v2.clone();
        no_v6.as_object_mut().unwrap().remove("ipv6");
        assert!(warp_account_from_json(&no_v6).is_some());
        // v1 wireguard и чужие tunnel_type — честный None.
        let v1 = serde_json::json!({"endpoint": "162.159.192.1:2408", "address": "172.16.0.2"});
        assert!(warp_account_from_json(&v1).is_none());
        let mut wrong = v2.clone();
        wrong["tunnel_type"] = serde_json::json!("wireguard");
        assert!(warp_account_from_json(&wrong).is_none());
        let mut missing_token = v2.clone();
        missing_token.as_object_mut().unwrap().remove("token");
        assert!(warp_account_from_json(&missing_token).is_none());
    }
}
