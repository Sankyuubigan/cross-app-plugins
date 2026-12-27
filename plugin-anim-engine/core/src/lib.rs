//! Чистое ядро анимаций (kimodo.cpp, SOMA30) — без Tauri и без CLI.
//!
//! Домен «анимации» по конвенции репозитория живёт в одной папке
//! `plugin-anim-engine/core/` (PLUGIN_STANDARD §0.1). Tauri-фасад и/или
//! карточка GPUI дописываются в эту же папку при появлении GUI-хоста.
//!
//! Ядро знает только про внешний движок `kimodo.cpp` (папка движка read-only:
//! клиент не пишет в её клон) и про рабочую папку `work_dir` вне клона.
//! Игровые правила (гейт хоста, игровые папки, имена клипов игры) — зона хоста.

pub mod config;
pub mod error;
pub mod generate;
pub mod preflight;
pub mod process;
pub mod staging;

pub use config::{AnimConfig, ConfigOverrides};
pub use error::AnimError;
pub use generate::{generate, validate, GenerateReport, GenerateRequest, SeedOutcome};
pub use preflight::{preflight, require_ready, PreflightReport};
pub use process::{run_seeds, SeedResult, SeedTask};
