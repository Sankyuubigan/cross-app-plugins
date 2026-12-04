//! Сборка текста: инструкции → структура → содержимое выбранных файлов.
//!
//! `build_prompt` — точная копия поведения VibeBridge (формат v2), нужна для
//! обратной совместимости и golden-тестов. `pack` — высокоуровневая точка
//! входа: сама строит структуру по режиму и отсекает непакуемые файлы.

use std::fs;
use std::path::Path;

use crate::scan::{FileEntry, FileStatus, MAX_FILE_SIZE_BYTES};
use crate::structure;

/// Разделитель секций промпта (как в старой версии).
const SECTION_SEP: &str = "\n\n---\n\n";

/// Порядок и разделители — как в старой версии (clipboard_logic.py).
/// Содержимое файлов читается от `root` по относительным путям записей.
pub fn build_prompt(
    root: &Path,
    selected: &[FileEntry],
    structure_text: Option<String>,
    instructions: &[String],
) -> PromptResult {
    let mut parts: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut file_count = 0usize;

    // 1) Инструкции (внешние md-файлы рядом с exe), в порядке UI.
    for instr in instructions {
        parts.push(instr.clone());
        parts.push(SECTION_SEP.to_string());
    }

    // 2) Блоки файлов (формат v2: путь и в открывающем, и в закрывающем теге).
    // Читаются ДО структуры: заголовок «Содержимое выбранных файлов:» включается
    // только при непустых блоках (баг 28.11.26: при одной структуре в конце
    // промпта оставался висячий заголовок с пустотой).
    let mut blocks: Vec<String> = Vec::new();
    let mut file_warnings: Vec<String> = Vec::new();
    for file in selected {
        match fs::read_to_string(root.join(&file.rel_path)) {
            Ok(content) => {
                blocks.push(format!(
                    "<<<FILE: {}>>>\n{}\n<<<END_FILE: {}>>>",
                    file.rel_path, content, file.rel_path
                ));
                file_count += 1;
            }
            Err(e) => file_warnings.push(format!("{}: не прочитан ({e})", file.rel_path)),
        }
    }

    // 3) Структура проекта (если включена) + заголовок файлов только при блоках.
    if let Some(structure) = structure_text {
        if !structure.trim().is_empty() {
            parts.push(structure);
            if !blocks.is_empty() {
                parts.push("\n\n---\nСодержимое выбранных файлов:\n---\n\n".to_string());
            }
        } else {
            warnings.push("структура проекта пуста — не включена".to_string());
        }
    }
    if !blocks.is_empty() {
        parts.push(blocks.join("\n\n"));
    }
    warnings.extend(file_warnings);

    PromptResult {
        text: parts.join("").trim().to_string(),
        file_count,
        warnings,
    }
}

/// Результат сборки промпта (точное поведение VibeBridge).
pub struct PromptResult {
    pub text: String,
    pub file_count: usize,
    pub warnings: Vec<String>,
}

/// Режим структуры в тексте.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StructureMode {
    /// Без структуры (компактный отчёт агента).
    None,
    /// Только выбранные файлы.
    Selected,
    /// Все файлы проекта (по правилам сканера).
    All,
}

/// Запрос высокоуровневой сборки.
pub struct PackRequest<'a> {
    pub root: &'a Path,
    /// Выбранные файлы (обычно из `scan`, но CLI может собрать вручную).
    pub selected: &'a [FileEntry],
    pub structure: StructureMode,
    /// Пути для `StructureMode::Selected`; `None` — взять из `selected`.
    /// Нужен UI: структура может показывать отмеченные файлы, даже когда
    /// мастер-чекбокс исключил их содержимое из текста.
    pub structure_paths: Option<&'a [String]>,
    /// Готовые тексты инструкций; поиск `doc/*.md` — забота хоста.
    pub instructions: &'a [String],
}

/// Результат сборки текста.
pub struct PackResult {
    pub text: String,
    pub file_count: usize,
    pub warnings: Vec<String>,
}

/// Собрать текст: отсечь непакуемые файлы, построить структуру, вызвать
/// `build_prompt`. Ошибки чтения остаются warning'ами (пакуем остальное).
pub fn pack(req: &PackRequest) -> PackResult {
    let mut warnings: Vec<String> = Vec::new();
    let packable: Vec<FileEntry> = req
        .selected
        .iter()
        .filter(|file| match &file.status {
            FileStatus::Binary => {
                warnings.push(format!("{}: бинарный файл — пропущен", file.rel_path));
                false
            }
            FileStatus::TooLarge => {
                warnings.push(format!(
                    "{}: больше {MAX_FILE_SIZE_BYTES} байт — пропущен",
                    file.rel_path
                ));
                false
            }
            // ExcludedByDefault пакуется, если выбран вручную; ReadError
            // попробуем прочитать — решение примет `build_prompt`.
            _ => true,
        })
        .cloned()
        .collect();

    let structure_text = match req.structure {
        StructureMode::None => None,
        StructureMode::Selected => {
            let rels: Vec<String> = match req.structure_paths {
                Some(paths) => paths.to_vec(),
                None => packable.iter().map(|f| f.rel_path.clone()).collect(),
            };
            structure::generate_selected(&root_name(req.root), &rels)
        }
        StructureMode::All => structure::generate_all(req.root),
    };

    let mut result = build_prompt(req.root, &packable, structure_text, req.instructions);
    warnings.append(&mut result.warnings);
    PackResult {
        text: result.text,
        file_count: result.file_count,
        warnings,
    }
}

fn root_name(root: &Path) -> String {
    root.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}
