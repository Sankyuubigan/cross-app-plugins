//! JNI-мост `libproxy_jni.so` для Android-плагина каналов.
//!
//! Контракт с Kotlin (`org.proxychannels.ProxyNative`):
//! - `startMihomoProxyOnly(configPath, port, user, pass)` — патчит YAML
//!   proxy-only инвариантами (TUN off, loopback mixed-port, сессионный auth,
//!   без REST API) и запускает `libmihomo.so` (c-shared Go).
//! - `stopMihomo()` — останавливает in-process mihomo.
//! - `startVpnTunnel(fd, socksPort, user, pass)` — поднимает
//!   `hev-socks5-tunnel` поверх `VpnService` TUN fd; все сокеты mihomo
//!   проходят `VpnService.protect(fd)` через callback `ProxyVpnService.protectFd`.
//! - `stopVpnTunnel()` / `protectSocket(fd)`.

use jni::objects::{JObject, JString, JValue};
use jni::sys::{jboolean, jint, JNI_FALSE, JNI_TRUE};
use jni::{JNIEnv, JavaVM};
use std::ffi::{c_void, CStr, CString};
use std::os::raw::{c_char, c_int, c_uchar, c_uint};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::Duration;

mod uid_filter;

/// C-сигнатура фильтра из `hev-socks5-tunnel.h` (патч `hev-uid-drop.patch`).
type UidFilterFn = extern "C" fn(c_int, *const c_char, u16, *const c_char, u16) -> c_int;

static VM_PTR: AtomicUsize = AtomicUsize::new(0);
static TUNNEL: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

#[cfg(target_os = "android")]
mod native {
    use super::*;

    extern "C" {
        pub fn mihomo_start(config_path: *const c_char, home: *const c_char) -> c_int;
        pub fn mihomo_stop() -> c_int;
        pub fn mihomo_running() -> c_int;
        pub fn mihomo_last_error() -> *mut c_char;
        pub fn mihomo_free(p: *mut c_char);
        pub fn mihomo_set_protect_cb(fn_ptr: *mut c_void);
        pub fn hev_socks5_tunnel_main_from_str(
            config: *const c_uchar,
            len: c_uint,
            tun_fd: c_int,
        ) -> c_int;
        pub fn hev_socks5_tunnel_quit();
        pub fn hev_socks5_tunnel_set_uid_filter(cb: Option<UidFilterFn>);
    }
}

#[cfg(not(target_os = "android"))]
mod native {
    use super::*;
    pub unsafe fn mihomo_start(_c: *const c_char, _h: *const c_char) -> c_int {
        -1
    }
    pub unsafe fn mihomo_stop() -> c_int {
        0
    }
    pub unsafe fn mihomo_running() -> c_int {
        0
    }
    pub unsafe fn mihomo_last_error() -> *mut c_char {
        std::ptr::null_mut()
    }
    pub unsafe fn mihomo_free(_p: *mut c_char) {}
    pub unsafe fn mihomo_set_protect_cb(_f: *mut c_void) {}
    pub unsafe fn hev_socks5_tunnel_main_from_str(
        _c: *const c_uchar,
        _l: c_uint,
        _f: c_int,
    ) -> c_int {
        -1
    }
    pub unsafe fn hev_socks5_tunnel_quit() {}
    pub unsafe fn hev_socks5_tunnel_set_uid_filter(_cb: Option<UidFilterFn>) {}
}

