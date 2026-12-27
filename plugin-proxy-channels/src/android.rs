//! JNI-мост тонкого Tauri-фасада к Android-контроллеру каналов.
//!
//! Хост (ProxyHydra Android) вызывает `plugin_proxy_channels::start()`,
//! который через `ChannelsController` запускает in-process proxy-only ядро
//! (`ChannelsForegroundService` + `libmihomo.so`). Пароль сессии остаётся
//! внутри Kotlin/JNI и никогда не попадает в `ChannelsStatus` или логи.

use jni::objects::{JClass, JObject, JString, JValue};
use jni::JavaVM;

const CONTROLLER: &str = "org.proxychannels.ChannelsController";

fn with_android<T>(
    f: impl FnOnce(&mut jni::JNIEnv, &JObject) -> Result<T, String>,
) -> Result<T, String> {
    let ctx = ndk_context::android_context();
    let vm = unsafe { JavaVM::from_raw(ctx.vm().cast()) }
        .map_err(|e| format!("Android JavaVM недоступна: {e}"))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|e| format!("attach JNI thread: {e}"))?;
    // context — глобальная ссылка на Application/Activity из ndk-context.
    let context = unsafe { JObject::from_raw(ctx.context() as jni::sys::jobject) };
    f(&mut env, &context)
}

fn load_class<'local>(
    env: &mut jni::JNIEnv<'local>,
    context: &JObject,
    class_name: &str,
) -> Result<JClass<'local>, String> {
    // FindClass с нативно привязанного потока может не видеть классы app-dex;
    // грузим через ClassLoader самого Context — гарантированно нужный загрузчик.
    let loader = env
        .call_method(context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])
        .and_then(|v| v.l())
        .map_err(|e| format!("Context.getClassLoader: {e}"))?;
    let name = env
        .new_string(class_name)
        .map_err(|e| format!("new_string class: {e}"))?;
    let cls = env
        .call_method(
            &loader,
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[JValue::Object(&name)],
        )
        .and_then(|v| v.l())
        .map_err(|e| format!("ClassLoader.loadClass({class_name}): {e}"))?;
    if cls.is_null() {
        return Err(format!("класс {class_name} не найден в APK"));
    }
    Ok(JClass::from(cls))
}

fn load_controller<'local>(
    env: &mut jni::JNIEnv<'local>,
    context: &JObject,
) -> Result<JClass<'local>, String> {
    load_class(env, context, CONTROLLER)
}

/// Если JNI-вызов оставил Java-исключение, очищаем его и возвращаем текст.
fn take_exception(env: &mut jni::JNIEnv, op: &str) -> Result<(), String> {
    if !env.exception_check().unwrap_or(false) {
        return Ok(());
    }
    let thrown = env.exception_occurred().ok();
    let _ = env.exception_clear();
    let mut detail: Option<String> = None;
    if let Some(ex) = thrown {
        if let Ok(v) = env.call_method(&ex, "toString", "()Ljava/lang/String;", &[]) {
            if let Ok(obj) = v.l() {
                if !obj.is_null() {
                    detail = {
                        let js = JString::from(obj);
                        env.get_string(&js).ok().map(|s| s.into())
                    };
                }
            }
        }
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
    }
    match detail {
        Some(d) if !d.is_empty() => Err(format!("{op}: {d}")),
        _ => Err(format!("{op}: Java exception")),
    }
}

fn call_with_strings(
    method: &str,
    sig: &str,
    args: &[&str],
) -> Result<(), String> {
    with_android(|env, context| {
        let class = load_controller(env, context)?;
        let mut local = Vec::with_capacity(args.len());
        for a in args {
            local.push(
                env.new_string(a)
                    .map_err(|e| format!("{method}: new_string: {e}"))?,
            );
        }
        let mut jargs: Vec<JValue> = Vec::with_capacity(local.len() + 1);
        jargs.push(JValue::Object(context));
        for s in &local {
            jargs.push(JValue::Object(s));
        }
        let res = env.call_static_method(&class, method, sig, &jargs);
        match res {
            Ok(_) => take_exception(env, method),
            Err(e) => match take_exception(env, method) {
                Err(java) => Err(format!("{java} (JNI: {e})")),
                Ok(()) => Err(format!("{method} JNI: {e}")),
            },
        }
    })
}

