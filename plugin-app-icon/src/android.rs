//! JNI-мост фасада к Android-хелперу `org.appicon.AppIconHelper`.
//!
//! Класс лежит в AAR-модуле плагина (`android/`), поэтому грузим его через
//! `context.getClassLoader()` (а не `FindClass` — с нативного потока он не
//! видит app-dex и падает `ClassNotFoundException`). В release хоста включён R8
//! — `consumer-rules.pro` плагина держит класс целиком.
//!
//! Протокол минимальный: строки CSV суффиксов alias'ов (`.AppIconDefault`).

use jni::objects::{JClass, JObject, JString, JValue};
use jni::JavaVM;

const HELPER: &str = "org.appicon.AppIconHelper";

fn with_android<T>(
    f: impl FnOnce(&mut jni::JNIEnv, &JObject) -> Result<T, String>,
) -> Result<T, String> {
    let ctx = ndk_context::android_context();
    let vm = unsafe { JavaVM::from_raw(ctx.vm().cast()) }
        .map_err(|e| format!("Android JavaVM недоступна: {e}"))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|e| format!("attach JNI thread: {e}"))?;
    let context = unsafe { JObject::from_raw(ctx.context() as jni::sys::jobject) };
    f(&mut env, &context)
}

fn load_class<'local>(
    env: &mut jni::JNIEnv<'local>,
    context: &JObject,
    class_name: &str,
) -> Result<JClass<'local>, String> {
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
                    let js = JString::from(obj);
                    detail = env.get_string(&js).ok().map(|s| s.into());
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

/// `AppIconHelper.getEnabledAlias(Context, aliasesCsv)` → включённый alias
/// (или None, если ни один не включён явно / все по умолчанию).
pub fn get_enabled_alias(aliases_csv: &str) -> Result<Option<String>, String> {
    with_android(|env, context| {
        let class = load_class(env, context, HELPER)?;
        let csv = env
            .new_string(aliases_csv)
            .map_err(|e| format!("new_string aliasesCsv: {e}"))?;
        let res = env.call_static_method(
            &class,
            "getEnabledAlias",
            "(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;",
            &[JValue::Object(context), JValue::Object(&csv)],
        );
        let value = match res {
            Ok(v) => {
                take_exception(env, "getEnabledAlias")?;
                v
            }
            Err(e) => match take_exception(env, "getEnabledAlias") {
                Err(java) => return Err(format!("{java} (JNI: {e})")),
                Ok(()) => return Err(format!("getEnabledAlias JNI: {e}")),
            },
        };
        let obj = value.l().map_err(|e| format!("getEnabledAlias l(): {e}"))?;
        if obj.is_null() {
            return Ok(None);
        }
        let js = JString::from(obj);
        let s: String = env
            .get_string(&js)
            .map_err(|e| format!("getEnabledAlias get_string: {e}"))?
            .into();
        if s.is_empty() {
            Ok(None)
        } else {
            Ok(Some(s))
        }
    })
}

/// `AppIconHelper.switchTo(Context, targetSuffix, allCsv)` → true, если
/// состояние изменилось (включён новый alias и выключены прежние).
pub fn switch_to(target_suffix: &str, all_csv: &str) -> Result<bool, String> {
    with_android(|env, context| {
        let class = load_class(env, context, HELPER)?;
        let target = env
            .new_string(target_suffix)
            .map_err(|e| format!("new_string target: {e}"))?;
        let all = env
            .new_string(all_csv)
            .map_err(|e| format!("new_string all: {e}"))?;
        let res = env.call_static_method(
            &class,
            "switchTo",
            "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)Z",
            &[
                JValue::Object(context),
                JValue::Object(&target),
                JValue::Object(&all),
            ],
        );
        match res {
            Ok(v) => {
                take_exception(env, "switchTo")?;
                v.z().map_err(|e| format!("switchTo z(): {e}"))
            }
            Err(e) => match take_exception(env, "switchTo") {
                Err(java) => Err(format!("{java} (JNI: {e})")),
                Ok(()) => Err(format!("switchTo JNI: {e}")),
            },
        }
    })
}
