//! Flight Recorder: кольцевой буфер последних записей + сброс в постоянные
//! файлы дампа при ошибке/панике.
//!
//! В отличие от `<имя>.log` (обнуляется на старте сессии), crash-дамп живёт
//! МЕЖДУ запусками: если приложение упало и перезапустилось, логи сессии уже
//! обнулены, а дамп с контекстом сбоя остаётся (append, ротация ~1MB).
//!
//! Имена дампов — per-app (28.11.26): приложения стека делят общий target-dir,
//! и общий `crash_dump.log` вытеснялся чужими дампами (king_orch спамил
//! gateway-ERROR, 49 дампов/сутки). Дамп производный от имени лог-файла:
//! `repos_control.log` → `repos_control.crash.log` (ERROR/фронт) и
//! `repos_control.panic.log` (паники, отдельный файл — не вытесняется
//! ERROR-ротацией). Fallback для хостов без лог-файла: `crash_dump.log` /
//! `panic_dump.log` рядом с exe.
//!
//! Буфер наполняется из единого конвейера (`logger::write_regular`/`write_files`)
//! и из команд фронта (`add_breadcrumb`). Сброс происходит на `ERROR`, панике
//! и unhandledrejection — с полной хроникой того, что было перед сбоем.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

/// Ёмкость кольцевого буфера (последние записи сессии).
const BUFFER_CAPACITY: usize = 200;
/// Предел размера файла дампа до ротации.
const DUMP_MAX_BYTES: u64 = 1 * 1024 * 1024;
/// Не чаще одного дампа ошибки в этот интервал (дамп на панику — всегда).
const ERROR_DUMP_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

static BUFFER: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static DUMP_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
static PANIC_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
static LAST_ERROR_DUMP: Mutex<Option<Instant>> = Mutex::new(None);

fn lock<T>(guard: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    guard.lock().unwrap_or_else(|p| p.into_inner())
}

/// Имя приложения = stem лог-файла (SSOT: производное, без отдельного
/// состояния): `repos_control.log` → `repos_control`.
fn app_stem() -> Option<String> {
    crate::logger::log_file_path()?
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
}

/// Каталог лог-файла: дампы обязаны лежать рядом с логом того же приложения
/// (а не «где открылось» — resolve_log_file мог бы выбрать другой кандидат).
fn app_log_dir() -> Option<PathBuf> {
    crate::logger::log_file_path()?
        .parent()
        .map(Path::to_path_buf)
}

/// ERROR/фронт-дамп: `<stem>.crash.log` рядом с логом; fallback — старое имя.
fn dump_path() -> PathBuf {
    if let Some(p) = lock(&DUMP_PATH).as_ref().cloned() {
        return p;
    }
    let fallback_name = "crash_dump.log";
    let Some(dir) = app_log_dir() else {
        return crate::path::resolve_log_file(fallback_name);
    };
    match app_stem() {
        Some(stem) => dir.join(format!("{stem}.crash.log")),
        None => dir.join(fallback_name),
    }
}

/// Паник-дамп: `<stem>.panic.log` — отдельный файл, не участвует в ротации
/// ERROR-дампов (паника — главный след терминального сбоя, её не вытесняет
/// спам чужих ошибок).
fn panic_path() -> PathBuf {
    if let Some(p) = lock(&PANIC_PATH).as_ref().cloned() {
        return p;
    }
    let fallback_name = "panic_dump.log";
    let Some(dir) = app_log_dir() else {
        return crate::path::resolve_log_file(fallback_name);
    };
    match app_stem() {
        Some(stem) => dir.join(format!("{stem}.panic.log")),
        None => dir.join(fallback_name),
    }
}

/// Задать путь дампа (только для тестов; в рантайме резолвится автоматически).
#[cfg(test)]
pub fn set_dump_path(path: PathBuf) {
    *lock(&DUMP_PATH) = Some(path);
}

/// Задать путь паник-дампа (только для тестов).
#[cfg(test)]
pub fn set_panic_path(path: PathBuf) {
    *lock(&PANIC_PATH) = Some(path);
}

/// Положить строку в кольцевой буфер (старьё вытесняется).
pub fn push(line: &str) {
    let mut buf = lock(&BUFFER);
    if buf.len() >= BUFFER_CAPACITY {
        buf.pop_front();
    }
    buf.push_back(line.to_string());
}

