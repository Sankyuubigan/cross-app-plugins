//! anim — тонкий CLI-адаптер ядра `anim-engine-core` (kimodo.cpp).
//!
//! Вся логика движка (конфиг, preflight, staging, пул процессов с таймаутами
//! и отменой) живёт в `plugin-anim-engine/core`. Здесь — только argv, коды
//! возврата, Ctrl+C → cancel, хост-хук `--gate-cmd` и атомарная установка
//! `--out-dir`. Игровые правила (Godot-гейт, ретаргет, имена клипов игры) —
//! зона игрового проекта, не этого тула.

use crate::exit::Exit;
use anim_engine_core::{AnimConfig, AnimError, ConfigOverrides, GenerateRequest, SeedResult};
use cli::{AnimCommand, CleanArgs, GenerateArgs, ParseOutcome, StatusArgs};
use std::fs;
use std::io::Read;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod cli;

/// Точка входа тула `agent-tools anim`.
pub fn run(args: Vec<String>) -> Exit {
    match cli::parse(&args) {
        Ok(ParseOutcome::Help(txt)) => {
            println!("{}", txt);
            Exit::Ok
        }
        Ok(ParseOutcome::Args(AnimCommand::Status(a))) => cmd_status(&a),
        Ok(ParseOutcome::Args(AnimCommand::Generate(a))) => cmd_generate(&a),
        Ok(ParseOutcome::Args(AnimCommand::Clean(a))) => cmd_clean(&a),
        Err(e) => {
            eprintln!("anim: {}\n(справка: agent-tools anim --help)", e);
            Exit::Input
        }
    }
}

fn resolve_cfg(kimodo: Option<PathBuf>, work_dir: Option<PathBuf>) -> Result<AnimConfig, AnimError> {
    let ov = ConfigOverrides {
        kimodo_dir: kimodo,
        work_dir,
        config_path: None,
    };
    anim_engine_core::config::resolve(&ov)
}

fn cmd_status(a: &StatusArgs) -> Exit {
    let cfg = match resolve_cfg(a.kimodo.clone(), a.work_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("anim FAIL: {}", e);
            return Exit::Internal;
        }
    };
    let rep = anim_engine_core::preflight(&cfg);
    if a.json {
        match serde_json::to_string_pretty(&rep) {
            Ok(s) => println!("{}", s),
            Err(e) => {
                eprintln!("anim FAIL: json: {}", e);
                return Exit::Internal;
            }
        }
    } else {
        println!("anim status: {}", if rep.ready { "READY" } else { "NOT READY" });
        println!("  kimodo_dir: {}", rep.kimodo_dir.display());
        println!("  work_dir:   {}", rep.work_dir.display());
        println!("  exe:        {}", rep.exe_path.display());
        println!("  motion:     {}", rep.motion_path.display());
        println!("  text:       {}", rep.text_path.display());
        for m in &rep.missing {
            println!("  НЕТ: {}", m);
        }
    }
    if rep.ready {
        Exit::Ok
    } else {
        Exit::Internal
    }
}

fn cmd_clean(a: &CleanArgs) -> Exit {
    let cfg = match resolve_cfg(a.kimodo.clone(), a.work_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("anim FAIL: {}", e);
            return Exit::Internal;
        }
    };
    let work_dir = cfg.resolved_work_dir();
    match anim_engine_core::staging::clean_work_dir(&work_dir, a.keep) {
        Ok(removed) => {
            if a.json {
                match serde_json::to_string_pretty(&serde_json::json!({
                    "work_dir": work_dir,
                    "removed": removed,
                    "kept": a.keep,
                })) {
                    Ok(s) => println!("{}", s),
                    Err(e) => {
                        eprintln!("anim FAIL: json: {}", e);
                        return Exit::Internal;
                    }
                }
            } else {
                println!(
                    "anim clean: удалено прогонов {} в {} (оставлено до {} на клип)",
                    removed,
                    work_dir.display(),
                    a.keep
                );
            }
            Exit::Ok
        }
        Err(e) => {
            eprintln!("anim FAIL: {}", e);
            Exit::Internal
        }
    }
}

