//! Драйвер `godot`: логика и UI — `--headless`, картинка — offscreen.
//!
//! `check` — `--check-only` с разбором stdout/stderr на `Parse Error` /
//! `SCRIPT ERROR` (exit 0 у Godot не гарантирует отсутствие ошибок скрипта).
//! `script` для `check` обязателен: без него Godot игнорирует `--check-only`
//! и зависает (B10).
//! `script` — headless-прогон зонда/GdUnit4. `screenshot` — запуск с
//! `--position 10000,10000 --audio-driver Dummy --write-movie`, окно вне
//! экрана; готовый кадр копируется в PNG для `vision`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{ok, screenshot_path, unix_ts, write_file, Args, UiError};

pub fn dispatch(args: &Args) -> Result<Value, UiError> {
    let exe = find_godot()?;
    match args.action.as_str() {
        "check" => check(&exe, args),
        "script" => script(&exe, args),
        "screenshot" => screenshot(&exe, args),
        other => Err(UiError::input(format!(
            "godot: неизвестное действие '{other}' (check|script|screenshot)"
        ))),
    }
}

fn find_godot() -> Result<PathBuf, UiError> {
    if let Some(path) = std::env::var_os("AGENT_GODOT_EXE") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(UiError::input(format!(
            "AGENT_GODOT_EXE указывает на несуществующий файл: {}",
            path.display()
        )));
    }
    if Command::new("godot")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        return Ok(PathBuf::from("godot"));
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    for root in [r"D:\Programs\Godot", r"C:\Programs\Godot", r"D:\Godot"] {
        let dir = Path::new(root);
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if name.starts_with("godot") && name.ends_with(".exe") {
                    candidates.push(entry.path());
                }
            }
        }
    }
    candidates.sort();
    candidates
        .pop()
        .ok_or_else(|| {
            UiError::input(
                "godot не найден: задай AGENT_GODOT_EXE или добавь godot.exe в PATH",
            )
        })
}

/// Запуск с таймаутом; stdout/stderr — в файлы, чтобы убитый процесс не
/// оставил заблокированный pipe.
struct Output {
    code: Option<i32>,
    text: String,
    timed_out: bool,
}

