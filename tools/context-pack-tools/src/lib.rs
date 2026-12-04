//! `context-pack-tools` — SSOT упаковки выбранных файлов проекта в текст.
//!
//! Одна реализация для всех потребителей:
//! - VibeBridge (кнопка «Собрать и скопировать», оба UI);
//! - CLI `agent-tools pack` (агент дописывает код к своему markdown-отчёту);
//! - будущие хосты (King Orch и др.).
//!
//! В крейте НЕТ Tauri/egui/UI/буфера обмена: только сканирование, текст
//! `<file_map>`, сборка `<<<FILE>>>`-блоков и запись markdown. Буфер и
//! поиск `doc/*.md` рядом с exe — специфика хоста.
//!
//! Инварианты формата (менять только отдельным решением):
//! - блок: `<<<FILE: rel>>>\n<content>\n<<<END_FILE: rel>>>`;
//! - блоки между собой: `\n\n`; секции: `\n\n---\n\n`;
//! - структура: `<file_map>…</file_map>`;
//! - заголовок «Содержимое выбранных файлов:» — только при непустых блоках;
//! - порядок: инструкции → структура → файлы;
//! - ошибка чтения файла — warning, не fatal; результат — UTF-8 без BOM.

pub mod pack;
pub mod paths;
pub mod scan;
pub mod structure;
pub mod write;

pub use pack::{
    build_prompt, pack, PackRequest, PackResult, PromptResult, StructureMode,
};
pub use paths::{normalize_rel, resolve_under_root};
pub use scan::*;
pub use structure::{generate_all, generate_selected};
pub use write::{write_markdown, WriteMode, WriteOutcome};

#[cfg(test)]
mod tests;
