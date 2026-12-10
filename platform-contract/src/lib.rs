//! platform-contract — L1-крейт контракта платформенного слоя
//! (PRP 261128_0153 Android, Фаза A1/A2.1).
//!
//! Строгий DAG: Хост → Плагины → platform-contract. Депы: serde + log — больше
//! ничего (проверка гейтом A: `cargo tree` без tauri/windows-sys/nix/nvml).
//!
//! - [`capability`] — CapabilityId / Capability / FeatureStatus (двухуровневая модель).
//! - [`budget`] — MemoryBudget / MemoryKind (факт памяти, не оценка).
//! - [`path`] — PathLayout / ArtifactKind / LayoutMode (замена current_exe-сайтов).
//! - [`desktop`] — DesktopPathLayout (Win Portable/Standard, Linux XDG).
//! - [`android`] — AndroidPathLayout (песочница filesDir/cacheDir, PRP §C5).
//! - [`process`] — silent_command (запуск без консольного окна; CREATE_NO_WINDOW).

pub mod android;
pub mod budget;
pub mod capability;
pub mod desktop;
pub mod path;
pub mod process;

pub use android::AndroidPathLayout;
pub use budget::{MemoryBudget, MemoryKind};
pub use capability::{Capability, CapabilityId, FeatureStatus, ReasonCode};
pub use desktop::DesktopPathLayout;
pub use path::{ArtifactKind, LayoutMode, PathLayout};
pub use process::silent_command;