fn resolve_prompt(a: &GenerateArgs) -> Result<String, String> {
    if let Some(f) = &a.prompt_file {
        return fs::read_to_string(f).map_err(|e| format!("prompt-file {}: {}", f.display(), e));
    }
    match &a.prompt {
        Some(p) if !p.trim().is_empty() => Ok(p.clone()),
        _ => Err("нужен --prompt \"...\" или --prompt-file F".into()),
    }
}

fn cmd_generate(a: &GenerateArgs) -> Exit {
    // Fail-fast ДО генерации: целевая папка уже есть, а --force не указан.
    if let Some(out) = &a.out_dir {
        if out.exists() && !a.force {
            eprintln!(
                "anim: {} уже существует — укажите --force для перезаписи",
                out.display()
            );
            return Exit::Input;
        }
    }
    let prompt_text = match resolve_prompt(a) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("anim: {}", e);
            return Exit::Input;
        }
    };
    let cfg = match resolve_cfg(a.kimodo.clone(), a.work_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("anim FAIL: {}", e);
            return Exit::Internal;
        }
    };
    let seeds: Vec<u64> = (0..a.seeds).map(|i| a.seed_base + i as u64).collect();
    let req = GenerateRequest {
        clip: a.name.clone(),
        prompt: prompt_text,
        frames: a.frames,
        steps: a.steps,
        seeds,
        jobs: a.jobs.unwrap_or(cfg.max_parallel),
        timeout_secs: a.timeout.unwrap_or(cfg.seed_timeout_secs),
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_clone = cancel.clone();
    // Ctrl+C → cancel: ядро гасит дерево процессов без зомби.
    let _ = ctrlc::set_handler(move || {
        cancel_clone.store(true, Ordering::SeqCst);
    });

    let mut winner: Option<(u64, PathBuf)> = None;
    let gate_cmd = a.gate_cmd.clone();
    let gate_timeout = a.gate_timeout;

    let report = {
        let mut on_done = |res: &SeedResult| -> ControlFlow<()> {
            if !res.ok {
                println!(
                    "anim: seed {} ПРОВАЛ ({})",
                    res.seed,
                    res.error.as_deref().unwrap_or("?")
                );
                return ControlFlow::Continue(());
            }
            println!("anim: seed {} готов → {}", res.seed, res.out_dir.display());
            match &gate_cmd {
                Some(cmd) => match run_gate_command(cmd, &res.out_dir, gate_timeout) {
                    Ok(true) => {
                        println!("anim: гейт PASS на seed {}", res.seed);
                        winner = Some((res.seed, res.out_dir.clone()));
                        ControlFlow::Break(())
                    }
                    Ok(false) => {
                        println!("anim: гейт FAIL на seed {}", res.seed);
                        ControlFlow::Continue(())
                    }
                    Err(e) => {
                        eprintln!("anim: гейт ошибка на seed {}: {}", res.seed, e);
                        ControlFlow::Continue(())
                    }
                },
                None => {
                    if winner.is_none() {
                        winner = Some((res.seed, res.out_dir.clone()));
                    }
                    ControlFlow::Continue(())
                }
            }
        };
        anim_engine_core::generate(&cfg, &req, &cancel, &mut on_done)
    };

    let report = match report {
        Ok(r) => r,
        Err(AnimError::Cancelled) => {
            eprintln!("anim: отменено пользователем (Ctrl+C)");
            return Exit::Internal;
        }
        Err(e) => {
            eprintln!("anim FAIL: {}", e);
            return Exit::Internal;
        }
    };

    let ok_count = report.outcomes.iter().filter(|o| o.ok).count();
    if ok_count == 0 {
        eprintln!("anim FAIL: ни один сид не сгенерировался (run_dir {})", report.run_dir.display());
        return Exit::Internal;
    }
    let Some((seed, src_dir)) = winner else {
        if gate_cmd.is_some() {
            eprintln!(
                "anim FAIL: все {} готовых сидов провалили --gate-cmd (кандидаты в {})",
                ok_count,
                report.run_dir.display()
            );
        } else {
            eprintln!("anim FAIL: победитель не выбран");
        }
        return Exit::Internal;
    };

    if let Some(out_dir) = &a.out_dir {
        if let Err(e) = install_out_dir(out_dir, &src_dir, &report.prompt_path, &report.meta_path) {
            eprintln!("anim FAIL: установка в {}: {}", out_dir.display(), e);
            return Exit::Internal;
        }
    }

    if a.json {
        let val = serde_json::json!({
            "clip": a.name,
            "winner_seed": seed,
            "source_dir": src_dir,
            "out_dir": a.out_dir,
            "run_dir": report.run_dir,
            "prompt_path": report.prompt_path,
            "meta_path": report.meta_path,
            "ok_seeds": ok_count,
        });
        match serde_json::to_string_pretty(&val) {
            Ok(s) => println!("{}", s),
            Err(e) => {
                eprintln!("anim FAIL: json: {}", e);
                return Exit::Internal;
            }
        }
    } else {
        println!("anim: '{}' готов (seed {}, источник {})", a.name, seed, src_dir.display());
        if let Some(out) = &a.out_dir {
            println!("anim: установлен в {}", out.display());
        }
        println!("anim: прогон {}", report.run_dir.display());
        println!("anim: кандидаты остаются в work_dir; старые прогоны чистит `agent-tools anim clean`");
    }
    Exit::Ok
}

