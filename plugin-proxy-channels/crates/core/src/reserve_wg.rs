//! Чистый парсер WireGuard .conf (личные креды юзера живут вне ядра —
//! в AppData/демоне; здесь только разбор текста, без AppHandle и путей).

/// Креды WireGuard-провайдера юзера (личные, хранить только в AppData).
/// Без `Debug`: структура несёт приватный ключ и PSK.
#[derive(Clone)]
pub struct WgCreds {
    pub private_key: String,
    pub public_key: String,
    pub server: String,
    pub port: u16,
    pub address: String,
    pub keepalive: u16,
    pub psk: Option<String>,
}

/// Парсер INI-style WireGuard .conf ([Interface]/[Peer]) — Proton или любой
/// WG-провайдер. Обязательные поля: PrivateKey, PublicKey, Endpoint, Address.
pub fn parse_wg_conf(text: &str) -> Result<WgCreds, String> {
    let mut iface: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut peer: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut section = String::new();
    for raw in text.lines() {
        let l = raw.trim();
        if l.is_empty() || l.starts_with('#') || l.starts_with(';') {
            continue;
        }
        if l.starts_with('[') {
            section = l.trim_matches(|c| c == '[' || c == ']').to_lowercase();
            continue;
        }
        let Some((k, v)) = l.split_once('=') else {
            continue; // чужой мусор в файле не фатален — добор по обязательным полям ниже
        };
        let key = k.trim().to_lowercase();
        let val = v.trim().to_string();
        match section.as_str() {
            "interface" => { iface.insert(key, val); }
            "peer" => { peer.insert(key, val); }
            _ => {}
        }
    }

    let get = |m: &std::collections::HashMap<String, String>, k: &str| {
        m.get(k).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    };

    let private_key = get(&iface, "privatekey")
        .ok_or("В .conf нет PrivateKey в [Interface]")?;
    let public_key = get(&peer, "publickey")
        .ok_or("В .conf нет PublicKey в [Peer]")?;
    let endpoint = get(&peer, "endpoint")
        .ok_or("В .conf нет Endpoint в [Peer]")?;
    let address_raw = get(&iface, "address")
        .ok_or("В .conf нет Address в [Interface]")?;

    // Address может быть списком через запятую ("10.2.0.2/32, fd00::/128") —
    // берём первый, без префикса длины (mihomo-поле ip ждёт чистый адрес).
    let address = address_raw
        .split(',')
        .next()
        .unwrap_or(&address_raw)
        .trim()
        .split('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if address.is_empty() {
        return Err("Address в [Interface] пуст".into());
    }

    // Endpoint "host:port"; IPv6 [2001:db8::1]:51820 — порт после последнего ':'.
    let (server, port) = match endpoint.rsplit_once(':') {
        Some((h, p)) => (
            h.trim_start_matches('[').trim_end_matches(']').to_string(),
            p.trim().parse::<u16>()
                .map_err(|_| format!("Endpoint «{}»: порт не число", endpoint))?,
        ),
        None => return Err(format!("Endpoint «{}» без порта", endpoint)),
    };
    if server.is_empty() {
        return Err("Endpoint: пустой хост".into());
    }

    let keepalive = get(&peer, "persistentkeepalive")
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(25);
    let psk = get(&peer, "presharedkey");

    Ok(WgCreds { private_key, public_key, server, port, address, keepalive, psk })
}

#[cfg(test)]
mod wg_conf_tests {
    use super::parse_wg_conf;

    const PROTON_STYLE: &str = "\
[Interface]
# comment
PrivateKey = sF1KPF4Wvyw/0BnhbkcAjf0ChAuBXH+8C07dzyRlPlc=
Address = 10.2.0.2/32
DNS = 10.2.0.1

[Peer]
PublicKey = pUY22Gd3zhSoZZO6p0rxg2F96gwNgkpFjYSun4TWf2s=
AllowedIPs = 0.0.0.0/0, ::/0
Endpoint = 185.107.56.22:51820
PersistentKeepalive = 25";

    #[test]
    fn parses_proton_style() {
        let c = parse_wg_conf(PROTON_STYLE).expect("должен парситься");
        assert_eq!(c.private_key, "sF1KPF4Wvyw/0BnhbkcAjf0ChAuBXH+8C07dzyRlPlc=");
        assert_eq!(c.public_key, "pUY22Gd3zhSoZZO6p0rxg2F96gwNgkpFjYSun4TWf2s=");
        assert_eq!(c.server, "185.107.56.22");
        assert_eq!(c.port, 51820);
        assert_eq!(c.address, "10.2.0.2"); // /32 срезан
        assert_eq!(c.keepalive, 25);
        assert!(c.psk.is_none());
    }

    #[test]
    fn default_keepalive_and_psk() {
        let conf = PROTON_STYLE
            .replace("PersistentKeepalive = 25", "")
            .replace("AllowedIPs = 0.0.0.0/0, ::/0", "PresharedKey = uW1c8Hk3cQ==\nAllowedIPs = 0.0.0.0/0");
        let c = parse_wg_conf(&conf).expect("должен парситься");
        assert_eq!(c.keepalive, 25); // дефолт при отсутствии поля
        assert_eq!(c.psk.as_deref(), Some("uW1c8Hk3cQ=="));
    }

    #[test]
    fn ipv6_endpoint_and_address_list() {
        let conf = PROTON_STYLE
            .replace("Address = 10.2.0.2/32", "Address = 10.2.0.2/32, fd42::2/128")
            .replace("Endpoint = 185.107.56.22:51820", "Endpoint = [2001:db8::1]:443");
        let c = parse_wg_conf(&conf).expect("должен парситься");
        assert_eq!(c.address, "10.2.0.2"); // первый из списка, без /32
        assert_eq!(c.server, "2001:db8::1"); // скобки срезаны
        assert_eq!(c.port, 443);
    }

    #[test]
    fn bundled_reserve_template_keeps_its_own_wg_target() {
        let tpl = include_str!("../defaults/reserve_template.yaml");
        assert!(tpl.contains("  - MATCH,PROTON-WG"));
        assert!(!tpl.contains("  - MATCH,DIRECT"));
    }

    #[test]
    fn missing_fields_are_honest_errors() {
        assert!(parse_wg_conf("[Interface]\nAddress = 10.2.0.2/32").is_err());
        let no_key = PROTON_STYLE.replace("PrivateKey = sF1KPF4Wvyw/0BnhbkcAjf0ChAuBXH+8C07dzyRlPlc=", "");
        assert!(parse_wg_conf(&no_key).is_err());
        assert!(parse_wg_conf("").is_err());
    }
}
