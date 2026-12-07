//! Юнит-тесты ядра: сканер, структура, промпт/pack, запись, пути.

use std::fs;
use std::path::Path;

use tempfile::tempdir;

use super::pack::{build_prompt, pack, PackRequest, StructureMode};
use super::paths::{normalize_rel, resolve_under_root};
use super::scan::{file_status, fnmatch, scan, FileEntry, FileStatus};
use super::structure::generate_selected;
use super::write::{write_markdown, WriteMode};

// ---------------------------------------------------------------- сканер

#[test]
fn fnmatch_star_patterns() {
    assert!(fnmatch("*.pyc", "foo.pyc"));
    assert!(fnmatch("*.pyc", "BAR.PYC"));
    assert!(fnmatch("LICENSE.*", "license.mit"));
    assert!(!fnmatch("*.pyc", "foo.py"));
    assert!(fnmatch("*.ipynb_checkpoints*", "a.ipynb_checkpoints.b"));
}

#[test]
fn file_status_by_extension_and_size() {
    assert_eq!(file_status("img.png", 100), FileStatus::Binary);
    assert_eq!(file_status("code.rs", 100), FileStatus::Ok);
    assert_eq!(file_status("LICENSE", 100), FileStatus::ExcludedByDefault);
    // .log в старом BINARY_EXTENSIONS нет — это TooLarge; в скане *.log
    // отсекается глоб-игнором ещё до статуса.
    assert_eq!(
        file_status("huge.log", 2 * 1024 * 1024),
        FileStatus::TooLarge
    );
    assert_eq!(
        file_status("huge.rs", 2 * 1024 * 1024),
        FileStatus::TooLarge
    );
}

#[test]
fn scan_skips_global_ignored_dirs_and_files() {
    let root = tempdir().unwrap();
    fs::create_dir_all(root.path().join("src")).unwrap();
    fs::create_dir_all(root.path().join("node_modules/pkg")).unwrap();
    fs::create_dir_all(root.path().join("target/debug")).unwrap();
    fs::create_dir_all(root.path().join("tasks")).unwrap();
    fs::write(root.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(root.path().join("src/bug.pyc"), "x").unwrap();
    fs::write(root.path().join("Thumbs.db"), "x").unwrap();
    fs::write(root.path().join("Cargo.lock"), "x").unwrap();
    fs::create_dir_all(root.path().join("crates/app")).unwrap();
    fs::write(root.path().join("crates/app/Cargo.lock"), "x").unwrap();
    fs::write(root.path().join("node_modules/pkg/i.js"), "x").unwrap();
    fs::write(root.path().join("target/debug/a.exe"), "x").unwrap();
    fs::write(root.path().join("tasks/plan.md"), "x").unwrap();

    let out = scan(root.path());
    let rels: Vec<&str> = out.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(rels, ["src/main.rs"], "{rels:?}");
    // Папки node_modules/target/tasks тоже не попадают в дерево.
    assert!(
        !out.dirs
            .iter()
            .any(|d| d.rel_path.contains("node_modules") || d.rel_path == "tasks"),
        "{:?}",
        out.dirs
    );
}

#[test]
fn scan_respects_project_gitignore() {
    let root = tempdir().unwrap();
    fs::create_dir_all(root.path().join("gen")).unwrap();
    fs::write(root.path().join(".gitignore"), "gen/\n").unwrap();
    fs::write(root.path().join("keep.rs"), "x").unwrap();
    fs::write(root.path().join("gen/made.rs"), "x").unwrap();

    let out = scan(root.path());
    let rels: Vec<&str> = out.files.iter().map(|f| f.rel_path.as_str()).collect();
    // gen/ проигнорирован по project .gitignore; сам .gitignore старая версия
    // в дереве показывала (глоб-игнор его не отсекает).
    assert_eq!(rels, [".gitignore", "keep.rs"], "{rels:?}");
}

// ---------------------------------------------------------------- структура

#[test]
fn structure_tree_rendering() {
    let tree = generate_selected(
        "MyProject",
        &[
            "src/main.rs".to_string(),
            "src/ui/mod.rs".to_string(),
            "Cargo.toml".to_string(),
        ],
    );
    // Как в старой версии: обёртка <file_map>, имя корня первой строкой,
    // папки первыми (внутри src: ui/ раньше main.rs).
    let expect = "\
<file_map>
MyProject
├── src/
│   ├── ui/
│   │   └── mod.rs
│   └── main.rs
└── Cargo.toml
</file_map>";
    assert_eq!(tree.as_deref(), Some(expect), "\n{tree:?}");
}

#[test]
fn structure_dirs_first_case_insensitive() {
    let tree = generate_selected("P", &["Beta/f.txt".to_string(), "alpha/g.txt".to_string()]);
    let expect = "\
<file_map>
P
├── alpha/
│   └── g.txt
└── Beta/
    └── f.txt
</file_map>";
    assert_eq!(tree.as_deref(), Some(expect), "\n{tree:?}");
}

#[test]
fn structure_empty_selection_is_none() {
    // Старая версия: «Структура не сгенерирована» → в промпт не попадает.
    assert_eq!(generate_selected("P", &[]), None);
}

// ---------------------------------------------------------------- промпт

fn entry(rel: &str, status: FileStatus) -> FileEntry {
    FileEntry {
        rel_path: rel.to_string(),
        size: 10,
        status,
    }
}

#[test]
fn prompt_order_instruction_structure_files() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "AAA\n").unwrap();
    fs::write(root.path().join("b.txt"), "BBB\n").unwrap();

    let selected = vec![
        entry("a.txt", FileStatus::Ok),
        entry("b.txt", FileStatus::Ok),
    ];
    let result = build_prompt(
        root.path(),
        &selected,
        Some("СТРУКТУРА".to_string()),
        &["ИНСТРУКЦИЯ".to_string()],
    );

    let expected = "ИНСТРУКЦИЯ\n\n---\n\nСТРУКТУРА\n\n---\nСодержимое выбранных файлов:\n---\n\n\
                    <<<FILE: a.txt>>>\nAAA\n\n<<<END_FILE: a.txt>>>\n\n\
                    <<<FILE: b.txt>>>\nBBB\n\n<<<END_FILE: b.txt>>>";
    assert_eq!(result.text, expected);
    assert_eq!(result.file_count, 2);
    assert!(result.warnings.is_empty());
}

