//! Жизненный цикл сессии лога (28.11.26, PRP «Тихие вылеты»).
//!
//! Диагноз тихих вылетов показал: основной лог обнулялся на каждом старте,
//! и след обрыва прошлой сессии терялся. Теперь:
//! 1. Прошлая сессия переезжает в `<stem>.prev.log` (хранится ровно одна —
//!    предыдущий `.prev` удаляется, место не пухнет), текущая стартует чистой.
//! 2. Если в прошлой сессии нет маркера «=== стоп процесса» — приложение
//!    оборвалось (внешний kill, job-убийство, смерть webview без маркеров):
//!    на новом старте в лог пишется WARN с последней строкой прошлой сессии.
//! 3. Heartbeat-поток раз в минуту обновляет sidecar `<stem>.heartbeat`
//!    (pid + uptime). В ОСНОВНОЙ лог heartbeat НЕ пишется: строка раз в минуту —
//!    шум, а не событие (30.11.26). По sidecar восстанавливается окно смерти.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Маркер штатного выхода, который пишет `RunEvent::Exit` (plugin src/lib.rs).
/// Ищем подстроку — суффикс «(штатный выход)» может эволюционировать.
const CLEAN_EXIT_MARKER: &str = "=== стоп процесса";
/// Сколько хвоста `.prev.log` читаем для анализа (маркер и последняя строка
/// живут в самом конце; целиком большой файл не читаем).
const PREV_TAIL_BYTES: u64 = 64 * 1024;
/// Интервал heartbeat.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

static HEARTBEAT_STARTED: std::sync::Once = std::sync::Once::new();
static PROCESS_START: OnceLock<Instant> = OnceLock::new();

/// Итог анализа прошлой сессии.
#[derive(Default, Debug)]
pub struct SessionStart {
    /// Прошлая сессия кончилась без маркера штатного выхода.
    pub previous_abrupt: bool,
    /// Последняя непустая строка прошлой сессии (контекст: где оборвалась).
    pub last_line: Option<String>,
    /// Последний heartbeat прошлой сессии из sidecar (окно смерти ± интервал).
    pub last_heartbeat: Option<String>,
}

/// Путь `.prev.log` рядом с текущим: `repos_control.log` → `repos_control.prev.log`.
fn prev_path(path: &Path) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "log".to_string());
    path.with_file_name(format!("{stem}.prev.log"))
}

/// Sidecar heartbeat рядом с логом: `quant_bot.log` → `quant_bot.heartbeat`.
/// Отдельный файл, потому что минутная пульсация — состояние, а не событие:
/// основной лог должен содержать только то, что случилось.
fn heartbeat_path(path: &Path) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "log".to_string());
    path.with_file_name(format!("{stem}.heartbeat"))
}

