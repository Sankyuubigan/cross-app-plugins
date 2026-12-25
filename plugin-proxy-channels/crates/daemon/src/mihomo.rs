//! mihomo-движок демона: proxy-only конфиг + спавн/стоп инстанса.
//!
//! Генераторы платных/WG/WARP-профилей пока живут в ProxyHydra; демон честно
//! требует `config.config_path` (путь к готовому YAML) и патчит его под порты
//! этой ячейки. Инварианты proxy-only повторяют ProxyHydra (`patch_paid_yaml_tree`):
//! TUN всегда выключен, dns.listen снят, fake-ip → redir-host.

use std::path::Path;

/// Пропатчить конфиг mihomo под инстанс: порты + proxy-only инварианты.
pub fn patch_instance_yaml(text: &str, port: u16, api_port: u16) -> Result<String, String> {
    let mut root: serde_yaml::Mapping = serde_yaml::from_str(text)
        .map_err(|e| format!("конфиг mihomo не является YAML-словарём: {}", e))?;
    let s = |k: &str| serde_yaml::Value::String(k.to_string());

    // TUN off — системный перехват недопустим (proxy-only инвариант).
    if let Some(serde_yaml::Value::Mapping(tm)) = root.get_mut(&s("tun")) {
        tm.insert(s("enable"), serde_yaml::Value::Bool(false));
    }

    // DNS: снять системный listener, fake-ip бесполезен без TUN.
    if let Some(serde_yaml::Value::Mapping(dm)) = root.get_mut(&s("dns")) {
        dm.remove(&s("listen"));
        if let Some(serde_yaml::Value::String(em)) = dm.get_mut(&s("enhanced-mode")) {
            if em == "fake-ip" {
                *em = "redir-host".to_string();
            }
        }
    }

    root.insert(s("mixed-port"), serde_yaml::Value::Number(serde_yaml::Number::from(port as u64)));
    root.insert(
        s("external-controller"),
        serde_yaml::Value::String(format!("127.0.0.1:{}", api_port)),
    );
    serde_yaml::to_string(&root).map_err(|e| format!("конфиг mihomo не сериализуется: {}", e))
}

/// Жив ли порт (TCP accept) — используется при ожидании старта mihomo.
pub fn port_alive(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        std::time::Duration::from_millis(250),
    )
    .is_ok()
}

/// Готовые профили, которые демон может взять без генераторов ProxyHydra:
/// сначала явный `config.config_yaml`, затем стандартные файлы data_dir.
pub fn profile_candidates(data_dir: &Path, id: &str, kind: &str) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    match kind {
        "paid" => {
            out.push(data_dir.join("paid_channels").join(format!("{}.yaml", id)));
            if id == "paid" {
                out.push(data_dir.join("paid_source.yaml"));
            }
            out.push(data_dir.join("paid_channels").join("paid.yaml"));
        }
        "warp" => out.push(data_dir.join("warp_profile.yaml")),
        "awg" => out.push(data_dir.join("awg_profile.yaml")),
        "pawg" => out.push(data_dir.join("pawg_profile.yaml")),
        "wg" => out.push(data_dir.join("reserve_profile.yaml")),
        "psiphon" => out.push(data_dir.join("psiphon_profile.yaml")),
        _ => {}
    }
    out.push(data_dir.join("instances").join(id).join("instance.yaml"));
    out
}

/// Путь к mihomo: config.engine_path → env → data_dir/bin/mihomo(.exe).
pub fn resolve_engine(data_dir: &Path, config: &serde_json::Value) -> Result<std::path::PathBuf, String> {
    if let Some(p) = config.get("engine_path").and_then(|v| v.as_str()) {
        let path = std::path::PathBuf::from(p);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!("config.engine_path не найден: {}", p));
    }
    if let Ok(p) = std::env::var("PROXY_CHANNELS_MIHOMO") {
        if !p.trim().is_empty() {
            let path = std::path::PathBuf::from(&p);
            if path.is_file() {
                return Ok(path);
            }
            return Err(format!("PROXY_CHANNELS_MIHOMO не найден: {}", p));
        }
    }
    let name = if cfg!(windows) { "mihomo.exe" } else { "mihomo" };
    let cands = [data_dir.join("bin").join(name), data_dir.join(name)];
    for c in cands {
        if c.is_file() {
            return Ok(c);
        }
    }
    Err(format!(
        "mihomo не найден в {} (задай config.engine_path или PROXY_CHANNELS_MIHOMO)",
        data_dir.join("bin").display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "mixed-port: 7897\nexternal-controller: 127.0.0.1:9097\ntun:\n  enable: true\ndns:\n  listen: 0.0.0.0:53\n  enhanced-mode: fake-ip\n";

    #[test]
    fn patches_ports_and_proxy_only_invariants() {
        let out = patch_instance_yaml(SRC, 6546, 7746).unwrap();
        assert!(out.contains("mixed-port: 6546"), "mixed-port не пропатчен: {out}");
        assert!(out.contains("127.0.0.1:7746"), "external-controller не пропатчен: {out}");
        assert!(out.contains("enable: false"), "TUN не выключен: {out}");
        assert!(!out.contains("listen: 0.0.0.0:53"), "dns.listen не снят: {out}");
        assert!(out.contains("redir-host"), "fake-ip не заменён: {out}");
    }

    #[test]
    fn inserts_ports_when_missing() {
        let out = patch_instance_yaml("proxies: []\n", 7897, 9097).unwrap();
        assert!(out.contains("mixed-port: 7897"));
        assert!(out.contains("127.0.0.1:9097"));
    }

    #[test]
    fn broken_yaml_is_honest_error() {
        assert!(patch_instance_yaml("a: [unclosed", 1, 2).is_err());
    }

    #[test]
    fn profile_candidates_prefer_channel_file() {
        let dir = Path::new("/data");
        let paid = profile_candidates(dir, "paid-2", "paid");
        assert_eq!(paid[0], dir.join("paid_channels").join("paid-2.yaml"));
        let legacy = profile_candidates(dir, "paid", "paid");
        assert_eq!(legacy[0], dir.join("paid_channels").join("paid.yaml"));
        assert!(legacy.contains(&dir.join("paid_source.yaml")));
        let pawg = profile_candidates(dir, "pawg", "pawg");
        assert_eq!(pawg[0], dir.join("pawg_profile.yaml"));
    }
}
