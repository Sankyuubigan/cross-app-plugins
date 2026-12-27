//! plugin-proxy-channels — тонкий Tauri-фасад к `proxy-channels-daemon.exe`.
//!
//! Desktop: находит/запускает демон (non-elevated: если хост запущен от
//! администратора — через `explorer.exe`, чтобы демон получил medium IL),
//! читает `server.json`/`control.token` из `%LOCALAPPDATA%\proxy-channels\`
//! и ходит в API с Bearer-токеном.
//!
//! Mobile (Android): in-process proxy-only ядро. Фасад вызывает
//! `ChannelsController` (Kotlin) через JNI: старт/стоп `ChannelsForegroundService`
//! с `libmihomo.so`, статус — только порт/канал активной сессии (auth-пароль
//! остаётся внутри процесса и наружу не отдаётся). Если активный mihomo YAML
//! не подготовлен хостом — честная ошибка, без имитации работы.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(any(desktop, target_os = "android"))]
use std::time::{Duration, Instant};

use proxy_channels_core::client::DaemonClient;
use proxy_channels_core::state as core_state;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime};

#[cfg(target_os = "android")]
mod android;
mod commands;
mod logs;
mod profile_import;
mod registry;
mod store;
mod vpn;

const DEFAULT_PORT: u16 = 20141;

/// Пакет приложения-хоста, у которого спрашиваем сессию по signature-AIDL.
/// Нейтральное имя (SSOT): `org.localnote.helper`.
pub const DEFAULT_PROVIDER_PACKAGE: &str = "org.localnote.helper";

/// Конфиг плагина (`plugins.proxy-channels` в tauri.conf.json хоста).
/// Устойчив к отсутствию секции (`null` → default).
#[derive(Clone, Default)]
pub struct Config {
    pub daemon_path: Option<String>,
    pub data_dir: Option<String>,
    pub port: Option<u16>,
    pub start_on_launch: Option<bool>,
    /// Пакет внешнего провайдера сессии (signature-AIDL).
    pub provider_package: Option<String>,
}

