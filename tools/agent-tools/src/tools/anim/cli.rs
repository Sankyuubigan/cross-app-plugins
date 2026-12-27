//! CLI тула anim: разбор подкоманд `status | generate | clean` и справка.
//!
//! Никаких путей конкретных машин/игр здесь нет: движок и рабочая папка
//! приходят из флагов, env (`KIMODO_DIR`, `KIMODO_WORK_DIR`) или JSON-конфига
//! `<exe_dir>/anim_config.json`; гейт задаётся хостом через `--gate-cmd`.

use std::path::PathBuf;

/// Результат разбора argv.
pub enum ParseOutcome {
    /// Разобранная команда.
    Args(AnimCommand),
    /// Явный `--help`: печатать и завершаться кодом 0.
    Help(String),
}

/// Подкоманды `agent-tools anim`.
#[derive(Debug, Clone)]
pub enum AnimCommand {
    Status(StatusArgs),
    Generate(GenerateArgs),
    Clean(CleanArgs),
}

#[derive(Debug, Clone, Default)]
pub struct StatusArgs {
    pub kimodo: Option<PathBuf>,
    pub work_dir: Option<PathBuf>,
    pub json: bool,
}

#[derive(Debug, Clone)]
pub struct GenerateArgs {
    /// Имя клипа (становится каталогом в work_dir).
    pub name: String,
    /// Текст промпта (`--prompt`).
    pub prompt: Option<String>,
    /// Либо файл промпта (`--prompt-file`).
    pub prompt_file: Option<PathBuf>,
    /// Кадров (fps=30).
    pub frames: u32,
    /// Шаги диффузии.
    pub steps: u32,
    /// Сколько сидов сгенерировать (лотерея хореографии).
    pub seeds: u32,
    /// База сидов (сиды идут подряд).
    pub seed_base: u64,
    /// Лимит параллельных процессов (None → из конфига).
    pub jobs: Option<usize>,
    /// Таймаут одного сида в секундах (None → из конфига).
    pub timeout: Option<u64>,
    pub kimodo: Option<PathBuf>,
    pub work_dir: Option<PathBuf>,
    /// Куда атомарно установить победителя (каталог клипа).
    pub out_dir: Option<PathBuf>,
    /// Разрешить перезапись существующего `--out-dir`.
    pub force: bool,
    /// Команда гейта-кандидата (подстановка `{dir}`, env `ANIM_CANDIDATE_DIR`).
    pub gate_cmd: Option<String>,
    /// Таймаут гейта на кандидата, секунды.
    pub gate_timeout: u64,
    /// Печатать отчёт JSON-ом.
    pub json: bool,
}

#[derive(Debug, Clone)]
pub struct CleanArgs {
    pub kimodo: Option<PathBuf>,
    pub work_dir: Option<PathBuf>,
    /// Сколько свежих прогонов на клип оставить.
    pub keep: usize,
    pub json: bool,
}

/// Общая справка.
pub fn usage() -> String {
    stock_usage("")
}