fn run_capture(
    exe: &Path,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<Output, UiError> {
    let stamp = unix_ts();
    let dir = std::env::temp_dir().join(format!("agent_tools_godot_{stamp}"));
    std::fs::create_dir_all(&dir)
        .map_err(|e| UiError::internal(format!("создать {}: {e}", dir.display())))?;
    let stdout_path = dir.join("stdout.log");
    let stderr_path = dir.join("stderr.log");
    let stdout = std::fs::File::create(&stdout_path)
        .map_err(|e| UiError::internal(format!("stdout.log: {e}")))?;
    let stderr = std::fs::File::create(&stderr_path)
        .map_err(|e| UiError::internal(format!("stderr.log: {e}")))?;
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| UiError::backend(format!("запуск godot: {e}")))?;
    super::tauri_cdp::push_windows_back(child.id());
    let started = Instant::now();
    let mut timed_out = false;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if started.elapsed() >= timeout => {
                timed_out = true;
                #[cfg(windows)]
                engine_proc_util::kill_pid_tree(child.id());
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(UiError::internal(format!("godot try_wait: {e}"))),
        }
    };
    let mut text = String::new();
    for path in [&stdout_path, &stderr_path] {
        if let Ok(part) = std::fs::read_to_string(path) {
            text.push_str(&part);
            if !text.ends_with('\n') {
                text.push('\n');
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(Output {
        code,
        text,
        timed_out,
    })
}

fn project_path(args: &Args) -> Result<&str, UiError> {
    args.require("path")
}

fn check(exe: &Path, args: &Args) -> Result<Value, UiError> {
    let path = project_path(args)?;
    // B10: без `--script` Godot игнорирует `--check-only` и висит до таймаута.
    let script = args.require("script")?;
    let argv = vec![
        "--headless".to_string(),
        "--path".to_string(),
        path.to_string(),
        "--check-only".to_string(),
        "--script".to_string(),
        script.to_string(),
    ];
    let out = run_capture(
        exe,
        &argv,
        Some(Path::new(path)),
        Duration::from_secs(args_timeout(args, 120)),
    )?;
    let errors = collect_errors(&out.text);
    let exit_zero = out.code == Some(0);
    let ok_flag = exit_zero && !out.timed_out && errors.is_empty();
    Ok(ok(
        "check",
        json!({
            "ok": ok_flag,
            "exit_code": out.code,
            "timed_out": out.timed_out,
            "errors": errors,
            "stdout_tail": tail(&out.text, 6000),
        }),
    ))
}

fn script(exe: &Path, args: &Args) -> Result<Value, UiError> {
    let path = project_path(args)?;
    let script = args.require("script")?;
    let mut argv = vec![
        "--headless".to_string(),
        "--path".to_string(),
        path.to_string(),
        "--script".to_string(),
        script.to_string(),
        "--fixed-fps".to_string(),
        "60".to_string(),
    ];
    let quit_after = args.flag("frames").unwrap_or("300");
    argv.push("--quit-after".to_string());
    argv.push(quit_after.to_string());
    let out = run_capture(
        exe,
        &argv,
        Some(Path::new(path)),
        Duration::from_secs(args_timeout(args, 120)),
    )?;
    let errors = collect_errors(&out.text);
    Ok(ok(
        "script",
        json!({
            "ok": out.code == Some(0) && !out.timed_out && errors.is_empty(),
            "exit_code": out.code,
            "timed_out": out.timed_out,
            "errors": errors,
            "stdout_tail": tail(&out.text, 6000),
        }),
    ))
}

fn screenshot(exe: &Path, args: &Args) -> Result<Value, UiError> {
    let path = project_path(args)?;
    let frames: u32 = args
        .flag("frames")
        .and_then(|v| v.parse().ok())
        .unwrap_or(10)
        .clamp(2, 600);
    let stamp = unix_ts();
    let out_file = screenshot_path(args);
    let frames_dir = std::env::temp_dir().join(format!("agent_tools_godot_frames_{stamp}"));
    std::fs::create_dir_all(&frames_dir)
        .map_err(|e| UiError::internal(format!("frames dir: {e}")))?;
    let movie = frames_dir.join("frame.png");
    let mut argv = vec![
        "--path".to_string(),
        path.to_string(),
        "--position".to_string(),
        "10000,10000".to_string(),
        "--audio-driver".to_string(),
        "Dummy".to_string(),
        "--fixed-fps".to_string(),
        "30".to_string(),
        "--quit-after".to_string(),
        frames.to_string(),
        "--write-movie".to_string(),
        movie.display().to_string(),
    ];
    if let Some(scene) = args.flag("scene") {
        argv.push(scene.to_string());
    }
    let out = run_capture(
        exe,
        &argv,
        Some(Path::new(path)),
        Duration::from_secs(args_timeout(args, 120)),
    )?;
    let frame = last_png(&frames_dir).ok_or_else(|| {
        UiError::backend(format!(
            "godot не записал ни одного кадра (exit {:?}, timed_out {})\n{}",
            out.code,
            out.timed_out,
            tail(&out.text, 3000)
        ))
    })?;
    let bytes = std::fs::read(&frame)
        .map_err(|e| UiError::internal(format!("прочитать кадр {}: {e}", frame.display())))?;
    write_file(&out_file, &bytes)?;
    let _ = std::fs::remove_dir_all(&frames_dir);
    Ok(ok(
        "screenshot",
        json!({
            "image": out_file.display().to_string(),
            "frames": frames,
            "bytes": bytes.len(),
            "errors": collect_errors(&out.text),
        }),
    ))
}

fn last_png(dir: &Path) -> Option<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("png"))
        })
        .collect();
    files.sort();
    files.pop()
}

fn collect_errors(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| {
            let lower = line.to_lowercase();
            lower.contains("parse error")
                || lower.contains("script error")
                || lower.contains("failed to load")
                || lower.contains("error at")
        })
        .map(|line| line.trim().to_string())
        .take(50)
        .collect()
}

fn tail(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let tail: String = text
        .chars()
        .skip(text.chars().count() - max)
        .collect();
    format!("…{tail}")
}

fn args_timeout(args: &Args, default: u64) -> u64 {
    args.flag("timeout")
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
        .clamp(10, 600)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_scan_catches_godot_script_errors() {
        let text = "SCRIPT ERROR: Parse Error: Expected indented block\nnormal line\nFAILED to load";
        let errors = collect_errors(text);
        assert_eq!(errors.len(), 2, "{errors:?}");
    }

    #[test]
    fn last_png_sorts_frame_sequence() {
        let dir = std::env::temp_dir().join(format!("ui_godot_test_{}", unix_ts()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("frame00000001.png"), b"a").unwrap();
        std::fs::write(dir.join("frame00000010.png"), b"b").unwrap();
        let last = last_png(&dir).unwrap();
        assert!(last.ends_with("frame00000010.png"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_keeps_last_chars() {
        assert_eq!(tail("012345", 3), "…345");
    }
}
