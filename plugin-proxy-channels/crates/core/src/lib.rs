//! Чистое ядро каналов (без tauri/windows-sys/winreg): общий домен для
//! Windows-демона и Android in-process режима.

pub mod app_socks;
pub mod awg_profile;
pub mod channels;
pub mod client;
pub mod combo_policy;
pub mod combo_socks;
pub mod drain;
pub mod dpi_socks_framing;
pub mod guard;
pub mod metrics_contract;
pub mod mihomo_api;
pub mod node_stability;
pub mod paid_countries;
pub mod ports;
pub mod psiphon;
pub mod reserve_wg;
pub mod stability;
pub mod state;
pub mod subscription;
pub mod update;
pub mod warp_core;
pub mod warpscout;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