/// `ChannelsController.startProxyOnly(Context, activeChannel, mihomoYaml)`.
pub fn start_proxy_only(channel: &str, yaml: &str) -> Result<(), String> {
    call_with_strings(
        "startProxyOnly",
        "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)V",
        &[channel, yaml],
    )
}

/// `ChannelsController.stopProxyOnly(Context)`.
pub fn stop_proxy_only() -> Result<(), String> {
    call_with_strings("stopProxyOnly", "(Landroid/content/Context;)V", &[])
}

/// `ChannelsController.startByedpi(Context, activeChannel, argsCsv)` —
/// DPI-канал (ciadpi из jniLibs на loopback-порту без auth).
pub fn start_byedpi(channel: &str, args_csv: &str) -> Result<(), String> {
    call_with_strings(
        "startByedpi",
        "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)V",
        &[channel, args_csv],
    )
}

/// `ChannelsController.queryExternalSession(Context, package, timeoutMs)`
/// — вопрос к ProxyHydra Android по signature-AIDL. Возвращает сырой JSON
/// сессии (`{port,user,pass,active_channel}`) или None, если сервис не
/// доступен/не активен. Секреты наружу из вызывающего слоя не логируются.
pub fn query_external_session(package: &str, timeout_ms: i64) -> Result<Option<String>, String> {
    with_android(|env, context| {
        let class = load_controller(env, context)?;
        let pkg = env
            .new_string(package)
            .map_err(|e| format!("queryExternalSession: new_string: {e}"))?;
        let res = env.call_static_method(
            &class,
            "queryExternalSession",
            "(Landroid/content/Context;Ljava/lang/String;J)Ljava/lang/String;",
            &[
                JValue::Object(context),
                JValue::Object(&pkg),
                JValue::Long(timeout_ms),
            ],
        );
        let obj = match res {
            Ok(v) => match v.l() {
                Ok(o) => o,
                Err(e) => {
                    take_exception(env, "queryExternalSession")?;
                    return Err(format!("queryExternalSession JNI: {e}"));
                }
            },
            Err(e) => {
                return match take_exception(env, "queryExternalSession") {
                    Err(java) => Err(format!("{java} (JNI: {e})")),
                    Ok(()) => Err(format!("queryExternalSession JNI: {e}")),
                };
            }
        };
        take_exception(env, "queryExternalSession")?;
        if obj.is_null() {
            return Ok(None);
        }
        let text: String = {
            let js = JString::from(obj);
            env.get_string(&js)
                .map(|s| s.into())
                .map_err(|e| format!("queryExternalSession get_string: {e}"))?
        };
        Ok(Some(text))
    })
}

/// `ChannelsController.activeSessionJson(Context)` → сырой JSON сессии или None.
pub fn active_session_json() -> Result<Option<String>, String> {
    with_android(|env, context| {
        let class = load_controller(env, context)?;
        let res = env.call_static_method(
            &class,
            "activeSessionJson",
            "(Landroid/content/Context;)Ljava/lang/String;",
            &[JValue::Object(context)],
        );
        let obj = match res {
            Ok(v) => match v.l() {
                Ok(o) => o,
                Err(e) => {
                    take_exception(env, "activeSessionJson")?;
                    return Err(format!("activeSessionJson JNI: {e}"));
                }
            },
            Err(e) => {
                return match take_exception(env, "activeSessionJson") {
                    Err(java) => Err(format!("{java} (JNI: {e})")),
                    Ok(()) => Err(format!("activeSessionJson JNI: {e}")),
                };
            }
        };
        take_exception(env, "activeSessionJson")?;
        if obj.is_null() {
            return Ok(None);
        }
        let text: String = {
            let js = JString::from(obj);
            env.get_string(&js)
                .map(|s| s.into())
                .map_err(|e| format!("activeSessionJson get_string: {e}"))?
        };
        Ok(Some(text))
    })
}

