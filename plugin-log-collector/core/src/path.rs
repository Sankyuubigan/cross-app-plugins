//! Резолв путей плагина.
//!
//! - Лог-файл рядом с exe (`king_orch.log`): fallback CWD → temp (чтобы юзер мог
//!   скинуть файл, даже если exe не имеет прав на запись — Program Files).
//! - Dev-зеркало `test/last_logs.txt`: пишется ТОЛЬКО если существует каталог
//!   `test/` (dev-комплект). Ищем в CWD, затем от каталога exe вверх.

use std::path::PathBuf;
use std::sync::OnceLock;

/// Переопределение каталога лога (PRP 261128_0153 C5, Android-песочница):
/// exe-соседство на Android нерасширяемо (/system/bin), CWD/temp недоступны
/// приложению — хост задаёт реальный каталог песочницы (filesDir/logs) ДО
/// early_init. First-wins: повторные вызовы игнорируются.
static LOG_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// Задать каталог лог-файла (первый кандидат резолва). После первого вызова
/// (или после первого ensure_log_file) изменения невозможны — это состояние,
/// а не подбрасываемая на каждом шагу догадка.
pub fn set_log_dir(dir: PathBuf) {
    if LOG_DIR_OVERRIDE.set(dir).is_err() {
        log::warn!("[logs] повторный set_log_dir проигнорирован (first-wins)");
    }
}

/// Переопределение dev-зеркала `last_logs.txt` (хост знает СВОЙ корень
/// проекта). Раньше зеркало резолвилось только от exe/CWD, и при общем кэше
/// сборки (`D:\Programs\cargo-target\release`) оно попадало в чужую папку
/// `test/` — все приложения писали в один файл (инцидент 02.12.26).
/// First-wins, как у `set_log_dir`.
static LAST_LOGS_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// Задать точный путь файла dev-зеркала ДО `early_init`. Хост передаёт свой
/// `<проект>/test/last_logs.txt`; каталог создаётся при необходимости.
pub fn set_last_logs_file(path: PathBuf) {
    if LAST_LOGS_OVERRIDE.set(path).is_err() {
        log::warn!("[logs] повторный set_last_logs_file проигнорирован (first-wins)");
    }
}

pub fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
}

/// Кандидаты пути лог-файла в порядке приоритета (чистая функция — тестируется
/// без глобального стейта): override → exe-соседство → CWD → temp.
fn candidate_paths(name: &str, override_dir: Option<&std::path::Path>) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = override_dir {
        candidates.push(dir.join(name));
    }
    if let Some(dir) = exe_dir() {
        let p = dir.join(name);
        if !candidates.contains(&p) {
            candidates.push(p);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let p = cwd.join(name);
        if !candidates.contains(&p) {
            candidates.push(p);
        }
    }
    let temp = std::env::temp_dir().join(name);
    if !candidates.contains(&temp) {
        candidates.push(temp);
    }
    candidates
}

/// Резолв файла лога рядом с exe. Первый путь, который удалось открыть на
/// дозапись (создавая файл при необходимости), становится итоговым.
pub fn resolve_log_file(name: &str) -> PathBuf {
    let candidates = candidate_paths(name, LOG_DIR_OVERRIDE.get().map(|p| p.as_path()));

    candidates
        .into_iter()
        .find(|p| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .is_ok()
        })
        .unwrap_or_else(|| std::env::temp_dir().join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Override-каталог — ПЕРВЫЙ кандидат резолва, exe/CWD/temp — следом
    /// (порядок приоритета, без глобального стейта).
    #[test]
    fn override_dir_is_first_candidate() {
        let override_dir = std::path::Path::new("D:\\tmp\\sandbox-logs");
        let candidates = candidate_paths("king_orch.log", Some(override_dir));
        assert_eq!(candidates[0], override_dir.join("king_orch.log"));
        // Остальные кандидаты не дублируются и идут в контрактом порядке.
        assert!(candidates.len() >= 2);
        let rest: Vec<&PathBuf> = candidates[1..].iter().collect();
        let expected = override_dir.join("king_orch.log");
        assert!(rest.iter().all(|p| **p != expected));
    }

    /// Без override порядок прежний: exe → CWD → temp (десктоп не меняется).
    #[test]
    fn no_override_keeps_legacy_order() {
        let candidates = candidate_paths("king_orch.log", None);
        let exe_first = exe_dir().map(|d| d.join("king_orch.log"));
        if let Some(expected) = exe_first {
            assert_eq!(candidates[0], expected);
        }
    }
}

/// Dev-зеркало: `test/last_logs.txt` ТОЛЬКО если существует каталог `test/`
/// (CWD первым, затем подъём от каталога exe). Иначе `None`.
/// Явный `set_last_logs_file` имеет абсолютный приоритет.
pub fn resolve_last_logs_file() -> Option<PathBuf> {
    if let Some(path) = LAST_LOGS_OVERRIDE.get() {
        // Хост сказал точный путь — доверяем ему (каталог создаём сами:
        // упакованное приложение или чистая машина могут не иметь test/).
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        return Some(path.clone());
    }
    if let Ok(cwd) = std::env::current_dir() {
        let dir = cwd.join("test");
        if dir.is_dir() {
            return Some(dir.join("last_logs.txt"));
        }
    }
    let mut dir = exe_dir()?;
    loop {
        let candidate = dir.join("test");
        if candidate.is_dir() {
            return Some(candidate.join("last_logs.txt"));
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