/// Патч proxy-only инвариантов + порт/аутентификация (чистая функция, тестируема).
pub fn patch_proxy_only(text: &str, port: u16, user: &str, pass: &str) -> Result<String, String> {
    let mut root: serde_yaml::Mapping = serde_yaml::from_str(text)
        .map_err(|e| format!("mihomo config is not a YAML mapping: {e}"))?;
    let key = |k: &str| serde_yaml::Value::String(k.to_string());

    if let Some(serde_yaml::Value::Mapping(tm)) = root.get_mut(&key("tun")) {
        tm.insert(key("enable"), serde_yaml::Value::Bool(false));
    }
    if let Some(serde_yaml::Value::Mapping(dm)) = root.get_mut(&key("dns")) {
        dm.remove(&key("listen"));
        if let Some(serde_yaml::Value::String(mode)) = dm.get_mut(&key("enhanced-mode")) {
            if mode == "fake-ip" {
                *mode = "redir-host".to_string();
            }
        }
    }
    // Только один loopback mixed-port с обязательной аутентификацией; никаких
    // дополнительных inbound-портов и открытого REST API.
    for k in [
        "port",
        "socks-port",
        "redir-port",
        "tproxy-port",
        "external-controller-tls",
        "external-controller-unix",
        "external-controller-pipe",
        "listeners",
        "secret",
    ] {
        root.remove(&key(k));
    }
    root.insert(
        key("mixed-port"),
        serde_yaml::Value::Number((port as u64).into()),
    );
    root.insert(key("bind-address"), serde_yaml::Value::String("127.0.0.1".into()));
    root.insert(key("allow-lan"), serde_yaml::Value::Bool(false));
    root.insert(
        key("external-controller"),
        serde_yaml::Value::String(String::new()),
    );
    root.insert(
        key("authentication"),
        serde_yaml::Value::Sequence(vec![serde_yaml::Value::String(format!("{user}:{pass}"))]),
    );
    serde_yaml::to_string(&root).map_err(|e| format!("mihomo config serialization failed: {e}"))
}

/// Конфиг hev-socks5-tunnel для VpnService TUN -> локальный SOCKS5.
pub fn build_hev_config(socks_port: u16, user: &str, pass: &str) -> Result<String, String> {
    let mut socks5 = serde_yaml::Mapping::new();
    let s = |k: &str| serde_yaml::Value::String(k.to_string());
    socks5.insert(s("port"), serde_yaml::Value::Number((socks_port as u64).into()));
    socks5.insert(s("address"), serde_yaml::Value::String("127.0.0.1".into()));
    socks5.insert(s("udp"), serde_yaml::Value::String("udp".into()));
    // Пустые креды = upstream без аутентификации (DPI-канал ciadpi её не умеет):
    // ключи username/password не пишем вовсе, иначе hev шлёт auth и получает отказ.
    if !user.is_empty() || !pass.is_empty() {
        socks5.insert(s("username"), serde_yaml::Value::String(user.to_string()));
        socks5.insert(s("password"), serde_yaml::Value::String(pass.to_string()));
    }

    let mut tunnel = serde_yaml::Mapping::new();
    tunnel.insert(s("mtu"), serde_yaml::Value::Number(1500.into()));

    let mut misc = serde_yaml::Mapping::new();
    misc.insert(s("log-level"), serde_yaml::Value::String("warn".into()));

    let mut root = serde_yaml::Mapping::new();
    root.insert(s("tunnel"), serde_yaml::Value::Mapping(tunnel));
    root.insert(s("socks5"), serde_yaml::Value::Mapping(socks5));
    root.insert(s("misc"), serde_yaml::Value::Mapping(misc));
    serde_yaml::to_string(&root).map_err(|e| format!("hev config serialization failed: {e}"))
}

fn log_line(tag: &str, msg: &str) {
    // В Android logcat через println недоступен; дублируем в stderr для отладки.
    eprintln!("[{tag}] {msg}");
}

fn log_error(env: &mut JNIEnv, msg: &str) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    let Ok(tag) = env.new_string("ProxyNative") else {
        return;
    };
    let Ok(text) = env.new_string(msg) else {
        return;
    };
    let _ = env.call_static_method(
        "android/util/Log",
        "e",
        "(Ljava/lang/String;Ljava/lang/String;)I",
        &[JValue::Object(&tag), JValue::Object(&text)],
    );
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

fn jstring_to(env: &mut JNIEnv, s: &JString) -> Option<String> {
    env.get_string(s).ok().map(|v| v.into())
}

/// Вызывается Go-хуком `dialer.DefaultSocketHook` для каждого сокета mihomo.
extern "C" fn proxy_protect_fd(fd: c_int) -> c_int {
    if fd < 0 {
        return 0;
    }
    let ptr = VM_PTR.load(Ordering::SeqCst);
    if ptr == 0 {
        return 0;
    }
    let Ok(vm) = (unsafe { JavaVM::from_raw(ptr as *mut jni::sys::JavaVM) }) else {
        return 0;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return 0;
    };
    let res = env.call_static_method(
        "org/proxychannels/ProxyVpnService",
        "protectFd",
        "(I)Z",
        &[JValue::Int(fd)],
    );
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    match res.and_then(|v| v.z()) {
        Ok(true) => 1,
        _ => 0,
    }
}