// ===================== VPN / prefs / опциональные Kotlin-методы =====================

/// `ChannelsController.isProxyOnlyActive(Context)`.
pub fn is_proxy_only_active() -> Result<bool, String> {
    with_android(|env, context| {
        let class = load_controller(env, context)?;
        let res = env.call_static_method(
            &class,
            "isProxyOnlyActive",
            "(Landroid/content/Context;)Z",
            &[JValue::Object(context)],
        );
        match res {
            Ok(v) => {
                take_exception(env, "isProxyOnlyActive")?;
                v.z().map_err(|e| format!("isProxyOnlyActive: {e}"))
            }
            Err(e) => match take_exception(env, "isProxyOnlyActive") {
                Err(java) => Err(format!("{java} (JNI: {e})")),
                Ok(()) => Err(format!("isProxyOnlyActive JNI: {e}")),
            },
        }
    })
}

/// `ChannelsController.startVpn(Context, Collection<String>)`.
/// Пустой allowlist — fail-closed: Kotlin бросает IllegalArgumentException.
pub fn start_vpn(allowed_packages: &[String]) -> Result<(), String> {
    with_android(|env, context| {
        let class = load_controller(env, context)?;
        let list = env
            .new_object("java/util/ArrayList", "()V", &[])
            .map_err(|e| format!("startVpn: new ArrayList: {e}"))?;
        for pkg in allowed_packages {
            let s = env
                .new_string(pkg)
                .map_err(|e| format!("startVpn: new_string: {e}"))?;
            env.call_method(&list, "add", "(Ljava/lang/Object;)Z", &[JValue::Object(&s)])
                .map_err(|e| format!("startVpn: list.add: {e}"))?;
        }
        let res = env.call_static_method(
            &class,
            "startVpn",
            "(Landroid/content/Context;Ljava/util/Collection;)V",
            &[JValue::Object(context), JValue::Object(&list)],
        );
        match res {
            Ok(_) => take_exception(env, "startVpn"),
            Err(e) => match take_exception(env, "startVpn") {
                Err(java) => Err(format!("{java} (JNI: {e})")),
                Ok(()) => Err(format!("startVpn JNI: {e}")),
            },
        }
    })
}

/// `ChannelsController.stopVpn(Context)`.
pub fn stop_vpn() -> Result<(), String> {
    with_android(|env, context| {
        let class = load_controller(env, context)?;
        let res = env.call_static_method(
            &class,
            "stopVpn",
            "(Landroid/content/Context;)V",
            &[JValue::Object(context)],
        );
        match res {
            Ok(_) => take_exception(env, "stopVpn"),
            Err(e) => match take_exception(env, "stopVpn") {
                Err(java) => Err(format!("{java} (JNI: {e})")),
                Ok(()) => Err(format!("stopVpn JNI: {e}")),
            },
        }
    })
}

/// `ProxyVpnService.active` — companion-свойство `@Volatile Boolean active`.
pub fn is_vpn_active() -> Result<bool, String> {
    with_android(|env, context| {
        let class = load_class(env, context, "org.proxychannels.ProxyVpnService")?;
        let field = env
            .get_static_field(
                &class,
                "Companion",
                "Lorg/proxychannels/ProxyVpnService$Companion;",
            )
            .map_err(|e| format!("ProxyVpnService.Companion: {e}"))?;
        let companion = field
            .l()
            .map_err(|e| format!("ProxyVpnService.Companion: {e}"))?;
        if companion.is_null() {
            return Err(String::from("ProxyVpnService.Companion == null"));
        }
        let res = env.call_method(&companion, "getActive", "()Z", &[]);
        match res {
            Ok(v) => {
                take_exception(env, "ProxyVpnService.getActive")?;
                v.z().map_err(|e| format!("ProxyVpnService.getActive: {e}"))
            }
            Err(e) => match take_exception(env, "ProxyVpnService.getActive") {
                Err(java) => Err(format!("{java} (JNI: {e})")),
                Ok(()) => Err(format!("ProxyVpnService.getActive JNI: {e}")),
            },
        }
    })
}

