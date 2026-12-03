//! Shell-тулы ядра: `bash` (выполнение команд с таймаутом и запретами) и
//! `run_tests` (запуск тестов/сборки по БЕЛОМУ СПИСКУ команд — без плашки).

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::contract::{is_within_root, resolve_path, truncate, CodeTool, ToolCtx, ToolError};
use crate::pruner::{self, Family};

/// Разрушительные операции, которые нельзя надёжно распарсить как git:
/// проверка подстрокой по всей команде (включая вложенные shell-строки).
const FORBIDDEN_DESTRUCTIVE: &[&str] = &[
    "rm -rf /",
    "rm -rf ~",
    "del /s /q c:",
    "format c:",
    "rd /s /q c:",
    "shutdown",
    "taskkill",
    "mkfs",
    "dd if=",
    "chmod -r 777 /",
];

/// Git-подкоманды, меняющие историю/рабочее дерево без разрешения.
const FORBIDDEN_GIT_SUBCOMMANDS: &[&str] = &[
    "commit", "push", "pull", "rebase", "merge", "checkout", "reset", "clean", "stash", "revert",
    "rm", "fetch",
];

/// Zero-Hijack: системный ввод мыши/клавиатуры, перехват фокуса и захват
/// рабочего стола запрещены. Агент тестирует GUI фоновым протоколом своего
/// стека (ADB, CDP, VisualTestContext, headless), а не мышью владельца.
const FORBIDDEN_OS_INPUT: &[&str] = &[
    "sendkeys",
    "sendinput",
    "mouse_event",
    "keybd_event",
    "setcursorpos",
    "setforegroundwindow",
    "switchtothiswindow",
    "appactivate",
    "blockinput",
    "pyautogui",
    "pynput",
    "pydirectinput",
    "xdotool",
    "nircmd",
    "copyfromscreen",
    "imagegrab.grab",
    "mss.mss",
];

/// Найти запрещённый паттерн системного ввода. `allow` — явный обход
/// (`CODE_TOOLS_ALLOW_OS_INPUT=1`), нужен только человеку за машиной.
fn os_input_blocked(command: &str, allow: bool) -> Option<&'static str> {
    if allow {
        return None;
    }
    let lower = command.to_lowercase();
    FORBIDDEN_OS_INPUT
        .iter()
        .copied()
        .find(|pattern| lower.contains(*pattern))
}

/// Проверка Zero-Hijack с учётом env-обхода.
fn os_input_forbidden(command: &str) -> Option<&'static str> {
    let allow = std::env::var("CODE_TOOLS_ALLOW_OS_INPUT")
        .map(|v| v == "1")
        .unwrap_or(false);
    os_input_blocked(command, allow)
}

/// Проверка команды: разбор на простые команды + git-подкоманда, а не
/// подстрока. Иначе `git -C repo commit`, `git  commit` и
/// `cmd /c "git commit"` проскакивают мимо списка запретов.
fn command_forbidden(command: &str) -> Option<String> {
    check_forbidden(command, 0)
}

fn check_forbidden(command: &str, depth: usize) -> Option<String> {
    if depth > 4 {
        return None;
    }
    let lower = command.to_lowercase();
    if let Some(pattern) = FORBIDDEN_DESTRUCTIVE.iter().find(|p| lower.contains(**p)) {
        return Some(format!("разрушительная операция: {}", pattern));
    }
    for simple in split_simple_commands(command) {
        let tokens = tokenize(&simple);
        let start = skip_wrappers(&tokens);
        let Some(program) = tokens.get(start) else {
            continue;
        };
        let name = program_name(program);
        let args = &tokens[start + 1..];
        if name == "git" {
            if let Some(sub) = git_subcommand(args) {
                let sub = sub.to_ascii_lowercase().replace('\\', "");
                if FORBIDDEN_GIT_SUBCOMMANDS.contains(&sub.as_str()) {
                    return Some(format!("git {}", sub));
                }
                if (sub == "branch" || sub == "tag")
                    && args
                        .iter()
                        .any(|a| a == "-d" || a == "-D" || a == "--delete")
                {
                    return Some(format!("git {} --delete", sub));
                }
            }
            continue;
        }
        if let Some(inner) = nested_shell_command(&name, args) {
            if let Some(bad) = check_forbidden(&inner, depth + 1) {
                return Some(bad);
            }
        }
    }
    None
}