impl Config {
    /// Пакет провайдера сессии; пустое/отсутствующее значение → дефолт.
    pub fn provider_package(&self) -> &str {
        match self.provider_package.as_deref().map(str::trim) {
            Some(p) if !p.is_empty() => p,
            _ => DEFAULT_PROVIDER_PACKAGE,
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ConfigInner {
    #[serde(alias = "daemonPath")]
    daemon_path: Option<String>,
    #[serde(alias = "dataDir")]
    data_dir: Option<String>,
    port: Option<u16>,
    #[serde(alias = "startOnLaunch")]
    start_on_launch: Option<bool>,
    #[serde(alias = "providerPackage")]
    provider_package: Option<String>,
}

impl<'de> Deserialize<'de> for Config {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(Option::<ConfigInner>::deserialize(deserializer)?
            .map(|c| Config {
                daemon_path: c.daemon_path,
                data_dir: c.data_dir,
                port: c.port,
                start_on_launch: c.start_on_launch,
                provider_package: c.provider_package,
            })
            .unwrap_or_default())
    }
}

pub struct PluginState {
    pub config: Config,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChannelsStatus {
    pub supported: bool,
    pub installed: bool,
    pub running: bool,
    pub version: Option<String>,
    pub port: u16,
    pub data_dir: String,
    pub daemon_pid: Option<u32>,
    pub combo: Option<serde_json::Value>,
    pub message: String,
    /// Явное предупреждение о границах режима (например, DPI-обход).
    pub warning: Option<String>,
}

struct StartupLatch(AtomicBool);
impl StartupLatch {
    fn new() -> Self {
        Self(AtomicBool::new(false))
    }
    fn claim(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }
}

pub(crate) fn data_dir<R: Runtime>(app: &AppHandle<R>) -> PathBuf {
    if let Some(cfg) = app.state::<PluginState>().config.data_dir.clone() {
        if !cfg.trim().is_empty() {
            return PathBuf::from(cfg);
        }
    }
    if let Ok(v) = std::env::var("HYDRA_CHANNELS_DATA_DIR") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    #[cfg(mobile)]
    {
        // Android/iOS: внутренний filesDir приложения, а не относительный путь
        // (dirs на мобильном не знает LOCALAPPDATA/XDG).
        if let Ok(base) = app.path().app_data_dir() {
            return base.join(core_state::DATA_DIR_NAME);
        }
    }
    core_state::default_data_dir().unwrap_or_else(|_| PathBuf::from("proxy-channels"))
}

pub(crate) fn configured_port<R: Runtime>(app: &AppHandle<R>) -> u16 {
    app.state::<PluginState>()
        .config
        .port
        .unwrap_or_else(|| {
            std::env::var("HYDRA_CHANNELS_PORT")
                .ok()
                .and_then(|v| v.parse::<u16>().ok())
                .filter(|p| *p > 0)
                .unwrap_or(DEFAULT_PORT)
        })
}

pub(crate) fn daemon_exe<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    if let Some(p) = app.state::<PluginState>().config.daemon_path.clone() {
        if !p.trim().is_empty() {
            let path = PathBuf::from(&p);
            if path.is_file() {
                return Ok(path);
            }
            return Err(format!("настроенный daemon_path не найден: {}", p));
        }
    }
    if let Ok(p) = std::env::var("HYDRA_CHANNELS_DAEMON_EXE") {
        if !p.trim().is_empty() {
            let path = PathBuf::from(&p);
            if path.is_file() {
                return Ok(path);
            }
            return Err(format!("HYDRA_CHANNELS_DAEMON_EXE не найден: {}", p));
        }
    }
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {}", e))?;
    let dir = exe.parent().ok_or("у exe нет родителя")?;
    let name = if cfg!(windows) {
        "proxy-channels-daemon.exe"
    } else {
        "proxy-channels-daemon"
    };
    let candidates = [
        dir.join(name),
        dir.join("bin").join(name),
        dir.join("..").join(name),
    ];
    for c in candidates {
        if c.is_file() {
            return Ok(c);
        }
    }
    Err(format!(
        "proxy-channels-daemon не найден рядом с {} (задай plugins.proxy-channels.daemonPath)",
        dir.display()
    ))
}

pub(crate) fn read_server_record(data_dir: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(data_dir.join("server.json")).ok()?;
    serde_json::from_str(&text).ok()
}

pub(crate) fn token(data_dir: &Path) -> Result<String, String> {
    core_state::load_or_create_token(data_dir)
}

pub(crate) fn make_client(data_dir: &Path, port: u16) -> Result<DaemonClient, String> {
    DaemonClient::new(port, token(data_dir)?)
}

pub(crate) fn probe_running(data_dir: &Path) -> Option<(u16, u32, String)> {
    let rec = read_server_record(data_dir)?;
    let port = rec.get("port")?.as_u64()? as u16;
    let pid = rec.get("pid")?.as_u64()? as u32;
    let client = make_client(data_dir, port).ok()?;
    let health = client.health().ok()?;
    if !health.ok {
        return None;
    }
    Some((port, pid, health.version))
}

#[cfg(windows)]
pub(crate) fn is_elevated() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut tok: HANDLE = 0;
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return false;
        }
        let mut elev: TOKEN_ELEVATION = std::mem::zeroed();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            tok,
            TokenElevation,
            &mut elev as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(tok);
        ok != 0 && elev.TokenIsElevated != 0
    }
}

#[cfg(not(windows))]
pub(crate) fn is_elevated() -> bool {
    false
}

pub(crate) fn spawn_daemon<R: Runtime>(_app: &AppHandle<R>, exe: &Path, data_dir: &Path, port: u16) -> Result<(), String> {
    let _ = std::fs::create_dir_all(data_dir);
    log::info!(
        "proxy-channels: запуск демона {} (port={}, elevated_host={})",
        exe.display(),
        port,
        is_elevated()
    );
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        if is_elevated() {
            // Де-элевация: shell (explorer medium IL) запускает демон без
            // наследования admin-токена. Аргументы передаём через env.
            let mut cmd = std::process::Command::new("explorer.exe");
            cmd.arg(exe);
            cmd.env("HYDRA_CHANNELS_DATA_DIR", data_dir);
            cmd.env("HYDRA_CHANNELS_PORT", port.to_string());
            cmd.spawn()
                .map_err(|e| format!("explorer.exe де-элевация демона: {}", e))?;
            return Ok(());
        }
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--data-dir")
            .arg(data_dir)
            .arg("--port")
            .arg(port.to_string())
            .creation_flags(CREATE_NO_WINDOW);
        let child = cmd
            .spawn()
            .map_err(|e| format!("запуск {}: {}", exe.display(), e))?;
        log::info!("proxy-channels: демон запущен pid={}", child.id());
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--data-dir")
            .arg(data_dir)
            .arg("--port")
            .arg(port.to_string());
        cmd.spawn()
            .map_err(|e| format!("запуск {}: {}", exe.display(), e))?;
        Ok(())
    }
}