/// Атомарная установка победителя: копия в `<out>.tmp` → замена целевой папки.
fn install_out_dir(out: &Path, src_dir: &Path, prompt_path: &Path, meta_path: &Path) -> Result<(), String> {
    let mut tmp_os = out.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp = PathBuf::from(tmp_os);
    if tmp.exists() {
        fs::remove_dir_all(&tmp).map_err(|e| format!("clean {}: {}", tmp.display(), e))?;
    }
    fs::create_dir_all(&tmp).map_err(|e| format!("mkdir {}: {}", tmp.display(), e))?;
    let result = (|| -> Result<(), String> {
        for f in anim_engine_core::staging::DATA_FILES {
            fs::copy(src_dir.join(f), tmp.join(f))
                .map_err(|e| format!("copy {}: {}", f, e))?;
        }
        fs::copy(prompt_path, tmp.join("prompt.txt")).map_err(|e| format!("copy prompt: {}", e))?;
        fs::copy(meta_path, tmp.join("meta.json")).map_err(|e| format!("copy meta: {}", e))?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    if out.exists() {
        fs::remove_dir_all(out).map_err(|e| format!("remove {}: {}", out.display(), e))?;
    }
    fs::rename(&tmp, out).map_err(|e| {
        let _ = fs::remove_dir_all(&tmp);
        format!("rename {} → {}: {}", tmp.display(), out.display(), e)
    })
}

/// Хост-хук гейта: `--gate-cmd` с подстановкой `{dir}` и env
/// `ANIM_CANDIDATE_DIR`, таймаут с убийством дерева; строки `GATE*`/`PATH*`
/// из stdout печатаются, stderr печатается при ненулевом коде возврата.
fn run_gate_command(template: &str, candidate: &Path, timeout_secs: u64) -> Result<bool, String> {
    let cmd_str = template.replace("{dir}", &candidate.to_string_lossy());
    let mut command = build_shell_command(&cmd_str);
    command.env("ANIM_CANDIDATE_DIR", candidate);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("spawn гейта: {}", e))?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    engine_proc_util::kill_process_tree(&mut child);
                    return Err(format!("таймаут гейта {} с", timeout_secs));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                engine_proc_util::kill_process_tree(&mut child);
                return Err(format!("wait гейта: {}", e));
            }
        }
    };
    let mut out = String::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_string(&mut out);
    }
    let mut err = String::new();
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut err);
    }
    for line in out.lines() {
        if line.starts_with("GATE") || line.starts_with("PATH") {
            println!("anim: {}", line);
        }
    }
    if !status.success() {
        if !err.trim().is_empty() {
            for line in err.lines().take(40) {
                eprintln!("anim(gate stderr): {}", line);
            }
        }
    }
    Ok(status.success())
}

