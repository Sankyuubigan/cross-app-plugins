//! SSOT-ядро ведической астрологии агента «Астролог» — порт
//! `agents/astrologist/tools/*.ts` на Rust.
//!
//! Правило порта: формулы НЕ переинтерпретируются — они переносятся дословно,
//! а совпадение с эталоном TS измеряется на золотом корпусе
//! (`tests/golden_astronomy.rs`, 107 дат 1900–2100), а не предполагается.

pub mod analysis;
pub mod ayanamsa;
pub mod chart;
pub mod detect;
pub mod ephemeris;
pub mod find_jhd;
pub mod houses;
pub mod jhd;
pub mod knowledge;
pub mod summary;
pub mod time;
pub mod vedic;
