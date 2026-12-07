//! Парсер и исполнитель `agent-tools pack`.
//!
//! Сценарий: агент сделал отчёт `report.md` и хочет приложить к нему код
//! важных файлов — одной командой:
//!   agent-tools pack --root . --files src/a.rs,src/b.rs --out report.md --append
//!
//! Существующий `--out` без `--append`/`--overwrite` — ошибка (защита от
//! потери отчёта). Явные пути запрещены вне корня (`..`, абсолютные).

use std::fs;
use std::path::PathBuf;

use context_pack_tools::pack::{pack, PackRequest, StructureMode};
use context_pack_tools::paths::{normalize_rel, resolve_under_root};
use context_pack_tools::scan::{file_status, scan, FileEntry, FileStatus};
use context_pack_tools::write::{write_markdown, WriteMode};

use crate::exit::Exit;

const USAGE: &str = "\
Использование:
  agent-tools pack --root . --files A,B --out report.md --append
  agent-tools pack --root . --all --out report.md --append --structure selected
  agent-tools pack --root . --files-from files.txt --print

Опции:
  --root DIR                  корень проекта (дефолт: .)
  --files A,B                 явные относительные пути (можно повторять/через запятую)
  --files-from FILE           список путей, по одному в строке (# — комментарий)
  --all                       все файлы из сканера (Ok; +ExcludedByDefault с --include-excluded)
  --include-excluded          в --all добавить ExcludedByDefault (lock-файлы и т.п.)
  --structure none|selected|all  структура в тексте (дефолт: none)
  --out FILE                  целевой markdown
  --append                    дописать в существующий (главный сценарий «отчёт + код»)
  --overwrite                 перезаписать существующий
  --print                     только stdout, без записи файла
  --json                      stats в stdout при записи файла
  --strict                    любой warning при сборке → ошибка (exit 2), запись отменена

Правила:
  - существующий --out без --append/--overwrite → ошибка;
  - пути только внутри --root (`..`, абсолютные запрещены);
  - дубли убираются, порядок — по rel_path без учёта регистра;
  - блоки: <<<FILE: путь>>> … <<<END_FILE: путь>>> (формат SSOT).";

/// Разобранные аргументы.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Options {
    pub root: PathBuf,
    pub out: Option<PathBuf>,
    pub print: bool,
    pub append: bool,
    pub overwrite: bool,
    pub files: Vec<String>,
    pub files_from: Vec<PathBuf>,
    pub all: bool,
    pub include_excluded: bool,
    pub structure: StructureMode,
    pub json: bool,
    pub strict: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            root: PathBuf::from("."),
            out: None,
            print: false,
            append: false,
            overwrite: false,
            files: Vec::new(),
            files_from: Vec::new(),
            all: false,
            include_excluded: false,
            structure: StructureMode::None,
            json: false,
            strict: false,
        }
    }
}

pub(crate) fn parse(args: &[String]) -> Result<Options, String> {
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        return Err(format!("help:{USAGE}"));
    }
    let mut opts = Options::default();
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--root" => {
                let value = value(args, i, arg)?;
                opts.root = PathBuf::from(value);
                i += 1;
            }
            "--out" => {
                let value = value(args, i, arg)?;
                opts.out = Some(PathBuf::from(value));
                i += 1;
            }
            "--files" => {
                let value = value(args, i, arg)?;
                push_files(value, &mut opts.files)?;
                i += 1;
            }
            "--files-from" => {
                let value = value(args, i, arg)?;
                opts.files_from.push(PathBuf::from(value));
                i += 1;
            }
            "--structure" => {
                let value = value(args, i, arg)?;
                opts.structure = match value {
                    "none" => StructureMode::None,
                    "selected" => StructureMode::Selected,
                    "all" => StructureMode::All,
                    other => {
                        return Err(format!(
                            "--structure: ожидается none|selected|all, получено {other}"
                        ))
                    }
                };
                i += 1;
            }
            "--append" => opts.append = true,
            "--overwrite" => opts.overwrite = true,
            "--print" => opts.print = true,
            "--all" => opts.all = true,
            "--include-excluded" => opts.include_excluded = true,
            "--json" => opts.json = true,
            "--strict" => opts.strict = true,
            other if other.starts_with('-') => return Err(format!("неизвестная опция: {other}")),
            // Позиционные аргументы — тоже пути (удобно: pack --root . a.rs b.rs).
            other => push_files(other, &mut opts.files)?,
        }
        i += 1;
    }
    validate(&opts)?;
    Ok(opts)
}

fn value<'a>(args: &'a [String], i: usize, opt: &str) -> Result<&'a str, String> {
    let value = args
        .get(i + 1)
        .map(String::as_str)
        .filter(|v| !v.is_empty() && !v.starts_with('-'))
        .ok_or_else(|| format!("нет значения для {opt}"))?;
    Ok(value)
}

