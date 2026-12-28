//! `cloud-routers-gateway` — локальный LLM-шлюз, библиотечная часть.
//!
//! ## Зачем lib + bin
//!
//! Исторически крейт был только бинарём: шлюз жил отдельным процессом, и
//! Tauri-плагину он был не нужен. С PRP Android-gateway (G2) появился второй
//! режим: на мобильных ОС отдельного `.exe` нет и быть не может — шлюз
//! поднимается **внутри процесса приложения**. Оба режима обязаны обслуживаться
//! ОДНИМ кодом: маршруты, прокси, ротация ключей и админка не должны
//! разойтись между «процессом» и «в процессе».
//!
//! Поэтому серверное ядро вынесено в lib, а `main.rs` — тонкая обёртка,
//! сохраняющая прежнее поведение desktop-бинаря (аргументы, лог-фасад, сигналы).
//!
//! ## Режим процесса — часть состояния
//!
//! `/api/restart` и `/api/shutdown` в standalone-режиме завершают процесс
//! (`std::process::exit`). В embedded-режиме тот же вызов убил бы всё
//! приложение-хост. Это не «крайний случай»: дашборд доступен и на телефоне.
//! Поэтому режим объявлен типом [`app::ProcessMode`], и обработчики физически
//! не могут выполнить exit в embedded-ветке — отказ конструктивный.

pub mod admin;
pub mod app;
pub mod bodydump;
pub mod client_id;
pub mod client_track;
pub mod comboactivity;
pub mod combos_admin;
pub mod eventstream;
pub mod infron_check;
pub mod key_check;
pub mod kiro_oauth;
pub mod kiro_stream;
pub mod logbuf;
pub mod metrics;
pub mod model_check;
pub mod neterr;
pub mod observe;
pub mod openrouter_check;
pub mod param_cache;
pub mod protocol;
pub mod protocol_kiro;
pub mod provider_health;
pub mod provider_stability;
pub mod proxy;
pub mod relay;
pub mod relay_cf;
pub mod relay_combos_admin;
pub mod reqtag;
pub mod respawn;
pub mod route_health;
pub mod runner;
pub mod sandbase_check;
pub mod server;
pub mod streamguard;
pub mod streamprobe;
pub mod streamrewrite;
pub mod tokenharbor_check;
pub mod upstream;
pub mod usage_store;

#[cfg(test)]
mod ambiguous_budget_tests;
#[cfg(test)]
mod client_track_tests;
#[cfg(test)]
mod combo_dangling_tests;
#[cfg(test)]
mod integration_tests;