fn stock_usage(sub: &str) -> String {
    let head = if sub.is_empty() { "anim — генерация анимаций через kimodo.cpp (ядро anim-engine-core)" } else { sub };
    format!(
        "{head}

USAGE:
    agent-tools anim status  [--kimodo DIR] [--work-dir DIR] [--json]
    agent-tools anim generate --name <clip> (--prompt \"...\" | --prompt-file F) [опции]
    agent-tools anim clean   [--kimodo DIR] [--work-dir DIR] [--keep N] [--json]

ПОДКОМАНДЫ:
    status     проверить готовность движка (exe, DLL, .gguf, папка вывода)
    generate   сгенерировать сиды клипа в рабочую папку (work_dir)
    clean      удалить старые прогоны в work_dir, оставив --keep свежих на клип

generate, ОПЦИИ:
    --name <clip>        имя клипа (латиница/цифры/_; обязательно)
    --prompt \"...\"       промпт plain English
    --prompt-file F      ...или файл с промптом
    --frames <N>         24   (кадров, fps=30)
    --steps <N>          50   (шагов диффузии)
    --seeds <N>          3    (лотерея: генерится N сидов подряд от --seed-base)
    --seed-base <N>      42
    --jobs <N>           из конфига (лимит одновременных процессов движка)
    --timeout <SEC>      из конфига (таймаут одного сида)
    --kimodo <DIR>       папка kimodo.cpp (или env KIMODO_DIR / конфиг)
    --work-dir <DIR>     рабочая папка (или env KIMODO_WORK_DIR / конфиг);
                         по умолчанию <kimodo>/../anim_outputs
    --out-dir <DIR>      установить победителя в этот каталог (атомарно)
    --force              разрешить перезапись существующего --out-dir
    --gate-cmd \"<CMD>\"    команда-гейт для каждого готового сида: {{dir}}
                         подставляется путём кандидата, также задаётся env
                         ANIM_CANDIDATE_DIR; первый PASS (exit 0) становится
                         победителем, остальные сиды гасятся
    --gate-timeout <SEC> 60   (таймаут гейта на кандидата)
    --json               отчёт в JSON

CONFIG:
    anim_config.json рядом с exe (или env ANIM_CONFIG_PATH): ключи kimodo_dir,
    work_dir, motion_model, text_model, max_parallel, seed_timeout_secs.
    Приоритет: флаги → env → файл.

КОДЫ ВОЗВРАТА:
    0 успех / --help · 2 ошибка ввода · 4 внутренняя ошибка (движок не готов,
    все сиды/гейт провалились, отмена)."
    )
}

fn generate_usage() -> String {
    stock_usage("anim generate — сгенерировать сиды клипа")
}

fn status_usage() -> String {
    "anim status — проверить готовность движка\n\nUSAGE:\n    agent-tools anim status [--kimodo DIR] [--work-dir DIR] [--json]".to_string()
}

fn clean_usage() -> String {
    "anim clean — удалить старые прогоны в work_dir\n\nUSAGE:\n    agent-tools anim clean [--kimodo DIR] [--work-dir DIR] [--keep N] [--json]".to_string()
}

fn parse_u32(v: &str, flag: &str) -> Result<u32, String> {
    v.parse().map_err(|_| format!("{}: нужно целое число, получено '{}'", flag, v))
}

fn parse_u64(v: &str, flag: &str) -> Result<u64, String> {
    v.parse().map_err(|_| format!("{}: нужно целое число, получено '{}'", flag, v))
}

fn parse_usize(v: &str, flag: &str) -> Result<usize, String> {
    v.parse().map_err(|_| format!("{}: нужно целое число, получено '{}'", flag, v))
}

/// Разбор argv (`argv[0]="agent-tools"`, `argv[1]="anim"`).
pub fn parse(args: &[String]) -> Result<ParseOutcome, String> {
    let rest = if args.len() > 2 { &args[2..] } else { &[][..] };
    let Some(first) = rest.first() else {
        return Err("нужна подкоманда: status | generate | clean (справка: agent-tools anim --help)".into());
    };
    if first == "--help" || first == "-h" {
        return Ok(ParseOutcome::Help(usage()));
    }
    let sub_args = &rest[1..];
    let wants_help = sub_args.iter().any(|s| s == "--help" || s == "-h");
    match first.as_str() {
        "status" => {
            if wants_help {
                return Ok(ParseOutcome::Help(status_usage()));
            }
            parse_status(sub_args).map(|a| ParseOutcome::Args(AnimCommand::Status(a)))
        }
        "generate" => {
            if wants_help {
                return Ok(ParseOutcome::Help(generate_usage()));
            }
            parse_generate(sub_args).map(|a| ParseOutcome::Args(AnimCommand::Generate(a)))
        }
        "clean" => {
            if wants_help {
                return Ok(ParseOutcome::Help(clean_usage()));
            }
            parse_clean(sub_args).map(|a| ParseOutcome::Args(AnimCommand::Clean(a)))
        }
        other => Err(format!(
            "неизвестная подкоманда '{}': нужна status | generate | clean",
            other
        )),
    }
}

/// Взять значение флага (следующий элемент), либо ошибка.
fn take_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("нет значения для {}", flag))
}

fn parse_status(args: &[String]) -> Result<StatusArgs, String> {
    let mut a = StatusArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--kimodo" => a.kimodo = Some(PathBuf::from(take_value(args, &mut i, "--kimodo")?)),
            "--work-dir" => a.work_dir = Some(PathBuf::from(take_value(args, &mut i, "--work-dir")?)),
            "--json" => a.json = true,
            other => return Err(format!("неизвестный флаг {}", other)),
        }
        i += 1;
    }
    Ok(a)
}