/// SharedPreferences("proxy_channels") — те же настройки, что читает BootReceiver.
const PREFS_NAME: &str = "proxy_channels";

fn with_prefs<T>(
    f: impl FnOnce(&mut jni::JNIEnv, &JObject) -> Result<T, String>,
) -> Result<T, String> {
    with_android(|env, context| {
        let name = env
            .new_string(PREFS_NAME)
            .map_err(|e| format!("prefs: new_string: {e}"))?;
        let prefs = env
            .call_method(
                context,
                "getSharedPreferences",
                "(Ljava/lang/String;I)Landroid/content/SharedPreferences;",
                &[JValue::Object(&name), JValue::Int(0)],
            )
            .and_then(|v| v.l())
            .map_err(|e| format!("getSharedPreferences({PREFS_NAME}): {e}"))?;
        if prefs.is_null() {
            return Err(format!("getSharedPreferences({PREFS_NAME}) вернул null"));
        }
        f(env, &prefs)
    })
}

pub fn prefs_get_string(key: &str) -> Result<Option<String>, String> {
    with_prefs(|env, prefs| {
        let k = env
            .new_string(key)
            .map_err(|e| format!("prefs_get_string: new_string: {e}"))?;
        let null = JObject::null();
        let res = env.call_method(
            prefs,
            "getString",
            "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
            &[JValue::Object(&k), JValue::Object(&null)],
        );
        let obj = match res {
            Ok(v) => v.l().map_err(|e| format!("prefs.getString({key}): {e}"))?,
            Err(e) => return Err(format!("prefs.getString({key}): {e}")),
        };
        if obj.is_null() {
            return Ok(None);
        }
        let js = JString::from(obj);
        let text: String = env
            .get_string(&js)
            .map(|s| s.into())
            .map_err(|e| format!("prefs.getString({key}): {e}"))?;
        Ok(Some(text))
    })
}

pub fn prefs_get_bool(key: &str) -> Result<Option<bool>, String> {
    with_prefs(|env, prefs| {
        let k = env
            .new_string(key)
            .map_err(|e| format!("prefs_get_bool: new_string: {e}"))?;
        let res = env.call_method(
            prefs,
            "getBoolean",
            "(Ljava/lang/String;Z)Z",
            &[JValue::Object(&k), JValue::Bool(0)],
        );
        match res {
            Ok(v) => v
                .z()
                .map(Some)
                .map_err(|e| format!("prefs.getBoolean({key}): {e}")),
            Err(e) => Err(format!("prefs.getBoolean({key}): {e}")),
        }
    })
}

pub fn prefs_put_string(key: &str, value: &str) -> Result<(), String> {
    with_prefs(|env, prefs| {
        let k = env
            .new_string(key)
            .map_err(|e| format!("prefs_put_string: new_string: {e}"))?;
        let v = env
            .new_string(value)
            .map_err(|e| format!("prefs_put_string: new_string: {e}"))?;
        let editor = env
            .call_method(
                prefs,
                "edit",
                "()Landroid/content/SharedPreferences$Editor;",
                &[],
            )
            .and_then(|v| v.l())
            .map_err(|e| format!("prefs.edit: {e}"))?;
        if editor.is_null() {
            return Err(String::from("prefs.edit вернул null"));
        }
        env.call_method(
            &editor,
            "putString",
            "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/SharedPreferences$Editor;",
            &[JValue::Object(&k), JValue::Object(&v)],
        )
        .map_err(|e| format!("prefs.putString({key}): {e}"))?;
        env.call_method(&editor, "apply", "()V", &[])
            .map_err(|e| format!("prefs.apply({key}): {e}"))?;
        Ok(())
    })
}