fn push_files(value: &str, out: &mut Vec<String>) -> Result<(), String> {
    for part in value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let rel = normalize_rel(part).map_err(|e| format!("путь {part}: {e}"))?;
        out.push(rel);
    }
    Ok(())
}

fn validate(opts: &Options) -> Result<(), String> {
    if opts.append && opts.overwrite {
        return Err("--append и --overwrite взаимоисключающие".to_string());
    }
    if opts.print && opts.out.is_some() {
        return Err("--print и --out взаимоисключающие".to_string());
    }
    if opts.json && opts.print {
        return Err("--json несовместим с --print".to_string());
    }
    if (opts.append || opts.overwrite) && opts.out.is_none() {
        return Err("--append/--overwrite требуют --out".to_string());
    }
    if opts.out.is_none() && !opts.print {
        return Err("нужен --out FILE или --print".to_string());
    }
    if opts.files.is_empty() && opts.files_from.is_empty() && !opts.all {
        return Err("не указаны файлы: --files, --files-from или --all".to_string());
    }
    Ok(())
}

pub(crate) fn run_to_exit(args: &[String]) -> Exit {
    let opts = match parse(args) {
        Ok(opts) => opts,
        Err(text) => {
            if let Some(usage) = text.strip_prefix("help:") {
                println!("{usage}");
                return Exit::Ok;
            }
            eprintln!("{text}");
            return Exit::Input;
        }
    };
    match execute(&opts) {
        Ok(()) => Exit::Ok,
        Err((exit, message)) => {
            eprintln!("{message}");
            exit
        }
    }
}

