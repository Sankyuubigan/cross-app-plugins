//! Оркестрация генерации: validate → preflight → staging → run_seeds → meta.json.
//!
//! Ядро не знает про Godot, гейт и папки игры: победителя выбирает хост через
//! `on_done` (например, прогнав `--gate-cmd` на готовом сиде и вернув
//! `ControlFlow::Break(())` на первом PASS).

use std::ffi::OsString;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde::Serialize;

use crate::config::AnimConfig;
use crate::error::AnimError;
use crate::preflight;
use crate::process::{run_seeds, SeedResult, SeedTask};
use crate::staging::{self, RunMeta, SeedMeta};

/// Запрос на генерацию сидов.
#[derive(Debug, Clone)]
pub struct GenerateRequest {
    pub clip: String,
    pub prompt: String,
    pub frames: u32,
    pub steps: u32,
    pub seeds: Vec<u64>,
    pub jobs: usize,
    pub timeout_secs: u64,
}

/// Результат одного сида в отчёте ядра.
#[derive(Debug, Clone, Serialize)]
pub struct SeedOutcome {
    pub seed: u64,
    pub out_dir: PathBuf,
    pub ok: bool,
    pub error: Option<String>,
}

/// Итог генерации (победителя выбирает хост).
#[derive(Debug, Clone, Serialize)]
pub struct GenerateReport {
    pub run_dir: PathBuf,
    pub prompt_path: PathBuf,
    pub meta_path: PathBuf,
    pub outcomes: Vec<SeedOutcome>,
}

/// Проверить параметры запроса ДО любых действий на диске.
pub fn validate(req: &GenerateRequest) -> Result<(), AnimError> {
    staging::validate_clip_name(&req.clip)?;
    if req.prompt.trim().is_empty() {
        return Err(AnimError::Validation("промпт пустой".into()));
    }
    if req.frames < 2 {
        return Err(AnimError::Validation("frames должен быть >= 2".into()));
    }
    if req.steps < 1 {
        return Err(AnimError::Validation("steps должен быть >= 1".into()));
    }
    if req.seeds.is_empty() {
        return Err(AnimError::Validation("нужен хотя бы один сид".into()));
    }
    if req.jobs < 1 {
        return Err(AnimError::Validation("jobs должен быть >= 1".into()));
    }
    if req.timeout_secs < 1 {
        return Err(AnimError::Validation("timeout должен быть >= 1 с".into()));
    }
    Ok(())
}

