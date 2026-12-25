//! AWG через warpscout (порт `awg.rs` ProxyHydra): регистрация учётки
//! (прямой путь → резерв через aether-bootstrap), скан эндпоинтов, статус.
//! Секреты (ключи/токены) не возвращаются и не логируются.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use proxy_channels_core::psiphon::{
    build_bootstrap_yaml, BOOT_LISTENER_PORT, BOOT_SOCKS_PORT,
};
use proxy_channels_core::warp_core::{load_warp_account_from, WarpAccount};
use proxy_channels_core::warpscout::{
    cap_endpoints, extract_endpoints_from_conf, log_tail, register_args, register_via_proxy_args,
    scan_args, REGISTER_TIMEOUT, SCAN_TIMEOUT, WARPS_EXE,
};
use serde_json::{json, Value};

use crate::win::win::TreeChild;

pub fn warp_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("warp")
}

pub fn account_file(data_dir: &Path) -> PathBuf {
    warp_dir(data_dir).join("awg_account.json")
}

pub fn scanned_endpoints_file(data_dir: &Path) -> PathBuf {
    warp_dir(data_dir).join("awg_endpoints.txt")
}

pub fn logs_dir(data_dir: &Path) -> PathBuf {
    warp_dir(data_dir).join("logs")
}

/// Путь к WARP masque-учётке (нужна для Psiphon и bootstrap AWG).
pub fn load_warp_account(data_dir: &Path) -> Result<WarpAccount, String> {
    let cands = [
        warp_dir(data_dir).join("warp_account.json"),
        data_dir.join("proxy").join("warp").join("warp_account.json"),
        data_dir.join("warp_account.json"),
        data_dir.join("proxy").join("warp_account.json"),
    ];
    for p in &cands {
        if p.is_file() {
            return load_warp_account_from(p);
        }
    }
    Err(String::from(
        "Нет WARP masque-учётки — канал ходит через WARP; зарегистрируй WARP-канал (нужен warp_account.json)",
    ))
}

/// Проверка AWG-учётки без раскрытия значений: поля на месте, tunnel_type
/// отсутствует или "awg".
pub fn account_valid(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    if let Some(t) = v.get("tunnel_type").and_then(|x| x.as_str()) {
        if t != "awg" {
            return false;
        }
    }
    let nonempty = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    };
    nonempty("id")
        && nonempty("token")
        && nonempty("private_key")
        && nonempty("peer_public_key")
        && nonempty("ipv4")
}

pub fn warpscout_path(data_dir: &Path) -> Result<PathBuf, String> {
    let src = if let Ok(p) = std::env::var("PROXY_CHANNELS_WARPSCOUT") {
        if !p.trim().is_empty() {
            let path = PathBuf::from(&p);
            if path.is_file() {
                path
            } else {
                return Err(format!("PROXY_CHANNELS_WARPSCOUT не найден: {}", p));
            }
        } else {
            return find_warpscout(data_dir);
        }
    } else {
        find_warpscout(data_dir)?
    };
    let dst = data_dir.join("runtime").join(WARPS_EXE);
    crate::psiphon::copy_if_changed(&src, &dst)?;
    Ok(dst)
}

fn find_warpscout(data_dir: &Path) -> Result<PathBuf, String> {
    for c in [data_dir.join("bin").join(WARPS_EXE), data_dir.join(WARPS_EXE)] {
        if c.is_file() {
            return Ok(c);
        }
    }
    Err(format!(
        "{} не найден в {} (задай PROXY_CHANNELS_WARPSCOUT)",
        WARPS_EXE,
        data_dir.join("bin").display()
    ))
}