#[test]
fn prompt_without_optional_parts() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "AAA\n").unwrap();
    let selected = vec![entry("a.txt", FileStatus::Ok)];
    let result = build_prompt(root.path(), &selected, None, &[]);
    assert_eq!(
        result.text,
        "<<<FILE: a.txt>>>\nAAA\n\n<<<END_FILE: a.txt>>>"
    );
    assert_eq!(result.file_count, 1);
}

#[test]
fn prompt_warns_on_unreadable_file() {
    let root = tempdir().unwrap();
    // Файла нет: read_to_string упадёт → warning, не паника.
    let selected = vec![entry("ghost.txt", FileStatus::Ok)];
    let result = build_prompt(root.path(), &selected, None, &[]);
    assert_eq!(result.file_count, 0);
    assert!(result.warnings.iter().any(|w| w.contains("ghost.txt")));
}

#[test]
fn prompt_structure_without_files_has_no_files_header() {
    let root = tempdir().unwrap();
    // Баг 28.11.26: при одной структуре (без файлов) в конце промпта оставался
    // висячий заголовок «Содержимое выбранных файлов:» с пустотой.
    let result = build_prompt(root.path(), &[], Some("СТРУКТУРА".to_string()), &[]);
    assert_eq!(result.text, "СТРУКТУРА");
    assert_eq!(result.file_count, 0);
}

#[test]
fn prompt_unreadable_files_leave_no_files_header() {
    let root = tempdir().unwrap();
    // Файлы отмечены, но все нечитаемы → блоков нет → заголовка тоже быть не должно.
    let selected = vec![entry("ghost.txt", FileStatus::Ok)];
    let result = build_prompt(root.path(), &selected, Some("СТРУКТУРА".to_string()), &[]);
    assert_eq!(result.text, "СТРУКТУРА");
    assert_eq!(result.file_count, 0);
    assert!(result.warnings.iter().any(|w| w.contains("ghost.txt")));
}

#[test]
fn prompt_two_instructions_separated() {
    let root = tempdir().unwrap();
    let result = build_prompt(
        root.path(),
        &[],
        None,
        &["ПЕРВАЯ".to_string(), "ВТОРАЯ".to_string()],
    );
    // Разделитель между инструкциями тот же, что и после одиночной раньше:
    // пара «инструкция + разделитель» пушится целиком, trim съедает только
    // пробелы — хвостовые «---» остаются (поведение старой версии).
    assert_eq!(result.text, "ПЕРВАЯ\n\n---\n\nВТОРАЯ\n\n---");
}

// ---------------------------------------------------------------- pack

