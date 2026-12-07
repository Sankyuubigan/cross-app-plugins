//! SSRF-защита — порт блока `urlSafety` из `docs_fetcher.ts`.
//!
//! Правило: запрашивать можно только публичные `http/https` адреса.
//! Проверка идёт на КАЖДОМ хопе редиректа (через `RequestOpts::check_url`):
//! домен резолвится, и любой приватный/локальный адрес — отказ.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};

use url::{Host, Url};

/// Попадает ли IPv4 в указанный CIDR. `bits` — длина маски.
pub fn ipv4_in_cidr(ip: Ipv4Addr, cidr: Ipv4Addr, bits: u32) -> bool {
    let mask: u32 = if bits == 0 {
        0
    } else {
        u32::MAX << (32 - bits.min(32))
    };
    (u32::from(ip) & mask) == (u32::from(cidr) & mask)
}

/// Порт `isPrivateIpv4`: диапазоны, недоступные снаружи.
pub fn is_private_ipv4(ip: Ipv4Addr) -> bool {
    const RANGES: [(Ipv4Addr, u32); 10] = [
        (Ipv4Addr::new(0, 0, 0, 0), 8),      // "this network"
        (Ipv4Addr::new(10, 0, 0, 0), 8),     // private
        (Ipv4Addr::new(100, 64, 0, 0), 10),  // CGNAT
        (Ipv4Addr::new(127, 0, 0, 0), 8),    // loopback
        (Ipv4Addr::new(169, 254, 0, 0), 16), // link-local
        (Ipv4Addr::new(172, 16, 0, 0), 12),  // private
        (Ipv4Addr::new(192, 168, 0, 0), 16), // private
        (Ipv4Addr::new(198, 18, 0, 0), 15),  // benchmark
        (Ipv4Addr::new(224, 0, 0, 0), 4),    // multicast
        (Ipv4Addr::new(240, 0, 0, 0), 4),    // reserved
    ];
    RANGES
        .iter()
        .any(|(cidr, bits)| ipv4_in_cidr(ip, *cidr, *bits))
}

/// Порт `isPrivateIpv6` (включая IPv4-mapped и link-local `fe80::/10`).
pub fn is_private_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_private_ipv4(v4);
    }
    let segments = ip.segments();
    if ip.is_unspecified() || ip.is_loopback() {
        return true; // :: и ::1
    }
    // fc00::/7 — unique local address.
    if segments[0] & 0xfe00 == 0xfc00 {
        return true;
    }
    // fe80::/10 — link-local.
    if segments[0] & 0xffc0 == 0xfe80 {
        return true;
    }
    // ff00::/8 — multicast.
    if segments[0] & 0xff00 == 0xff00 {
        return true;
    }
    false
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_ipv4(v4),
        IpAddr::V6(v6) => is_private_ipv6(v6),
    }
}

