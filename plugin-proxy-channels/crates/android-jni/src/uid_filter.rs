//! Per-flow UID filter (антислежка, слой 1) для `hev-socks5-tunnel`.
//!
//! C-сторона (`plugin-proxy-channels/android/native/hev-uid-drop.patch`)
//! вызывает [`uid_filter_cb`] один раз на новый поток: TCP — до открытия
//! SOCKS5-upstream, UDP — при создании новой UDP-сессии. Вердикт берётся из
//! Kotlin: `ProxyVpnService.isUidAllowedStatic(proto, srcIp, srcPort, dstIp, dstPort)`.
//!
//! Fail-closed: нет VM, нет класса/метода, исключение в Kotlin, невалидный
//! указатель — поток запрещён (DROP).
//!
//! Вердикты кэшируются на [`VERDICT_TTL`] по ключу
//! `(proto, srcIp, srcPort, dstIp, dstPort)`; `refreshAllowedUids()` в Kotlin
//! сбрасывает кэш через [`invalidate_verdicts`].

use jni::objects::{GlobalRef, JClass, JStaticMethodID, JValue};
use jni::signature::{Primitive, ReturnType};
use jni::sys::{jclass, jmethodID};
use jni::{JNIEnv, JavaVM};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Время жизни вердикта в кэше (ТЗ: 5–10 с).
pub const VERDICT_TTL: Duration = Duration::from_secs(8);
/// Предел числа записей; при переполнении кэш сбрасывается целиком.
pub const VERDICT_CACHE_CAP: usize = 4096;

/// `org/proxychannels/ProxyVpnService` в JNI-форме.
const SERVICE_CLASS: &str = "org/proxychannels/ProxyVpnService";
const IS_UID_ALLOWED_NAME: &str = "isUidAllowedStatic";
const IS_UID_ALLOWED_SIG: &str = "(ILjava/lang/String;ILjava/lang/String;I)Z";

/// Глобальная ссылка на класс сервиса: `FindClass` с привязанного нативного
/// потока не видит классы приложения, поэтому класс берём один раз в
/// `JNI_OnLoad` (там поток ещё Java-шный).
static CLASS_REF: OnceLock<GlobalRef> = OnceLock::new();

/// Потокобезопасный TTL-кэш вердиктов.
static VERDICTS: OnceLock<Mutex<VerdictCache>> = OnceLock::new();

thread_local! {
    /// Кэш jclass/jmethodID на поток: `hev-socks5-tunnel` спрашивает фильтр из
    /// своих (hev task) потоков, каждый привязывается к VM один раз.
    static METHOD_CACHE: RefCell<Option<CachedMethod>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy)]
struct CachedMethod {
    class: jclass,
    method: jmethodID,
}

/// Ключ потока: `proto|srcIp|srcPort|dstIp|dstPort`.
pub fn flow_key(proto: i32, src_ip: &str, src_port: u16, dst_ip: &str, dst_port: u16) -> String {
    format!("{proto}|{src_ip}|{src_port}|{dst_ip}|{dst_port}")
}

/// Обратный разбор [`flow_key`]; `None` — битый ключ.
pub fn parse_flow_key(key: &str) -> Option<(i32, String, u16, String, u16)> {
    let mut parts = key.split('|');
    let proto = parts.next()?.parse::<i32>().ok()?;
    let src_ip = parts.next()?;
    let src_port = parts.next()?.parse::<u16>().ok()?;
    let dst_ip = parts.next()?;
    let dst_port = parts.next()?.parse::<u16>().ok()?;
    if parts.next().is_some() || src_ip.is_empty() || dst_ip.is_empty() {
        return None;
    }
    Some((
        proto,
        src_ip.to_string(),
        src_port,
        dst_ip.to_string(),
        dst_port,
    ))
}

/// TTL-кэш вердиктов «поток разрешён / запрещён».
pub struct VerdictCache {
    ttl: Duration,
    cap: usize,
    entries: HashMap<String, (Instant, bool)>,
}