#[test]
fn pack_skips_binary_and_builds_selected_structure() {
    let root = tempdir().unwrap();
    let proj = root.path().join("proj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("a.txt"), "AAA\n").unwrap();
    fs::write(proj.join("img.png"), "PNG").unwrap();

    let selected = vec![
        entry("a.txt", FileStatus::Ok),
        entry("img.png", FileStatus::Binary),
    ];
    let result = pack(&PackRequest {
        root: &proj,
        selected: &selected,
        structure: StructureMode::Selected,
        structure_paths: None,
        instructions: &[],
    });

    assert_eq!(result.file_count, 1);
    assert!(result
        .text
        .contains("<file_map>\nproj\n└── a.txt\n</file_map>"));
    assert!(result.text.contains("<<<FILE: a.txt>>>"));
    assert!(!result.text.contains("img.png>>>"));
    assert!(result.warnings.iter().any(|w| w.contains("img.png")));
}

#[test]
fn pack_structure_all_includes_unselected_files() {
    let root = tempdir().unwrap();
    let proj = root.path().join("proj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("a.txt"), "A").unwrap();
    fs::write(proj.join("b.txt"), "B").unwrap();

    let selected = vec![entry("a.txt", FileStatus::Ok)];
    let result = pack(&PackRequest {
        root: &proj,
        selected: &selected,
        structure: StructureMode::All,
        structure_paths: None,
        instructions: &[],
    });

    assert_eq!(result.file_count, 1);
    assert!(result.text.contains("b.txt"));
    assert!(result.text.contains("<<<FILE: a.txt>>>"));
    assert!(!result.text.contains("<<<FILE: b.txt>>>"));
}

#[test]
fn pack_structure_none_has_no_file_map() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "A").unwrap();
    let selected = vec![entry("a.txt", FileStatus::Ok)];
    let result = pack(&PackRequest {
        root: root.path(),
        selected: &selected,
        structure: StructureMode::None,
        structure_paths: None,
        instructions: &[],
    });
    assert!(!result.text.contains("<file_map>"));
    assert_eq!(result.text, "<<<FILE: a.txt>>>\nA\n<<<END_FILE: a.txt>>>");
}

#[test]
fn pack_skips_too_large_with_warning() {
    let root = tempdir().unwrap();
    let selected = vec![entry("big.rs", FileStatus::TooLarge)];
    let result = pack(&PackRequest {
        root: root.path(),
        selected: &selected,
        structure: StructureMode::None,
        structure_paths: None,
        instructions: &[],
    });
    assert_eq!(result.file_count, 0);
    assert!(result.text.is_empty());
    assert!(result.warnings.iter().any(|w| w.contains("big.rs")));
}

// ---------------------------------------------------------------- запись

#[test]
fn write_create_utf8_without_bom() {
    let root = tempdir().unwrap();
    let path = root.path().join("out.md");
    let outcome = write_markdown(&path, "привет", WriteMode::Create).unwrap();
    assert_eq!(outcome.bytes, "привет".len());
    let raw = fs::read(&path).unwrap();
    assert!(
        !raw.starts_with(&[0xEF, 0xBB, 0xBF]),
        "BOM не должен писаться"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "привет");
}

#[test]
fn write_create_existing_is_error_and_keeps_content() {
    let root = tempdir().unwrap();
    let path = root.path().join("out.md");
    fs::write(&path, "старое").unwrap();
    let err = write_markdown(&path, "новое", WriteMode::Create).unwrap_err();
    assert!(err.contains("уже существует"), "{err}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "старое");
}

#[test]
fn write_overwrite_replaces_content() {
    let root = tempdir().unwrap();
    let path = root.path().join("out.md");
    fs::write(&path, "старое").unwrap();
    write_markdown(&path, "новое", WriteMode::Overwrite).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "новое");
}

#[test]
fn write_append_separates_with_rule_and_keeps_report() {
    let root = tempdir().unwrap();
    let path = root.path().join("report.md");
    fs::write(&path, "# Отчёт\n").unwrap();
    write_markdown(&path, "КОД", WriteMode::Append).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "# Отчёт\n\n---\n\nКОД");
}

#[test]
fn write_append_twice_adds_two_rules() {
    let root = tempdir().unwrap();
    let path = root.path().join("report.md");
    write_markdown(&path, "A", WriteMode::Append).unwrap();
    write_markdown(&path, "B", WriteMode::Append).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "A\n\n---\n\nB");
}

#[test]
fn write_empty_text_is_error() {
    let root = tempdir().unwrap();
    let path = root.path().join("out.md");
    let err = write_markdown(&path, "  \n", WriteMode::Create).unwrap_err();
    assert!(err.contains("пуст"), "{err}");
    assert!(!path.exists());
}

// ---------------------------------------------------------------- пути

#[test]
fn normalize_rel_accepts_backslashes_and_dot() {
    assert_eq!(normalize_rel("src\\main.rs").unwrap(), "src/main.rs");
    assert_eq!(normalize_rel("./a/b.txt").unwrap(), "a/b.txt");
}

#[test]
fn normalize_rel_rejects_escape_and_absolute() {
    assert!(normalize_rel("").is_err());
    assert!(normalize_rel("../x").is_err());
    assert!(normalize_rel("a/../../b").is_err());
    assert!(normalize_rel("C:/Windows/win.ini").is_err());
    assert!(normalize_rel("/etc/passwd").is_err());
}

#[test]
fn resolve_under_root_accepts_nested_file() {
    let root = tempdir().unwrap();
    fs::create_dir_all(root.path().join("src")).unwrap();
    fs::write(root.path().join("src/main.rs"), "fn main() {}").unwrap();
    let path = resolve_under_root(root.path(), "src/main.rs").unwrap();
    assert!(path.ends_with(Path::new("src/main.rs")));
}

#[test]
fn resolve_under_root_rejects_missing_and_escape() {
    let root = tempdir().unwrap();
    assert!(resolve_under_root(root.path(), "../outside.txt").is_err());
    assert!(resolve_under_root(root.path(), "ghost.txt").is_err());
}