#[cfg(desktop)]
pub(crate) fn ensure_daemon<R: Runtime>(app: &AppHandle<R>, wait: Duration) -> Result<(u16, Option<u32>, Option<String>), String> {
    let dir = data_dir(app);
    if let Some((port, pid, ver)) = probe_running(&dir) {
        return Ok((port, Some(pid), Some(ver)));
    }
    let port = configured_port(app);
    let exe = daemon_exe(app)?;
    spawn_daemon(app, &exe, &dir, port)?;
    let deadline = Instant::now() + wait;
    loop {
        if let Some((p, pid, ver)) = probe_running(&dir) {
            return Ok((p, Some(pid), Some(ver)));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "демон не ответил на 127.0.0.1:{} за {} мс (проверь логи запуска)",
                port,
                wait.as_millis()
            ));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Кандидаты mihomo-профиля активного канала на Android (тот же порядок, что
/// у desktop-демона, но без генераторов ProxyHydra: ANdroid берёт готовый YAML).
pub(crate) fn mobile_profile_candidates(data_dir: &Path, id: &str, kind: &str) -> Vec<PathBuf> {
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

/// Дефолтная стратегия DPI-канала (ciadpi) — пример из официального README
/// hufrea/byedpi (`ciadpi --disorder 1 --tlsrec 1+s`). Не выдумка.
#[cfg(any(mobile, test))]
pub(crate) const BYEDPI_DEFAULT_ARGS: &[&str] = &["--disorder", "1", "--tlsrec", "1+s"];

/// План старта канала на Android: mihomo YAML либо DPI-канал (ByeDPI/ciadpi).
#[cfg(any(mobile, test))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MobileStartPlan {
    Mihomo { id: String, yaml: String },
    /// kind:"dpi", egress_scope: HostlistDesync; ciadpi на loopback без auth.
    Byedpi { id: String, args: Vec<String> },
}

/// Аргументы ciadpi для DPI-канала `id`:
/// - `instances/<id>/byedpi_args.txt` — токены по пробелам, строки `#` — комментарии;
///   пустой/отсутствующий файл → [`BYEDPI_DEFAULT_ARGS`];
/// - `instances/<id>/hostlist.txt` (непустой) → `--hosts <абс. путь>` (HostlistDesync:
///   десинкаются только перечисленные домены).
#[cfg(any(mobile, test))]
pub(crate) fn read_byedpi_args(data_dir: &Path, id: &str) -> Vec<String> {
    let base = data_dir.join("instances").join(id);
    let mut args: Vec<String> = Vec::new();
    if let Ok(text) = std::fs::read_to_string(base.join("byedpi_args.txt")) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            args.extend(line.split_whitespace().map(str::to_string));
        }
    }
    if args.is_empty() {
        args = BYEDPI_DEFAULT_ARGS.iter().map(|s| s.to_string()).collect();
    }
    let hosts = base.join("hostlist.txt");
    let hosts_ok = std::fs::read_to_string(&hosts)
        .map(|t| !t.trim().is_empty())
        .unwrap_or(false);
    if hosts_ok {
        if let Some(p) = hosts.to_str() {
            args.push("--hosts".to_string());
            args.push(p.to_string());
        }
    }
    args
}