#[no_mangle]
pub extern "system" fn JNI_OnLoad(vm: JavaVM, _reserved: *mut c_void) -> jint {
    VM_PTR.store(vm.get_java_vm_pointer() as usize, Ordering::SeqCst);
    // Класс сервиса кэшируем здесь: FindClass с привязанного нативного потока
    // (hev task) классы приложения не видит.
    if let Err(e) = uid_filter::on_load(&vm) {
        log_line("UidFilter", &format!("on_load failed: {e}"));
    }
    jni::sys::JNI_VERSION_1_6
}

/// Сброс TTL-кэша вердиктов UID-фильтра (вызывает `refreshAllowedUids()`).
#[no_mangle]
pub extern "system" fn Java_org_proxychannels_ProxyNative_invalidateUidCache(
    _env: JNIEnv,
    _this: JObject,
) {
    uid_filter::invalidate_verdicts();
}

fn mihomo_err(prefix: &str) -> String {
    let raw = unsafe { native::mihomo_last_error() };
    if raw.is_null() {
        return prefix.to_string();
    }
    let text = unsafe { CStr::from_ptr(raw) }.to_string_lossy().into_owned();
    unsafe { native::mihomo_free(raw) };
    if text.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}: {text}")
    }
}

fn bool_ret(v: bool) -> jboolean {
    if v {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[no_mangle]
pub extern "system" fn Java_org_proxychannels_ProxyNative_startMihomoProxyOnly(
    mut env: JNIEnv,
    _this: JObject,
    config_path: JString,
    port: jint,
    user: JString,
    pass: JString,
) -> jboolean {
    let Some(raw_path) = jstring_to(&mut env, &config_path) else {
        log_error(&mut env, "startMihomoProxyOnly: bad configPath");
        return JNI_FALSE;
    };
    let Some(user) = jstring_to(&mut env, &user) else {
        log_error(&mut env, "startMihomoProxyOnly: bad user");
        return JNI_FALSE;
    };
    let Some(pass) = jstring_to(&mut env, &pass) else {
        log_error(&mut env, "startMihomoProxyOnly: bad pass");
        return JNI_FALSE;
    };
    if !(1..=65535).contains(&port) || user.is_empty() || pass.is_empty() {
        log_error(&mut env, "startMihomoProxyOnly: invalid port or empty credentials");
        return JNI_FALSE;
    }
    if user.contains('\n') || pass.contains('\n') || user.contains(':') {
        log_error(&mut env, "startMihomoProxyOnly: credentials contain forbidden characters");
        return JNI_FALSE;
    }
    let src = PathBuf::from(&raw_path);
    let text = match std::fs::read_to_string(&src) {
        Ok(t) => t,
        Err(e) => {
            log_error(
                &mut env,
                &format!("startMihomoProxyOnly: config {} unreadable: {e}", src.display()),
            );
            return JNI_FALSE;
        }
    };
    let patched = match patch_proxy_only(&text, port as u16, &user, &pass) {
        Ok(p) => p,
        Err(e) => {
            log_error(&mut env, &format!("startMihomoProxyOnly: {e}"));
            return JNI_FALSE;
        }
    };
    let parent = src.parent().unwrap_or_else(|| Path::new("."));
    let home = parent.join("mihomo-home");
    let runtime = parent.join("mihomo-runtime.yaml");
    if let Err(e) = std::fs::create_dir_all(&home) {
        log_error(&mut env, &format!("startMihomoProxyOnly: mkdir {}: {e}", home.display()));
        return JNI_FALSE;
    }
    if let Err(e) = std::fs::write(&runtime, patched) {
        log_error(&mut env, &format!("startMihomoProxyOnly: write {}: {e}", runtime.display()));
        return JNI_FALSE;
    }
    let (c_cfg, c_home) = match (
        CString::new(runtime.to_string_lossy().as_bytes()),
        CString::new(home.to_string_lossy().as_bytes()),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        _ => {
            log_error(&mut env, "startMihomoProxyOnly: path contains NUL");
            return JNI_FALSE;
        }
    };
    let ok = unsafe { native::mihomo_start(c_cfg.as_ptr(), c_home.as_ptr()) } != 0;
    if ok {
        log_line("ProxyNative", &format!("mihomo proxy-only started on 127.0.0.1:{port}"));
        JNI_TRUE
    } else {
        let msg = mihomo_err("startMihomoProxyOnly failed");
        log_error(&mut env, &msg);
        JNI_FALSE
    }
}

#[no_mangle]
pub extern "system" fn Java_org_proxychannels_ProxyNative_stopMihomo(
    mut env: JNIEnv,
    _this: JObject,
) {
    unsafe {
        native::mihomo_stop();
    }
    log_line("ProxyNative", "mihomo stopped");
    let _ = &mut env;
}

#[no_mangle]
pub extern "system" fn Java_org_proxychannels_ProxyNative_startVpnTunnel(
    mut env: JNIEnv,
    _this: JObject,
    fd: jint,
    socks_port: jint,
    user: JString,
    pass: JString,
) -> jboolean {
    if fd < 0 || !(1..=65535).contains(&socks_port) {
        log_error(&mut env, "startVpnTunnel: invalid tun fd or socks port");
        return JNI_FALSE;
    }
    let Some(user) = jstring_to(&mut env, &user) else {
        log_error(&mut env, "startVpnTunnel: bad user");
        return JNI_FALSE;
    };
    let Some(pass) = jstring_to(&mut env, &pass) else {
        log_error(&mut env, "startVpnTunnel: bad pass");
        return JNI_FALSE;
    };
    let cfg = match build_hev_config(socks_port as u16, &user, &pass) {
        Ok(c) => c,
        Err(e) => {
            log_error(&mut env, &format!("startVpnTunnel: {e}"));
            return JNI_FALSE;
        }
    };
    stop_tunnel();
    // Антислежка слой 1: per-flow UID-DROP. Фильтр ставим ДО старта туннеля;
    // без него hev-socks5-tunnel работает fail-closed и не пропустит ни одного
    // потока.
    unsafe { native::hev_socks5_tunnel_set_uid_filter(Some(uid_filter::uid_filter_cb)) };
    unsafe {
        native::mihomo_set_protect_cb(proxy_protect_fd as *mut c_void);
    }
    let (tx, rx) = mpsc::channel::<i32>();
    let bytes = cfg.into_bytes();
    let handle = thread::Builder::new()
        .name("hev-socks5-tunnel".into())
        .spawn(move || {
            let res = unsafe {
                native::hev_socks5_tunnel_main_from_str(
                    bytes.as_ptr(),
                    bytes.len() as c_uint,
                    fd as c_int,
                )
            };
            let _ = tx.send(res);
            drop(bytes);
        });
    let handle = match handle {
        Ok(h) => h,
        Err(e) => {
            unsafe { native::mihomo_set_protect_cb(std::ptr::null_mut()) };
            unsafe { native::hev_socks5_tunnel_set_uid_filter(None) };
            log_error(&mut env, &format!("startVpnTunnel: spawn failed: {e}"));
            return JNI_FALSE;
        }
    };
    match rx.recv_timeout(Duration::from_millis(350)) {
        Err(mpsc::RecvTimeoutError::Timeout) => {
            *TUNNEL.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
            log_line("ProxyNative", &format!("hev-socks5-tunnel started -> 127.0.0.1:{socks_port}"));
            JNI_TRUE
        }
        Ok(res) => {
            unsafe { native::mihomo_set_protect_cb(std::ptr::null_mut()) };
            unsafe { native::hev_socks5_tunnel_set_uid_filter(None) };
            let _ = handle.join();
            log_error(&mut env, &format!("startVpnTunnel: hev exited immediately (code {res})"));
            JNI_FALSE
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            unsafe { native::mihomo_set_protect_cb(std::ptr::null_mut()) };
            unsafe { native::hev_socks5_tunnel_set_uid_filter(None) };
            log_error(&mut env, "startVpnTunnel: hev thread disconnected");
            JNI_FALSE
        }
    }
}

fn stop_tunnel() {
    let handle = TUNNEL.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(h) = handle {
        unsafe { native::hev_socks5_tunnel_quit() };
        let _ = h.join();
    }
    // Сбрасываем callback и TTL-кэш вердиктов: от остановленного туннеля
    // в нативной части не должно остаться ссылки на Java-метод.
    unsafe { native::hev_socks5_tunnel_set_uid_filter(None) };
    uid_filter::invalidate_verdicts();
    unsafe { native::mihomo_set_protect_cb(std::ptr::null_mut()) };
}

#[no_mangle]
pub extern "system" fn Java_org_proxychannels_ProxyNative_stopVpnTunnel(
    _env: JNIEnv,
    _this: JObject,
) {
    stop_tunnel();
}

#[no_mangle]
pub extern "system" fn Java_org_proxychannels_ProxyNative_protectSocket(
    mut env: JNIEnv,
    _this: JObject,
    fd: jint,
) -> jboolean {
    if fd < 0 {
        return JNI_FALSE;
    }
    let res = env.call_static_method(
        "org/proxychannels/ProxyVpnService",
        "protectFd",
        "(I)Z",
        &[JValue::Int(fd)],
    );
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
        return JNI_FALSE;
    }
    bool_ret(matches!(res.and_then(|v| v.z()), Ok(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = "mixed-port: 7890\nexternal-controller: 0.0.0.0:9090\nport: 7891\nsocks-port: 7892\ntun:\n  enable: true\ndns:\n  listen: 0.0.0.0:53\n  enhanced-mode: fake-ip\nauthentication:\n  - old:old\n";

    #[test]
    fn patch_enforces_proxy_only_invariants() {
        let out = patch_proxy_only(SRC, 45678, "u1", "p1").unwrap();
        let y: serde_yaml::Value = serde_yaml::from_str(&out).unwrap();
        assert_eq!(y["mixed-port"].as_u64(), Some(45678));
        assert_eq!(y["bind-address"].as_str(), Some("127.0.0.1"));
        assert_eq!(y["allow-lan"].as_bool(), Some(false));
        assert_eq!(y["tun"]["enable"].as_bool(), Some(false));
        assert!(y["port"].is_null());
        assert!(y["socks-port"].is_null());
        assert!(y["redir-port"].is_null());
        assert!(y["tproxy-port"].is_null());
        assert!(y["listeners"].is_null());
        assert_eq!(y["external-controller"].as_str(), Some(""));
        assert_eq!(y["authentication"][0].as_str(), Some("u1:p1"));
        assert!(y["dns"]["listen"].is_null());
        assert_eq!(y["dns"]["enhanced-mode"].as_str(), Some("redir-host"));
    }

    #[test]
    fn hev_config_without_auth_for_byedpi() {
        let c = build_hev_config(41234, "", "").unwrap();
        let y: serde_yaml::Value = serde_yaml::from_str(&c).unwrap();
        assert_eq!(y["socks5"]["port"].as_u64(), Some(41234));
        assert_eq!(y["socks5"]["address"].as_str(), Some("127.0.0.1"));
        assert!(y["socks5"]["username"].is_null(), "ciadpi не умеет SOCKS5 auth");
        assert!(y["socks5"]["password"].is_null());
    }

    #[test]
    fn broken_yaml_is_honest_error() {
        assert!(patch_proxy_only("a: [unclosed", 1, "u", "p").is_err());
    }

    #[test]
    fn hev_config_has_auth_and_loopback() {
        let c = build_hev_config(45678, "user", "pass").unwrap();
        let y: serde_yaml::Value = serde_yaml::from_str(&c).unwrap();
        assert_eq!(y["socks5"]["port"].as_u64(), Some(45678));
        assert_eq!(y["socks5"]["address"].as_str(), Some("127.0.0.1"));
        assert_eq!(y["socks5"]["username"].as_str(), Some("user"));
        assert_eq!(y["socks5"]["password"].as_str(), Some("pass"));
        assert_eq!(y["tunnel"]["mtu"].as_u64(), Some(1500));
    }
}
