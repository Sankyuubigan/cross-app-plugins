//! (реэкспорт-шим) Утилиты жизненного цикла процессов движков вынесены в
//! общий крейт `engine-proc-util` (SSOT, PRP 261128_0153 A3.3): деревобезопасный
//! `kill_process_tree` (+wait) и per-instance `JobGuard` — все символы доступны
//! по прежнему пути `crate::process_util::*` (dialog/stt/tts импортируют
//! `use crate::process_util::{kill_process_tree, JobGuard}` без изменений).
//!
//! Локально осталась только crispasr-специфика [`engine_running`] — проверка
//! живого движка ПО ИМЕНИ ОБРАЗА (tasklist/pgrep) для внятной ошибки при
//! установке поверх работающего движка; SSOT работает по PID-реестру и имён
//! образов не знает. Прежняя копия `kill_active_engines` (taskkill /IM
//! crispasr.exe) удалена как мёртвый код: каллеров в ядре, фасаде и хосте нет
//! (проверено rg 28.11.26); убийство по имени образа — антипаттерн правил
//! хоста (AGENTS.md §0.3), PID-путь SSOT покрывает живые сценарии.

pub use engine_proc_util::{kill_process_tree, JobGuard};

/// Проверяет, запущен ли в системе хотя бы один процесс движка (по имени образа).
/// Нужна для внятной ошибки при установке поверх работающего движка.
pub fn engine_running() -> bool {
    #[cfg(windows)]
    {
        match std::process::Command::new("tasklist")
            .args(["/NH", "/FI", "IMAGENAME eq crispasr.exe"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output()
        {
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stdout);
                // В строке «INFO: No tasks...» тоже есть «crispasr.exe» (условие фильтра),
                // поэтому проверяем именно имя образа в начале строки процесса.
                text.lines().any(|line| {
                    line.split_whitespace()
                        .next()
                        .map(|w| w.eq_ignore_ascii_case("crispasr.exe"))
                        .unwrap_or(false)
                })
            }
            Err(_) => false,
        }
    }
    #[cfg(not(windows))]
    {
        matches!(
            std::process::Command::new("pgrep")
                .args(["-f", "crispasr"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status(),
            Ok(s) if s.success()
        )
    }
}