impl VerdictCache {
    pub fn new(ttl: Duration, cap: usize) -> Self {
        Self {
            ttl,
            cap: cap.max(1),
            entries: HashMap::new(),
        }
    }

    /// Свежий вердикт по ключу; протухшая запись выкидывается.
    pub fn get(&self, key: &str, now: Instant) -> Option<bool> {
        let (at, verdict) = self.entries.get(key)?;
        if now.saturating_duration_since(*at) >= self.ttl {
            return None;
        }
        Some(*verdict)
    }

    pub fn insert(&mut self, key: String, verdict: bool, now: Instant) {
        if self.entries.len() >= self.cap && !self.entries.contains_key(&key) {
            self.entries.clear();
        }
        self.entries.insert(key, (now, verdict));
    }

    /// Полный сброс (вызывается из `refreshAllowedUids()`).
    pub fn invalidate(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn verdicts() -> &'static Mutex<VerdictCache> {
    VERDICTS.get_or_init(|| Mutex::new(VerdictCache::new(VERDICT_TTL, VERDICT_CACHE_CAP)))
}

/// Сброс TTL-кэша (JNI-экспорт `ProxyNative.invalidateUidCache`).
pub fn invalidate_verdicts() {
    verdicts().lock().unwrap_or_else(|p| p.into_inner()).invalidate();
}

/// Вызывается из `JNI_OnLoad`: кэширует глобальную ссылку на класс сервиса и
/// проверяет, что Kotlin-метод существует (иначе фильтр молча всё бы дропал).
pub fn on_load(vm: &JavaVM) -> Result<(), String> {
    let mut env = vm.get_env().map_err(|e| format!("get_env: {e}"))?;
    let class = env.find_class(SERVICE_CLASS).map_err(|e| {
        let _ = env.exception_clear();
        format!("find_class {SERVICE_CLASS}: {e}")
    })?;
    env.get_static_method_id(&class, IS_UID_ALLOWED_NAME, IS_UID_ALLOWED_SIG)
        .map_err(|e| {
            let _ = env.exception_clear();
            format!("get_static_method_id {IS_UID_ALLOWED_NAME}: {e}")
        })?;
    let global = env
        .new_global_ref(&class)
        .map_err(|e| format!("new_global_ref: {e}"))?;
    CLASS_REF
        .set(global)
        .map_err(|_| "class ref already cached".to_string())
}

/// C-callback для `hev_socks5_tunnel_set_uid_filter`.
///
/// 1 — поток разрешён, 0 — DROP. Паника внутри не должна перелетать через
/// границу FFI: трактуем её как отказ.
pub extern "C" fn uid_filter_cb(
    proto: c_int,
    src_ip: *const c_char,
    src_port: u16,
    dst_ip: *const c_char,
    dst_port: u16,
) -> c_int {
    let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        filter_flow(proto, src_ip, src_port, dst_ip, dst_port)
    }))
    .unwrap_or(false);
    if verdict {
        1
    } else {
        0
    }
}

fn filter_flow(
    proto: c_int,
    src_ip: *const c_char,
    src_port: u16,
    dst_ip: *const c_char,
    dst_port: u16,
) -> bool {
    if src_ip.is_null() || dst_ip.is_null() {
        return false;
    }
    let src = match unsafe { CStr::from_ptr(src_ip) }.to_str() {
        Ok(s) => s,
        Err(_) => return false,
    };
    let dst = match unsafe { CStr::from_ptr(dst_ip) }.to_str() {
        Ok(s) => s,
        Err(_) => return false,
    };
    let key = flow_key(i32::from(proto), src, src_port, dst, dst_port);
    let now = Instant::now();
    {
        let cache = verdicts().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(verdict) = cache.get(&key, now) {
            return verdict;
        }
    }
    let verdict = ask_kotlin(proto, src, src_port, dst, dst_port);
    verdicts()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key, verdict, now);
    verdict
}

