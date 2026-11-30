//! updater-cli — тонкий CLI-сайдкар обновлений для НЕ-Tauri хостов (Godot и др.).
//!
//! SSOT: вся логика в about-updates-core (check_for_update + run_install +
//! install_report); здесь только разбор аргументов, JSON stdout и ожидание
//! выхода игры. В Steam-билде не поставляется (кнопка в игре скрыта).
//!
//! Контракт (спец 05-ответ):
//!   updater.exe --check --current-version <ver> --json [--repo owner/name]
//!               [--latest-url URL] [--pubkey B64]
//!     → stdout: {"update_available": bool, "version": str|null,
//!                "notes": str|null, "size_bytes": num|null}
//!     → EXIT 0 · 2 (сеть/конфиг) · 3 (нет данных)
//!   updater.exe --apply --current-version <ver> [--wait-pid <pid>]
//!               [--install-dir <dir>] [--relaunch <exe>] [--repo ...]
//!     → ждёт выхода игры (wait-pid), скачивает установщик через SSOT,
//!       запускает NSIS c /P /UPDATE /R — перезапуск делает сам NSIS (/R).
//!     → EXIT 0 · 2 (сеть/конфиг) · 3 (обновления нет)

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use about_updates_core::{
    check_for_update, run_install, InstallKind, InstallOptions, UpdateConfig,
};

const EXIT_OK: i32 = 0;
const EXIT_ERR: i32 = 2;
const EXIT_NO_UPDATE: i32 = 3;

/// Минимальный stderr-логгер: ядро (about-updates-core) пишет причины отказов
/// через `log`, а у CLI логгера не было — ошибки уходили в никуда, и в логе
/// игры оставалось только «проверка не удалась» без причины. Хост (Godot)
/// читает stderr сайдкара, поэтому включаем Debug-уровень в stderr.
struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, _m: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        eprintln!("[{}] {}", record.level(), record.args());
    }
    fn flush(&self) {}
}

fn init_logger() {
    static LOGGER: StderrLogger = StderrLogger;
    let _ = log::set_logger(&LOGGER).map(|()| log::set_max_level(log::LevelFilter::Debug));
}

/// Сколько ждём выхода игры (--wait-pid): NSIS сам taskkill'ит её как
/// резерв, но стартовать установку при живой игре нельзя — файлы залочены.
const WAIT_PID_TIMEOUT_MS: u64 = 60_000;

#[derive(serde::Serialize)]
struct CheckJson {
    update_available: bool,
    version: Option<String>,
    notes: Option<String>,
    size_bytes: Option<u64>,
}

struct Args {
    mode: String,
    current_version: String,
    repo: String,
    latest_url: String,
    pubkey: String,
    wait_pid: Option<u32>,
    install_dir: PathBuf,
    /// Контрактный флаг спеца; перезапуск делает сам NSIS (/R → Exec APP_EXE),
    /// поэтому updater.exe его не использует — принимаем для совместимости.
    #[allow(dead_code)]
    relaunch: Option<String>,
}

fn parse_args() -> Option<Args> {
    let mut mode = String::new();
    let mut current_version = String::new();
    let mut repo = String::new();
    let mut latest_url = String::new();
    let mut pubkey = String::new();
    let mut wait_pid: Option<u32> = None;
    let mut install_dir: Option<PathBuf> = None;
    let mut relaunch: Option<String> = None;

    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            // Булевы флаги — значение НЕ съедают (иначе --check глотает
            // --current-version и парсер падает в usage).
            "--check" => mode = "check".into(),
            "--apply" => mode = "apply".into(),
            "--current-version" => current_version = it.next().unwrap_or_default(),
            "--repo" => repo = it.next().unwrap_or_default(),
            "--latest-url" => latest_url = it.next().unwrap_or_default(),
            "--pubkey" => pubkey = it.next().unwrap_or_default(),
            "--wait-pid" => wait_pid = it.next().and_then(|v| v.parse().ok()),
            "--install-dir" => install_dir = it.next().map(PathBuf::from),
            "--relaunch" => relaunch = it.next(),
            _ => {}
        }
    }
    if mode.is_empty() || current_version.is_empty() {
        eprintln!("usage: updater.exe (--check|--apply) --current-version <ver> [flags]");
        return None;
    }
    Some(Args {
        mode,
        current_version,
        repo,
        latest_url,
        pubkey,
        wait_pid,
        install_dir: install_dir.unwrap_or_else(current_exe_dir),
        relaunch,
    })
}