/// Снимок буфера (порядок: от самой старой записи к свежей).
pub fn snapshot() -> Vec<String> {
    lock(&BUFFER).iter().cloned().collect()
}

/// Очистить буфер (старт новой сессии flight-данных).
pub fn clear() {
    lock(&BUFFER).clear();
}

fn append_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(content.as_bytes());
    }
}

/// Ротация: если файл превысил лимит — переименовать в `<name>.old`,
/// текущий начинает с чистого состояния (append переживает рестарты).
/// Архив ровно один: предыдущий `.old` удаляется (место не пухнет).
fn rotate_if_needed(path: &Path) {
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if size < DUMP_MAX_BYTES {
        return;
    }
    let old = path.with_extension("old");
    let _ = std::fs::remove_file(&old);
    let _ = std::fs::rename(path, &old);
}

fn header(trigger: &str) -> String {
    let version = env!("CARGO_PKG_VERSION");
    format!(
        "\n============== CRASH / ERROR DUMP ==============\n\
         Timestamp: {}\n\
         Trigger: {}\n\
         App version: {}\n\
         OS: {} | arch: {}\n",
        crate::logger::timestamp(),
        trigger,
        version,
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

/// Тело дампа: шапка + ring-буфер + доп. хроника.
///
/// `detail` — строка-описание самого сбоя (сообщение паники/ошибки);
/// `extra_lines` — доп. хроника (например, буфер breadcrumbs фронта),
/// вставляется ПОСЛЕ общего буфера, непосредственно перед ошибкой.
fn build_body(trigger: &str, detail: Option<&str>, extra_lines: &[String]) -> String {
    let buf = snapshot();
    let detail = detail.unwrap_or("");

    let mut body = header(trigger);
    body.push_str(&format!("Detail: {}\n", detail));
    body.push_str("-- кольцевой буфер (последние записи сессии) --\n");
    if buf.is_empty() {
        body.push_str("(пусто)\n");
    }
    for line in &buf {
        body.push_str(line);
        body.push('\n');
    }
    if !extra_lines.is_empty() {
        body.push_str("-- breadcrumbs фронта --\n");
        for line in extra_lines {
            body.push_str(line);
            body.push('\n');
        }
    }
    body.push_str("==============================================\n");
    body
}

/// Дамп в постоянный файл (`<stem>.crash.log`). Безопасна для вызова из
/// panic-hook: только файловый I/O.
pub fn dump(trigger: &str, detail: Option<&str>, extra_lines: &[String]) {
    let path = dump_path();
    rotate_if_needed(&path);
    append_file(&path, &build_body(trigger, detail, extra_lines));
}

/// Дамп на ERROR (rate-limited) — подробный cтек/локация прилагается.
pub fn dump_error(location: &str, bt: &str) {
    let detail = if bt.is_empty() {
        location.to_string()
    } else {
        format!("{}\nBacktrace:\n{}", location, bt)
    };
    let now = Instant::now();
    {
        let mut last = lock(&LAST_ERROR_DUMP);
        if let Some(t) = last.as_ref() {
            if now.duration_since(*t) < ERROR_DUMP_MIN_INTERVAL {
                return;
            }
        }
        *last = Some(now);
    }
    dump("ERROR", Some(&detail), &[]);
}

/// Дамп на панику — без rate-limit (терминальное событие). Пишется в ОТДЕЛЬНЫЙ
/// файл `<stem>.panic.log`: ERROR-ротация его не трогает, `.panic.old` максимум
/// один — паника не может быть вытеснена спамом ошибок.
pub fn dump_panic(detail: &str) {
    let path = panic_path();
    rotate_if_needed(&path);
    append_file(&path, &build_body("PANIC", Some(detail), &[]));
}

/// Дамп по отчёту с фронта (unhandledrejection / window.onerror).
/// В `extra_lines` фронт присылает свой буфер breadcrumbs.
pub fn dump_frontend(kind: &str, detail: &str, extra_lines: &[String]) {
    dump(kind, Some(detail), extra_lines);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Все тесты ниже работают с глобальным буфером/путём — сериализуем их.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn buffer_evicts_oldest() {
        let _g = lock(&TEST_LOCK);
        clear();
        for i in 0..(BUFFER_CAPACITY + 50) {
            push(&format!("line {}", i));
        }
        let snap = snapshot();
        assert_eq!(snap.len(), BUFFER_CAPACITY);
        assert_eq!(snap.first().map(|s| s.as_str()), Some("line 50"));
        assert_eq!(
            snap.last().map(|s| s.as_str()),
            Some(format!("line {}", BUFFER_CAPACITY + 49).as_str())
        );
    }

    #[test]
    fn rotation_moves_old_file_to_old_extension() {
        let _g = lock(&TEST_LOCK);
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("crash_dump.log");
        // «прошлый дамп» занимает больше лимита
        std::fs::write(&path, vec![b'x'; (DUMP_MAX_BYTES + 10) as usize]).unwrap();
        set_dump_path(path.clone());
        dump("TEST", Some("большой прошлый файл"), &[]);
        assert!(
            path.with_extension("old").exists(),
            "старый файл должен уехать в .old"
        );
        assert!(path.exists(), "текущий файл создан заново");
    }

    #[test]
    fn dump_contains_trigger_detail_and_buffer() {
        let _g = lock(&TEST_LOCK);
        clear();
        push("до ошибки: работало");
        push("до ошибки: ещё работало");
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("crash_dump.log");
        set_dump_path(path.clone());
        dump(
            "ERROR",
            Some("что-то сломалось"),
            &["[UI ACTION] клик".to_string()],
        );
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("Trigger: ERROR"));
        assert!(content.contains("Detail: что-то сломалось"));
        assert!(content.contains("до ошибки: работало"));
        assert!(content.contains("[UI ACTION] клик"));
    }

    #[test]
    fn panic_goes_to_separate_file_and_error_dump_stays_clean() {
        let _g = lock(&TEST_LOCK);
        clear();
        push("контекст перед паникой");
        let tmp = tempfile::tempdir().unwrap();
        let err_path = tmp.path().join("app.crash.log");
        let panic_path = tmp.path().join("app.panic.log");
        set_dump_path(err_path.clone());
        set_panic_path(panic_path.clone());
        dump("ERROR", Some("ошибка шлюза"), &[]);
        dump_panic("текст паники");
        let err = std::fs::read_to_string(&err_path).unwrap();
        let pan = std::fs::read_to_string(&panic_path).unwrap();
        assert!(err.contains("Trigger: ERROR") && !err.contains("Trigger: PANIC"));
        assert!(pan.contains("Trigger: PANIC") && pan.contains("текст паники"));
        assert!(
            pan.contains("контекст перед паникой"),
            "ring-буфер доступен и паник-дампу"
        );
        assert!(
            !err.contains("текст паники"),
            "паника не попадает в ERROR-дамп"
        );
        assert!(
            !pan.contains("ошибка шлюза"),
            "ERROR не попадает в паник-дамп"
        );
    }

    #[test]
    fn panic_file_rotates_into_single_old_archive() {
        let _g = lock(&TEST_LOCK);
        let tmp = tempfile::tempdir().unwrap();
        let panic_log = tmp.path().join("app.panic.log");
        // «прошлые паники» занимают больше лимита
        std::fs::write(&panic_log, vec![b'x'; (DUMP_MAX_BYTES + 10) as usize]).unwrap();
        set_panic_path(panic_log.clone());
        dump_panic("свежая паника");
        let old = panic_log.with_extension("old");
        assert!(old.exists(), "переполненный паник-лог уезжает в .panic.old");
        let current = std::fs::read_to_string(&panic_log).unwrap();
        assert!(
            current.contains("Trigger: PANIC"),
            "текущий файл начинается заново"
        );
        assert!(current.contains("свежая паника"));
    }

    #[test]
    fn per_app_names_derive_from_log_file_name() {
        let _g = lock(&TEST_LOCK);
        // Чистое имя: stem лога → `<stem>.crash.log` / `<stem>.panic.log` рядом с ним.
        fn names_for(log_name: &str) -> (String, String) {
            let stem = std::path::Path::new(log_name)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            (format!("{stem}.crash.log"), format!("{stem}.panic.log"))
        }
        assert_eq!(
            names_for("repos_control.log"),
            (
                "repos_control.crash.log".into(),
                "repos_control.panic.log".into()
            )
        );
        assert_eq!(
            names_for("king_orch.log"),
            ("king_orch.crash.log".into(), "king_orch.panic.log".into())
        );
        assert_eq!(
            names_for("app"),
            ("app.crash.log".into(), "app.panic.log".into()),
            "лог без расширения — stem всё равно есть"
        );
    }
}