/// Разбить строку на простые команды по `&&`, `||`, `;`, `|`, `&` и переводам
/// строк — только вне кавычек.
fn split_simple_commands(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                current.push(ch);
            }
            '"' if !in_single => {
                in_double = !in_double;
                current.push(ch);
            }
            '&' | '|' | ';' | '\n' if !in_single && !in_double => {
                if (ch == '&' || ch == '|') && chars.peek() == Some(&ch) {
                    chars.next();
                }
                if !current.trim().is_empty() {
                    out.push(std::mem::take(&mut current));
                } else {
                    current.clear();
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

/// Разбить простую команду на токены с учётом кавычек.
///
/// Обратный слэш снимается только перед кавычкой/слэшем/пробелом: иначе
/// Windows-путь `C:\Git\git.exe` потерял бы разделители.
fn tokenize(segment: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = segment.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '\\' if !in_single => match chars.peek().copied() {
                Some(next) if matches!(next, '"' | '\'' | '\\') || next.is_whitespace() => {
                    current.push(chars.next().unwrap_or(next));
                }
                _ => current.push(ch),
            },
            c if c.is_whitespace() && !in_single && !in_double => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Имя исполняемого файла без пути, в нижнем регистре.
fn program_name(token: &str) -> String {
    let name = token.rsplit(['\\', '/']).next().unwrap_or(token);
    name.trim_matches('"').to_ascii_lowercase()
}

/// Присваивание переменной перед командой (`FOO=bar git ...`).
fn is_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Пропустить обёртки `env`/`sudo`/`command`/присваивания и их флаги.
fn skip_wrappers(tokens: &[String]) -> usize {
    let mut i = 0;
    while i < tokens.len() {
        let name = program_name(&tokens[i]);
        match name.as_str() {
            "env" => {
                i += 1;
                while i < tokens.len() && (tokens[i].starts_with('-') || is_assignment(&tokens[i]))
                {
                    let takes_value =
                        matches!(tokens[i].as_str(), "-u" | "--unset" | "-C" | "--chdir");
                    i += if takes_value { 2 } else { 1 };
                }
            }
            "sudo" | "doas" => {
                i += 1;
                while i < tokens.len() && tokens[i].starts_with('-') {
                    let takes_value = matches!(
                        tokens[i].as_str(),
                        "-u" | "-g" | "-C" | "-p" | "--user" | "--group"
                    );
                    i += if takes_value { 2 } else { 1 };
                }
            }
            "command" | "builtin" | "exec" | "time" | "nohup" => {
                i += 1;
                while i < tokens.len() && tokens[i].starts_with('-') {
                    i += 1;
                }
            }
            _ if is_assignment(&tokens[i]) => i += 1,
            _ => break,
        }
    }
    i
}

/// Первая не-опция git после флагов, которые сами потребляют значение.
fn git_subcommand(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            i += 1;
            continue;
        }
        if matches!(
            arg.as_str(),
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--exec-path"
                | "--config-env"
                | "--super-prefix"
        ) {
            i += 2;
            continue;
        }
        if arg.starts_with("-C") || arg.starts_with("-c") {
            i += 1;
            continue;
        }
        if arg.starts_with("--git-dir=")
            || arg.starts_with("--work-tree=")
            || arg.starts_with("--namespace=")
            || arg.starts_with("--exec-path=")
            || arg.starts_with("--config-env=")
        {
            i += 1;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            i += 1;
            continue;
        }
        // `git co\mmit` в shell эквивалентен `git commit` — снимаем экранирование.
        return Some(arg.clone());
    }
    None
}

/// Внутренняя команда вложенного shell (`cmd /c`, `bash -c`, `pwsh -Command`).
fn nested_shell_command(name: &str, args: &[String]) -> Option<String> {
    let name = name.strip_suffix(".exe").unwrap_or(name);
    let (flags, shell): (&[&str], bool) = match name {
        "cmd" => (&["/c", "/k"], false),
        "powershell" | "pwsh" => (&["-command", "-c"], false),
        "bash" | "sh" | "dash" | "zsh" | "ksh" | "ash" => (&["-c"], true),
        _ => return None,
    };
    for (i, arg) in args.iter().enumerate() {
        let lower = arg.to_ascii_lowercase();
        let matched = flags.contains(&lower.as_str())
            || (shell
                && lower.starts_with('-')
                && !lower.starts_with("--")
                && lower.ends_with('c'));
        if matched {
            let inner = args[i + 1..].join(" ");
            return (!inner.trim().is_empty()).then_some(inner);
        }
    }
    None
}

/// Найти исполняемый файл в PATH (на Windows npm/cargo — это npm.cmd и т.п.).
fn resolve_executable(program: &str) -> String {
    if !cfg!(windows) {
        return program.to_string();
    }
    let mut candidates: Vec<String> = vec![program.to_string()];
    let has_ext = Path::new(program).extension().is_some();
    if !has_ext {
        candidates.insert(0, format!("{}.cmd", program));
        candidates.insert(1, format!("{}.exe", program));
        candidates.insert(2, format!("{}.bat", program));
    }
    let paths = std::env::var("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&paths) {
        for c in &candidates {
            let p = dir.join(c);
            if p.is_file() {
                return p.to_string_lossy().to_string();
            }
        }
    }
    program.to_string()
}

/// Запуск команды с таймаутом. Возвращает (stdout+stderr, exit_code).
/// Убивает процесс по истечении таймаута. На Windows npm/cargo — это .cmd/.exe
/// обёртки: резолвим исполняемый файл по PATH.
fn run_command(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout: Duration,
) -> Result<(String, i32), ToolError> {
    let resolved = resolve_executable(program);
    let mut cmd = Command::new(&resolved);
    cmd.args(args)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW — без пустых консольных окон
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| ToolError::Io(format!("не удалось запустить {}: {}", resolved, e)))?;
    // Job Object: таймаут/отмена гасят ВСЁ дерево (cmd → npm → node, godot),
    // а не только прямого ребёнка. Best-effort: без job остаётся kill_process_tree.
    let job = engine_proc_util::JobGuard::assign(&child);

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    if let Some(job) = &job {
                        job.terminate();
                    }
                    engine_proc_util::kill_process_tree(&mut child);
                    return Err(ToolError::Timeout(format!(
                        "команда превысила таймаут {} сек",
                        timeout.as_secs()
                    )));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(ToolError::Io(format!("ошибка ожидания процесса: {}", e))),
        }
    };

    let mut output = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        use std::io::Read;
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        output.push_str(&String::from_utf8_lossy(&buf));
    }
    if let Some(mut stderr) = child.stderr.take() {
        use std::io::Read;
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        let stderr = String::from_utf8_lossy(&buf);
        if !stderr.trim().is_empty() {
            output.push_str(&format!("\n[stderr]\n{}", stderr));
        }
    }

    let code = status.code().unwrap_or(-1);
    Ok((output, code))
}