/// Обновить sidecar heartbeat (tmp + rename: читатель не увидит половину
/// строки). Лог не трогаем.
pub(crate) fn write_heartbeat(log: &Path, line: &str) {
    let sidecar = heartbeat_path(log);
    if let Some(parent) = sidecar.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let tmp = sidecar.with_extension("heartbeat.tmp");
    if std::fs::write(&tmp, format!("{line}\n")).is_ok() {
        // Windows: rename поверх существующего может быть отвергнут — тогда
        // убираем старый sidecar и пробуем ещё раз (единственный писатель).
        if std::fs::rename(&tmp, &sidecar).is_err() {
            let _ = std::fs::remove_file(&sidecar);
            if std::fs::rename(&tmp, &sidecar).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

/// Прочитать последний heartbeat прошлой сессии (до первого тика новой).
fn read_heartbeat(log: &Path) -> Option<String> {
    std::fs::read_to_string(heartbeat_path(log))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Подготовка лог-файла к новой сессии: прошлая сессия уезжает в `.prev.log`,
/// анализируется на предмет обрыва. Вызывается ДО `fresh_file`.
///
/// Если переименовать не удалось (файл занят вторым инстансом) — остаёмся
/// на прежнем поведении (truncate), лог не является критическим барьером.
pub fn prepare_log_session(path: &Path) -> SessionStart {
    // Heartbeat прошлой сессии читаем ДО того, как новый поток перезапишет
    // sidecar. Старый sidecar удаляем: если новая сессия умрёт до первого
    // тика, пусть лучше не будет данных, чем чужая пульсация.
    let last_heartbeat = read_heartbeat(path);
    let _ = std::fs::remove_file(heartbeat_path(path));
    let prev = prev_path(path);
    // Храним ровно один .prev: старый архив прошлых запусков не нужен.
    let _ = std::fs::remove_file(&prev);
    let has_content = std::fs::metadata(path)
        .map(|m| m.len() > 0)
        .unwrap_or(false);
    if !has_content {
        return SessionStart {
            last_heartbeat,
            ..Default::default()
        };
    }
    if std::fs::rename(path, &prev).is_err() {
        return SessionStart {
            last_heartbeat,
            ..Default::default()
        };
    }
    let mut report = analyze_prev(&prev);
    report.last_heartbeat = last_heartbeat;
    report
}

/// Анализ хвоста прошлой сессии: был ли штатный выход, где оборвались.
fn analyze_prev(prev: &Path) -> SessionStart {
    let mut report = SessionStart::default();
    let Ok(meta) = std::fs::metadata(prev) else {
        return report;
    };
    let skip = meta.len().saturating_sub(PREV_TAIL_BYTES);
    let Ok(mut f) = std::fs::File::open(prev) else {
        return report;
    };
    if f.seek(SeekFrom::Start(skip)).is_err() {
        return report;
    }
    let mut raw = Vec::new();
    // lossy: битый UTF-8 в чужом/старом файле не отменяет анализ хвоста.
    if f.read_to_end(&mut raw).is_err() {
        return report;
    }
    let text = String::from_utf8_lossy(&raw);
    report.last_line = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .last()
        .map(|l| l.to_string());
    report.previous_abrupt = !text.contains(CLEAN_EXIT_MARKER);
    report
}

/// Записать WARN о оборванной прошлой сессии в свежий лог (после `fresh_file`,
/// когда LOG_FILE уже назначен: запись идёт обычным файловым конвейером).
pub fn report_previous_session(report: &SessionStart) {
    if !report.previous_abrupt {
        return;
    }
    let tail = match report.last_line.as_deref() {
        Some(line) => format!("последняя строка: {line}"),
        None => "прошлый лог пуст или нечитаем".to_string(),
    };
    let heartbeat = match report.last_heartbeat.as_deref() {
        Some(hb) => format!("; heartbeat: {hb}"),
        None => String::new(),
    };
    crate::logger::write_files(
        "WARN",
        &format!(
            "прошлая сессия оборвалась без штатного выхода (вероятен внешний kill); {tail}{heartbeat}"
        ),
    );
}

/// Heartbeat-поток: раз в минуту обновляет sidecar `<stem>.heartbeat`
/// (`[ts] pid=… uptime=…с`). В основной лог НЕ пишет — минутная пульсация
/// забивала файл (506 из 552 строк за сессию, 30.11.26). Sidecar даёт то же
/// окно смерти: последний heartbeat перед kill. Достаточно одного запуска за
/// процесс; поток-демон умирает вместе с процессом. Ошибка спавна не глотается
/// молча (stderr + работа без heartbeat).
pub fn start_heartbeat() {
    HEARTBEAT_STARTED.call_once(|| {
        let start = PROCESS_START.get_or_init(Instant::now);
        let spawned = std::thread::Builder::new()
            .name("log-heartbeat".to_string())
            .spawn(move || loop {
                if let Some(log) = crate::logger::log_file_path() {
                    let msg = format!(
                        "[{}] pid={} uptime={}с",
                        crate::logger::timestamp(),
                        std::process::id(),
                        start.elapsed().as_secs()
                    );
                    write_heartbeat(&log, &msg);
                }
                std::thread::sleep(HEARTBEAT_INTERVAL);
            });
        if let Err(e) = spawned {
            eprintln!("[log-collector] heartbeat-поток не запущен: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abrupt_prev_session_detected_with_last_line() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("app.log");
        std::fs::write(
            &log,
            "[t] [INFO] старт\n[t] [INFO] работа\n[t] [ERROR] что-то началось\n",
        )
        .unwrap();
        let report = prepare_log_session(&log);
        assert!(
            report.previous_abrupt,
            "нет маркера штатного выхода — обрыв"
        );
        assert_eq!(
            report.last_line.as_deref(),
            Some("[t] [ERROR] что-то началось"),
            "последняя непустая строка прошлой сессии сохранена"
        );
        let prev = tmp.path().join("app.prev.log");
        assert!(prev.exists(), "прошлая сессия переименована в .prev.log");
        assert!(
            !log.exists(),
            "текущий файл уехал в prev, место для новой сессии свободно"
        );
    }

    #[test]
    fn clean_prev_session_not_flagged() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("app.log");
        std::fs::write(
            &log,
            "[t] [INFO] старт\n[t] [INFO] === стоп процесса (штатный выход) ===\n",
        )
        .unwrap();
        let report = prepare_log_session(&log);
        assert!(
            !report.previous_abrupt,
            "маркер штатного выхода найден — WARN не нужен"
        );
    }

    #[test]
    fn old_prev_log_replaced_by_latest_session() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("app.log");
        let prev = tmp.path().join("app.prev.log");
        std::fs::write(&prev, "two sessions ago\n").unwrap();
        std::fs::write(&log, "latest session\n").unwrap();
        prepare_log_session(&log);
        let content = std::fs::read_to_string(&prev).unwrap();
        assert_eq!(
            content, "latest session\n",
            "хранится ровно один .prev — последний"
        );
        assert!(!content.contains("two sessions ago"));
    }

    #[test]
    fn empty_or_missing_log_is_silent_start() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("app.log");
        let report = prepare_log_session(&log);
        assert!(
            !report.previous_abrupt,
            "первый запуск вообще без лога — не обрыв"
        );
        std::fs::write(&log, "").unwrap();
        let report2 = prepare_log_session(&log);
        assert!(
            !report2.previous_abrupt,
            "пустой файл — не сессия, обрыва нет"
        );
    }

    #[test]
    fn prev_path_names_derive_from_log_name() {
        let dir = Path::new("D:/Programs/cargo-target/release");
        assert_eq!(
            prev_path(&dir.join("repos_control.log")),
            dir.join("repos_control.prev.log")
        );
        assert_eq!(prev_path(&dir.join("app")), dir.join("app.prev.log"));
    }

    #[test]
    fn heartbeat_path_names_derive_from_log_name() {
        let dir = Path::new("D:/x");
        assert_eq!(
            heartbeat_path(&dir.join("quant_bot.log")),
            dir.join("quant_bot.heartbeat")
        );
    }

    #[test]
    fn heartbeat_goes_to_sidecar_and_replaces_without_touching_log() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("app.log");
        let sidecar = tmp.path().join("app.heartbeat");
        write_heartbeat(&log, "[t] pid=1 uptime=0с");
        assert_eq!(
            std::fs::read_to_string(&sidecar).unwrap().trim(),
            "[t] pid=1 uptime=0с"
        );
        assert!(
            !log.exists(),
            "heartbeat не создаёт и не трогает основной лог"
        );
        write_heartbeat(&log, "[t2] pid=1 uptime=60с");
        let second = std::fs::read_to_string(&sidecar).unwrap();
        assert!(
            second.contains("uptime=60с"),
            "sidecar заменяется: {second}"
        );
        assert_eq!(
            second.lines().count(),
            1,
            "ровно одна строка, без накопления"
        );
    }

    #[test]
    fn abrupt_prev_session_carries_last_heartbeat() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("app.log");
        std::fs::write(&log, "[t] [INFO] работа\n").unwrap();
        std::fs::write(tmp.path().join("app.heartbeat"), "[t] pid=7 uptime=95с\n").unwrap();
        let report = prepare_log_session(&log);
        assert!(report.previous_abrupt, "маркера выхода нет — обрыв");
        assert_eq!(
            report.last_heartbeat.as_deref(),
            Some("[t] pid=7 uptime=95с"),
            "окно смерти берётся из sidecar"
        );
        assert!(
            !tmp.path().join("app.heartbeat").exists(),
            "sidecar прошлой сессии убран, чтобы не врать новой"
        );
    }
}
