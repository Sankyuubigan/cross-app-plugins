//! Psiphon/aether sidecar демона (порт `psiphon.rs` ProxyHydra, без tauri):
//! runtime-копия aether+cygwin1.dll+pt/, спавн под Job Object, ожидание socks
//! 10818, стоп деревом, подметание сирот. Секреты не логируются.

use std::fs::OpenOptions;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use proxy_channels_core::psiphon::{
    BOOT_SOCKS_PORT, LISTENER_PORT, READY_TIMEOUT_SECS, REGION, SOCKS_PORT,
};
use serde_json::{json, Value};

use crate::win::win::TreeChild;

pub const AETHER_EXE: &str = "aether.exe";
const RUNTIME_FILES: [&str; 4] = [
    "aether.exe",
    "cygwin1.dll",
    "pt/psiphon-tunnel-core.exe",
    "pt/lyrebird.exe",
];

fn find_source(data_dir: &Path, explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!("указанный aether_path не найден: {}", p));
    }
    if let Ok(p) = std::env::var("PROXY_CHANNELS_AETHER") {
        if !p.trim().is_empty() {
            let path = PathBuf::from(&p);
            if path.is_file() {
                return Ok(path);
            }
            return Err(format!("PROXY_CHANNELS_AETHER не найден: {}", p));
        }
    }
    let cands = [data_dir.join("bin").join(AETHER_EXE), data_dir.join(AETHER_EXE)];
    for c in &cands {
        if c.is_file() {
            return Ok(c.clone());
        }
    }
    Err(format!(
        "aether.exe не найден (искали: {}; задай aether_path или PROXY_CHANNELS_AETHER)",
        cands
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Копировать файл, только если размер/mtime отличаются (runtime-копия).
pub fn copy_if_changed(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.is_file() {
        return Err(format!("нет файла окружения aether: {}", src.display()));
    }
    let meta_src = std::fs::metadata(src)
        .map_err(|e| format!("metadata {}: {}", src.display(), e))?;
    if let Ok(meta_dst) = std::fs::metadata(dst) {
        let same_size = meta_src.len() == meta_dst.len();
        let same_mtime = match (meta_src.modified().ok(), meta_dst.modified().ok()) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        if same_size && same_mtime {
            return Ok(());
        }
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("не создать {}: {}", parent.display(), e))?;
    }
    std::fs::copy(src, dst)
        .map_err(|e| format!("копия {} → {}: {}", src.display(), dst.display(), e))?;
    Ok(())
}

/// Runtime-копия aether и окружения: aether.exe, cygwin1.dll, pt/tunnel-core,
/// pt/lyrebird. Живой aether не лочит файлы бандла.
pub fn resolve_aether(data_dir: &Path, explicit: Option<&str>) -> Result<PathBuf, String> {
    let src_exe = find_source(data_dir, explicit)?;
    let src_root = src_exe
        .parent()
        .ok_or_else(|| format!("у {} нет родительского каталога", src_exe.display()))?;
    let dst_root = data_dir.join("runtime").join("psiphon");
    for rel in RUNTIME_FILES {
        let src = src_root.join(rel);
        let dst = dst_root.join(rel);
        if rel == "aether.exe" {
            copy_if_changed(&src_exe, &dst)?;
        } else {
            copy_if_changed(&src, &dst)?;
        }
    }
    Ok(dst_root.join(AETHER_EXE))
}

pub fn socks_alive(port: u16) -> bool {
    let addr: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
}

pub fn wait_socks(port: u16, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        if socks_alive(port) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("socks {} не поднялся за {}с", port, timeout.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Спавн aether: `--psiphon-only --upstream http://127.0.0.1:<listener>
/// --bind 127.0.0.1:<socks> --psiphon-region DE`, cwd — своя папка данных.
pub fn spawn_aether(
    aether: &Path,
    upstream: &str,
    bind: u16,
    cwd: &Path,
    log: &Path,
) -> Result<TreeChild, String> {
    std::fs::create_dir_all(cwd).map_err(|e| format!("не создать {}: {}", cwd.display(), e))?;
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("не создать {}: {}", parent.display(), e))?;
    }
    let open_log = || {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .map_err(|e| format!("не открыть лог {}: {}", log.display(), e))
    };
    let out = open_log()?;
    let err = open_log()?;
    let mut cmd = std::process::Command::new(aether);
    cmd.arg("--psiphon-only")
        .arg("--upstream")
        .arg(upstream)
        .arg("--bind")
        .arg(format!("127.0.0.1:{}", bind))
        .arg("--psiphon-region")
        .arg(REGION)
        .current_dir(cwd)
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    TreeChild::spawn(&mut cmd)
}

/// Старт боевого aether: страховка от дубля, runtime-копия, спавн, ожидание
/// socks 10818 до 40с. При ошибке процесс гасится.
pub fn start_sidecar(
    data_dir: &Path,
    explicit_aether: Option<&str>,
    slot: &Mutex<Option<TreeChild>>,
) -> Result<u32, String> {
    stop_sidecar(slot);
    let aether = resolve_aether(data_dir, explicit_aether)?;
    let cwd = data_dir.join("psiphon");
    let log = cwd.join("aether.log");
    let child = spawn_aether(
        &aether,
        &format!("http://127.0.0.1:{}", LISTENER_PORT),
        SOCKS_PORT,
        &cwd,
        &log,
    )?;
    let pid = child.id();
    {
        let mut g = slot
            .lock()
            .map_err(|_| "psiphon lock poisoned".to_string())?;
        *g = Some(child);
    }
    match wait_socks(SOCKS_PORT, Duration::from_secs(READY_TIMEOUT_SECS)) {
        Ok(()) => {
            // socks мог ответить с чужого/старого процесса — проверяем, что
            // именно наш aether ещё жив, иначе честная ошибка, а не ложь.
            if !sidecar_running(slot) {
                stop_sidecar(slot);
                return Err(format!(
                    "[PSIPHON] aether pid {} завершился, хотя socks {} ответил — лог: {}",
                    pid,
                    SOCKS_PORT,
                    log.display()
                ));
            }
            log::info!("[PSIPHON] aether pid {} готов: socks {} жив", pid, SOCKS_PORT);
            Ok(pid)
        }
        Err(e) => {
            stop_sidecar(slot);
            Err(format!(
                "[PSIPHON] socks {} не поднялся за {}с: {} — лог: {}",
                SOCKS_PORT,
                READY_TIMEOUT_SECS,
                e,
                log.display()
            ))
        }
    }
}

/// Погасить sidecar вместе с деревом (Job Object kill-on-close).
pub fn stop_sidecar(slot: &Mutex<Option<TreeChild>>) -> bool {
    if let Ok(mut g) = slot.lock() {
        if let Some(mut c) = g.take() {
            c.kill_tree();
            return true;
        }
    }
    false
}

/// Подметание сирот прошлых сессий (aether/tunnel-core/lyrebird).
pub fn cleanup_stale_sidecar() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        for exe in ["aether.exe", "psiphon-tunnel-core.exe", "lyrebird.exe"] {
            let _ = std::process::Command::new("taskkill")
                .args(["/F", "/IM", exe])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
    }
    #[cfg(not(windows))]
    {
        log::info!("[PSIPHON] cleanup_stale_sidecar: не-Windows — пропуск");
    }
}