/// `bash` — выполнение shell-команды в корне проекта.
pub struct Bash;

impl CodeTool for Bash {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        "Выполнить shell-команду в корне проекта (cwd — корень или указанная папка внутри корня). command — команда; timeout_sec — таймаут (по умолчанию 30, максимум 120); cwd — рабочая папка относительно корня. ЗАПРЕЩЕНЫ git-мутации (commit/push/pull/rebase/merge/checkout/reset и т.п.), разрушительные команды и Zero-Hijack: SendInput/SendKeys/mouse_event/keybd_event/SetCursorPos/SetForegroundWindow/pyautogui/CopyFromScreen (обход только CODE_TOOLS_ALLOW_OS_INPUT=1). GUI тестируй фоновым ui_test. Результат — stdout+stderr. Запуск в корне авто-разрешён (логируется); вне корня — запросит подтверждение."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell-команда для выполнения"},
                "timeout_sec": {"type": "integer", "description": "Таймаут в секундах (по умолчанию 30, максимум 120)"},
                "cwd": {"type": "string", "description": "Рабочая папка относительно корня (по умолчанию корень)"}
            },
            "required": ["command"]
        })
    }
    fn is_readonly(&self) -> bool {
        false
    }
    fn execute(&self, args: &Value, ctx: &ToolCtx) -> Result<String, ToolError> {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                ToolError::Usage("параметр 'command' (строка) обязателен".to_string())
            })?;
        if command.trim().is_empty() {
            return Err(ToolError::Usage("command пуст".to_string()));
        }
        if let Some(bad) = command_forbidden(command) {
            return Err(ToolError::Forbidden(format!(
                "команда содержит запрещённую операцию: {}",
                bad
            )));
        }
        if let Some(pattern) = os_input_forbidden(command) {
            return Err(ToolError::Forbidden(format!(
                "ЗАБЛОКИРОВАНО (Zero-Hijack): системный ввод мыши/клавиатуры, перехват фокуса и скриншот экрана владельца запрещены (паттерн `{pattern}`). Используй фоновый тул ui_test (android/tauri/gpui/godot) или run_tests."
            )));
        }
        let timeout = Duration::from_secs(
            args.get("timeout_sec")
                .and_then(|v| v.as_u64())
                .unwrap_or(30)
                .clamp(1, 120),
        );
        let cwd = args
            .get("cwd")
            .and_then(|v| v.as_str())
            .map(|p| resolve_path(ctx.workspace_root, p))
            .unwrap_or_else(|| ctx.workspace_root.to_path_buf());
        // bash — исполнитель кода в рабочем воркспейсе: разрешение проверяем по
        // `workspace_root`, а НЕ по узкой файловой зоне записи. Файловые мутаторы
        // (write_file/edit_file) строго ограничены авторизатором записи хоста.
        if !is_within_root(ctx.workspace_root, &cwd) {
            return Err(ToolError::Forbidden(format!(
                "запуск bash вне рабочего воркспейса '{}' запрещён (cwd: {})",
                ctx.workspace_root.display(),
                cwd.display()
            )));
        }

        let program = if cfg!(target_os = "windows") {
            "cmd"
        } else {
            "sh"
        };
        let args: Vec<String> = if cfg!(target_os = "windows") {
            vec!["/C".to_string(), command.to_string()]
        } else {
            vec!["-c".to_string(), command.to_string()]
        };
        let (output, code) = run_command(program, &args, &cwd, timeout)?;
        let status = if code == 0 { "✅" } else { "❌" };
        let out = if output.trim().is_empty() {
            format!("{} Команда завершилась с кодом {}", status, code)
        } else {
            format!(
                "{} Команда завершилась с кодом {}\n{}",
                status,
                code,
                truncate(&output, 12000)
            )
        };
        Ok(out)
    }
}