fn parse_generate(args: &[String]) -> Result<GenerateArgs, String> {
    let mut a = GenerateArgs {
        name: String::new(),
        prompt: None,
        prompt_file: None,
        frames: 24,
        steps: 50,
        seeds: 3,
        seed_base: 42,
        jobs: None,
        timeout: None,
        kimodo: None,
        work_dir: None,
        out_dir: None,
        force: false,
        gate_cmd: None,
        gate_timeout: 60,
        json: false,
    };
    let mut name_set = false;
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "--name" => {
                a.name = take_value(args, &mut i, flag)?;
                name_set = true;
            }
            "--prompt" => a.prompt = Some(take_value(args, &mut i, flag)?),
            "--prompt-file" => a.prompt_file = Some(PathBuf::from(take_value(args, &mut i, flag)?)),
            "--frames" => a.frames = parse_u32(&take_value(args, &mut i, flag)?, flag)?,
            "--steps" => a.steps = parse_u32(&take_value(args, &mut i, flag)?, flag)?,
            "--seeds" => a.seeds = parse_u32(&take_value(args, &mut i, flag)?, flag)?,
            "--seed-base" => a.seed_base = parse_u64(&take_value(args, &mut i, flag)?, flag)?,
            "--jobs" => a.jobs = Some(parse_usize(&take_value(args, &mut i, flag)?, flag)?),
            "--timeout" => a.timeout = Some(parse_u64(&take_value(args, &mut i, flag)?, flag)?),
            "--kimodo" => a.kimodo = Some(PathBuf::from(take_value(args, &mut i, flag)?)),
            "--work-dir" => a.work_dir = Some(PathBuf::from(take_value(args, &mut i, flag)?)),
            "--out-dir" => a.out_dir = Some(PathBuf::from(take_value(args, &mut i, flag)?)),
            "--force" => a.force = true,
            "--gate-cmd" => a.gate_cmd = Some(take_value(args, &mut i, flag)?),
            "--gate-timeout" => {
                a.gate_timeout = parse_u64(&take_value(args, &mut i, flag)?, flag)?
            }
            "--json" => a.json = true,
            other => return Err(format!("неизвестный флаг {}", other)),
        }
        i += 1;
    }
    if !name_set {
        return Err("обязателен --name <clip>".into());
    }
    anim_engine_core::staging::validate_clip_name(&a.name).map_err(|e| e.to_string())?;
    if a.prompt.is_some() && a.prompt_file.is_some() {
        return Err("--prompt и --prompt-file взаимоисключающи".into());
    }
    match (&a.prompt, &a.prompt_file) {
        (None, None) => return Err("нужен --prompt \"...\" или --prompt-file F".into()),
        (Some(p), _) if p.trim().is_empty() => return Err("--prompt пустой".into()),
        _ => {}
    }
    if a.frames < 2 {
        return Err(format!("--frames: нужно >= 2, получено {}", a.frames));
    }
    if a.steps < 1 {
        return Err("--steps: нужно >= 1".into());
    }
    if a.seeds < 1 {
        return Err("--seeds: нужно >= 1".into());
    }
    if let Some(j) = a.jobs {
        if j < 1 {
            return Err("--jobs: нужно >= 1".into());
        }
    }
    if let Some(t) = a.timeout {
        if t < 1 {
            return Err("--timeout: нужно >= 1 с".into());
        }
    }
    if a.gate_timeout < 1 {
        return Err("--gate-timeout: нужно >= 1 с".into());
    }
    Ok(a)
}