/// Спросить `ProxyVpnService.isUidAllowedStatic(...)` через JNI.
fn ask_kotlin(proto: c_int, src: &str, src_port: u16, dst: &str, dst_port: u16) -> bool {
    let vm_ptr = crate::VM_PTR.load(Ordering::SeqCst);
    if vm_ptr == 0 {
        return false;
    }
    let Ok(vm) = (unsafe { JavaVM::from_raw(vm_ptr as *mut jni::sys::JavaVM) }) else {
        return false;
    };
    let Ok(mut env) = vm.attach_current_thread_permanently() else {
        return false;
    };
    let Some(cached) = cached_method(&mut env) else {
        return false;
    };
    let Ok(src_j) = env.new_string(src) else {
        return false;
    };
    let Ok(dst_j) = env.new_string(dst) else {
        return false;
    };
    let args = [
        JValue::Int(i32::from(proto)).as_jni(),
        JValue::Object(&src_j).as_jni(),
        JValue::Int(i32::from(src_port)).as_jni(),
        JValue::Object(&dst_j).as_jni(),
        JValue::Int(i32::from(dst_port)).as_jni(),
    ];
    let class = unsafe { JClass::from_raw(cached.class) };
    let method = unsafe { JStaticMethodID::from_raw(cached.method) };
    let res = unsafe {
        env.call_static_method_unchecked(
            class,
            method,
            ReturnType::Primitive(Primitive::Boolean),
            &args,
        )
    };
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
        crate::log_line("UidFilter", "isUidAllowedStatic threw, drop flow");
        return false;
    }
    matches!(res.and_then(|v| v.z()), Ok(true))
}