/// Хвост лога с маскировкой строк, похожих на секреты (ключи/токены).
pub fn sanitize_tail(tail: &str) -> String {
    let sensitive = ["private", "token", "secret", "password", "uuid", "key=", "key:", "key "];
    tail.lines()
        .map(|line| {
            let low = line.to_lowercase();
            if sensitive.iter().any(|s| low.contains(s)) {
                "[скрыто: строка лога содержит секрет]".to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Прогон warpscout с дедлайном; честная ошибка = код/таймаут + хвост лога.
fn run_warpscout(
    warpscout: &Path,
    args: &[String],
    log_path: &Path,
    timeout: Duration,
) -> Result<(), String> {
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("не создать {}: {}", parent.display(), e))?;
    }
    let open_log = || {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .map_err(|e| format!("не открыть лог {}: {}", log_path.display(), e))
    };
    let out = open_log()?;
    let err = open_log()?;
    let mut cmd = std::process::Command::new(warpscout);
    for a in args {
        cmd.arg(a);
    }
    cmd.stdout(Stdio::from(out)).stderr(Stdio::from(err));
    let mut child = crate::win::win::spawn_isolated(&mut cmd)
        .map_err(|e| format!("запуск {}: {}", warpscout.display(), e))?;
    let deadline = Instant::now() + timeout;
    let op = args.first().map(|s| s.as_str()).unwrap_or("");
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                return Err(format!(
                    "warpscout {} упал (код {:?}). Хвост лога {}:\n{}",
                    op,
                    status.code(),
                    log_path.display(),
                    sanitize_tail(&log_tail(log_path))
                ));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "warpscout {} висел > {}с — убит. Хвост лога {}:\n{}",
                        op,
                        timeout.as_secs(),
                        log_path.display(),
                        sanitize_tail(&log_tail(log_path))
                    ));
                }
            }
            Err(e) => return Err(format!("warpscout: ошибка ожидания: {}", e)),
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Регистрация AWG-учётки: прямой путь, при неудаче — через aether-bootstrap.
pub fn register(data_dir: &Path, force: bool) -> Result<Value, String> {
    let acct_path = account_file(data_dir);
    if acct_path.is_file() && !force {
        return Err(String::from(
            "AWG-учётка уже есть — повторная регистрация перезаписала бы ключи и эндпоинты (передай force=true или сбрось учётку)",
        ));
    }
    let warpscout = warpscout_path(data_dir)?;
    std::fs::create_dir_all(warp_dir(data_dir))
        .map_err(|e| format!("не создать {}: {}", warp_dir(data_dir).display(), e))?;
    let acct_str = acct_path.display().to_string();
    let direct = run_warpscout(
        &warpscout,
        &register_args(&acct_str),
        &logs_dir(data_dir).join("register.log"),
        REGISTER_TIMEOUT,
    );
    let direct_err = match direct {
        Ok(()) => None,
        Err(e) => {
            log::info!("[AWG] прямой путь регистрации не прошёл — пробую через aether");
            match register_via_aether(data_dir, &warpscout) {
                Ok(()) => None,
                Err(boot_err) => Some(format!(
                    "прямой путь: {}; резерв через aether: {}",
                    e, boot_err
                )),
            }
        }
    };
    if let Some(err) = direct_err {
        return Err(err);
    }
    if !account_valid(&acct_path) {
        return Err(format!(
            "warpscout отработал, но учётка не сохранилась/битая: {} (логи в {})",
            acct_path.display(),
            logs_dir(data_dir).display()
        ));
    }
    log::info!("[AWG] учётка зарегистрирована (ключи в файле, в логи не пишутся)");
    Ok(status(data_dir))
}