/// Выбрать план старта для Android proxy-only:
/// 1) явный `<data>/active.yaml` (mihomo); 2) первый включённый канал из
/// `channels.json` с найденным профилем: mihomo-типы → YAML, `dpi` → ByeDPI.
/// `combo` — честный отказ (нужен движок combo, которого нет в Android v1),
/// без подмены другим каналом.
#[cfg(any(mobile, test))]
pub(crate) fn select_mobile_config(data_dir: &Path) -> Result<MobileStartPlan, String> {
    let explicit = data_dir.join("active.yaml");
    if explicit.is_file() {
        let text = std::fs::read_to_string(&explicit)
            .map_err(|e| format!("чтение {}: {e}", explicit.display()))?;
        if text.trim().is_empty() {
            return Err(format!("{} пуст — нечего запускать", explicit.display()));
        }
        return Ok(MobileStartPlan::Mihomo {
            id: "active".to_string(),
            yaml: text,
        });
    }
    let channels_path = data_dir.join("channels.json");
    if !channels_path.is_file() {
        return Err(format!(
            "Android: не найден активный mihomo YAML ({}) и channels.json — положи готовый профиль в active.yaml",
            explicit.display()
        ));
    }
    let value: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&channels_path)
            .map_err(|e| format!("чтение {}: {e}", channels_path.display()))?,
    )
    .map_err(|e| format!("{}: {e}", channels_path.display()))?;
    let reg = proxy_channels_core::channels::Registry::from_value(&value)?;

    let mut ids = reg.order.clone();
    let mut rest: Vec<String> = reg
        .instances
        .keys()
        .filter(|k| !ids.contains(k))
        .cloned()
        .collect();
    rest.sort();
    ids.extend(rest);

    let mut skipped: Vec<String> = Vec::new();
    let mut enabled_seen = 0usize;
    for id in ids {
        let Some(inst) = reg.instances.get(&id) else {
            continue;
        };
        if !inst.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        enabled_seen += 1;
        let kind = inst
            .get("kind")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| reg.kind_of(&id))
            .unwrap_or_default();
        if kind == "combo" {
            skipped.push(format!(
                "{id}: тип {kind} не поддерживается Android in-process (нужен отдельный движок)"
            ));
            continue;
        }
        if kind == "dpi" {
            // DPI-канал: ByeDPI/ciadpi (HostlistDesync), отдельный движок из jniLibs.
            let args = read_byedpi_args(data_dir, &id);
            return Ok(MobileStartPlan::Byedpi { id, args });
        }
        if !matches!(kind.as_str(), "paid" | "warp" | "awg" | "pawg" | "wg" | "psiphon") {
            skipped.push(format!("{id}: неизвестный тип канала {kind:?}"));
            continue;
        }
        let cands = mobile_profile_candidates(data_dir, &id, &kind);
        let Some(path) = cands.iter().find(|p| p.is_file()) else {
            skipped.push(format!(
                "{id} ({kind}): профиль не найден (искал: {})",
                cands
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            continue;
        };
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("чтение {}: {e}", path.display()))?;
        if text.trim().is_empty() {
            skipped.push(format!("{id} ({kind}): {} пуст", path.display()));
            continue;
        }
        return Ok(MobileStartPlan::Mihomo { id, yaml: text });
    }
    if enabled_seen == 0 {
        return Err(format!(
            "Android: в {} нет включённых каналов",
            channels_path.display()
        ));
    }
    Err(format!(
        "Android: нет готового mihomo-профиля включённого канала ({}); положи active.yaml в {}",
        skipped.join("; "),
        data_dir.display()
    ))
}

/// Разобрать JSON сессии Android, вернув ТОЛЬКО порт и имя канала.
/// Пароль/логин не покидают этот слой.
#[cfg(mobile)]
fn parse_mobile_session(raw: &str) -> Option<(u16, String)> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let port = v.get("port")?.as_u64()?;
    if !(1..=65535).contains(&port) {
        return None;
    }
    let channel = v
        .get("active_channel")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string();
    Some((port as u16, channel))
}

/// Полная локальная сессия для in-process gateway на Android (порт + auth).
/// Не сериализуется и не логируется: пароль живёт только в памяти и в
/// `gateway.json` (прокси-слот), наружу через команды/статусы не отдаётся.
#[derive(Clone)]
pub struct MobileProxySession {
    pub port: u16,
    pub user: String,
    pub password: String,
    pub active_channel: String,
    /// `"external"` — сессия внешнего провайдера по signature-AIDL,
    /// `"local"` — собственная proxy-only сессия этого приложения.
    pub source: &'static str,
}

/// Разбор полной сессии (port/user/pass) без утечки секретов в ошибки.
#[cfg(any(mobile, test))]
fn parse_mobile_full_session(raw: &str, source: &'static str) -> Option<MobileProxySession> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let port = v.get("port")?.as_u64()?;
    if !(1..=65535).contains(&port) {
        return None;
    }
    let user = v.get("user").and_then(|u| u.as_str()).unwrap_or("");
    let password = v.get("pass").and_then(|p| p.as_str()).unwrap_or("");
    if user.is_empty() || password.is_empty() {
        return None;
    }
    Some(MobileProxySession {
        port: port as u16,
        user: user.to_string(),
        password: password.to_string(),
        active_channel: v
            .get("active_channel")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string(),
        source,
    })
}

/// DPI-канал (ByeDPI) не даёт туннельного auth-прокси — встроенному gateway
/// (King Orch) нужен mihomo-канал; честный отказ, без подмены.
#[cfg(any(mobile, test))]
pub(crate) const BYEDPI_NO_GATEWAY_AUTH: &str =
    "Android: активный канал — DPI (ByeDPI, HostlistDesync) без SOCKS5-auth; встроенный gateway требует mihomo-канал";

/// Честное предупреждение о границах DPI-обхода (возвращается в статусе).
#[cfg(any(mobile, test))]
pub(crate) const BYEDPI_WARNING: &str =
    "DPI-обход не скрывает IP, не работает при белых списках и запускается без SOCKS5-пароля";

