//! Конфиг ядра: `AnimConfig` + резолв без хардкода путей.
//!
//! Приоритет источников: CLI-оверрайды → env (`KIMODO_DIR`, `KIMODO_WORK_DIR`,
//! `ANIM_CONFIG_PATH`) → JSON-файл (`ANIM_CONFIG_PATH` или `<exe_dir>/anim_config.json`,
//! пишется/читается через `json-store`) → честная ошибка с инструкцией.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::AnimError;

/// Путь к модели движения по умолчанию (относительно `kimodo_dir`).
pub const DEFAULT_MOTION_MODEL: &str = "weights/kimodo-soma-rp-v1.1-f32.gguf";
/// Путь к текстовой модели по умолчанию (относительно `kimodo_dir`).
pub const DEFAULT_TEXT_MODEL: &str = "weights/Llama-3-Kimodo-Q6_K.gguf";
/// Сколько процессов движка параллельно по умолчанию (~8 ГБ RAM на процесс).
pub const DEFAULT_MAX_PARALLEL: usize = 2;
/// Таймаут одного сида по умолчанию, секунды.
pub const DEFAULT_SEED_TIMEOUT_SECS: u64 = 600;

/// Конфиг движка анимаций.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnimConfig {
    /// Корень клона kimodo.cpp (строго read-only для ядра).
    pub kimodo_dir: PathBuf,
    /// Рабочая папка ядра (staging). `None` → `<kimodo_dir>/../anim_outputs`.
    pub work_dir: Option<PathBuf>,
    /// Модель движения относительно `kimodo_dir`.
    pub motion_model: String,
    /// Текстовая модель относительно `kimodo_dir`.
    pub text_model: String,
    /// Лимит одновременных процессов движка.
    pub max_parallel: usize,
    /// Таймаут одного сида, секунды.
    pub seed_timeout_secs: u64,
}

impl Default for AnimConfig {
    fn default() -> Self {
        Self {
            kimodo_dir: PathBuf::new(),
            work_dir: None,
            motion_model: DEFAULT_MOTION_MODEL.to_string(),
            text_model: DEFAULT_TEXT_MODEL.to_string(),
            max_parallel: DEFAULT_MAX_PARALLEL,
            seed_timeout_secs: DEFAULT_SEED_TIMEOUT_SECS,
        }
    }
}

/// CLI-оверрайды поверх конфига (самые приоритетные).
#[derive(Debug, Clone, Default)]
pub struct ConfigOverrides {
    pub kimodo_dir: Option<PathBuf>,
    pub work_dir: Option<PathBuf>,
    /// Явный путь к JSON-конфигу (иначе env `ANIM_CONFIG_PATH` / `<exe_dir>`).
    pub config_path: Option<PathBuf>,
}

impl AnimConfig {
    /// Фактическая рабочая папка: явная либо `<kimodo_dir>/../anim_outputs`.
    pub fn resolved_work_dir(&self) -> PathBuf {
        if let Some(w) = &self.work_dir {
            return w.clone();
        }
        let parent = self
            .kimodo_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        parent.join("anim_outputs")
    }

    /// Путь к бинарю движка: `<kimodo_dir>/build/cpu/kmd-generate.exe`.
    pub fn exe_path(&self) -> PathBuf {
        self.kimodo_dir.join("build").join("cpu").join("kmd-generate.exe")
    }

    /// Папки, которые добавляются в `PATH` при спавне движка
    /// (`build/cpu/bin` — DLL, `build/cpu` — exe/зависимости).
    pub fn dll_dirs(&self) -> Vec<PathBuf> {
        let cpu = self.kimodo_dir.join("build").join("cpu");
        vec![cpu.join("bin"), cpu]
    }

    /// Абсолютный путь к модели движения.
    pub fn motion_path(&self) -> PathBuf {
        self.kimodo_dir.join(&self.motion_model)
    }

    /// Абсолютный путь к текстовой модели.
    pub fn text_path(&self) -> PathBuf {
        self.kimodo_dir.join(&self.text_model)
    }
}