/// Резервная регистрация: bootstrap mini-mihomo (7910/9110/7911) + aether
/// (socks 10819) + `warpscout register -x socks5://127.0.0.1:10819`.
/// Bootstrap-процессы всегда гасятся, даже при ошибке.
pub fn register_via_aether(data_dir: &Path, warpscout: &Path) -> Result<(), String> {
    let acct = load_warp_account(data_dir)?;
    if let Some(p) = crate::psiphon::bootstrap_ports_busy() {
        return Err(format!(
            "порт {} занят — bootstrap AWG не стартует; освободи порт и повтори",
            p
        ));
    }
    let wdir = warp_dir(data_dir);
    std::fs::create_dir_all(&wdir).map_err(|e| format!("не создать {}: {}", wdir.display(), e))?;
    let logs = logs_dir(data_dir);
    let cfg = wdir.join("awg_bootstrap.yaml");
    let acct_str = account_file(data_dir).display().to_string();

    let mut mihomo_child: Option<TreeChild> = None;
    let mut aether_child: Option<TreeChild> = None;
    let result = (|| -> Result<(), String> {
        let yaml = build_bootstrap_yaml(&acct);
        std::fs::write(&cfg, &yaml).map_err(|e| format!("не записать {}: {}", cfg.display(), e))?;
        let engine = crate::mihomo::resolve_engine(data_dir, &json!({}))?;
        let mut cmd = std::process::Command::new(&engine);
        cmd.arg("-f").arg(&cfg).stdout(Stdio::null()).stderr(Stdio::null());
        let m = TreeChild::spawn(&mut cmd)
            .map_err(|e| format!("запуск bootstrap mihomo: {}", e))?;
        mihomo_child = Some(m);

        let dl = Instant::now() + Duration::from_secs(10);
        loop {
            if crate::psiphon::socks_alive(BOOT_LISTENER_PORT) {
                break;
            }
            if Instant::now() >= dl {
                return Err(format!(
                    "bootstrap mihomo не поднял listener {} за 10с",
                    BOOT_LISTENER_PORT
                ));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        log::info!("[AWG] bootstrap mihomo готов (listener {} → WARP)", BOOT_LISTENER_PORT);

        let aether = crate::psiphon::resolve_aether(data_dir, None)?;
        let a = crate::psiphon::spawn_aether(
            &aether,
            &format!("http://127.0.0.1:{}", BOOT_LISTENER_PORT),
            BOOT_SOCKS_PORT,
            &data_dir.join("psiphon_bootstrap"),
            &logs.join("aether-bootstrap.log"),
        )?;
        aether_child = Some(a);

        crate::psiphon::wait_socks(BOOT_SOCKS_PORT, Duration::from_secs(40)).map_err(|e| {
            format!(
                "aether-bootstrap не поднял socks {}: {} — лог: {}",
                BOOT_SOCKS_PORT,
                e,
                logs.join("aether-bootstrap.log").display()
            )
        })?;
        log::info!("[AWG] aether-bootstrap готов (socks {})", BOOT_SOCKS_PORT);

        let args = register_via_proxy_args(
            &acct_str,
            &format!("socks5://127.0.0.1:{}", BOOT_SOCKS_PORT),
        );
        run_warpscout(
            warpscout,
            &args,
            &logs.join("register_aether.log"),
            REGISTER_TIMEOUT,
        )
    })();

    if let Some(mut c) = aether_child.take() {
        c.kill_tree();
    }
    if let Some(mut c) = mihomo_child.take() {
        c.kill_tree();
    }
    result
}

/// Пересканирование эндпоинтов: `warpscout scan -a -conf OUT -conf-type mihomo`.
pub fn scan(data_dir: &Path) -> Result<Value, String> {
    let warpscout = warpscout_path(data_dir)?;
    let wdir = warp_dir(data_dir);
    std::fs::create_dir_all(&wdir).map_err(|e| format!("не создать {}: {}", wdir.display(), e))?;
    let out = wdir.join("awg_scan_conf.yaml");
    let out_str = out.display().to_string();
    run_warpscout(
        &warpscout,
        &scan_args(&out_str),
        &logs_dir(data_dir).join("scan.log"),
        SCAN_TIMEOUT,
    )?;
    let text = std::fs::read_to_string(&out)
        .map_err(|e| format!("скан отработал, но {} не читается: {}", out.display(), e))?;
    let eps = extract_endpoints_from_conf(&text)?;
    if eps.is_empty() {
        return Err(String::from(
            "скан вернул 0 эндпоинтов — шортлист не обновлён (старый остался в силе)",
        ));
    }
    let capped = cap_endpoints(eps);
    let count = capped.len();
    let file = scanned_endpoints_file(data_dir);
    std::fs::write(&file, capped.join("\n") + "\n")
        .map_err(|e| format!("не записать {}: {}", file.display(), e))?;
    log::info!("[AWG] найдено эндпоинтов: {} (сохранено {})", count, count);
    Ok(status(data_dir))
}

pub fn endpoints_count(data_dir: &Path) -> usize {
    std::fs::read_to_string(scanned_endpoints_file(data_dir))
        .map(|t| t.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

/// Статус AWG без секретов.
pub fn status(data_dir: &Path) -> Value {
    let has_scan = endpoints_count(data_dir) > 0;
    let warps_installed = std::env::var("PROXY_CHANNELS_WARPSCOUT")
        .map(|p| PathBuf::from(p).is_file())
        .unwrap_or(false)
        || [
            data_dir.join("bin").join(WARPS_EXE),
            data_dir.join(WARPS_EXE),
            data_dir.join("runtime").join(WARPS_EXE),
        ]
        .iter()
        .any(|p| p.is_file());
    json!({
        "installed": warps_installed,
        "has_account": account_valid(&account_file(data_dir)),
        "endpoints_count": endpoints_count(data_dir),
        "endpoints_source": if has_scan { "scan" } else { "none" },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_tail_masks_secret_lines() {
        let tail = "ok line\ntoken=abc123\nprivate_key: deadbeef\ndone";
        let clean = sanitize_tail(tail);
        assert!(clean.contains("ok line"));
        assert!(clean.contains("done"));
        assert!(!clean.contains("abc123"));
        assert!(!clean.contains("deadbeef"));
        assert_eq!(clean.lines().filter(|l| l.contains("скрыто")).count(), 2);
    }

    #[test]
    fn account_valid_requires_awg_fields_and_honors_tunnel_type() {
        let dir = std::env::temp_dir().join(format!(
            "proxy-channels-awg-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("awg_account.json");
        std::fs::write(
            &p,
            r#"{"tunnel_type":"awg","id":"i","token":"t","private_key":"k","peer_public_key":"p","ipv4":"172.16.0.2"}"#,
        )
        .unwrap();
        assert!(account_valid(&p));
        std::fs::write(
            &p,
            r#"{"tunnel_type":"masque","id":"i","token":"t","private_key":"k","peer_public_key":"p","ipv4":"172.16.0.2"}"#,
        )
        .unwrap();
        assert!(!account_valid(&p));
        std::fs::write(&p, "{bad").unwrap();
        assert!(!account_valid(&p));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_has_no_secret_fields() {
        let dir = std::env::temp_dir().join(format!(
            "proxy-channels-awg-status-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let st = status(&dir);
        assert_eq!(st["has_account"], false);
        assert_eq!(st["endpoints_source"], "none");
        assert!(st.get("token").is_none());
        assert!(st.get("private_key").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