pub fn prefs_put_bool(key: &str, value: bool) -> Result<(), String> {
    with_prefs(|env, prefs| {
        let k = env
            .new_string(key)
            .map_err(|e| format!("prefs_put_bool: new_string: {e}"))?;
        let editor = env
            .call_method(
                prefs,
                "edit",
                "()Landroid/content/SharedPreferences$Editor;",
                &[],
            )
            .and_then(|v| v.l())
            .map_err(|e| format!("prefs.edit: {e}"))?;
        if editor.is_null() {
            return Err(String::from("prefs.edit вернул null"));
        }
        env.call_method(
            &editor,
            "putBoolean",
            "(Ljava/lang/String;Z)Landroid/content/SharedPreferences$Editor;",
            &[JValue::Object(&k), JValue::Bool(u8::from(value))],
        )
        .map_err(|e| format!("prefs.putBoolean({key}): {e}"))?;
        env.call_method(&editor, "apply", "()V", &[])
            .map_err(|e| format!("prefs.apply({key}): {e}"))?;
        Ok(())
    })
}

/// Опциональный Kotlin-метод: `None` = метода нет в APK (честный supported:false).
fn call_optional_static_string(method: &str, sig: &str) -> Result<Option<String>, String> {
    with_android(|env, context| {
        let class = load_controller(env, context)?;
        let res = env.call_static_method(&class, method, sig, &[JValue::Object(context)]);
        match res {
            Ok(v) => {
                let obj = v.l().map_err(|e| format!("{method} JNI: {e}"))?;
                take_exception(env, method)?;
                if obj.is_null() {
                    return Ok(None);
                }
                let js = JString::from(obj);
                let text: String = env
                    .get_string(&js)
                    .map(|s| s.into())
                    .map_err(|e| format!("{method} get_string: {e}"))?;
                Ok(Some(text))
            }
            Err(e) => match take_exception(env, method) {
                Err(java) if java.contains("NoSuchMethodError") => Ok(None),
                Err(java) => Err(format!("{java} (JNI: {e})")),
                Ok(()) => Err(format!("{method} JNI: {e}")),
            },
        }
    })
}

/// Опциональный Kotlin-метод с boolean-результатом: `None` = метода нет в APK.
fn call_optional_static_bool(method: &str, sig: &str) -> Result<Option<bool>, String> {
    with_android(|env, context| {
        let class = load_controller(env, context)?;
        let res = env.call_static_method(&class, method, sig, &[JValue::Object(context)]);
        match res {
            Ok(v) => {
                take_exception(env, method)?;
                v.z().map(Some).map_err(|e| format!("{method}: {e}"))
            }
            Err(e) => match take_exception(env, method) {
                Err(java) if java.contains("NoSuchMethodError") => Ok(None),
                Err(java) => Err(format!("{java} (JNI: {e})")),
                Ok(()) => Err(format!("{method} JNI: {e}")),
            },
        }
    })
}

/// `ChannelsController.installedAppsJson(Context)` — список приложений для
/// allowlist. Метода пока нет в APK → `Ok(None)` (фасад честно скажет
/// supported:false и что именно нужно добавить на стороне Kotlin).
pub fn installed_apps_json() -> Result<Option<String>, String> {
    call_optional_static_string(
        "installedAppsJson",
        "(Landroid/content/Context;)Ljava/lang/String;",
    )
}

/// `ChannelsController.requestBatteryExemption(Context)` — запрос
/// игнорирования оптимизации батареи. Метода пока нет в APK → `Ok(None)`.
pub fn request_battery_exemption() -> Result<Option<bool>, String> {
    call_optional_static_bool(
        "requestBatteryExemption",
        "(Landroid/content/Context;)Z",
    )
}
