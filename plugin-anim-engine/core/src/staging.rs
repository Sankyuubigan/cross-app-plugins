//! Staging вне клона движка: `<work_dir>/<clip>/<run_id>/…`.
//!
//! Внешний клон `kimodo.cpp` ядро НЕ пишет (read-only): промпт, мета и
//! результаты сидов живут в рабочей папке. Старые прогоны подчищаются
//! `clean_work_dir`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::AnimError;

/// Файлы результата одного сида (контракт `kmd-generate`).
pub const DATA_FILES: [&str; 2] = ["root_positions.f32", "local_rotations_xyzw.f32"];

static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Имя клипа: непустое, только ASCII-латиница/цифры/`_` (становится каталогом).
pub fn validate_clip_name(name: &str) -> Result<(), AnimError> {
    if name.is_empty() {
        return Err(AnimError::Validation("имя клипа пустое".into()));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(AnimError::Validation(format!(
            "имя клипа '{}': только латиница, цифры и _",
            name
        )));
    }
    Ok(())
}

/// Раскладка одного запуска генерации.
#[derive(Debug, Clone)]
pub struct RunLayout {
    pub clip: String,
    pub run_id: String,
    pub run_dir: PathBuf,
    pub prompt_path: PathBuf,
    pub meta_path: PathBuf,
}

impl RunLayout {
    /// Каталог результата конкретного сида: `<run_dir>/s<seed>`.
    pub fn seed_dir(&self, seed: u64) -> PathBuf {
        self.run_dir.join(format!("s{}", seed))
    }
}

/// Мета прогона (`meta.json`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RunMeta {
    pub clip: String,
    pub frames: u32,
    pub steps: u32,
    pub seeds: Vec<u64>,
    pub status: String,
    pub results: Vec<SeedMeta>,
}

/// Строка результата сида в мете.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeedMeta {
    pub seed: u64,
    pub out_dir: PathBuf,
    pub ok: bool,
    pub error: Option<String>,
}

/// Создать staging-раскладку запуска и записать `prompt.txt`.
pub fn create_run(work_dir: &Path, clip: &str, prompt_text: &str) -> Result<RunLayout, AnimError> {
    validate_clip_name(clip)?;
    if prompt_text.trim().is_empty() {
        return Err(AnimError::Validation("пустой промпт".into()));
    }
    let run_id = new_run_id();
    let run_dir = work_dir.join(clip).join(&run_id);
    std::fs::create_dir_all(&run_dir)
        .map_err(|e| AnimError::Io(format!("создание {}: {}", run_dir.display(), e)))?;
    let prompt_path = run_dir.join("prompt.txt");
    std::fs::write(&prompt_path, prompt_text)
        .map_err(|e| AnimError::Io(format!("запись {}: {}", prompt_path.display(), e)))?;
    Ok(RunLayout {
        clip: clip.to_string(),
        run_id,
        meta_path: run_dir.join("meta.json"),
        run_dir,
        prompt_path,
    })
}

/// Сохранить мету прогона атомарно (json-store).
pub fn write_meta(layout: &RunLayout, meta: &RunMeta) -> Result<(), AnimError> {
    let text = serde_json::to_string_pretty(meta)
        .map_err(|e| AnimError::Io(format!("сериализация meta: {}", e)))?;
    json_store::write_atomic(&layout.meta_path, &text)
        .map_err(|e| AnimError::Io(format!("запись {}: {}", layout.meta_path.display(), e)))
}

/// Оба `.f32` на месте И непустые (0 байт = битый результат).
pub fn data_files_present(dir: &Path) -> bool {
    DATA_FILES.iter().all(|f| {
        std::fs::metadata(dir.join(f))
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false)
    })
}

