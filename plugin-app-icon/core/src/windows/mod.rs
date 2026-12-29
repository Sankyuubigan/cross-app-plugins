//! Windows-слой иконок: окно/панель задач, трей, ярлыки `.lnk`.

pub mod tray;
pub mod window;

#[cfg(feature = "shortcuts")]
pub mod shortcuts;