fn parse_clean(args: &[String]) -> Result<CleanArgs, String> {
    let mut a = CleanArgs {
        kimodo: None,
        work_dir: None,
        keep: 5,
        json: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--kimodo" => a.kimodo = Some(PathBuf::from(take_value(args, &mut i, "--kimodo")?)),
            "--work-dir" => a.work_dir = Some(PathBuf::from(take_value(args, &mut i, "--work-dir")?)),
            "--keep" => a.keep = parse_usize(&take_value(args, &mut i, "--keep")?, "--keep")?,
            "--json" => a.json = true,
            other => return Err(format!("неизвестный флаг {}", other)),
        }
        i += 1;
    }
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        let mut v = vec!["agent-tools".to_string(), "anim".to_string()];
        v.extend(items.iter().map(|s| s.to_string()));
        v
    }

    fn expect_generate(items: &[&str]) -> GenerateArgs {
        match parse(&argv(items)) {
            Ok(ParseOutcome::Args(AnimCommand::Generate(a))) => a,
            Ok(ParseOutcome::Args(_)) => panic!("ожидалась generate"),
            Ok(ParseOutcome::Help(_)) => panic!("ожидалась generate, а не help"),
            Err(e) => panic!("ожидалась generate, получена ошибка: {e}"),
        }
    }

    #[test]
    fn help_returns_help_outcome() {
        for items in [vec!["--help"], vec!["generate", "--help"], vec!["status", "--help"], vec!["clean", "--help"]] {
            match parse(&argv(&items)) {
                Ok(ParseOutcome::Help(txt)) => assert!(txt.contains("USAGE"), "справка без USAGE"),
                _ => panic!("--help обязан вернуть Help"),
            }
        }
    }

    #[test]
    fn no_subcommand_or_old_style_is_input_error() {
        for items in [vec![], vec!["--name", "clip", "--prompt", "x"], vec!["gen"] ] {
            assert!(parse(&argv(&items)).is_err(), "{items:?} обязано быть ошибкой ввода");
        }
    }

    #[test]
    fn generate_minimal_defaults() {
        let a = expect_generate(&["generate", "--name", "cast_zap", "--prompt", "a short cast"]);
        assert_eq!(a.name, "cast_zap");
        assert_eq!(a.frames, 24);
        assert_eq!(a.steps, 50);
        assert_eq!(a.seeds, 3);
        assert_eq!(a.seed_base, 42);
        assert_eq!(a.gate_timeout, 60);
        assert!(a.jobs.is_none());
        assert!(a.timeout.is_none());
        assert!(a.kimodo.is_none(), "путей машин в дефолтах быть не должно");
        assert!(a.out_dir.is_none());
        assert!(!a.force);
    }

    #[test]
    fn generate_rejects_bad_inputs() {
        let bad: Vec<Vec<&str>> = vec![
            vec!["generate", "--prompt", "x"],
            vec!["generate", "--name", "", "--prompt", "x"],
            vec!["generate", "--name", "cast-zap", "--prompt", "x"],
            vec!["generate", "--name", "a/b", "--prompt", "x"],
            vec!["generate", "--name", "clip", "--prompt", "   "],
            vec!["generate", "--name", "clip"],
            vec!["generate", "--name", "clip", "--prompt", "x", "--prompt-file", "p.txt"],
            vec!["generate", "--name", "clip", "--prompt", "x", "--frames", "1"],
            vec!["generate", "--name", "clip", "--prompt", "x", "--steps", "0"],
            vec!["generate", "--name", "clip", "--prompt", "x", "--seeds", "0"],
            vec!["generate", "--name", "clip", "--prompt", "x", "--jobs", "0"],
            vec!["generate", "--name", "clip", "--prompt", "x", "--timeout", "0"],
            vec!["generate", "--name", "clip", "--prompt", "x", "--gate-timeout", "0"],
            vec!["generate", "--name", "clip", "--prompt"],
            vec!["generate", "--name", "clip", "--prompt", "x", "--type", "legacy_flag"],
        ];
        for items in bad {
            assert!(
                parse(&argv(&items)).is_err(),
                "вход {items:?} обязан отбраковаться"
            );
        }
    }

    #[test]
    fn generate_accepts_full_flags() {
        let a = expect_generate(&[
            "generate", "--name", "clip", "--prompt-file", "p.txt",
            "--frames", "60", "--steps", "30", "--seeds", "2", "--seed-base", "100",
            "--jobs", "1", "--timeout", "300", "--kimodo", "K", "--work-dir", "W",
            "--out-dir", "O", "--force", "--gate-cmd", "probe {dir}", "--gate-timeout", "15", "--json",
        ]);
        assert_eq!(a.frames, 60);
        assert_eq!(a.seeds, 2);
        assert_eq!(a.seed_base, 100);
        assert_eq!(a.jobs, Some(1));
        assert_eq!(a.timeout, Some(300));
        assert_eq!(a.gate_cmd.as_deref(), Some("probe {dir}"));
        assert!(a.force && a.json);
    }

    #[test]
    fn status_and_clean_parse() {
        match parse(&argv(&["status", "--kimodo", "K", "--json"])) {
            Ok(ParseOutcome::Args(AnimCommand::Status(a))) => {
                assert_eq!(a.kimodo, Some(PathBuf::from("K")));
                assert!(a.json);
            }
            _ => panic!("status обязан парситься"),
        }
        match parse(&argv(&["clean", "--work-dir", "W", "--keep", "3"])) {
            Ok(ParseOutcome::Args(AnimCommand::Clean(a))) => {
                assert_eq!(a.work_dir, Some(PathBuf::from("W")));
                assert_eq!(a.keep, 3);
            }
            _ => panic!("clean обязан парситься"),
        }
        assert!(parse(&argv(&["clean", "--keep", "x"])).is_err());
        assert!(parse(&argv(&["status", "--nope"])).is_err());
    }
}
