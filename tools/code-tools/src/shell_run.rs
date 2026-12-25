//! Параллельный запуск процесса с чтением труб на лету (C1, C17, C16 спеца 06).
//! Вынесено из `shell.rs`, чтобы файл не разрастался: здесь — движок `run_command`,
//! декодирование OEM 866 и детект `&`-цепочек.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::contract::ToolError;

#[cfg(windows)]
mod win_diag {
    use std::ffi::c_void;

    type HANDLE = *mut c_void;
    type DWORD = u32;
    type BOOL = i32;

    const SEM_FAILCRITICALERRORS: DWORD = 0x0001;
    const SEM_NOGPFAULTERRORBOX: DWORD = 0x0002;
    const SEM_NOOPENFILEERRORBOX: DWORD = 0x8000;
    const UOI_NAME: i32 = 2;

    #[link(name = "user32")]
    extern "system" {
        fn SetErrorMode(u_mode: DWORD) -> DWORD;
        fn GetCurrentThreadId() -> DWORD;
        fn GetThreadDesktop(thread_id: DWORD) -> HANDLE;
        fn GetUserObjectInformationW(
            h_obj: HANDLE,
            n_index: i32,
            pv_info: *mut c_void,
            n_length: DWORD,
            lpn_length_needed: *mut DWORD,
        ) -> BOOL;
    }

    /// R58: в headless-процессе (fleet-worker/fleet-lead и CLI-тулы) никаких
    /// системных диалогов о критических ошибках/DLL/файлах.
    pub fn disable_error_dialogs() {
        unsafe {
            SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
        }
    }

    /// Имя десктопа текущего потока (для структурного лога 0xC0000142).
    pub fn desktop_name() -> String {
        unsafe {
            let handle = GetThreadDesktop(GetCurrentThreadId());
            if handle.is_null() {
                return "unknown".to_string();
            }
            let mut buf = [0u16; 256];
            let mut needed = 0u32;
            if GetUserObjectInformationW(
                handle,
                UOI_NAME,
                buf.as_mut_ptr() as *mut c_void,
                (buf.len() * 2) as DWORD,
                &mut needed,
            ) != 0
            {
                let len = (needed as usize / 2).min(buf.len());
                let end = buf[..len].iter().position(|&c| c == 0).unwrap_or(len);
                String::from_utf16_lossy(&buf[..end])
            } else {
                "unknown".to_string()
            }
        }
    }
}



/// Потолок памяти на поток чтения (2 МБ): дальше — голова+хвост (C1 спеца 06).
pub(crate) const COND_CAP_BYTES: usize = 2 * 1024 * 1024;
const CHUNK_BYTES: usize = 8192;
const HEAD_BYTES: usize = COND_CAP_BYTES / 2;

/// Найти исполняемый файл в PATH (на Windows npm/cargo — это npm.cmd и т.п.).
fn resolve_executable(program: &str) -> String {
    if !cfg!(windows) {
        return program.to_string();
    }
    let mut candidates: Vec<String> = vec![program.to_string()];
    let has_ext = Path::new(program).extension().is_some();
    if !has_ext {
        candidates.insert(0, format!("{}.cmd", program));
        candidates.insert(1, format!("{}.exe", program));
        candidates.insert(2, format!("{}.bat", program));
    }
    let paths = std::env::var("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&paths) {
        for c in &candidates {
            let p = dir.join(c);
            if p.is_file() {
                return p.to_string_lossy().to_string();
            }
        }
    }
    program.to_string()
}