#[cfg(any(mobile, test))]
fn session_is_byedpi(raw: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v.get("engine").and_then(|e| e.as_str()).map(|e| e == "byedpi"))
        .unwrap_or(false)
}

#[cfg(target_os = "android")]
fn wait_active_session_json(timeout: Duration) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match android::active_session_json() {
            // Сессия публикуется FGS только ПОСЛЕ живого старта движка
            // (currentSession ставится после startMihomoProxyOnly == true),
            // поэтому первое же Ok(Some) — валидная сессия; хак с повторным
            // чтением после sleep(250ms) больше не нужен.
            Ok(Some(raw)) => return Ok(raw),
            Ok(None) => {
                // FGS ещё стартует (или честно отказался и погасит сервис).
            }
            Err(e) => return Err(e),
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(
        "Android: proxy-only не поднялся за 3с — FGS не сообщил сессию (см. logcat ProxyChannels/ProxyNative)"
            .to_string(),
    )
}

/// Сессия локального прокси для встроенного gateway Android (ТЗ §3.3):
/// 1) если внешнее приложение-провайдер (пакет из `providerPackage`)
///    установлено и активно — берём его loopback-порт и сессионный auth
///    по signature-AIDL (один mihomo и один набор каналов на телефоне);
/// 2) иначе используем собственную proxy-only сессию (FGS), а если она не
///    запущена — поднимаем её из активного mihomo-профиля.
#[cfg(mobile)]
pub fn mobile_gateway_session<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<MobileProxySession, String> {
    #[cfg(target_os = "android")]
    {
        // Пакет внешнего провайдера сессии — из конфига хоста
        // (`plugins.proxy-channels.providerPackage`), дефолт — нейтральный SSOT.
        let provider = app
            .state::<PluginState>()
            .config
            .provider_package()
            .to_string();
        if let Some(raw) = android::query_external_session(&provider, 1500)? {
            return parse_mobile_full_session(&raw, "external").ok_or_else(|| {
                "AIDL внешнего провайдера вернул некорректную сессию (ожидались port/user/pass)".to_string()
            });
        }
        if let Some(raw) = android::active_session_json()? {
            if session_is_byedpi(&raw) {
                return Err(BYEDPI_NO_GATEWAY_AUTH.to_string());
            }
            return parse_mobile_full_session(&raw, "local").ok_or_else(|| {
                "Собственная proxy-only сессия вернула некорректный JSON (ожидались port/user/pass)"
                    .to_string()
            });
        }
        let dir = data_dir(app);
        match select_mobile_config(&dir)? {
            MobileStartPlan::Mihomo { id, yaml } => {
                android::start_proxy_only(&id, &yaml)?;
            }
            MobileStartPlan::Byedpi { .. } => return Err(BYEDPI_NO_GATEWAY_AUTH.to_string()),
        }
        let raw = wait_active_session_json(Duration::from_secs(3))?;
        parse_mobile_full_session(&raw, "local").ok_or_else(|| {
            "Собственная proxy-only сессия вернула некорректный JSON (ожидались port/user/pass)"
                .to_string()
        })
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err("in-process ядро каналов поддерживается только на Android".to_string())
    }
}