/// Выполнить разобранные аргументы. Возвращает `(Exit, сообщение)` при ошибке.
pub(crate) fn execute(opts: &Options) -> Result<(), (Exit, String)> {
    let root = fs::canonicalize(&opts.root)
        .map_err(|e| (Exit::Input, format!("корень {}: {e}", opts.root.display())))?;

    let mut selected: Vec<FileEntry> = Vec::new();

    if opts.all {
        let scan = scan(&root);
        let mut skipped = 0usize;
        for file in scan.files {
            let keep = match file.status {
                FileStatus::Ok => true,
                FileStatus::ExcludedByDefault => opts.include_excluded,
                _ => false,
            };
            if keep {
                selected.push(file);
            } else {
                skipped += 1;
            }
        }
        if skipped > 0 {
            eprintln!(
                "info: --all: пропущено по статусу файлов: {skipped} \
                 (бинарные/большие/исключённые; --include-excluded добавляет исключённые)"
            );
        }
    }

    let mut explicit: Vec<String> = opts.files.clone();
    for list in &opts.files_from {
        let text = fs::read_to_string(list)
            .map_err(|e| (Exit::Input, format!("{}: {e}", list.display())))?;
        for line in text.lines() {
            let line = line.trim().trim_start_matches('\u{feff}');
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            push_files(line, &mut explicit)
                .map_err(|e| (Exit::Input, format!("{}: {e}", list.display())))?;
        }
    }

    for rel in explicit {
        let canon = resolve_under_root(&root, &rel).map_err(|e| (Exit::Input, e))?;
        let meta =
            fs::metadata(&canon).map_err(|e| (Exit::Input, format!("{}: {e}", canon.display())))?;
        let name = canon
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let status = file_status(&name, meta.len());
        selected.push(FileEntry {
            rel_path: rel,
            size: meta.len(),
            status,
        });
    }

    selected.sort_by(|a, b| a.rel_path.to_lowercase().cmp(&b.rel_path.to_lowercase()));
    selected.dedup_by(|a, b| a.rel_path == b.rel_path);

    if selected.is_empty() {
        return Err((
            Exit::Input,
            "нечего паковать: ни один файл не выбран".to_string(),
        ));
    }

    let result = pack(&PackRequest {
        root: &root,
        selected: &selected,
        structure: opts.structure,
        structure_paths: None,
        instructions: &[],
    });

    for warning in &result.warnings {
        eprintln!("warning: {warning}");
    }
    if opts.strict && !result.warnings.is_empty() {
        return Err((
            Exit::Input,
            format!(
                "--strict: {} warning(ов), запись отменена",
                result.warnings.len()
            ),
        ));
    }
    if result.text.trim().is_empty() {
        return Err((
            Exit::Input,
            "нечего записывать: пустой результат (файлы не прочитаны?)".to_string(),
        ));
    }

    let chars = result.text.chars().count();
    if opts.print {
        println!("{}", result.text);
        eprintln!(
            "упаковано: {} файлов, {} символов",
            result.file_count, chars
        );
        return Ok(());
    }

    let Some(out) = opts.out.as_ref() else {
        return Err((Exit::Internal, "нет --out после валидации".to_string()));
    };
    let mode = match (out.exists(), opts.append, opts.overwrite) {
        (true, true, _) => WriteMode::Append,
        (true, false, true) => WriteMode::Overwrite,
        (true, false, false) => {
            return Err((
                Exit::Input,
                format!(
                    "{}: файл существует (нужен --append или --overwrite)",
                    out.display()
                ),
            ))
        }
        (false, _, _) => WriteMode::Create,
    };
    let outcome = write_markdown(out, &result.text, mode).map_err(|e| (Exit::Internal, e))?;

    if opts.json {
        let payload = serde_json::json!({
            "out": outcome.path.display().to_string(),
            "files": result.file_count,
            "chars": chars,
            "bytes": outcome.bytes,
            "warnings": result.warnings,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
        );
    } else {
        eprintln!(
            "упаковано: {} файлов, {} символов → {}",
            result.file_count,
            chars,
            outcome.path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    fn opts(root: PathBuf, out: PathBuf) -> Options {
        Options {
            root,
            out: Some(out),
            append: true,
            files: vec!["a.txt".to_string()],
            ..Options::default()
        }
    }

    #[test]
    fn parses_minimal_append() {
        let o = parse(&argv(&[
            "--files",
            "a.rs,b.rs",
            "--out",
            "report.md",
            "--append",
        ]))
        .unwrap();
        assert_eq!(o.files, ["a.rs", "b.rs"]);
        assert_eq!(o.out.as_deref(), Some(std::path::Path::new("report.md")));
        assert!(o.append);
        assert_eq!(o.structure, StructureMode::None);
    }

    #[test]
    fn positional_files_are_accepted() {
        let o = parse(&argv(&["--root", ".", "src/a.rs", "src/b.rs", "--print"])).unwrap();
        assert_eq!(o.files, ["src/a.rs", "src/b.rs"]);
        assert!(o.print);
    }

    #[test]
    fn parses_structure_modes() {
        for (text, expected) in [
            ("none", StructureMode::None),
            ("selected", StructureMode::Selected),
            ("all", StructureMode::All),
        ] {
            let o = parse(&argv(&["--files", "a.txt", "--print", "--structure", text])).unwrap();
            assert_eq!(o.structure, expected);
        }
        assert!(parse(&argv(&[
            "--files",
            "a.txt",
            "--print",
            "--structure",
            "bad"
        ]))
        .is_err());
    }

    #[test]
    fn rejects_conflicting_output_flags() {
        assert!(parse(&argv(&["--files", "a.txt", "--print", "--out", "x.md"])).is_err());
        assert!(parse(&argv(&["--files", "a.txt", "--print", "--json"])).is_err());
        assert!(parse(&argv(&[
            "--files",
            "a.txt",
            "--out",
            "x.md",
            "--append",
            "--overwrite",
        ]))
        .is_err());
        assert!(parse(&argv(&["--files", "a.txt", "--append"])).is_err());
        assert!(parse(&argv(&["--files", "a.txt"])).is_err());
    }

    #[test]
    fn rejects_escape_and_absolute_paths() {
        assert!(parse(&argv(&["--files", "../x", "--print"])).is_err());
        assert!(parse(&argv(&["--files", "C:/Windows/win.ini", "--print"])).is_err());
    }

    #[test]
    fn execute_appends_and_preserves_report() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::write(root.join("a.txt"), "AAA").unwrap();
        let report = root.join("report.md");
        fs::write(&report, "# Отчёт").unwrap();

        execute(&opts(root.clone(), report.clone())).unwrap();
        let first = fs::read_to_string(&report).unwrap();
        assert!(first.starts_with("# Отчёт\n\n---\n\n"));
        assert!(first.contains("<<<FILE: a.txt>>>\nAAA\n<<<END_FILE: a.txt>>>"));

        execute(&opts(root, report.clone())).unwrap();
        let second = fs::read_to_string(&report).unwrap();
        assert_eq!(second.matches("<<<FILE: a.txt>>>").count(), 2);
    }

    #[test]
    fn execute_refuses_existing_without_mode() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::write(root.join("a.txt"), "AAA").unwrap();
        let report = root.join("report.md");
        fs::write(&report, "СТАРОЕ").unwrap();
        let options = Options {
            root,
            out: Some(report.clone()),
            files: vec!["a.txt".to_string()],
            ..Options::default()
        };
        let err = execute(&options).unwrap_err();
        assert_eq!(err.0, Exit::Input);
        assert!(err.1.contains("файл существует"), "{}", err.1);
        assert_eq!(fs::read_to_string(&report).unwrap(), "СТАРОЕ");
    }

    #[test]
    fn execute_rejects_path_outside_root() {
        let dir = tempdir().unwrap();
        let options = Options {
            root: dir.path().to_path_buf(),
            out: Some(dir.path().join("report.md")),
            files: vec!["../outside.txt".to_string()],
            ..Options::default()
        };
        let err = execute(&options).unwrap_err();
        assert_eq!(err.0, Exit::Input);
    }
}