/// Один поток чтения: читает трубу сразу после spawn, держит голову+хвост
/// до `COND_CAP_BYTES`, ошибки чтения возвращает (никаких `let _ =`, C1).
/// Результат — сырые байты (декодирование — в `decode_output`).
fn spawn_reader<R: Read + Send + 'static>(
    mut reader: R,
) -> thread::JoinHandle<Result<Vec<u8>, std::io::Error>> {
    thread::spawn(move || {
        let mut head: Vec<u8> = Vec::new();
        let mut tail: Vec<u8> = Vec::new();
        let mut buf = [0u8; CHUNK_BYTES];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = &buf[..n];
                    if head.len() < HEAD_BYTES {
                        let take = (HEAD_BYTES - head.len()).min(n);
                        head.extend_from_slice(&chunk[..take]);
                        // Остаток чанка после головы — в хвост.
                        if take < n {
                            tail.extend_from_slice(&chunk[take..]);
                        }
                    } else {
                        tail.extend_from_slice(chunk);
                    }
                    let over = tail.len().saturating_sub(HEAD_BYTES);
                    if over > 0 {
                        tail.drain(..over);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let mut out = head;
        out.extend_from_slice(&tail);
        Ok(out)
    })
}

/// Декодирование вывода: сначала UTF-8 (git/cargo/godot/python — он и есть),
/// при ошибке на Windows — OEM-кодовая страница консоли (CP866 у `find`/`where`,
/// C17 спеца 06) через `MultiByteToWideChar(GetOEMCP())`, иначе lossy.
/// Никогда не возвращает строку с заменами на валидном вводе.
pub(crate) fn decode_output(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    #[cfg(windows)]
    {
        if let Some(s) = decode_oem_windows(bytes) {
            return s;
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(windows)]
fn decode_oem_windows(bytes: &[u8]) -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetOEMCP() -> u32;
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            src: *const u8,
            src_len: i32,
            dst: *mut u16,
            dst_len: i32,
        ) -> i32;
    }
    const MB_ERR_INVALID_CHARS: u32 = 0x0000_0008;
    unsafe {
        let cp = GetOEMCP();
        if cp == 0 || bytes.is_empty() {
            return None;
        }
        let needed = MultiByteToWideChar(
            cp,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            std::ptr::null_mut(),
            0,
        );
        if needed <= 0 {
            return None;
        }
        let mut wide: Vec<u16> = vec![0; needed as usize];
        let got = MultiByteToWideChar(
            cp,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            bytes.len() as i32,
            wide.as_mut_ptr(),
            needed,
        );
        if got <= 0 {
            return None;
        }
        wide.truncate(got as usize);
        Some(String::from_utf16_lossy(&wide))
    }
}