/// Удалить старые прогоны внутри `work_dir`, оставив `keep_last` свежих на клип.
/// Возвращает число удалённых папок прогонов. Файлы вне `work_dir` не трогает.
pub fn clean_work_dir(work_dir: &Path, keep_last: usize) -> Result<usize, AnimError> {
    if !work_dir.is_dir() {
        return Ok(0);
    }
    let mut removed = 0usize;
    let clips = std::fs::read_dir(work_dir)
        .map_err(|e| AnimError::Io(format!("чтение {}: {}", work_dir.display(), e)))?;
    for clip_entry in clips.flatten() {
        let clip_dir = clip_entry.path();
        if !clip_dir.is_dir() {
            continue;
        }
        let mut runs: Vec<PathBuf> = std::fs::read_dir(&clip_dir)
            .map_err(|e| AnimError::Io(format!("чтение {}: {}", clip_dir.display(), e)))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        runs.sort();
        if runs.len() <= keep_last {
            continue;
        }
        let to_remove = runs.len() - keep_last;
        for dir in runs.into_iter().take(to_remove) {
            std::fs::remove_dir_all(&dir)
                .map_err(|e| AnimError::Io(format!("удаление {}: {}", dir.display(), e)))?;
            removed += 1;
        }
    }
    Ok(removed)
}

fn new_run_id() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let n = RUN_COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("{:010}-{}-{:04}", secs, std::process::id(), n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_clip_accepts_and_rejects() {
        assert!(validate_clip_name("cast_zap").is_ok());
        assert!(validate_clip_name("Clip2026").is_ok());
        for bad in ["", "cast-zap", "a/b", "a\\b", "клип", "a b", ".."] {
            assert!(
                validate_clip_name(bad).is_err(),
                "имя '{bad}' обязано отбраковаться"
            );
        }
    }

    #[test]
    fn create_run_lays_out_staging_outside_kimodo() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let work = tmp.path().join("anim_outputs");
        let layout = create_run(&work, "cast_zap", "a short cast").expect("create run");
        assert!(layout.run_dir.starts_with(&work));
        assert_eq!(std::fs::read_to_string(&layout.prompt_path).unwrap(), "a short cast");
        assert_ne!(layout.seed_dir(42), layout.seed_dir(43));
        assert!(layout.meta_path.ends_with("meta.json"));
        let layout2 = create_run(&work, "cast_zap", "again").expect("second run");
        assert_ne!(layout.run_id, layout2.run_id, "run_id обязан быть уникальным");
    }

    #[test]
    fn create_run_rejects_empty_prompt() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(create_run(tmp.path(), "clip", "   ").is_err());
    }

    #[test]
    fn data_files_present_requires_both_nonzero() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(!data_files_present(tmp.path()));
        std::fs::write(tmp.path().join("root_positions.f32"), b"x").unwrap();
        assert!(!data_files_present(tmp.path()));
        std::fs::write(tmp.path().join("local_rotations_xyzw.f32"), b"").unwrap();
        assert!(!data_files_present(tmp.path()), "0 байт = битый результат");
        std::fs::write(tmp.path().join("local_rotations_xyzw.f32"), b"y").unwrap();
        assert!(data_files_present(tmp.path()));
    }

    #[test]
    fn write_meta_roundtrip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let layout = create_run(tmp.path(), "clip", "prompt").expect("run");
        let meta = RunMeta {
            clip: "clip".into(),
            frames: 24,
            steps: 50,
            seeds: vec![42, 43],
            status: "running".into(),
            results: vec![SeedMeta {
                seed: 42,
                out_dir: layout.seed_dir(42),
                ok: true,
                error: None,
            }],
        };
        write_meta(&layout, &meta).expect("write meta");
        let read = json_store::read_json::<RunMeta>(&layout.meta_path).expect("read meta");
        assert_eq!(read.seeds, vec![42, 43]);
        assert!(read.results[0].ok);
    }

    #[test]
    fn clean_work_dir_keeps_last_runs_per_clip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let work = tmp.path().join("anim_outputs");
        let mut dirs = Vec::new();
        for name in ["run_a_1", "run_a_2", "run_a_3"] {
            let d = work.join("clip").join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("root_positions.f32"), b"x").unwrap();
            dirs.push(d);
        }
        std::fs::write(work.join("clip").join("notes.txt"), b"keep").unwrap();
        let removed = clean_work_dir(&work, 1).expect("clean");
        assert_eq!(removed, 2);
        assert!(!dirs[0].exists());
        assert!(!dirs[1].exists());
        assert!(dirs[2].exists());
        assert!(work.join("clip").join("notes.txt").exists(), "файлы клипа не трогаем");
    }

    #[test]
    fn clean_missing_work_dir_is_noop() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert_eq!(clean_work_dir(&tmp.path().join("nope"), 2).unwrap(), 0);
    }
}
