//! SSOT палитры кита gpui-kit: 4 слоя глубины + акценты (hex-константы).
//!
//! ТЁМНАЯ — паритет egui `ui/style.rs::visuals` (VibeBridge, утверждена
//! владельцем 15.11.26). СВЕТЛАЯ — черновик GitHub-light-аналога, ждёт
//! утверждения владельца (PRP 261115 Шаг 1): править можно только hex,
//! структуру слоёв не менять.

use gpui_kit::Hsla;

/// Литерал hex → Hsla (ThemeColor хранит Hsla).
pub fn c(hex: u32) -> Hsla {
    gpui_kit::rgb(hex).into()
}

// — ТЁМНАЯ: слои (паритет egui visuals(dark=true)) —
pub const WINDOW_BG: u32 = 0x181A20; // фон окна
pub const CARD_BG: u32 = 0x1F222A; // карточки — СВЕТЛЕЕ фона (слой вверх)
pub const FIELD_BG: u32 = 0x121419; // поля/списки/дерево — утопленный слой
pub const BORDER: u32 = 0x323846; // рамки
pub const TEXT: u32 = 0xE6EDF3; // основной текст
pub const MUTED: u32 = 0x8B949E; // второстепенный текст
pub const FAINT: u32 = 0x16181E; // faint-плашки

// — ТЁМНАЯ: акценты (GitHub-палитра, план спеца 15.11.26) —
pub const PRIMARY: u32 = 0x1F6FEB; // синие кнопки/активная вкладка
pub const PRIMARY_HOVER: u32 = 0x388BFD;
pub const SUCCESS: u32 = 0x238636; // зелёные кнопки (сохранить/применить)
pub const SUCCESS_HOVER: u32 = 0x2EA043;
pub const ON_ACCENT: u32 = 0xFFFFFF; // текст на синих/зелёных кнопках

// — ТЁМНАЯ: статус-токены (GitHub-dark палитра; ответ спеца 01, Q1) —
// danger/warning/info как НАБОРЫ (bg/hover/active/fg) задаются все:
// компоненты кита читают пары *_hover/*_active/*_foreground напрямую.
pub const DANGER: u32 = 0xF85149;
pub const DANGER_HOVER: u32 = 0xFF7B72;
pub const DANGER_ACTIVE: u32 = 0xDA3633;
pub const DANGER_FG: u32 = 0xFFFFFF;
pub const WARNING: u32 = 0xD29922;
pub const WARNING_HOVER: u32 = 0xE3B341;
pub const WARNING_ACTIVE: u32 = 0x9E6A03;
pub const WARNING_FG: u32 = 0x1F2328;
pub const INFO: u32 = 0x58A6FF;
pub const INFO_HOVER: u32 = 0x79B8FF;
pub const INFO_ACTIVE: u32 = 0x1F6FEB;
pub const INFO_FG: u32 = 0xFFFFFF;

// — ТЁМНАЯ: вторичные кнопки / скроллбар (паритет egui) —
pub const SEC_BG: u32 = 0x282C34;
pub const SEC_HOVER: u32 = 0x32363F;
pub const SEC_ACTIVE: u32 = 0x3B4252;
pub const SCROLL_THUMB: u32 = 0x3B4252;
pub const SCROLL_THUMB_HOVER: u32 = 0x4C566A;

// — СВЕТЛАЯ (ЧЕРНОВИК — на утверждение владельца) —
pub const L_WINDOW_BG: u32 = 0xEEF2F6; // фон окна — утоплен относительно L_CARD_BG = белый (спец 02, Q2: иначе белые карточки на почти белом фоне сливаются)
pub const L_CARD_BG: u32 = 0xFFFFFF; // карточки — светлее фона
pub const L_FIELD_BG: u32 = 0xE1E7ED; // поля/списки/сайдбар — чётко темнее L_WINDOW_BG 0xEEF2F6 (спец 02: sidebar ≈ фон был ΔL ≈ 0.001)
pub const L_BORDER: u32 = 0xD0D7DE;
pub const L_TEXT: u32 = 0x1F2328;
pub const L_MUTED: u32 = 0x656D76;
pub const L_FAINT: u32 = 0xE7EBEF;
pub const L_PRIMARY: u32 = 0x1F6FEB; // синий тот же
pub const L_PRIMARY_HOVER: u32 = 0x1B63D3; // в светлой теме hover ТЕМНЕЕ
pub const L_SUCCESS: u32 = 0x1A7F37;
pub const L_SUCCESS_HOVER: u32 = 0x15702E;
pub const L_SEC_BG: u32 = 0xEAEEF2;
pub const L_SEC_HOVER: u32 = 0xDFE4E9;
pub const L_SEC_ACTIVE: u32 = 0xD5DBE1;
pub const L_SCROLL_THUMB: u32 = 0xC4CCD4;
pub const L_SCROLL_THUMB_HOVER: u32 = 0xB0BAC4;
// — СВЕТЛАЯ: статус-токены (GitHub-light; те же наборы, что тёмная) —
pub const L_DANGER: u32 = 0xCF222E;
pub const L_DANGER_HOVER: u32 = 0xA40E26;
pub const L_DANGER_ACTIVE: u32 = 0x82071E;
pub const L_DANGER_FG: u32 = 0xFFFFFF;
pub const L_WARNING: u32 = 0x9A6700;
pub const L_WARNING_HOVER: u32 = 0x7F5301;
pub const L_WARNING_ACTIVE: u32 = 0x633C01;
pub const L_WARNING_FG: u32 = 0xFFFFFF;
pub const L_INFO: u32 = 0x0969DA;
pub const L_INFO_HOVER: u32 = 0x0860CA;
pub const L_INFO_ACTIVE: u32 = 0x0550AE;
pub const L_INFO_FG: u32 = 0xFFFFFF;