/// Собрать конфиг из реального окружения процесса.
pub fn resolve(overrides: &ConfigOverrides) -> Result<AnimConfig, AnimError> {
    resolve_with(overrides, &|key| std::env::var(key).ok())
}

/// Собрать конфиг с подстановкой env-провайдера (для тестов без глобального env).
pub fn resolve_with(
    overrides: &ConfigOverrides,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<AnimConfig, AnimError> {
    let config_path = overrides
        .config_path
        .clone()
        .or_else(|| env("ANIM_CONFIG_PATH").filter(|s| !s.trim().is_empty()).map(PathBuf::from))
        .unwrap_or_else(default_config_path);

    let mut cfg = if config_path.is_file() {
        let raw = json_store::read_text(&config_path)
            .map_err(|e| AnimError::Config(format!("чтение {}: {}", config_path.display(), e)))?
            .unwrap_or_default();
        serde_json::from_str::<AnimConfig>(&raw).map_err(|e| {
            AnimError::Config(format!(
                "{} не разобран ({}): исправьте файл или укажите другой ANIM_CONFIG_PATH",
                config_path.display(),
                e
            ))
        })?
    } else {
        AnimConfig::default()
    };

    if let Some(k) = overrides.kimodo_dir.clone() {
        cfg.kimodo_dir = k;
    } else if let Some(k) = env("KIMODO_DIR").filter(|s| !s.trim().is_empty()) {
        cfg.kimodo_dir = PathBuf::from(k);
    }

    if let Some(w) = overrides.work_dir.clone() {
        cfg.work_dir = Some(w);
    } else if let Some(w) = env("KIMODO_WORK_DIR").filter(|s| !s.trim().is_empty()) {
        cfg.work_dir = Some(PathBuf::from(w));
    }

    if cfg.kimodo_dir.as_os_str().is_empty() {
        return Err(AnimError::Config(format!(
            "не задан путь к kimodo.cpp: укажите --kimodo <DIR>, env KIMODO_DIR или \
             \"kimodo_dir\" в {}",
            config_path.display()
        )));
    }
    if cfg.motion_model.trim().is_empty() || cfg.text_model.trim().is_empty() {
        return Err(AnimError::Config("motion_model/text_model не могут быть пустыми".into()));
    }
    if cfg.max_parallel == 0 {
        cfg.max_parallel = DEFAULT_MAX_PARALLEL;
    }
    if cfg.seed_timeout_secs == 0 {
        cfg.seed_timeout_secs = DEFAULT_SEED_TIMEOUT_SECS;
    }
    Ok(cfg)
}

/// Путь к JSON-конфигу по умолчанию: `<exe_dir>/anim_config.json` (или
/// `<cwd>/anim_config.json`, если каталог exe недоступен).
pub fn default_config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("anim_config.json")
}

/// Сохранить `max_parallel` и прочие поля в JSON-конфиг (через json-store).
pub fn save_config(path: &Path, cfg: &AnimConfig) -> Result<(), AnimError> {
    let text = serde_json::to_string_pretty(cfg)
        .map_err(|e| AnimError::Config(format!("сериализация конфига: {}", e)))?;
    json_store::write_atomic(path, &text)
        .map_err(|e| AnimError::Config(format!("запись {}: {}", path.display(), e)))
}