/// Белый список команд `run_tests`. Имена — ключи, значение — (программа, аргументы).
fn test_commands() -> Vec<(&'static str, &'static str, &'static [&'static str])> {
    vec![
        ("npm_test", "npm", &["test"]),
        ("npm_build", "npm", &["run", "build"]),
        ("npm_lint", "npm", &["run", "lint"]),
        ("npm_typecheck", "npm", &["run", "typecheck"]),
        ("cargo_test", "cargo", &["test"]),
        ("cargo_check", "cargo", &["check"]),
        // Godot 4: --check-only со скриптом; headless-прогон проекта/скрипта.
        (
            "godot_check",
            "godot",
            &["--headless", "--check-only", "--script"],
        ),
        (
            "godot_script",
            "godot",
            &["--headless", "--fixed-fps", "60", "--quit-after"],
        ),
    ]
}

/// Godot 4 часто завершается с кодом 0 даже при `Parse Error` / `SCRIPT ERROR`:
/// такие строки в stdout/stderr — провал независимо от exit code.
fn godot_output_failed(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.contains("Parse Error") || line.contains("SCRIPT ERROR"))
}

/// Семейство команды для чистки вывода: у сборки и линтера PASS-шума нет.
fn family_for(command: &str) -> Family {
    match command {
        "cargo_test" => Family::Cargo,
        "npm_test" => Family::Vitest,
        _ => Family::None,
    }
}

/// `run_tests` — запуск тестов/сборки по белому списку (без подтверждения).
pub struct RunTests;

