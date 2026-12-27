//! Пул процессов `kmd-generate`: лимит параллельности, таймаут на сид,
//! отмена, ранняя остановка по `ControlFlow::Break`, kill дерева без зомби.
//!
//! Жизненный цикл каждого ребёнка: регистрация PID в `engine-proc-util`,
//! per-instance Windows Job Object (`JobGuard`), а при таймауте/отмене/ошибке —
//! `kill_process_tree` (taskkill /F /T / PID).

use std::collections::VecDeque;
use std::ffi::OsString;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use engine_proc_util::{
    assign_child_to_kill_job, kill_process_tree, register_engine_pid, unregister_engine_pid,
    JobGuard,
};

use crate::error::AnimError;

/// Описание запуска одного сида (программа + аргументы + окружение).
#[derive(Debug, Clone)]
pub struct SeedTask {
    pub seed: u64,
    pub out_dir: PathBuf,
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    /// Префикс `PATH` (DLL-каталоги движка).
    pub path_prefix: Vec<PathBuf>,
}

/// Итог одного сида.
#[derive(Debug, Clone)]
pub struct SeedResult {
    pub seed: u64,
    pub out_dir: PathBuf,
    /// Процесс вышел с кодом 0 И результат на диске полный (`is_complete`).
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

struct Running {
    task: SeedTask,
    child: Child,
    _guard: Option<JobGuard>,
    started: Instant,
}

/// Команда процесса с `PATH`-префиксом через `std::env::join_paths` (не
/// литеральным `;` — Windows/Unix-разделитель корректен на обеих платформах).
fn build_command(task: &SeedTask) -> Result<Command, AnimError> {
    let mut cmd = Command::new(&task.program);
    cmd.args(&task.args);
    cmd.current_dir(&task.cwd);
    if !task.path_prefix.is_empty() {
        let existing = std::env::var_os("PATH").unwrap_or_default();
        let parts: Vec<PathBuf> = task
            .path_prefix
            .iter()
            .cloned()
            .chain(std::env::split_paths(&existing))
            .collect();
        let joined = std::env::join_paths(parts)
            .map_err(|e| AnimError::Process(format!("сборка PATH: {}", e)))?;
        cmd.env("PATH", joined);
    }
    Ok(cmd)
}

/// Запустить сиды с пулом `jobs`, таймаутом `timeout` на сид и отменой.
///
/// - `is_complete` — проверка полноты результата сида на диске (ядро зовёт
///   `staging::data_files_present`);
/// - `on_done` вызывается по факту завершения каждого сида; `Break(())`
///   останавливает пул (уже идущие процессы гасятся, новые не стартуют);
/// - при `cancel == true` все живые дети гасятся, возвращается `Cancelled`.
pub fn run_seeds(
    tasks: Vec<SeedTask>,
    jobs: usize,
    timeout: Duration,
    cancel: &AtomicBool,
    is_complete: impl Fn(&Path) -> bool,
    mut on_done: impl FnMut(&SeedResult) -> ControlFlow<()>,
) -> Result<Vec<SeedResult>, AnimError> {
    if jobs == 0 {
        return Err(AnimError::Validation("jobs должен быть >= 1".into()));
    }
    let mut queue: VecDeque<SeedTask> = tasks.into();
    let mut running: Vec<Running> = Vec::new();
    let mut results: Vec<SeedResult> = Vec::new();
    let mut stopped = false;

    loop {
        if cancel.load(Ordering::SeqCst) {
            kill_running(&mut running);
            return Err(AnimError::Cancelled);
        }

        while !stopped && running.len() < jobs {
            let Some(task) = queue.pop_front() else {
                break;
            };
            let mut cmd = build_command(&task)?;
            match cmd.spawn() {
                Ok(child) => {
                    register_engine_pid(child.id());
                    let guard = JobGuard::assign(&child);
                    assign_child_to_kill_job(&child);
                    running.push(Running {
                        task,
                        child,
                        _guard: guard,
                        started: Instant::now(),
                    });
                }
                Err(e) => {
                    kill_running(&mut running);
                    return Err(AnimError::Process(format!(
                        "не удалось запустить сид {} ({}): {}",
                        task.seed,
                        task.program.display(),
                        e
                    )));
                }
            }
        }

        if running.is_empty() {
            break;
        }

        let mut i = 0;
        while i < running.len() {
            if stopped {
                break;
            }
            let wait = running[i].child.try_wait();
            match wait {
                Ok(Some(status)) => {
                    let r = running.swap_remove(i);
                    unregister_engine_pid(r.child.id());
                    let ok = status.success() && is_complete(&r.task.out_dir);
                    let error = if ok {
                        None
                    } else if status.success() {
                        Some("результат на диске неполный (нет/пустые .f32)".to_string())
                    } else {
                        Some(format!("exit={:?}", status.code()))
                    };
                    let res = SeedResult {
                        seed: r.task.seed,
                        out_dir: r.task.out_dir,
                        ok,
                        exit_code: status.code(),
                        error,
                    };
                    let flow = on_done(&res);
                    results.push(res);
                    if flow.is_break() {
                        stopped = true;
                        kill_running(&mut running);
                    }
                }
                Ok(None) => {
                    if r_elapsed(&running[i]) >= timeout {
                        let mut r = running.swap_remove(i);
                        kill_process_tree(&mut r.child);
                        unregister_engine_pid(r.child.id());
                        let res = SeedResult {
                            seed: r.task.seed,
                            out_dir: r.task.out_dir,
                            ok: false,
                            exit_code: None,
                            error: Some(format!("timeout {} с", timeout.as_secs())),
                        };
                        let flow = on_done(&res);
                        results.push(res);
                        if flow.is_break() {
                            stopped = true;
                            kill_running(&mut running);
                        }
                    } else {
                        i += 1;
                    }
                }
                Err(e) => {
                    let mut r = running.swap_remove(i);
                    kill_process_tree(&mut r.child);
                    unregister_engine_pid(r.child.id());
                    let res = SeedResult {
                        seed: r.task.seed,
                        out_dir: r.task.out_dir,
                        ok: false,
                        exit_code: None,
                        error: Some(format!("wait: {}", e)),
                    };
                    let flow = on_done(&res);
                    results.push(res);
                    if flow.is_break() {
                        stopped = true;
                        kill_running(&mut running);
                    }
                }
            }
        }

        if stopped {
            break;
        }
        if running.is_empty() {
            continue;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    Ok(results)
}

fn r_elapsed(r: &Running) -> Duration {
    r.started.elapsed()
}

/// Погасить все живые процессы пула и снять их из PID-реестра.
fn kill_running(running: &mut Vec<Running>) {
    for mut r in running.drain(..) {
        kill_process_tree(&mut r.child);
        unregister_engine_pid(r.child.id());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Собрать задачу-заглушку вместо kmd-generate: `cmd /C <script>` на Windows,
    /// `sh -c <script>` на Unix.
    fn task(seed: u64, script: &str) -> SeedTask {
        let (program, shell_arg) = if cfg!(windows) {
            (PathBuf::from("cmd.exe"), "/C")
        } else {
            (PathBuf::from("sh"), "-c")
        };
        SeedTask {
            seed,
            out_dir: std::env::temp_dir().join(format!("anim_proc_test_s{}", seed)),
            program,
            args: vec![OsString::from(shell_arg), OsString::from(script)],
            cwd: std::env::temp_dir(),
            path_prefix: Vec::new(),
        }
    }

    fn sleep_script(secs: u32) -> String {
        if cfg!(windows) {
            format!("ping -n {} 127.0.0.1 >nul", secs + 1)
        } else {
            format!("sleep {}", secs)
        }
    }

    fn quick_ok() -> String {
        if cfg!(windows) {
            "exit 0".to_string()
        } else {
            "true".to_string()
        }
    }

    fn cancel_flag() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn runs_all_seeds_and_marks_ok() {
        let tasks = vec![task(42, &quick_ok()), task(43, &quick_ok())];
        let cancel = cancel_flag();
        let res = run_seeds(
            tasks,
            2,
            Duration::from_secs(10),
            &cancel,
            |_| true,
            |_| ControlFlow::Continue(()),
        )
        .expect("pool ok");
        assert_eq!(res.len(), 2);
        assert!(res.iter().all(|r| r.ok), "{:?}", res);
        let mut seeds: Vec<u64> = res.iter().map(|r| r.seed).collect();
        seeds.sort();
        assert_eq!(seeds, vec![42, 43]);
    }

    #[test]
    fn incomplete_result_is_not_ok_even_with_exit_zero() {
        let tasks = vec![task(1, &quick_ok())];
        let cancel = cancel_flag();
        let res = run_seeds(
            tasks,
            1,
            Duration::from_secs(10),
            &cancel,
            |_| false,
            |_| ControlFlow::Continue(()),
        )
        .expect("pool ok");
        assert!(!res[0].ok);
        assert!(res[0].error.as_deref().unwrap_or("").contains("неполный"));
    }

    #[test]
    fn jobs_limit_one_serializes() {
        let t0 = Instant::now();
        let tasks = vec![task(1, &sleep_script(1)), task(2, &sleep_script(1))];
        let cancel = cancel_flag();
        let res = run_seeds(
            tasks,
            1,
            Duration::from_secs(30),
            &cancel,
            |_| true,
            |_| ControlFlow::Continue(()),
        )
        .expect("pool ok");
        let elapsed = t0.elapsed();
        assert_eq!(res.len(), 2);
        assert!(
            elapsed >= Duration::from_millis(1500),
            "при jobs=1 два сида по ~1 с обязаны идти последовательно, прошло {:?}",
            elapsed
        );
    }

    #[test]
    fn timeout_kills_seed() {
        let t0 = Instant::now();
        let tasks = vec![task(1, &sleep_script(30))];
        let cancel = cancel_flag();
        let res = run_seeds(
            tasks,
            1,
            Duration::from_millis(400),
            &cancel,
            |_| true,
            |_| ControlFlow::Continue(()),
        )
        .expect("pool ok");
        assert_eq!(res.len(), 1);
        assert!(!res[0].ok);
        assert!(res[0].error.as_deref().unwrap_or("").contains("timeout"));
        assert!(
            t0.elapsed() < Duration::from_secs(8),
            "таймаут обязан убить процесс быстро, прошло {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn cancel_kills_all_and_returns_cancelled() {
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            c2.store(true, Ordering::SeqCst);
        });
        let t0 = Instant::now();
        let tasks = vec![task(1, &sleep_script(30)), task(2, &sleep_script(30))];
        let err = run_seeds(
            tasks,
            2,
            Duration::from_secs(30),
            &cancel,
            |_| true,
            |_| ControlFlow::Continue(()),
        )
        .expect_err("отмена обязана вернуть ошибку");
        assert!(matches!(err, AnimError::Cancelled), "{err:?}");
        assert!(
            t0.elapsed() < Duration::from_secs(8),
            "отмена обязана погасить детей быстро, прошло {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn early_break_kills_pending_and_running() {
        // 3 сида, jobs=2: первый быстрый, остальные «долгие». Break после
        // первого результата → долгие гасятся, третий не стартует.
        let tasks = vec![
            task(1, &quick_ok()),
            task(2, &sleep_script(30)),
            task(3, &quick_ok()),
        ];
        let cancel = cancel_flag();
        let t0 = Instant::now();
        let res = run_seeds(
            tasks,
            2,
            Duration::from_secs(30),
            &cancel,
            |_| true,
            |_| ControlFlow::Break(()),
        )
        .expect("pool ok");
        assert_eq!(res.len(), 1, "после Break новых результатов быть не должно");
        assert!(
            t0.elapsed() < Duration::from_secs(8),
            "ранний Break обязан убить долгий процесс, прошло {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn spawn_failure_kills_already_running() {
        let mut bad = task(2, &quick_ok());
        bad.program = PathBuf::from("definitely_missing_anim_binary_xyz");
        let tasks = vec![task(1, &sleep_script(30)), bad];
        let cancel = cancel_flag();
        let t0 = Instant::now();
        let err = run_seeds(
            tasks,
            2,
            Duration::from_secs(30),
            &cancel,
            |_| true,
            |_| ControlFlow::Continue(()),
        )
        .expect_err("ошибка спавна обязана вернуть Err");
        assert!(matches!(err, AnimError::Process(_)), "{err:?}");
        assert!(
            t0.elapsed() < Duration::from_secs(8),
            "ошибка спавна обязана погасить уже запущенных детей, прошло {:?}",
            t0.elapsed()
        );
    }
}