/// Порт `assertPublicUrlResolved`: только публичные http/https, без логина,
/// с DNS-резолвом домена и блокировкой приватных адресов.
pub fn assert_public_url(raw_url: &str, label: &str) -> Result<Url, String> {
    let parsed = Url::parse(raw_url).map_err(|_| format!("{label}: невалидный URL"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(format!(
            "{label}: разрешён только http/https, получено '{}'",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("{label}: URL с логином/паролем запрещён"));
    }

    match parsed.host() {
        Some(Host::Domain(domain)) => {
            let host = domain.trim().to_lowercase();
            if host.is_empty() || host == "localhost" || host.ends_with(".localhost") {
                return Err(format!(
                    "{label}: приватный/локальный адрес '{host}' запрещён (SSRF)"
                ));
            }
            let addr = (host.as_str(), 0u16)
                .to_socket_addrs()
                .map_err(|_| format!("{label}: не удалось разрешить DNS для '{host}'"))?;
            let mut any = false;
            for sock in addr {
                any = true;
                if is_private_ip(sock.ip()) {
                    return Err(format!(
                        "{label}: '{host}' резолвится в приватный/локальный адрес {} (SSRF)",
                        sock.ip()
                    ));
                }
            }
            if !any {
                return Err(format!("{label}: не удалось разрешить DNS для '{host}'"));
            }
            Ok(parsed)
        }
        Some(Host::Ipv4(v4)) => {
            if is_private_ipv4(v4) {
                return Err(format!(
                    "{label}: приватный/локальный адрес '{v4}' запрещён (SSRF)"
                ));
            }
            Ok(parsed)
        }
        Some(Host::Ipv6(v6)) => {
            if is_private_ipv6(v6) {
                return Err(format!(
                    "{label}: приватный/локальный адрес '{v6}' запрещён (SSRF)"
                ));
            }
            Ok(parsed)
        }
        None => Err(format!("{label}: в URL нет хоста")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_and_private_ranges_blocked() {
        assert!(is_private_ipv4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(is_private_ipv4(Ipv4Addr::new(10, 1, 2, 3)));
        assert!(is_private_ipv4(Ipv4Addr::new(192, 168, 1, 1)));
        assert!(is_private_ipv4(Ipv4Addr::new(172, 16, 0, 1)));
        assert!(is_private_ipv4(Ipv4Addr::new(169, 254, 0, 1)));
        assert!(is_private_ipv4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(is_private_ipv4(Ipv4Addr::new(0, 0, 0, 0)));
        // Публичные адреса — не приватные.
        assert!(!is_private_ipv4(Ipv4Addr::new(8, 8, 8, 8)));
        assert!(!is_private_ipv4(Ipv4Addr::new(140, 82, 121, 4)));
        // Границы 172.16/12: 172.15 и 172.32 — публичные.
        assert!(!is_private_ipv4(Ipv4Addr::new(172, 15, 0, 1)));
        assert!(!is_private_ipv4(Ipv4Addr::new(172, 32, 0, 1)));
    }

    #[test]
    fn ipv6_private_ranges_blocked() {
        assert!(is_private_ipv6(Ipv6Addr::LOCALHOST));
        assert!(is_private_ipv6(Ipv6Addr::UNSPECIFIED));
        assert!(is_private_ipv6("fc00::1".parse().unwrap()));
        assert!(is_private_ipv6("fd12:3456::1".parse().unwrap()));
        assert!(is_private_ipv6("fe80::1".parse().unwrap()));
        assert!(is_private_ipv6("ff02::1".parse().unwrap()));
        // IPv4-mapped приватный адрес.
        assert!(is_private_ipv6("::ffff:127.0.0.1".parse().unwrap()));
        // Публичный.
        assert!(!is_private_ipv6("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn rejects_non_http_scheme_and_credentials() {
        let err = assert_public_url("ftp://example.com/x", "URL").unwrap_err();
        assert!(err.contains("разрешён только http/https"));
        let err = assert_public_url("https://user:pass@example.com/", "URL").unwrap_err();
        assert!(err.contains("логином/паролем"));
    }

    #[test]
    fn rejects_localhost_and_private_literals_without_dns() {
        assert!(assert_public_url("http://localhost/x", "URL").is_err());
        assert!(assert_public_url("http://sub.localhost/x", "URL").is_err());
        assert!(assert_public_url("http://127.0.0.1:8080/x", "URL").is_err());
        assert!(assert_public_url("http://192.168.1.1/", "URL").is_err());
        assert!(assert_public_url("http://[::1]/", "URL").is_err());
        assert!(assert_public_url("not a url", "URL").is_err());
    }

    #[test]
    fn public_ip_literal_allowed_without_dns() {
        // Литеральный публичный IPv4 не требует DNS-резолва.
        assert!(assert_public_url("https://8.8.8.8/x", "URL").is_ok());
    }

    #[test]
    fn cidr_math_matches_expected_bounds() {
        assert!(ipv4_in_cidr(
            Ipv4Addr::new(10, 255, 255, 255),
            Ipv4Addr::new(10, 0, 0, 0),
            8
        ));
        assert!(!ipv4_in_cidr(
            Ipv4Addr::new(11, 0, 0, 0),
            Ipv4Addr::new(10, 0, 0, 0),
            8
        ));
        assert!(ipv4_in_cidr(
            Ipv4Addr::new(172, 31, 255, 255),
            Ipv4Addr::new(172, 16, 0, 0),
            12
        ));
    }
}