#[cfg(windows)]
fn build_shell_command(cmd_str: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut c = Command::new("cmd.exe");
    c.arg("/C");
    c.raw_arg(cmd_str);
    c
}

#[cfg(not(windows))]
fn build_shell_command(cmd_str: &str) -> Command {
    let mut c = Command::new("sh");
    c.args(["-c", cmd_str]);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        let mut v = vec!["agent-tools".to_string(), "anim".to_string()];
        v.extend(items.iter().map(|s| s.to_string()));
        v
    }

    #[test]
    fn help_exits_ok() {
        assert_eq!(run(argv(&["--help"])), Exit::Ok);
        assert_eq!(run(argv(&["generate", "--help"])), Exit::Ok);
    }

    #[test]
    fn bad_input_exits_2() {
        assert_eq!(run(argv(&[])), Exit::Input);
        assert_eq!(run(argv(&["--name", "clip", "--prompt", "x"])), Exit::Input);
        assert_eq!(run(argv(&["generate", "--name", "clip", "--prompt", "x", "--seeds", "0"])), Exit::Input);
        assert_eq!(run(argv(&["generate", "--name", "", "--prompt", "x"])), Exit::Input);
        assert_eq!(run(argv(&["generate", "--name", "clip", "--prompt", "x", "--bogus"])), Exit::Input);
    }

    #[test]
    fn status_on_empty_kimodo_dir_is_not_zero() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let kimodo = tmp.path().join("empty_kimodo");
        fs::create_dir_all(&kimodo).expect("mkdir");
        let exit = run(argv(&[
            "status",
            "--kimodo",
            &kimodo.to_string_lossy(),
            "--work-dir",
            &tmp.path().join("work").to_string_lossy(),
        ]));
        assert_ne!(exit, Exit::Ok, "неготовый движок обязан давать ненулевой код");
        assert_eq!(exit, Exit::Internal);
    }

    #[test]
    fn generate_existing_out_dir_without_force_fails_fast_input() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let out = tmp.path().join("existing_clip");
        fs::create_dir_all(&out).expect("mkdir");
        let exit = run(argv(&[
            "generate",
            "--name",
            "clip",
            "--prompt",
            "x",
            "--out-dir",
            &out.to_string_lossy(),
        ]));
        assert_eq!(exit, Exit::Input, "конфликт --out-dir без --force обязан отсекаться до генерации");
    }

    #[test]
    fn gate_command_prints_and_checks_exit_code() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let candidate = tmp.path();
        let ok = if cfg!(windows) {
            "echo GATE PASS & echo PATH k0 & exit 0"
        } else {
            "echo GATE PASS; echo PATH k0; exit 0"
        };
        let pass = run_gate_command(ok, candidate, 10).expect("gate run");
        assert!(pass, "exit 0 обязан дать PASS");
        let fail = if cfg!(windows) {
            "echo GATE FAIL & echo oops 1>&2 & exit 1"
        } else {
            "echo GATE FAIL; echo oops >&2; exit 1"
        };
        let pass2 = run_gate_command(fail, candidate, 10).expect("gate run fail");
        assert!(!pass2, "exit 1 обязан дать FAIL");
    }

    #[test]
    fn gate_timeout_kills_command() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let slow = if cfg!(windows) {
            "ping -n 30 127.0.0.1 >nul"
        } else {
            "sleep 30"
        };
        let t0 = Instant::now();
        let err = run_gate_command(slow, tmp.path(), 1).expect_err("таймаут обязан вернуть Err");
        assert!(err.contains("таймаут"), "{err}");
        assert!(t0.elapsed() < Duration::from_secs(10));
    }
}
