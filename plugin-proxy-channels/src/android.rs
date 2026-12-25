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

fn load_controller<'local>(
    env: &mut jni::JNIEnv<'local>,
    context: &JObject,
) -> Result<JClass<'local>, String> {
    // FindClass с нативно привязанного потока может не видеть классы app-dex;
    // грузим через ClassLoader самого Context — гарантированно нужный загрузчик.
    let loader = env
        .call_method(context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])
        .and_then(|v| v.l())
        .map_err(|e| format!("Context.getClassLoader: {e}"))?;
    let name = env
        .new_string(CONTROLLER)
        .map_err(|e| format!("new_string class: {e}"))?;
    let cls = env
        .call_method(
            &loader,
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[JValue::Object(&name)],
        )
        .and_then(|v| v.l())
        .map_err(|e| format!("ClassLoader.loadClass({CONTROLLER}): {e}"))?;
    if cls.is_null() {
        return Err(format!("класс {CONTROLLER} не найден в APK"));
    }
    Ok(JClass::from(cls))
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