/// Одиночный `&` вне кавычек и вне `&&` (C16 спеца 06): как у `split_simple_commands`,
/// но только детект. Двойные кавычки внутри — с экранированием `\"`; одинарные — как есть.
pub(crate) fn has_unconditional_amp(command: &str) -> bool {
    let bytes = command.as_bytes();
    let (mut i, mut in_single, mut in_double) = (0usize, false, false);
    while i < bytes.len() {
        let c = bytes[i];
        if in_single {
            if c == b'\'' {
                in_single = false;
            }
        } else if in_double {
            if c == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                i += 1;
            } else if c == b'"' {
                in_double = false;
            }
        } else if c == b'\'' {
            in_single = true;
        } else if c == b'"' {
            in_double = true;
        } else if c == b'&' {
            let prev_amp = i > 0 && bytes[i - 1] == b'&';
            let next_amp = i + 1 < bytes.len() && bytes[i + 1] == b'&';
            if !prev_amp && !next_amp {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Запуск процесса с параллельным чтением труб (C1): потоки чтения стартуют
/// сразу после spawn и JobGuard, главный поток крутит `try_wait()` до выхода
/// или таймаута, затем `join()` — хвост вывода не теряется, а процесс не висит
/// на полном буфере трубы. Ошибки чтения пробрасываются, не глушатся.
pub(crate) fn run_command(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
) -> Result<(String, i32), ToolError> {
    run_command_impl(program, args, cwd, timeout, false)
}

/// То же, но на Windows аргументы передаются сырой командной строкой
/// (`CommandExt::raw_arg`): кавычки внутри не экранируются (C15 спеца 06 —
/// `cmd /D /S /C "{command}"` снимает ровно внешнюю пару).
pub(crate) fn run_command_raw(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
) -> Result<(String, i32), ToolError> {
    run_command_impl(program, args, cwd, timeout, true)
}

fn run_command_impl(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
    raw_args: bool,
) -> Result<(String, i32), ToolError> {
    let resolved = resolve_executable(program);
    let mut cmd = Command::new(&resolved);
    cmd.current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // R58: только CREATE_NO_WINDOW; CREATE_DEFAULT_ERROR_MODE НЕ передаём.
        cmd.creation_flags(0x08000000);
        win_diag::disable_error_dialogs();
        if raw_args {
            for a in args {
                cmd.raw_arg(a.as_str());
            }
        } else {
            cmd.args(args);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = raw_args; // raw-режим есть только на Windows (cmd.exe)
        cmd.args(args);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| ToolError::Io(format!("не удалось запустить {}: {}", resolved, e)))?;
    // Job Object: таймаут/отмена гасят ВСЁ дерево (cmd → npm → node, godot),
    // а не только прямого ребёнка. Best-effort: без job остаётся kill_process_tree.
    let job = engine_proc_util::JobGuard::assign(&child);

    // Потоки чтения — СРАЗУ (C1): иначе процесс, пишущий больше буфера трубы
    // (~64 КБ), блокируется на записи и никогда не завершается → таймаут.
    let stdout_thread = child.stdout.take().map(spawn_reader);
    let stderr_thread = child.stderr.take().map(spawn_reader);

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    if let Some(job) = &job {
                        job.terminate();
                    }
                    engine_proc_util::kill_process_tree(&mut child);
                    return Err(ToolError::Timeout(format!(
                        "команда превысила таймаут {} сек",
                        timeout.as_secs()
                    )));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(ToolError::Io(format!("ошибка ожидания процесса: {}", e))),
        }
    };

    let mut output = String::new();
    if let Some(handle) = stdout_thread {
        let bytes = handle
            .join()
            .map_err(|_| ToolError::Io("поток чтения stdout запаниковал".to_string()))?
            .map_err(|e| ToolError::Io(format!("чтение stdout: {}", e)))?;
        output.push_str(&decode_output(&bytes));
    }
    if let Some(handle) = stderr_thread {
        let bytes = handle
            .join()
            .map_err(|_| ToolError::Io("поток чтения stderr запаниковал".to_string()))?
            .map_err(|e| ToolError::Io(format!("чтение stderr: {}", e)))?;
        let stderr = decode_output(&bytes);
        if !stderr.trim().is_empty() {
            output.push_str(&format!("\n[stderr]\n{}", stderr));
        }
    }

    let code = status.code().unwrap_or(-1);
    // R58: структурный лог и понятное сообщение вместо молчаливых popup'ов.
    if code == -1_073_741_502 {
        let desktop = {
            #[cfg(windows)]
            {
                win_diag::desktop_name()
            }
            #[cfg(not(windows))]
            {
                "n/a".to_string()
            }
        };
        let in_job = job.is_some();
        log::error!(
            "[shell_run] 0xC0000142 / STATUS_DLL_INIT_FAILED: binary={} args={:?} creation_flags=0x08000000 desktop={} in_job={}",
            resolved,
            args,
            desktop,
            in_job
        );
        output.push_str(&format!(
            "
[ОШИБКА ЗАПУСКА] {} завершился с кодом 0xC0000142 / STATUS_DLL_INIT_FAILED (бинарь={}, desktop={}, in_job={}). Повтор без смены условий не поможет — проверь окружение/десктоп и логи.
",
            resolved, resolved, desktop, in_job
        ));
    }
    Ok((output, code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_keeps_head_and_tail_under_cap() {
        let data: Vec<u8> = (0..300_000u32).map(|i| b'a' + (i % 26) as u8).collect();
        let handle = spawn_reader(std::io::Cursor::new(data.clone()));
        let out = handle.join().unwrap().unwrap();
        assert!(out.len() <= COND_CAP_BYTES, "len={}", out.len());
        assert!(out.starts_with(&data[..1024]));
        assert!(out.ends_with(&data[data.len() - 1024..]));
    }

    #[test]
    fn amp_detects_single_but_not_and_and() {
        assert!(has_unconditional_amp("echo a & where nope"));
        assert!(!has_unconditional_amp("echo a && echo b"));
        assert!(!has_unconditional_amp("echo \"a & b\""));
        assert!(!has_unconditional_amp("echo 'a & b'"));
        assert!(has_unconditional_amp("echo a & echo b"));
    }

    /// R58: реальная цепочка spawn (pipes + JobGuard + CREATE_NO_WINDOW) на
    /// обычном столе демона: >=30 вызовов git/powershell/cmd без 0xC0000142.
    #[cfg(windows)]
    #[test]
    fn r58_lead_cli_spawn_chain_32_calls_no_dll_init_failure() {
        let tmp = std::env::temp_dir().join(format!("shell_run_r58_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let _ = std::process::Command::new("git").arg("init").arg("-q").arg(&tmp).status();
        let cwd = tmp.clone();
        let mut failures = Vec::new();
        for i in 0..32 {
            let (program, args): (&str, Vec<String>) = match i % 4 {
                0 => ("git", vec!["--version".to_string()]),
                1 => ("git", vec!["status".to_string()]),
                2 => (
                    "powershell",
                    vec!["-NoProfile".to_string(), "-Command".to_string(), "1+1".to_string()],
                ),
                _ => ("cmd", vec!["/c".to_string(), "echo ok".to_string()]),
            };
            match run_command_raw(program, &args, &cwd, Duration::from_secs(20)) {
                Ok((out, code)) if code == 0 => {
                    if out.contains("-1073741502") {
                        failures.push(format!("#{i} {program}: {out}"));
                    }
                }
                Ok((out, code)) => failures.push(format!("#{i} {program} code={code}: {out}")),
                Err(e) => failures.push(format!("#{i} {program} err: {e}")),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(failures.is_empty(), "сбои 0xC0000142/запуска: {failures:#?}");
    }
}
