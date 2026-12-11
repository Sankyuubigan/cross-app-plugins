//! Tauri-команды плагина.

use serde_json::Value;
use tauri::command;

use crate::error_reporting::JsErrorReport;

/// Разрешённый путь dev-зеркала `test/last_logs.txt` (или пустая строка,
/// если dev-комплект не найден). Показывается во вкладке «Логи».
#[command]
pub(crate) fn get_last_logs_path() -> String {
    crate::logger::last_logs_path()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Хвост лога текущей сессии (последние `max_lines` непустых строк) — историю
/// для вкладки «Логи», которая появилась раньше, чем подписался вебвью.
#[command]
pub(crate) fn read_log_tail(max_lines: usize) -> String {
    crate::logger::read_tail(max_lines)
}

/// Путь exe-файла лога (`king_orch.log`) или null.
#[command]
pub(crate) fn get_log_file_path() -> Option<String> {
    crate::logger::log_file_path().map(|p| p.to_string_lossy().to_string())
}

/// Запись строки лога из frontend через единый логгер.
/// `level` — любая короткая метка (FE, WARN, ERROR…).
#[command]
pub(crate) fn log_frontend_event(level: String, msg: String) {
    crate::logger::write_regular(&level, &msg);
}

/// Аналитическое событие (проверяет флаги reporting + events).
#[command]
pub(crate) fn track_event(name: String, props: Option<Value>) -> Result<(), String> {
    if let Some(p) = &props {
        if !p.is_object() {
            return Err("props must be a JSON object".to_string());
        }
    }
    crate::error_reporting::track_event(&name, props);
    Ok(())
}

/// Ошибка с фронта (window.onerror / unhandledrejection и т.п.).
#[command]
pub(crate) fn track_error(
    error_type: String,
    message: String,
    stack: Option<String>,
    severity: Option<String>,
    kind: Option<String>,
    breadcrumbs: Option<Vec<String>>,
) {
    crate::error_reporting::report_js(JsErrorReport {
        error_type,
        message,
        stack,
        severity: severity.unwrap_or_default(),
        kind: kind.unwrap_or_default(),
        breadcrumbs,
    });
}

/// Необработанная ошибка фронта: сброс контекста (breadcrumbs) в постоянный
/// `crash_dump.log` + запись в лог сессии + облачный отчёт (если включено).
#[command]
pub(crate) fn dump_frontend_error(
    error_type: String,
    message: String,
    stack: Option<String>,
    breadcrumbs: Option<Vec<String>>,
) {
    crate::logger::write_regular("FE-CRASH", &message);
    let crumbs = breadcrumbs.unwrap_or_default();
    crate::flight::dump_frontend(&error_type, &message, &crumbs);
    crate::error_reporting::report_js(JsErrorReport {
        error_type,
        message,
        stack,
        severity: "fatal".to_string(),
        kind: "unhandled".to_string(),
        breadcrumbs: Some(crumbs),
    });
}

/// Рантайм-переключатель облачной отправки (флаг `allow_error_reports` хоста —
/// единственный источник правды, плагин лишь исполняет).
#[command]
pub(crate) fn set_reporting_enabled(enabled: bool) {
    crate::error_reporting::set_enabled(enabled);
}

/// Запись текста лога в файл, который выбрал юзер в диалоге сохранения.
///
/// На Android диалог «Сохранить как» — это `ACTION_CREATE_DOCUMENT`, он
/// возвращает НЕ путь, а SAF-документ `content://…` (доказано:
/// `tauri-plugin-dialog/android/.../DialogPlugin.kt`, `callResult.put("file",
/// uri.toString())`). `std::fs::write` по такой строке молча не пишет:
/// DocumentsUI файл уже СОЗДАЛ (пустой) и он остаётся 0 байт — ровно этот
/// дефект владелец видел в `Download/Nagram/king_orch_logs_*.txt`. Поэтому
/// `content://` пишем через SAF-мост плагина android-fs; `std::fs` остаётся
/// для обычных путей (десктоп и явные пути).
#[command]
pub(crate) async fn save_logs_file(
    app: tauri::AppHandle,
    path: String,
    content: String,
) -> Result<(), String> {
    if path.starts_with("content://") {
        return write_saf_document(&app, &path, content.as_bytes()).await;
    }
    std::fs::write(&path, content).map_err(|e| format!("не удалось сохранить логи: {e}"))
}

/// Запись байтов в SAF-документ (`content://`) через мост android-fs.
/// На не-Android честный отказ: такой URI там неоткуда взять.
///
/// Асинхронно, потому что `AndroidFs::write` в крейте помечен `#[maybe_async]`:
/// его sync-вариант блокирует вызвавший поток на `run_mobile_plugin`, дожидаясь
/// Kotlin-корутины. Собственные команды плагина (`cmds/mod.rs`) по этой же
/// причине объявлены `async` и берут `android_fs_async()` — идём тем же путём.
#[cfg(target_os = "android")]
async fn write_saf_document(app: &tauri::AppHandle, uri: &str, bytes: &[u8]) -> Result<(), String> {
    use tauri_plugin_android_fs::{AndroidFsExt, FsUri};
    let fs_uri = FsUri::from_uri(uri);
    app.android_fs_async()
        .write(&fs_uri, bytes)
        .await
        .map_err(|e| format!("не удалось записать логи в выбранный документ: {e}"))
}

#[cfg(not(target_os = "android"))]
async fn write_saf_document(
    _app: &tauri::AppHandle,
    uri: &str,
    _bytes: &[u8],
) -> Result<(), String> {
    Err(format!(
        "запись в документ {uri} через SAF поддерживается только на Android"
    ))
}

/// Поделиться файлом логов системным шитом (Telegram, почта, мессенджеры).
///
/// Буфер панели — источник, а не сам `king_orch.log`: пользователь делится
/// тем, что видит, и файл получает читаемое имя с датой. Сама механика —
/// `share_text_impl` (единый примитив шаринга текстового файла плагина).
#[command]
pub(crate) async fn share_logs_file(
    app: tauri::AppHandle,
    content: String,
) -> Result<String, String> {
    if content.trim().is_empty() {
        // Пустой буфер — не «поделиться пустотой»: честный отказ, чтобы юзер
        // не отправил собеседнику 0-байтный файл (дефект экспорта уже был).
        return Err("логи пусты — делиться нечем".to_string());
    }
    let name = format!(
        "king_orch_logs_{}.txt",
        chrono::Local::now().format("%Y-%m-%d_%H%M%S")
    );
    share_text_impl(&app, &content, &name, "text/plain", "logs_share").await
}

/// Поделиться произвольным текстовым содержимым файлом с именем и MIME
/// вызывающего (переписка .md, отчёты и т.п.). Тот же примитив, что у логов:
/// файл кладётся в кэш приложения и уходит в системный share-sheet через
/// content-provider; Web Share API в Android WebView для файлов недоступен
/// (`canShare({files}) === false`, доказано на живом устройстве 11.12.2026),
/// поэтому фронт зовёт эту команду, а не `navigator.share`.
#[command]
pub(crate) async fn share_text_file(
    app: tauri::AppHandle,
    content: String,
    file_name: String,
    mime: String,
) -> Result<String, String> {
    if content.trim().is_empty() {
        return Err("нечего отправлять: содержимое пусто".to_string());
    }
    // Имя файла приходит с фронта — оно не должно выходить за каталог кэша:
    // только имя файла, без сепараторов пути.
    let name = std::path::Path::new(&file_name)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| "некорректное имя файла для шаринга".to_string())?;
    share_text_impl(&app, &content, &name, &mime, "text_share").await
}