#[cfg(mobile)]
pub(crate) fn status_mobile<R: Runtime>(app: &AppHandle<R>) -> ChannelsStatus {
    let dir = data_dir(app);
    let data_dir_str = dir.to_string_lossy().to_string();
    #[cfg(target_os = "android")]
    {
        match android::active_session_json() {
            Ok(Some(raw)) => match parse_mobile_session(&raw) {
                Some((port, channel)) => ChannelsStatus {
                    supported: true,
                    installed: true,
                    running: true,
                    version: Some(proxy_channels_core::VERSION.to_string()),
                    port,
                    data_dir: data_dir_str,
                    daemon_pid: None,
                    combo: None,
                    message: if channel.is_empty() {
                        format!("Android proxy-only активен на 127.0.0.1:{port}")
                    } else {
                        format!("Android proxy-only активен на 127.0.0.1:{port} (канал {channel})")
                    },
                    // DPI-обход имеет принципиальные границы — говорим об этом явно.
                    warning: if session_is_byedpi(&raw) {
                        Some(BYEDPI_WARNING.to_string())
                    } else {
                        None
                    },
                },
                None => ChannelsStatus {
                    supported: true,
                    installed: true,
                    running: false,
                    version: Some(proxy_channels_core::VERSION.to_string()),
                    port: 0,
                    data_dir: data_dir_str,
                    daemon_pid: None,
                    combo: None,
                    message: "Android: активная сессия вернула некорректный JSON".to_string(),
                    warning: None,
                },
            },
            Ok(None) => ChannelsStatus {
                supported: true,
                installed: true,
                running: false,
                version: Some(proxy_channels_core::VERSION.to_string()),
                port: 0,
                data_dir: data_dir_str,
                daemon_pid: None,
                combo: None,
                message: "Android proxy-only не запущен".to_string(),
                warning: None,
            },
            Err(e) => ChannelsStatus {
                supported: true,
                installed: true,
                running: false,
                version: Some(proxy_channels_core::VERSION.to_string()),
                port: 0,
                data_dir: data_dir_str,
                daemon_pid: None,
                combo: None,
                message: format!("Android JNI: {e}"),
                warning: None,
            },
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        ChannelsStatus {
            supported: false,
            installed: false,
            running: false,
            version: Some(proxy_channels_core::VERSION.to_string()),
            port: 0,
            data_dir: data_dir_str,
            daemon_pid: None,
            combo: None,
            message: "in-process ядро каналов поддерживается только на Android".to_string(),
            warning: None,
        }
    }
}

#[cfg(mobile)]
pub(crate) fn start_mobile<R: Runtime>(app: &AppHandle<R>) -> Result<ChannelsStatus, String> {
    #[cfg(target_os = "android")]
    {
        if matches!(android::active_session_json(), Ok(Some(_))) {
            return Ok(status_mobile(app));
        }
        let dir = data_dir(app);
        match select_mobile_config(&dir)? {
            MobileStartPlan::Mihomo { id, yaml } => {
                android::start_proxy_only(&id, &yaml)?;
            }
            MobileStartPlan::Byedpi { id, args } => {
                // Аргументы — токены через '\n' (Kotlin-сторона режет по строкам).
                android::start_byedpi(&id, &args.join("\n"))?;
            }
        }
        wait_active_session_json(Duration::from_secs(3))?;
        Ok(status_mobile(app))
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err("in-process ядро каналов поддерживается только на Android".to_string())
    }
}

#[cfg(mobile)]
pub(crate) fn stop_mobile<R: Runtime>(app: &AppHandle<R>) -> Result<ChannelsStatus, String> {
    #[cfg(target_os = "android")]
    {
        android::stop_proxy_only()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match android::active_session_json() {
                Ok(None) => return Ok(status_mobile(app)),
                Ok(Some(_)) | Err(_) => {}
            }
            if Instant::now() >= deadline {
                let st = status_mobile(app);
                if st.running {
                    return Err("Android: proxy-only сессия не остановилась за 2с".to_string());
                }
                return Ok(st);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err("in-process ядро каналов поддерживается только на Android".to_string())
    }
}

pub(crate) fn status_desktop<R: Runtime>(app: &AppHandle<R>) -> ChannelsStatus {
    let dir = data_dir(app);
    let exe_ok = daemon_exe(app).is_ok();
    match probe_running(&dir) {
        Some((port, pid, ver)) => {
            let combo = make_client(&dir, port)
                .and_then(|c| c.state())
                .ok()
                .and_then(|s| s.get("combo").cloned());
            ChannelsStatus {
                supported: true,
                installed: exe_ok,
                running: true,
                version: Some(ver),
                port,
                data_dir: dir.to_string_lossy().to_string(),
                daemon_pid: Some(pid),
                combo,
                message: "Демон каналов активен".to_string(),
                warning: None,
            }
        }
        None => ChannelsStatus {
            supported: true,
            installed: exe_ok,
            running: false,
            version: None,
            port: configured_port(app),
            data_dir: dir.to_string_lossy().to_string(),
            daemon_pid: None,
            combo: None,
            message: if exe_ok {
                "Демон не запущен".to_string()
            } else {
                "proxy-channels-daemon.exe не найден".to_string()
            },
            warning: None,
        },
    }
}

pub(crate) fn is_startup_event(event: &tauri::RunEvent) -> bool {
    matches!(event, tauri::RunEvent::Ready)
}

fn startup_task<R: Runtime>(app: AppHandle<R>) {
    let start_on_launch = app
        .state::<PluginState>()
        .config
        .start_on_launch
        .unwrap_or(false);
    if !start_on_launch {
        return;
    }
    #[cfg(desktop)]
    {
        if let Err(e) = ensure_daemon(&app, Duration::from_secs(5)) {
            log::warn!("proxy-channels: автозапуск демона не удался: {}", e);
        }
    }
    #[cfg(mobile)]
    let _ = app;
}

pub fn init() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    let startup = Arc::new(StartupLatch::new());
    tauri::plugin::Builder::new("proxy-channels")
        .setup(|app, _api| {
            logs::install_logger();
            let cfg = app
                .config()
                .plugins
                .0
                .get("proxy-channels")
                .cloned()
                .map(serde_json::from_value::<Config>)
                .transpose()
                .map_err(|e| format!("plugins.proxy-channels: {}", e))?
                .unwrap_or_default();
            app.manage(PluginState { config: cfg });
            Ok(())
        })
        .on_event(move |app, event| {
            if !is_startup_event(event) || !startup.claim() {
                return;
            }
            let handle = app.clone();
            let _ = std::thread::Builder::new()
                .name("proxy-channels-startup".into())
                .spawn(move || startup_task(handle));
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_status,
            commands::start,
            commands::stop,
            commands::open_dashboard,
            commands::channels_list,
            commands::channel_import_profile,
            commands::channel_enable_mobile,
            commands::channel_delete_mobile,
            commands::channel_set_byedpi_profile,
            commands::profile_import_uri,
            commands::profile_import_file_b64,
            commands::vpn_get_state,
            commands::vpn_start,
            commands::vpn_stop,
            commands::installed_apps_list,
            commands::request_battery_exemption,
            commands::mobile_autostart_set,
            commands::logs_tail,
            commands::logs_clear
        ])
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_deserializes_null_and_camelcase() {
        let cfg: Config = serde_json::from_value(serde_json::Value::Null).unwrap();
        assert!(cfg.daemon_path.is_none());
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "daemonPath": "C:/x/proxy-channels-daemon.exe",
            "dataDir": "C:/data",
            "port": 20200,
            "startOnLaunch": true
        }))
        .unwrap();
        assert_eq!(cfg.daemon_path.as_deref(), Some("C:/x/proxy-channels-daemon.exe"));
        assert_eq!(cfg.port, Some(20200));
        assert_eq!(cfg.start_on_launch, Some(true));
    }

    #[test]
    fn provider_package_defaults_to_neutral_and_reads_camelcase() {
        // Дефолт — нейтральный SSOT-пакет, а не захардкоженный бренд.
        assert_eq!(Config::default().provider_package(), DEFAULT_PROVIDER_PACKAGE);
        assert_eq!(DEFAULT_PROVIDER_PACKAGE, "org.localnote.helper");
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "providerPackage": "com.example.other"
        }))
        .unwrap();
        assert_eq!(cfg.provider_package(), "com.example.other");
        // Пустая строка = не задан → дефолт.
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "providerPackage": "   "
        }))
        .unwrap();
        assert_eq!(cfg.provider_package(), DEFAULT_PROVIDER_PACKAGE);
    }

    #[test]
    fn byedpi_warning_is_explicit() {
        assert!(BYEDPI_WARNING.contains("не скрывает IP"));
        assert!(BYEDPI_WARNING.contains("белых списках"));
        assert!(BYEDPI_WARNING.contains("SOCKS5-пароля"));
    }

    #[test]
    fn startup_latch_is_single_winner() {
        let latch = StartupLatch::new();
        assert!(latch.claim());
        for _ in 0..100 {
            assert!(!latch.claim());
        }
    }

    #[cfg(any(mobile, test))]
    fn test_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::AtomicUsize;
        static N: AtomicUsize = AtomicUsize::new(0);
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!(
                "mobile-config-test-{}-{}-{}",
                tag,
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[cfg(any(mobile, test))]
    #[test]
    fn mobile_select_prefers_explicit_active_yaml() {
        let dir = test_dir("active");
        std::fs::write(dir.join("active.yaml"), "mixed-port: 7890\n").unwrap();
        match select_mobile_config(&dir).unwrap() {
            MobileStartPlan::Mihomo { id, yaml } => {
                assert_eq!(id, "active");
                assert!(yaml.contains("7890"));
            }
            other => panic!("ожидался mihomo-план, получен {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(mobile, test))]
    #[test]
    fn mobile_select_uses_enabled_paid_profile() {
        let dir = test_dir("paid");
        std::fs::write(
            dir.join("channels.json"),
            r#"{"version":2,"order":["paid"],"instances":{"paid":{"kind":"paid","enabled":true}}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("paid_source.yaml"), "proxies: []\nmixed-port: 7897\n").unwrap();
        match select_mobile_config(&dir).unwrap() {
            MobileStartPlan::Mihomo { id, yaml } => {
                assert_eq!(id, "paid");
                assert!(yaml.contains("mixed-port: 7897"));
            }
            other => panic!("ожидался mihomo-план, получен {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(mobile, test))]
    #[test]
    fn mobile_select_starts_byedpi_plan_for_dpi_channel() {
        let dir = test_dir("dpi");
        std::fs::write(
            dir.join("channels.json"),
            r#"{"version":2,"order":["dpi"],"instances":{"dpi":{"kind":"dpi","enabled":true}}}"#,
        )
        .unwrap();
        // Без файлов профиля — дефолтная стратегия из README byedpi.
        match select_mobile_config(&dir).unwrap() {
            MobileStartPlan::Byedpi { id, args } => {
                assert_eq!(id, "dpi");
                assert_eq!(args, vec!["--disorder", "1", "--tlsrec", "1+s"]);
            }
            other => panic!("ожидался byedpi-план, получен {other:?}"),
        }
        // byedpi_args.txt + hostlist.txt → токены аргументов + --hosts <abs>.
        let inst = dir.join("instances").join("dpi");
        std::fs::create_dir_all(&inst).unwrap();
        std::fs::write(
            inst.join("byedpi_args.txt"),
            "# стратегия под провайдера\n--fake -1\n--ttl 8\n",
        )
        .unwrap();
        std::fs::write(inst.join("hostlist.txt"), "youtube.com\nrutracker.org\n").unwrap();
        match select_mobile_config(&dir).unwrap() {
            MobileStartPlan::Byedpi { id, args } => {
                assert_eq!(id, "dpi");
                assert!(args.starts_with(&["--fake".to_string(), "-1".to_string(), "--ttl".to_string(), "8".to_string()]));
                assert!(args.contains(&"--hosts".to_string()));
                let hosts_idx = args.iter().position(|a| a == "--hosts").unwrap();
                assert!(args[hosts_idx + 1].replace('\\', "/").ends_with("hostlist.txt"));
            }
            other => panic!("ожидался byedpi-план, получен {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(mobile, test))]
    #[test]
    fn mobile_read_byedpi_args_falls_back_to_default_only_when_file_empty() {
        let dir = test_dir("dpiargs");
        let inst = dir.join("instances").join("dpi");
        std::fs::create_dir_all(&inst).unwrap();
        std::fs::write(inst.join("byedpi_args.txt"), "\n# только комментарии\n\n").unwrap();
        assert_eq!(
            read_byedpi_args(&dir, "dpi"),
            vec!["--disorder", "1", "--tlsrec", "1+s"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(mobile, test))]
    #[test]
    fn mobile_select_rejects_combo_and_empty_config_honestly() {
        let dir = test_dir("combo");
        std::fs::write(
            dir.join("channels.json"),
            r#"{"version":2,"order":["combo"],"instances":{"combo":{"kind":"combo","enabled":true}}}"#,
        )
        .unwrap();
        let err = select_mobile_config(&dir).unwrap_err();
        assert!(err.contains("combo"), "неожиданная ошибка: {err}");
        assert!(err.contains("не поддерживается"), "неожиданная ошибка: {err}");
        std::fs::write(dir.join("active.yaml"), "   \n").unwrap();
        let err = select_mobile_config(&dir).unwrap_err();
        assert!(err.contains("пуст"), "неожиданная ошибка: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(mobile, test))]
    #[test]
    fn mobile_full_session_requires_port_and_auth() {
        let s = parse_mobile_full_session(
            r#"{"port":41234,"user":"u","pass":"p","active_channel":"paid"}"#,
            "proxyhydra",
        )
        .expect("валидная сессия");
        assert_eq!(s.port, 41234);
        assert_eq!(s.user, "u");
        assert_eq!(s.password, "p");
        assert_eq!(s.active_channel, "paid");
        assert_eq!(s.source, "proxyhydra");
        assert!(parse_mobile_full_session(
            r#"{"port":0,"user":"u","pass":"p"}"#,
            "local"
        )
        .is_none());
        assert!(parse_mobile_full_session(
            r#"{"port":41234,"user":"","pass":"p"}"#,
            "local"
        )
        .is_none());
        assert!(parse_mobile_full_session("not json", "local").is_none());
    }

    #[cfg(any(mobile, test))]
    #[test]
    fn byedpi_session_is_not_a_gateway_upstream() {
        assert!(session_is_byedpi(r#"{"port":1,"user":"","pass":"","engine":"byedpi"}"#));
        assert!(!session_is_byedpi(r#"{"port":1,"engine":"mihomo"}"#));
        assert!(!session_is_byedpi("not json"));
        // Пустые креды (ciadpi без auth) не проходят проверку gateway-сессии.
        assert!(parse_mobile_full_session(
            r#"{"port":41234,"user":"","pass":"","active_channel":"dpi","engine":"byedpi"}"#,
            "local"
        )
        .is_none());
        assert!(BYEDPI_NO_GATEWAY_AUTH.contains("ByeDPI"));
    }
}