impl CodeTool for RunTests {
    fn name(&self) -> &str {
        "run_tests"
    }
    fn description(&self) -> &str {
        "Запустить тесты/сборку/линт по БЕЛОМУ СПИСКУ команд (без подтверждения пользователя — это безопасно, команды предопределены). command — одно из: npm_test, npm_build, npm_lint, npm_typecheck, cargo_test, cargo_check, godot_check, godot_script. filter — необязательный фильтр тестов (передаётся после команды). cwd — необязательный рабочий каталог ВНУТРИ воркспейса (например папка Godot-проекта). godot_check требует script (путь к .gd), godot_script принимает quit_after (по умолчанию 600) и опциональный script; godot_bin — путь к Godot.exe (иначе env GODOT_BIN или 'godot' из PATH). timeout_sec — таймаут (по умолчанию 120, для Godot 300, максимум 300). Godot 4 иногда возвращает exit 0 при Parse Error / SCRIPT ERROR — такие строки считаются провалом. Вывод тестов очищается от PASS-шума: остаются сводка, имена упавших тестов и их вывод со стектрейсами; огромный блок упавшего теста режется ПОСЕРЕДИНЕ (голова и хвост), потому что стектрейс в конце."
    }
    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "enum": ["npm_test", "npm_build", "npm_lint", "npm_typecheck", "cargo_test", "cargo_check", "godot_check", "godot_script"], "description": "Команда из белого списка"},
                "filter": {"type": "string", "description": "Необязательный фильтр тестов (например имя теста или файл)"},
                "cwd": {"type": "string", "description": "Рабочий каталог внутри воркспейса (для Godot — корень проекта)"},
                "script": {"type": "string", "description": "Путь к .gd для godot_check (обязателен) или для godot_script (опционален)"},
                "quit_after": {"type": "integer", "description": "Для godot_script: кадров/итераций до выхода (по умолчанию 600)"},
                "godot_bin": {"type": "string", "description": "Путь к Godot.exe (иначе env GODOT_BIN или 'godot' из PATH)"},
                "timeout_sec": {"type": "integer", "description": "Таймаут в секундах (по умолчанию 120, для Godot 300, максимум 300)"}
            },
            "required": ["command"]
        })
    }
    fn is_readonly(&self) -> bool {
        false
    }
    fn execute(&self, args: &Value, ctx: &ToolCtx) -> Result<String, ToolError> {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::Usage("параметр 'command' обязателен".to_string()))?;
        let (program, base_args) = test_commands()
            .into_iter()
            .find(|(name, _, _)| name == &command)
            .map(|(_, p, a)| (p, a.iter().map(|s| s.to_string()).collect::<Vec<String>>()))
            .ok_or_else(|| {
                ToolError::Usage(format!(
                    "неизвестная команда '{}' (см. список в описании)",
                    command
                ))
            })?;
        let is_godot = command.starts_with("godot");
        let timeout = Duration::from_secs(
            args.get("timeout_sec")
                .and_then(|v| v.as_u64())
                .unwrap_or(if is_godot { 300 } else { 120 })
                .clamp(1, 300),
        );
        let cwd = match args
            .get("cwd")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            Some(p) => resolve_path(ctx.workspace_root, p),
            None => ctx.workspace_root.to_path_buf(),
        };
        if !is_within_root(ctx.workspace_root, &cwd) {
            return Err(ToolError::Forbidden(format!(
                "run_tests вне рабочего воркспейса '{}' запрещён (cwd: {})",
                ctx.workspace_root.display(),
                cwd.display()
            )));
        }
        let filter = args.get("filter").and_then(|v| v.as_str()).unwrap_or("");
        let script = args
            .get("script")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut full_args = base_args;
        if is_godot {
            if command == "godot_check" {
                let script = script.ok_or_else(|| {
                    ToolError::Usage(
                        "godot_check требует параметр 'script' (путь к .gd относительно cwd)"
                            .to_string(),
                    )
                })?;
                full_args.push(script.to_string());
            } else {
                let quit_after = args
                    .get("quit_after")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(600)
                    .clamp(1, 100_000);
                full_args.push(quit_after.to_string());
                if let Some(script) = script {
                    full_args.push("--script".to_string());
                    full_args.push(script.to_string());
                }
            }
        } else if !filter.is_empty() {
            full_args.push("--".to_string());
            full_args.push(filter.to_string());
        }

        let program = if is_godot {
            args.get("godot_bin")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    std::env::var("GODOT_BIN")
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| "godot".to_string())
        } else {
            program.to_string()
        };

        let (output, code) = run_command(&program, &full_args, &cwd, timeout)?;
        let godot_failed = is_godot && godot_output_failed(&output);
        let ok = code == 0 && !godot_failed;
        let status = if ok { "✅" } else { "❌" };
        // PASS-шум выкидывается ДО обрезки по длине: иначе обрезка съест хвост,
        // где находится стектрейс упавшего теста.
        let cleaned = pruner::prune(family_for(command), &output);
        log::info!(
            "run_tests: {} — вывод до {} символов, после чистки {} символов",
            command,
            output.chars().count(),
            cleaned.chars().count()
        );
        let mut out = if cleaned.trim().is_empty() {
            format!("{} {} завершилась с кодом {}", status, command, code)
        } else {
            format!(
                "{} {} завершилась с кодом {}\n{}",
                status,
                command,
                code,
                truncate(&cleaned, 16000)
            )
        };
        if godot_failed {
            out.push_str(
                "\n❌ В выводе Godot есть Parse Error / SCRIPT ERROR — считаем провалом, даже если exit code 0.",
            );
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::test_util::{auth_for, tmpdir};
    use crate::contract::ToolCtx;

    #[test]
    fn bash_echo_works() {
        let d = tmpdir("shell", "bash_echo");
        let auth = auth_for(&d);
        let ctx = ToolCtx::new(&d, &auth);
        let r = Bash
            .execute(&serde_json::json!({"command": "echo hello_world"}), &ctx)
            .unwrap();
        assert!(r.contains("hello_world"));
        assert!(r.contains("✅") || r.contains("кодом 0"));
    }

    #[test]
    fn bash_rejects_git_mutation() {
        let d = tmpdir("shell", "bash_git");
        let auth = auth_for(&d);
        let ctx = ToolCtx::new(&d, &auth);
        let err = Bash
            .execute(&serde_json::json!({"command": "git commit -m x"}), &ctx)
            .unwrap_err();
        assert!(matches!(err, ToolError::Forbidden(_)));
    }

    #[test]
    fn bash_rejects_git_mutations_with_flags_and_whitespace() {
        for command in [
            "git  commit -m x",
            "git -C repo commit -m x",
            "git -c user.name=x commit -m x",
            "git --git-dir=.git push",
            "git branch -D feature",
            "git branch --delete feature",
            "git tag -d v1",
        ] {
            assert!(
                command_forbidden(command).is_some(),
                "должно быть запрещено: {command}"
            );
        }
    }

    #[test]
    fn bash_allows_readonly_git_and_mentions_in_other_commands() {
        for command in [
            "git status",
            "git -C repo status",
            "git log --oneline",
            "git branch feature",
            "echo git commit",
        ] {
            assert!(
                command_forbidden(command).is_none(),
                "должно быть разрешено: {command}"
            );
        }
    }

    #[test]
    fn bash_rejects_git_inside_nested_shells() {
        for command in [
            "cmd /c \"git commit -m x\"",
            "bash -lc 'git push origin main'",
            "powershell -Command \"git merge feature\"",
            "echo ok && git reset --hard",
        ] {
            assert!(
                command_forbidden(command).is_some(),
                "вложенный запрет: {command}"
            );
        }
    }

    #[test]
    fn bash_rejects_os_input_and_screen_capture() {
        for command in [
            "powershell -Command \"(New-Object -ComObject WScript.Shell).SendKeys('x')\"",
            "powershell -c \"Add-Type ...; [W]::mouse_event(2,0,0,0,0)\"",
            "powershell -c \"[W]::SetCursorPos(10,10)\"",
            "powershell -c \"[W]::SetForegroundWindow($h)\"",
            "python -c \"import pyautogui; pyautogui.click(1,2)\"",
            "python -c \"from pynput import mouse\"",
            "python -c \"from PIL import ImageGrab; ImageGrab.grab()\"",
            "python -c \"import mss; mss.mss()\"",
            "powershell -c \"$bmp.CopyFromScreen(0,0,0,0,$size)\"",
            "xdotool mousemove 10 10",
            "nircmd sendkeypress enter",
        ] {
            assert!(
                os_input_blocked(command, false).is_some(),
                "Zero-Hijack должен блокировать: {command}"
            );
        }
    }

    #[test]
    fn bash_allows_background_ui_and_regular_commands() {
        for command in [
            "cargo test",
            "git status",
            "agent-tools.exe ui android tree",
            "agent-tools.exe ui godot screenshot --path .",
            "cargo run -p fleet-ui",
        ] {
            assert!(
                os_input_blocked(command, false).is_none(),
                "должно быть разрешено: {command}"
            );
        }
    }

    #[test]
    fn bash_os_input_guard_has_explicit_owner_bypass() {
        let command = "python -c \"import pyautogui; pyautogui.click()\"";
        assert!(os_input_blocked(command, false).is_some());
        assert!(os_input_blocked(command, true).is_none());
    }

    #[test]
    fn bash_timeout_kills_long_command() {
        let d = tmpdir("shell", "bash_timeout");
        let auth = auth_for(&d);
        let ctx = ToolCtx::new(&d, &auth);
        let cmd = if cfg!(target_os = "windows") {
            "ping -n 10 127.0.0.1 > nul"
        } else {
            "sleep 30"
        };
        let err = Bash
            .execute(&serde_json::json!({"command": cmd, "timeout_sec": 1}), &ctx)
            .unwrap_err();
        assert!(matches!(err, ToolError::Timeout(_)));
    }

    #[test]
    fn run_tests_unknown_command_is_usage() {
        let d = tmpdir("shell", "rt_unknown");
        let auth = auth_for(&d);
        let ctx = ToolCtx::new(&d, &auth);
        let err = RunTests
            .execute(&serde_json::json!({"command": "rm -rf"}), &ctx)
            .unwrap_err();
        assert!(matches!(err, ToolError::Usage(_)));
    }

    #[test]
    fn test_commands_include_godot_headless_variants() {
        let commands = test_commands();
        let names: Vec<&str> = commands.iter().map(|(name, _, _)| *name).collect();
        assert!(names.contains(&"godot_check"));
        assert!(names.contains(&"godot_script"));
        let check = commands
            .iter()
            .find(|(name, _, _)| *name == "godot_check")
            .expect("godot_check");
        assert_eq!(check.1, "godot");
        assert!(check.2.contains(&"--headless"));
        assert!(check.2.contains(&"--check-only"));
    }

    #[test]
    fn godot_parse_errors_are_failures_even_with_exit_zero() {
        assert!(godot_output_failed(
            "Godot Engine v4.8\nParse Error: expected ':'"
        ));
        assert!(godot_output_failed("SCRIPT ERROR: Invalid call in main.gd"));
        assert!(!godot_output_failed("Godot Engine v4.8\nscene ready\n"));
    }

    #[test]
    fn run_tests_godot_check_requires_script() {
        let d = tmpdir("shell", "rt_godot_script");
        let auth = auth_for(&d);
        let ctx = ToolCtx::new(&d, &auth);
        let err = RunTests
            .execute(&serde_json::json!({"command": "godot_check"}), &ctx)
            .unwrap_err();
        assert!(matches!(err, ToolError::Usage(_)));
    }

    #[test]
    fn run_tests_rejects_cwd_outside_workspace() {
        let d = tmpdir("shell", "rt_cwd_inside");
        let outside = d.parent().expect("parent").join("rt_cwd_outside");
        std::fs::create_dir_all(&outside).expect("outside dir");
        let auth = auth_for(&d);
        let ctx = ToolCtx::new(&d, &auth);
        let err = RunTests
            .execute(
                &serde_json::json!({
                    "command": "cargo_check",
                    "cwd": outside.to_string_lossy(),
                }),
                &ctx,
            )
            .unwrap_err();
        assert!(matches!(err, ToolError::Forbidden(_)));
    }

    #[test]
    fn run_tests_npm_build_fails_gracefully_in_empty_dir() {
        let d = tmpdir("shell", "rt_npm");
        let auth = auth_for(&d);
        let ctx = ToolCtx::new(&d, &auth);
        // В пустой папке npm test упадёт с кодом != 0 — но это НЕ падение тула,
        // а результат команды (не код 0 → статус ❌ в выводе).
        let r = RunTests
            .execute(
                &serde_json::json!({"command": "npm_test", "timeout_sec": 30}),
                &ctx,
            )
            .unwrap_or_else(|e| format!("ERR:{}", e));
        assert!(!r.starts_with("ERR:"), "run_tests не должен падать: {}", r);
    }
}
