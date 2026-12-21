//! audit-tools — L1-ядро код-аудита (финальное ТЗ спеца v2.1, 21.12.26).
//!
//! ИНВАРИАНТЫ (DoD спеца §4.5):
//! - pure Rust: 0 build-dep на cc/cmake во всём графе зависимостей;
//! - НЕ зависит от `agent-tools` (цикл Cargo), НЕ линкуется в хост-приложения;
//! - read-only к проверяемым репозиториям: на диск пишется только свой кэш
//!   `.audit-cache/` (и только без `--no-cache`);
//! - детерминизм: два прогона без `timing_ms` дают побайтово равный JSON.

pub mod cache;
pub mod cli;
pub mod config_parse;
pub mod discovery;
pub mod dominator;
pub mod gate;
pub mod graph;
pub mod index;
pub mod ir;
pub mod lines;
pub mod metrics;
pub mod model;
pub mod pipeline;
pub mod policy;
pub mod ranking;
pub mod render;
pub mod rust_extract;
pub mod ts_extract;
pub mod ts_resolve;