/// Полный цикл генерации сидов во внешней рабочей папке.
pub fn generate(
    cfg: &AnimConfig,
    req: &GenerateRequest,
    cancel: &AtomicBool,
    on_done: impl FnMut(&SeedResult) -> ControlFlow<()>,
) -> Result<GenerateReport, AnimError> {
    validate(req)?;
    preflight::require_ready(cfg)?;

    let work_dir = cfg.resolved_work_dir();
    let layout = staging::create_run(&work_dir, &req.clip, &req.prompt)?;

    let mut meta = RunMeta {
        clip: req.clip.clone(),
        frames: req.frames,
        steps: req.steps,
        seeds: req.seeds.clone(),
        status: "running".into(),
        results: Vec::new(),
    };
    staging::write_meta(&layout, &meta)?;

    let motion = cfg.motion_path();
    let text = cfg.text_path();
    let exe = cfg.exe_path();
    let dll_dirs = cfg.dll_dirs();
    let tasks: Vec<SeedTask> = req
        .seeds
        .iter()
        .map(|&seed| SeedTask {
            seed,
            out_dir: layout.seed_dir(seed),
            program: exe.clone(),
            args: vec![
                OsString::from(motion.as_os_str()),
                OsString::from(text.as_os_str()),
                OsString::from(layout.prompt_path.as_os_str()),
                OsString::from(req.frames.to_string()),
                OsString::from(req.steps.to_string()),
                OsString::from(seed.to_string()),
                OsString::from(layout.seed_dir(seed).as_os_str()),
            ],
            cwd: cfg.kimodo_dir.clone(),
            path_prefix: dll_dirs.clone(),
        })
        .collect();

    let results = match run_seeds(
        tasks,
        req.jobs,
        Duration::from_secs(req.timeout_secs),
        cancel,
        staging::data_files_present,
        on_done,
    ) {
        Ok(r) => r,
        Err(e) => {
            meta.status = match &e {
                AnimError::Cancelled => "cancelled".into(),
                _ => "failed".into(),
            };
            let _ = staging::write_meta(&layout, &meta);
            return Err(e);
        }
    };

    let outcomes: Vec<SeedOutcome> = results
        .iter()
        .map(|r| SeedOutcome {
            seed: r.seed,
            out_dir: r.out_dir.clone(),
            ok: r.ok,
            error: r.error.clone(),
        })
        .collect();
    let any_ok = outcomes.iter().any(|o| o.ok);
    meta.results = results
        .iter()
        .map(|r| SeedMeta {
            seed: r.seed,
            out_dir: r.out_dir.clone(),
            ok: r.ok,
            error: r.error.clone(),
        })
        .collect();
    meta.status = if any_ok { "done" } else { "no_success" }.into();
    staging::write_meta(&layout, &meta)?;

    Ok(GenerateReport {
        run_dir: layout.run_dir.clone(),
        prompt_path: layout.prompt_path.clone(),
        meta_path: layout.meta_path.clone(),
        outcomes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> GenerateRequest {
        GenerateRequest {
            clip: "cast_zap".into(),
            prompt: "a short cast".into(),
            frames: 24,
            steps: 50,
            seeds: vec![42, 43],
            jobs: 1,
            timeout_secs: 60,
        }
    }

    #[test]
    fn validate_accepts_good_request() {
        assert!(validate(&req()).is_ok());
    }

    #[test]
    fn validate_rejects_bad_fields() {
        let cases: Vec<(&str, Box<dyn Fn(&mut GenerateRequest)>)> = vec![
            ("clip", Box::new(|r| r.clip = "bad-clip".into())),
            ("prompt", Box::new(|r| r.prompt = "  ".into())),
            ("frames", Box::new(|r| r.frames = 1)),
            ("steps", Box::new(|r| r.steps = 0)),
            ("seeds", Box::new(|r| r.seeds.clear())),
            ("jobs", Box::new(|r| r.jobs = 0)),
            ("timeout", Box::new(|r| r.timeout_secs = 0)),
        ];
        for (label, mutate) in cases {
            let mut r = req();
            mutate(&mut r);
            assert!(validate(&r).is_err(), "поле {label} обязано отбраковаться");
        }
    }

    #[test]
    fn generate_fails_fast_on_preflight() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = AnimConfig {
            kimodo_dir: tmp.path().join("no_kimodo"),
            work_dir: Some(tmp.path().join("work")),
            ..AnimConfig::default()
        };
        let cancel = AtomicBool::new(false);
        let err = generate(&cfg, &req(), &cancel, |_| ControlFlow::Continue(()))
            .expect_err("без движка генерация обязана упасть до staging");
        assert!(matches!(err, AnimError::Preflight(_)));
        assert!(
            !tmp.path().join("work").join("cast_zap").exists(),
            "staging не должен создаваться при проваленном preflight"
        );
    }

    #[test]
    fn generate_rejects_invalid_before_preflight() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = AnimConfig {
            kimodo_dir: tmp.path().join("no_kimodo"),
            work_dir: Some(tmp.path().join("work")),
            ..AnimConfig::default()
        };
        let mut r = req();
        r.frames = 1;
        let cancel = AtomicBool::new(false);
        let err = generate(&cfg, &r, &cancel, |_| ControlFlow::Continue(()))
            .expect_err("валидация раньше preflight");
        assert!(matches!(err, AnimError::Validation(_)));
    }
}