fn current_exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// HEAD-запрос: размер релиз-ассета (для подписи «сколько весит обновление»).
/// GitHub редиректит на CDN — reqwest следует за редиректами по умолчанию.
async fn asset_size(url: &str) -> Option<u64> {
    let client = reqwest::Client::new();
    let resp = client.head(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
}

fn wait_pid_exit(pid: u32) -> bool {
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(WAIT_PID_TIMEOUT_MS) {
        // tasklist — Windows-гарантированный «жив ли PID» без winapi-депа.
        let alive = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {}", pid)])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
            .unwrap_or(true); // tasklist недоступен — считаем живым (безопаснее)
        if !alive {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

async fn run(args: Args) -> i32 {
    let cfg = UpdateConfig {
        repo: args.repo.clone(),
        latest_json_url: if args.latest_url.is_empty() {
            None
        } else {
            Some(args.latest_url.clone())
        },
        pubkey: if args.pubkey.is_empty() {
            None
        } else {
            Some(args.pubkey.clone())
        },
    };

    let candidate = match check_for_update(&cfg, &args.current_version).await {
        Ok(Some(c)) => Some(c),
        Ok(None) => None,
        Err(e) => {
            eprintln!("updater: проверка не удалась: {}", e);
            return EXIT_ERR;
        }
    };
    let Some(c) = candidate else {
        if args.mode == "check" {
            let out = CheckJson {
                update_available: false,
                version: None,
                notes: None,
                size_bytes: None,
            };
            println!("{}", serde_json::to_string(&out).unwrap_or_default());
            return EXIT_OK;
        }
        println!("updater: обновлений нет");
        return EXIT_NO_UPDATE;
    };

    let size = asset_size(&c.download_url).await;

    if args.mode == "check" {
        let out = CheckJson {
            update_available: true,
            version: Some(c.version.clone()),
            notes: c.notes.clone(),
            size_bytes: size,
        };
        println!("{}", serde_json::to_string(&out).unwrap_or_default());
        return EXIT_OK;
    }

    if let Some(pid) = args.wait_pid {
        if !wait_pid_exit(pid) {
            eprintln!(
                "updater: игра не закрылась за {} мс — отменяю (NSIS taskkill резервный)",
                WAIT_PID_TIMEOUT_MS
            );
            return EXIT_ERR;
        }
    }

    let install_dir = args.install_dir.clone();
    let opts = InstallOptions {
        data_dir: &install_dir,
        previous_version: &args.current_version,
        // Updater-CLI обновляет приложение в `--install-dir`: NSIS ставит
        // ровно туда, без обращения к реестровому InstallLocation.
        install_dir: Some(&install_dir),
        signature: c.signature.as_deref(),
        pubkey: if args.pubkey.is_empty() {
            None
        } else {
            Some(args.pubkey.as_str())
        },
    };
    match run_install(InstallKind::Update, &c.version, &c.download_url, &opts).await {
        Ok(()) => {
            println!("updater: установка запущена; перезапуск выполнит NSIS (/R)");
            EXIT_OK
        }
        Err(e) => {
            eprintln!("updater: установка не удалась: {}", e);
            EXIT_ERR
        }
    }
}

fn main() {
    init_logger();
    let Some(args) = parse_args() else {
        std::process::exit(EXIT_ERR);
    };
    let code = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|rt| rt.block_on(run(args)))
        .unwrap_or(EXIT_ERR);
    std::process::exit(code);
}