/// Достать jclass/jmethodID из потокового кэша, при первом обращении — найти.
fn cached_method(env: &mut JNIEnv) -> Option<CachedMethod> {
    if let Some(cached) = METHOD_CACHE.with(|cell| *cell.borrow()) {
        return Some(cached);
    }
    let class_ref = CLASS_REF.get()?;
    let class = unsafe { JClass::from_raw(class_ref.as_raw()) };
    let mid = env
        .get_static_method_id(&class, IS_UID_ALLOWED_NAME, IS_UID_ALLOWED_SIG)
        .map_err(|e| {
            let _ = env.exception_clear();
            crate::log_line(
                "UidFilter",
                &format!("get_static_method_id {IS_UID_ALLOWED_NAME}: {e}"),
            );
        })
        .ok()?;
    let cached = CachedMethod {
        class: class_ref.as_raw(),
        method: mid.into_raw(),
    };
    METHOD_CACHE.with(|cell| *cell.borrow_mut() = Some(cached));
    Some(cached)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flow_key_roundtrip() {
        let key = flow_key(17, "10.0.0.2", 5353, "1.1.1.1", 53);
        assert_eq!(key, "17|10.0.0.2|5353|1.1.1.1|53");
        let (proto, src, sport, dst, dport) = parse_flow_key(&key).expect("ключ разбирается");
        assert_eq!((proto, src.as_str(), sport, dst.as_str(), dport), (17, "10.0.0.2", 5353, "1.1.1.1", 53));
    }

    #[test]
    fn flow_key_ipv6_roundtrip() {
        let key = flow_key(6, "fd00::1", 44321, "2001:db8::5", 443);
        let (proto, src, sport, dst, dport) = parse_flow_key(&key).expect("ipv6-ключ разбирается");
        assert_eq!(proto, 6);
        assert_eq!(src, "fd00::1");
        assert_eq!(sport, 44321);
        assert_eq!(dst, "2001:db8::5");
        assert_eq!(dport, 443);
    }

    #[test]
    fn flow_key_differs_by_every_field() {
        let base = flow_key(6, "10.0.0.2", 1000, "1.1.1.1", 443);
        assert_ne!(base, flow_key(17, "10.0.0.2", 1000, "1.1.1.1", 443));
        assert_ne!(base, flow_key(6, "10.0.0.3", 1000, "1.1.1.1", 443));
        assert_ne!(base, flow_key(6, "10.0.0.2", 1001, "1.1.1.1", 443));
        assert_ne!(base, flow_key(6, "10.0.0.2", 1000, "1.1.1.2", 443));
        assert_ne!(base, flow_key(6, "10.0.0.2", 1000, "1.1.1.1", 8443));
    }

    #[test]
    fn parse_flow_key_rejects_garbage() {
        assert!(parse_flow_key("").is_none());
        assert!(parse_flow_key("6|10.0.0.2|1000|1.1.1.1").is_none());
        assert!(parse_flow_key("6|10.0.0.2|1000|1.1.1.1|443|hmm").is_none());
        assert!(parse_flow_key("tcp|10.0.0.2|1000|1.1.1.1|443").is_none());
        assert!(parse_flow_key("6|10.0.0.2|abc|1.1.1.1|443").is_none());
        assert!(parse_flow_key("6||1000|1.1.1.1|443").is_none());
    }

    #[test]
    fn verdict_cache_hits_within_ttl_and_expires() {
        let t0 = Instant::now();
        let mut cache = VerdictCache::new(Duration::from_secs(8), 16);
        let key = flow_key(6, "10.0.0.2", 1000, "1.1.1.1", 443);
        assert_eq!(cache.get(&key, t0), None, "пустой кэш — промах");
        cache.insert(key.clone(), true, t0);
        assert_eq!(cache.get(&key, t0), Some(true));
        assert_eq!(cache.get(&key, t0 + Duration::from_secs(7)), Some(true));
        assert_eq!(
            cache.get(&key, t0 + Duration::from_secs(8)),
            None,
            "TTL истёк — вердикт перезапрашивается"
        );
    }

    #[test]
    fn verdict_cache_deny_is_cached_too() {
        let t0 = Instant::now();
        let mut cache = VerdictCache::new(Duration::from_secs(8), 16);
        let key = flow_key(17, "10.0.0.2", 5353, "1.1.1.1", 53);
        cache.insert(key.clone(), false, t0);
        assert_eq!(cache.get(&key, t0), Some(false));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn verdict_cache_invalidate_drops_everything() {
        let t0 = Instant::now();
        let mut cache = VerdictCache::new(Duration::from_secs(8), 16);
        cache.insert(flow_key(6, "10.0.0.2", 1, "1.1.1.1", 443), true, t0);
        cache.insert(flow_key(17, "10.0.0.2", 2, "1.1.1.1", 53), false, t0);
        assert_eq!(cache.len(), 2);
        cache.invalidate();
        assert!(cache.is_empty());
        assert_eq!(cache.get(&flow_key(6, "10.0.0.2", 1, "1.1.1.1", 443), t0), None);
    }

    #[test]
    fn verdict_cache_survives_overflow_without_growing() {
        let t0 = Instant::now();
        let mut cache = VerdictCache::new(Duration::from_secs(8), 4);
        for i in 0..10u16 {
            cache.insert(flow_key(6, "10.0.0.2", i, "1.1.1.1", 443), true, t0);
            assert!(cache.len() <= 4, "кэш ограничен: {}", cache.len());
        }
    }

    #[test]
    fn callback_denies_when_vm_is_absent() {
        // На хосте (и в Android до JNI_OnLoad) VM нет — фильтр обязан дропать.
        let src = std::ffi::CString::new("10.0.0.2").unwrap();
        let dst = std::ffi::CString::new("1.1.1.1").unwrap();
        let verdict = uid_filter_cb(6, src.as_ptr(), 1000, dst.as_ptr(), 443);
        assert_eq!(verdict, 0, "fail-closed: без VM поток запрещён");
    }

    #[test]
    fn callback_denies_null_pointers() {
        assert_eq!(uid_filter_cb(6, std::ptr::null(), 1000, std::ptr::null(), 443), 0);
    }
}