/// Единый примитив системного шаринга текстового файла: запись в кэш
/// приложения (`<cache>/<dir>/<name>`), регистрация в custom-file-provider
/// и `opener().share_file` (ACTION_SEND). Файл именно в кэше: `share` не
/// требует разрешений, а принимающее приложение читает его через наш
/// content-provider. Возвращает имя переданного файла.
#[cfg(target_os = "android")]
async fn share_text_impl(
    app: &tauri::AppHandle,
    content: &str,
    name: &str,
    mime: &str,
    dir: &str,
) -> Result<String, String> {
    use std::io::Write as _;
    use tauri::Manager;
    use tauri_plugin_android_fs::{AndroidFsExt, CustomFile};

    let cache_dir = app
        .path()
        .app_cache_dir()
        .map_err(|e| format!("не удалось получить каталог кэша: {e}"))?
        .join(dir);
    std::fs::create_dir_all(&cache_dir)
        .map_err(|e| format!("не удалось создать каталог для файла: {e}"))?;

    let path = cache_dir.join(name);
    let mut file =
        std::fs::File::create(&path).map_err(|e| format!("не удалось создать файл: {e}"))?;
    file.write_all(content.as_bytes())
        .and_then(|_| file.flush())
        .map_err(|e| format!("не удалось записать файл: {e}"))?;
    let len = file
        .metadata()
        .map(|m| m.len())
        .map_err(|e| format!("не удалось прочитать размер файла: {e}"))?;
    drop(file);

    let fs = app.android_fs_async();
    // Провайдер читает файл по требованию принимающего приложения: сам файл
    // уже на диске, дескриптор отдаём свежий на каждый open.
    let open_path = path.clone();
    let uri = fs
        .register_simple_readonly_custom_file(
            name.to_string(),
            Some(mime.to_string()),
            Some(len),
            None,
            move || std::fs::File::open(&open_path).map(CustomFile::from_file),
        )
        .map_err(|e| format!("не удалось подготовить файл к отправке: {e}"))?;

    fs.opener().share_file(&uri).await.map_err(|e| {
        // URI живёт до конца процесса, но раз шаринг не открылся — освобождаем
        // запись провайдера, чтобы повтор не копил висячие регистрации.
        let _ = fs.unregister_simple_custom_file(&uri);
        format!("не удалось открыть системный выбор приложения: {e}")
    })?;

    Ok(name.to_string())
}

#[cfg(not(target_os = "android"))]
async fn share_text_impl(
    _app: &tauri::AppHandle,
    _content: &str,
    _name: &str,
    _mime: &str,
    _dir: &str,
) -> Result<String, String> {
    // Десктоп: системного share-sheet нет, а второй путь сохранения уже
    // существует — диалог «Сохранить» (save_logs_file). Второй механизм
    // не строим (§0.7).
    Err("системный шаринг файлов есть только на Android — используйте «Сохранить»".to_string())
}

/// Поддерживает ли платформа системный шаринг файлов (кнопка в панели).
/// Компиляционная константа, а не рантайм-детект: на десктопе механики нет.
#[command]
pub(crate) fn logs_share_supported() -> bool {
    cfg!(target_os = "android")
}
