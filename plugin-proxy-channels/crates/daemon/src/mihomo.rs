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

/// Путь к mihomo (инцидент 28.12): config.engine_path → env PROXY_CHANNELS_MIHOMO →
/// data_dir/bin/mihomo(.exe) → data_dir/mihomo(.exe) → рядом с exe демона
/// (exe_dir/bin, exe_dir) → %LOCALAPPDATA%\DPI_GUI\runtime\mihomo(.exe) → PATH.
/// Первый существующий файл выигрывает; если ничего не нашли — ошибка
/// перечисляет все проверенные пути.
pub fn resolve_engine(data_dir: &Path, config: &serde_json::Value) -> Result<std::path::PathBuf, String> {
    let env_mihomo = std::env::var("PROXY_CHANNELS_MIHOMO")
        .ok()
        .filter(|p| !p.trim().is_empty());
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let local_appdata = std::env::var("LOCALAPPDATA").ok();
    let path_dirs: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    resolve_engine_in(
        data_dir,
        config,
        env_mihomo.as_deref(),
        exe_dir.as_deref(),
        local_appdata.as_deref(),
        &path_dirs,
    )
}

/// Чистое ядро поиска mihomo с инъекцией окружения (для тестов без реальной
/// машины). `path_dirs` — каталоги PATH (последняя надежда).
pub fn resolve_engine_in(
    data_dir: &Path,
    config: &serde_json::Value,
    env_mihomo: Option<&str>,
    exe_dir: Option<&Path>,
    local_appdata: Option<&str>,
    path_dirs: &[std::path::PathBuf],
) -> Result<std::path::PathBuf, String> {
    let name = if cfg!(windows) { "mihomo.exe" } else { "mihomo" };
    let mut cands: Vec<std::path::PathBuf> = Vec::new();
    if let Some(p) = config
        .get("engine_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        cands.push(std::path::PathBuf::from(p));
    }
    if let Some(p) = env_mihomo {
        cands.push(std::path::PathBuf::from(p));
    }
    cands.push(data_dir.join("bin").join(name));
    cands.push(data_dir.join(name));
    if let Some(d) = exe_dir {
        cands.push(d.join("bin").join(name));
        cands.push(d.join(name));
    }
    if let Some(la) = local_appdata.filter(|s| !s.trim().is_empty()) {
        cands.push(Path::new(la).join("DPI_GUI").join("runtime").join(name));
    }
    for c in &cands {
        if c.is_file() {
            return Ok(c.clone());
        }
    }
    for d in path_dirs {
        let c = d.join(name);
        if c.is_file() {
            return Ok(c);
        }
    }
    let mut checked: Vec<String> = cands.iter().map(|p| p.display().to_string()).collect();
    if !path_dirs.is_empty() {
        checked.push("PATH".into());
    }
    Err(format!(
        "mihomo не найден; проверенные пути: {} (задайте config.engine_path или PROXY_CHANNELS_MIHOMO)",
        checked.join(", ")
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

    fn touch(p: &Path) -> std::path::PathBuf {
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(p, b"fake").unwrap();
        p.to_path_buf()
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "mihomo-resolve-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Порядок поиска (инцидент 28.12): engine_path → env → data_dir/bin →
    /// data_dir → exe_dir/bin → exe_dir → DPI_GUI runtime → PATH.
    #[test]
    fn engine_search_order_falls_through_all_candidates() {
        let data = tmp("order");
        let exe = tmp("order-exe");
        let la = tmp("order-la");
        let pathd = tmp("order-path");
        let name = if cfg!(windows) { "mihomo.exe" } else { "mihomo" };
        // Ничего нет — ошибка перечисляет все проверенные пути.
        let err = resolve_engine_in(&data, &serde_json::json!({}), None, Some(&exe), Some(&la.to_string_lossy()), &[])
            .unwrap_err();
        assert!(err.contains("mihomo не найден"), "нет префикса: {err}");
        assert!(err.contains("PROXY_CHANNELS_MIHOMO"), "нет подсказки env: {err}");
        assert!(err.contains(&data.join("bin").join(name).display().to_string()), "нет data_dir/bin: {err}");
        assert!(err.contains(&data.join(name).display().to_string()), "нет data_dir: {err}");
        assert!(err.contains(&exe.join("bin").join(name).display().to_string()), "нет exe_dir/bin: {err}");
        assert!(err.contains(&exe.join(name).display().to_string()), "нет exe_dir: {err}");
        assert!(
            err.contains(&la.join("DPI_GUI").join("runtime").join(name).display().to_string()),
            "нет DPI_GUI runtime: {err}"
        );
        assert!(!err.contains("PATH"), "пустой PATH не должен попадать в список: {err}");

        // PATH — последний: находится, только если раньше ничего нет.
        let in_path = touch(&pathd.join(name));
        let got = resolve_engine_in(&data, &serde_json::json!({}), None, Some(&exe), Some(&la.to_string_lossy()), &[pathd.clone()])
            .unwrap();
        assert_eq!(got, in_path);

        // DPI_GUI runtime бьёт PATH.
        let dpi_gui = touch(&la.join("DPI_GUI").join("runtime").join(name));
        let got = resolve_engine_in(&data, &serde_json::json!({}), None, Some(&exe), Some(&la.to_string_lossy()), &[pathd.clone()])
            .unwrap();
        assert_eq!(got, dpi_gui);

        // exe_dir/mihomo.exe бьёт DPI_GUI.
        let beside_exe = touch(&exe.join(name));
        let got = resolve_engine_in(&data, &serde_json::json!({}), None, Some(&exe), Some(&la.to_string_lossy()), &[])
            .unwrap();
        assert_eq!(got, beside_exe);

        // data_dir/bin бьёт exe_dir.
        let in_bin = touch(&data.join("bin").join(name));
        let got = resolve_engine_in(&data, &serde_json::json!({}), None, Some(&exe), Some(&la.to_string_lossy()), &[])
            .unwrap();
        assert_eq!(got, in_bin);

        // env бьёт data_dir/bin; engine_path бьёт env.
        let env_p = touch(&data.join("env-mihomo.exe"));
        let got = resolve_engine_in(
            &data,
            &serde_json::json!({}),
            Some(env_p.to_str().unwrap()),
            Some(&exe),
            Some(&la.to_string_lossy()),
            &[],
        )
        .unwrap();
        assert_eq!(got, env_p);
        let cfg_p = touch(&data.join("cfg-mihomo.exe"));
        let got = resolve_engine_in(
            &data,
            &serde_json::json!({ "engine_path": cfg_p.to_str().unwrap() }),
            Some(env_p.to_str().unwrap()),
            Some(&exe),
            Some(&la.to_string_lossy()),
            &[],
        )
        .unwrap();
        assert_eq!(got, cfg_p);

        // Несуществующий engine_path не роняет поиск: fallback на data_dir/bin.
        let got = resolve_engine_in(
            &data,
            &serde_json::json!({ "engine_path": data.join("no-such.exe").to_str().unwrap() }),
            None,
            Some(&exe),
            Some(&la.to_string_lossy()),
            &[],
        )
        .unwrap();
        assert_eq!(got, in_bin);
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&exe);
        let _ = std::fs::remove_dir_all(&la);
        let _ = std::fs::remove_dir_all(&pathd);
    }
}
