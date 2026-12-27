//! Строгий preflight: exe движка, DLL-каталог, оба `.gguf` с размером > 0,
//! рабочая папка вне клона `kimodo.cpp` и доступна для записи.
//!
//! Никаких авто-установщиков: пути задаёт конфиг/env, отсутствие файлов —
//! готовая инструкция (прецедент skin-tokens/trellis).

use std::path::PathBuf;

use serde::Serialize;

use crate::config::{is_within, AnimConfig};
use crate::error::AnimError;

/// Результат проверки готовности движка.
#[derive(Debug, Clone, Serialize)]
pub struct PreflightReport {
    pub ready: bool,
    pub missing: Vec<String>,
    pub kimodo_dir: PathBuf,
    pub work_dir: PathBuf,
    pub exe_path: PathBuf,
    pub motion_path: PathBuf,
    pub text_path: PathBuf,
}

/// Проверить всё, что нужно для генерации (без запуска процессов).
pub fn preflight(cfg: &AnimConfig) -> PreflightReport {
    let work_dir = cfg.resolved_work_dir();
    let exe_path = cfg.exe_path();
    let motion_path = cfg.motion_path();
    let text_path = cfg.text_path();
    let mut missing: Vec<String> = Vec::new();

    if !cfg.kimodo_dir.is_dir() {
        missing.push(format!(
            "нет папки движка kimodo.cpp: {} — укажите --kimodo / KIMODO_DIR / kimodo_dir",
            cfg.kimodo_dir.display()
        ));
    }
    if !exe_path.is_file() {
        missing.push(format!(
            "нет бинаря движка: {} — соберите kimodo.cpp (build/cpu/kmd-generate.exe)",
            exe_path.display()
        ));
    }
    let dll_dir = cfg.kimodo_dir.join("build").join("cpu").join("bin");
    if !dll_dir.is_dir() {
        missing.push(format!(
            "нет DLL-каталога движка: {} — проверьте сборку kimodo.cpp",
            dll_dir.display()
        ));
    } else if !dir_has_files(&dll_dir) {
        missing.push(format!("DLL-каталог {} пуст", dll_dir.display()));
    }
    check_weight(&motion_path, "модель движения", &mut missing);
    check_weight(&text_path, "текстовая модель", &mut missing);

    if is_within(&work_dir, &cfg.kimodo_dir) {
        missing.push(format!(
            "work_dir ({}) лежит внутри клона kimodo.cpp ({}) — клон движка read-only, \
             задайте папку вне его (--work-dir / KIMODO_WORK_DIR / work_dir)",
            work_dir.display(),
            cfg.kimodo_dir.display()
        ));
    } else {
        match std::fs::create_dir_all(&work_dir) {
            Err(e) => missing.push(format!(
                "не удалось создать work_dir {}: {}",
                work_dir.display(),
                e
            )),
            Ok(()) => {
                let probe = work_dir.join(format!(".anim_preflight_{}", std::process::id()));
                match std::fs::write(&probe, b"ok") {
                    Ok(_) => {
                        let _ = std::fs::remove_file(&probe);
                    }
                    Err(e) => missing.push(format!(
                        "work_dir {} недоступен для записи: {}",
                        work_dir.display(),
                        e
                    )),
                }
            }
        }
    }

    PreflightReport {
        ready: missing.is_empty(),
        missing,
        kimodo_dir: cfg.kimodo_dir.clone(),
        work_dir,
        exe_path,
        motion_path,
        text_path,
    }
}

/// Требовать готовность: при проблемах — `AnimError::Preflight` со списком.
pub fn require_ready(cfg: &AnimConfig) -> Result<PreflightReport, AnimError> {
    let report = preflight(cfg);
    if report.ready {
        Ok(report)
    } else {
        Err(AnimError::Preflight(report.missing.join("; ")))
    }
}

fn check_weight(path: &std::path::Path, label: &str, missing: &mut Vec<String>) {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() > 0 => {}
        Ok(m) if m.is_file() => missing.push(format!(
            "{} пустой (0 байт): {} — перекачайте веса kimodo.cpp (репозиторий localai-org/kimodo.cpp)",
            label,
            path.display()
        )),
        _ => missing.push(format!(
            "нет {}: {} — скачайте GGUF-веса kimodo.cpp в weights/ (localai-org/kimodo.cpp)",
            label,
            path.display()
        )),
    }
}

fn dir_has_files(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir)
        .map(|mut it| it.any(|e| e.map(|e| e.path().is_file()).unwrap_or(false)))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_base(tmp: &std::path::Path) -> AnimConfig {
        let kimodo = tmp.join("kimodo.cpp");
        std::fs::create_dir_all(kimodo.join("build/cpu/bin")).expect("bin dir");
        std::fs::write(kimodo.join("build/cpu/kmd-generate.exe"), b"exe").expect("exe");
        std::fs::write(kimodo.join("build/cpu/bin/ggml.dll"), b"dll").expect("dll");
        std::fs::create_dir_all(kimodo.join("weights")).expect("weights dir");
        std::fs::write(kimodo.join("weights/kimodo-soma-rp-v1.1-f32.gguf"), b"gguf").expect("motion");
        std::fs::write(kimodo.join("weights/Llama-3-Kimodo-Q6_K.gguf"), b"gguf").expect("text");
        AnimConfig {
            kimodo_dir: kimodo,
            work_dir: Some(tmp.join("anim_outputs")),
            ..AnimConfig::default()
        }
    }

    #[test]
    fn valid_layout_is_ready() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = make_base(tmp.path());
        let rep = preflight(&cfg);
        assert!(rep.ready, "валидная раскладка обязана быть ready: {:?}", rep.missing);
    }

    #[test]
    fn missing_exe_and_dll_are_reported() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = make_base(tmp.path());
        std::fs::remove_file(cfg.exe_path()).expect("rm exe");
        let rep = preflight(&cfg);
        assert!(!rep.ready);
        assert!(rep.missing.iter().any(|m| m.contains("kmd-generate.exe")));
    }

    #[test]
    fn empty_weight_is_reported() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = make_base(tmp.path());
        std::fs::write(cfg.text_path(), b"").expect("empty weight");
        let rep = preflight(&cfg);
        assert!(!rep.ready);
        assert!(rep.missing.iter().any(|m| m.contains("пустой")), "{:?}", rep.missing);
    }

    #[test]
    fn work_dir_inside_kimodo_is_rejected() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut cfg = make_base(tmp.path());
        cfg.work_dir = Some(cfg.kimodo_dir.join("out"));
        let rep = preflight(&cfg);
        assert!(!rep.ready);
        assert!(
            rep.missing.iter().any(|m| m.contains("read-only")),
            "{:?}",
            rep.missing
        );
    }

    #[test]
    fn require_ready_returns_err_with_all_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = AnimConfig {
            kimodo_dir: tmp.path().join("nope"),
            work_dir: Some(tmp.path().join("w")),
            ..AnimConfig::default()
        };
        let err = require_ready(&cfg).expect_err("должен быть отказ");
        assert!(matches!(err, AnimError::Preflight(_)));
        assert!(err.to_string().contains("kimodo.cpp"));
    }
}