/// Нормализованный абсолютный путь: канонизация существующей части (без
/// расхождения verbatim-префиксов `\\?\` между существующим и ещё не
/// созданным путём) + лексическая чистка `.`/`..`.
pub fn clean_path(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    };
    // Самый длинный существующий предок: его канонизируем, хвост дописываем как есть.
    let mut existing = abs.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        match existing.parent().map(Path::to_path_buf) {
            Some(parent) if parent != existing => {
                if let Some(last) = existing.file_name().map(std::ffi::OsString::from) {
                    tail.insert(0, last);
                }
                existing = parent;
            }
            _ => break,
        }
    }
    let mut abs = std::fs::canonicalize(&existing).unwrap_or(existing);
    for part in tail {
        abs.push(part);
    }
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(c.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `child` лежит внутри `parent` (или равен ему) — регистронезависимо на Windows.
pub fn is_within(child: &Path, parent: &Path) -> bool {
    let c: Vec<String> = clean_path(child)
        .components()
        .map(|x| x.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    let p: Vec<String> = clean_path(parent)
        .components()
        .map(|x| x.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    !p.is_empty() && c.len() >= p.len() && c[..p.len()] == p[..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn missing_kimodo_dir_is_config_error() {
        let env = fake_env(&[]);
        let ov = ConfigOverrides {
            config_path: Some(PathBuf::from("__definitely_missing_anim_cfg__.json")),
            ..Default::default()
        };
        let err = resolve_with(&ov, &env).expect_err("без kimodo_dir обязан быть отказ");
        assert!(matches!(err, AnimError::Config(_)));
        assert!(err.to_string().contains("kimodo"), "в ошибке должно быть имя ключа: {err}");
    }

    #[test]
    fn priority_override_beats_env_beats_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("anim_config.json");
        let mut file_cfg = AnimConfig::default();
        file_cfg.kimodo_dir = PathBuf::from("from_file");
        file_cfg.work_dir = Some(PathBuf::from("work_from_file"));
        save_config(&cfg_path, &file_cfg).expect("save cfg");

        let env = fake_env(&[
            ("KIMODO_DIR", "from_env"),
            ("KIMODO_WORK_DIR", "work_from_env"),
        ]);

        // Только файл.
        let ov = ConfigOverrides {
            config_path: Some(cfg_path.clone()),
            ..Default::default()
        };
        let env_empty = fake_env(&[]);
        let cfg = resolve_with(&ov, &env_empty).expect("file cfg");
        assert_eq!(cfg.kimodo_dir, PathBuf::from("from_file"));
        assert_eq!(cfg.work_dir, Some(PathBuf::from("work_from_file")));

        // Env перекрывает файл.
        let cfg = resolve_with(&ov, &env).expect("env cfg");
        assert_eq!(cfg.kimodo_dir, PathBuf::from("from_env"));
        assert_eq!(cfg.work_dir, Some(PathBuf::from("work_from_env")));

        // Оверрайд перекрывает env.
        let ov2 = ConfigOverrides {
            kimodo_dir: Some(PathBuf::from("from_cli")),
            work_dir: Some(PathBuf::from("work_from_cli")),
            config_path: Some(cfg_path),
        };
        let cfg = resolve_with(&ov2, &env).expect("cli cfg");
        assert_eq!(cfg.kimodo_dir, PathBuf::from("from_cli"));
        assert_eq!(cfg.work_dir, Some(PathBuf::from("work_from_cli")));
    }

    #[test]
    fn broken_json_is_honest_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg_path = tmp.path().join("anim_config.json");
        std::fs::write(&cfg_path, "{это не json").expect("write");
        let ov = ConfigOverrides {
            config_path: Some(cfg_path),
            ..Default::default()
        };
        let err = resolve_with(&ov, &fake_env(&[])).expect_err("битый JSON должен падать");
        assert!(matches!(err, AnimError::Config(_)));
    }

    #[test]
    fn resolved_work_dir_is_sibling_of_kimodo() {
        let mut cfg = AnimConfig::default();
        cfg.kimodo_dir = PathBuf::from("X:/models/kimodo.cpp");
        assert_eq!(cfg.resolved_work_dir(), PathBuf::from("X:/models/anim_outputs"));
        cfg.work_dir = Some(PathBuf::from("X:/wtmp"));
        assert_eq!(cfg.resolved_work_dir(), PathBuf::from("X:/wtmp"));
    }

    #[test]
    fn is_within_detects_nested_and_sibling() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let parent = tmp.path().join("kimodo");
        let child = parent.join("out");
        let sibling = tmp.path().join("kimodo2");
        assert!(is_within(&child, &parent));
        assert!(is_within(&parent, &parent));
        assert!(!is_within(&sibling, &parent));
        assert!(!is_within(&parent, &child));
        // `..` внутри пути не обманывает проверку.
        let sneaky = parent.join("..").join("anim_outputs");
        assert!(!is_within(&sneaky, &parent));
    }
}