pub fn sidecar_running(slot: &Mutex<Option<TreeChild>>) -> bool {
    let mut g = match slot.lock() {
        Ok(g) => g,
        Err(_) => return false,
    };
    match g.as_mut() {
        Some(c) => c.is_alive(),
        None => false,
    }
}

pub fn installed(data_dir: &Path) -> bool {
    if let Ok(p) = std::env::var("PROXY_CHANNELS_AETHER") {
        if PathBuf::from(&p).is_file() {
            return true;
        }
    }
    [
        data_dir.join("bin").join(AETHER_EXE),
        data_dir.join(AETHER_EXE),
        data_dir.join("runtime").join("psiphon").join(AETHER_EXE),
    ]
    .iter()
    .any(|p| p.is_file())
}

/// Публичный статус (без ключей/секретов).
pub fn status_json(data_dir: &Path, slot: &Mutex<Option<TreeChild>>) -> Value {
    let running = sidecar_running(slot);
    json!({
        "installed": installed(data_dir),
        "running": running,
        "ready": running && socks_alive(SOCKS_PORT),
    })
}

/// Статус bootstrap-портов для AWG через aether.
pub fn bootstrap_ports_busy() -> Option<u16> {
    [
        proxy_channels_core::psiphon::BOOT_LISTEN_PORT,
        proxy_channels_core::psiphon::BOOT_API_PORT,
        proxy_channels_core::psiphon::BOOT_LISTENER_PORT,
        BOOT_SOCKS_PORT,
    ]
    .into_iter()
    .find(|p| socks_alive(*p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "proxy-channels-psiphon-{}-{}-{}",
            std::process::id(),
            tag,
            proxy_channels_core::state::generate_token().unwrap_or_else(|_| "x".repeat(16))
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copy_if_changed_copies_and_skips_same() {
        let dir = temp_dir("copy");
        let src_root = dir.join("src");
        let dst_root = dir.join("runtime").join("psiphon");
        std::fs::create_dir_all(src_root.join("pt")).unwrap();
        for (rel, body) in [
            ("aether.exe", "exe"),
            ("cygwin1.dll", "dll"),
            ("pt/psiphon-tunnel-core.exe", "core"),
            ("pt/lyrebird.exe", "lyre"),
        ] {
            std::fs::write(src_root.join(rel), body).unwrap();
        }
        let resolved = resolve_aether(&dir, Some(&src_root.join("aether.exe").display().to_string()))
            .expect("resolve runtime");
        assert_eq!(resolved, dst_root.join("aether.exe"));
        assert_eq!(std::fs::read_to_string(dst_root.join("pt/psiphon-tunnel-core.exe")).unwrap(), "core");
        // Повторный вызов при неизменных файлах не падает.
        let resolved2 = resolve_aether(&dir, Some(&src_root.join("aether.exe").display().to_string())).unwrap();
        assert_eq!(resolved, resolved2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_aether_or_pt_is_honest_error() {
        let dir = temp_dir("missing");
        let err = resolve_aether(&dir, None).unwrap_err();
        assert!(err.contains("aether.exe не найден"), "{}", err);
        let src_root = dir.join("src");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::write(src_root.join("aether.exe"), "exe").unwrap();
        let err = resolve_aether(&dir, Some(&src_root.join("aether.exe").display().to_string()))
            .unwrap_err();
        assert!(err.contains("cygwin1.dll"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_does_not_leak_and_reports_stopped() {
        let dir = temp_dir("status");
        let slot: Mutex<Option<TreeChild>> = Mutex::new(None);
        let st = status_json(&dir, &slot);
        assert_eq!(st["running"], false);
        assert_eq!(st["ready"], false);
        assert_eq!(st["installed"], false);
        assert!(st.get("token").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
