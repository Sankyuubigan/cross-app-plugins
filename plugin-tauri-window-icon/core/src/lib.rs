//! DEPRECATED: `window-icon-core` поглощён `app-icon-core`
//! (`plugin-app-icon/core`, решение владельца 28.12.26 — единое ядро выбора
//! иконки приложения для desktop+Android). Этот крейт — тонкий шим-реэкспорт,
//! чтобы прежние потребители (king_orch_3, gpui-kit, fleet-ui, quant-bot)
//! собирались без изменений до миграции. Новый код использует `app_icon_core`.
//!
//! Сохранённый контракт: `embed::embed_exe_icon`, `tray::TrayIconHandle`,
//! `to_wide`, `apply_window_icons`, фичи `embed`.

#![allow(deprecated)]

pub use app_icon_core::*;
