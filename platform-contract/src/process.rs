//! Тихий запуск внешних процессов без консольного окна.
//!
//! ## Зачем это состояние вообще нужно (§00.2)
//! GUI-приложение (Tauri), спавнящее консольный exe (`powershell`, `cmd`,
//! `ffmpeg`…) через `std::process::Command` БЕЗ флага `CREATE_NO_WINDOW`,
//! получает видимое пустое окно консоли: процесс наследует десктоп, а
//! окна у родителя нет — Windows создаёт консоль сама. Доказанный
//! инцидент: «Показать QR» → выскакивало пустое окно PowerShell
//! (`infra/firewall.rs::run_powershell` в King Orch спавнил powershell
//! без флага).
//!
//! Лечится конструктивно, а не «где-то не забыть флаг»: ЕДИНАЯ точка
//! создания команды — [`silent_command`]. Она ставит
//! `CREATE_NO_WINDOW` (0x08000000) на Windows и ничего — на остальных
//! платформах (там механизма консольных окон у GUI-процесса нет).
//! Вызывающий код не выбирает флаг сам и не может его забыть.
//!
//! Ограничение контракта: для процессов, которым консоль НУЖНА
//! (интерактивный ввод юзера), хелпер неприменим — такой процесс
//! сознательно строится обычным `Command::new` мимо хелпера.

use std::process::Command;

/// Флаг создания процесса Windows: дочернему процессу не создаётся консоль.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Команда внешнего процесса без консольного окна.
///
/// На Windows ставит `CREATE_NO_WINDOW` через `creation_flags`
/// (`std::os::windows::process::CommandExt`); на Linux/macOS/Android —
/// обычный `Command` (флага не требуется).
pub fn silent_command<S: AsRef<std::ffi::OsStr>>(program: S) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_command_is_constructible() {
        // Конструирование не должно паниковать и не требует запуска.
        let _cmd = silent_command("definitely-not-a-real-binary-king-orch");
    }

    #[cfg(windows)]
    #[test]
    fn create_no_window_value_matches_windows() {
        // Значение флага — контракт Win32 (`CreateProcessW`): другой
        // бит дал бы другой процессный режим, а не «чуть другое окно».
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
    }
}
