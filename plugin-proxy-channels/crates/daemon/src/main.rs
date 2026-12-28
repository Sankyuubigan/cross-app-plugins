//! proxy-channels-daemon — не-elevated фоновый владелец каналов (Windows).
//! Аргументы: `--data-dir <path>` (по умолчанию `%LOCALAPPDATA%\proxy-channels`),
//! `--port <n>` (по умолчанию 20141), `--print-token` (для хоста/отладки),
//! `--no-restore` (не поднимать enabled-каналы при старте; то же — env
//! PROXY_CHANNELS_NO_RESTORE).

// Windows: GUI-subsystem, чтобы демон НИКОГДА не показывал консольное окно.
// Хост поднимает нас через explorer.exe (де-элевация из elevated-процесса), а
// explorer любому console-subsystem exe выделяет видимую консоль — окно висело
// на рабочем столе после закрытия хоста (инцидент 25.12.26). Логи и так идут
// в stderr, который при CREATE_NO_WINDOW/explorer всё равно не виден.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod awg;
mod guards;
mod mihomo;
mod ops;
mod ports_check;
mod psiphon;
mod server;
mod state;
mod test_stand;
mod win;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use proxy_channels_core::state as core_state;

const DEFAULT_PORT: u16 = 20141;

#[derive(Debug, Default)]
struct Args {
    data_dir: Option<PathBuf>,
    port: Option<u16>,
    print_token: bool,
    no_restore: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--data-dir" => {
                let v = it.next().ok_or("--data-dir требует путь")?;
                args.data_dir = Some(PathBuf::from(v));
            }
            "--port" => {
                let v = it.next().ok_or("--port требует число")?;
                let p: u16 = v.parse().map_err(|_| format!("--port: неверное число «{}»", v))?;
                if p == 0 {
                    return Err("--port должен быть > 0".into());
                }
                args.port = Some(p);
            }
            "--print-token" => args.print_token = true,
            "--no-restore" => args.no_restore = true,
            other => return Err(format!("неизвестный аргумент «{}»", other)),
        }
    }
    if args.data_dir.is_none() {
        if let Some(v) = std::env::var_os("HYDRA_CHANNELS_DATA_DIR") {
            if !v.is_empty() {
                args.data_dir = Some(PathBuf::from(v));
            }
        }
    }
    if args.port.is_none() {
        if let Ok(v) = std::env::var("HYDRA_CHANNELS_PORT") {
            if let Ok(p) = v.parse::<u16>() {
                if p > 0 {
                    args.port = Some(p);
                }
            }
        }
    }
    if !args.no_restore {
        if let Ok(v) = std::env::var("PROXY_CHANNELS_NO_RESTORE") {
            if !v.trim().is_empty() && v.trim() != "0" {
                args.no_restore = true;
            }
        }
    }
    Ok(args)
}

fn setup_logger() {
    // Простой stderr-логгер без внешних зависимостей.
    struct L;
    impl log::Log for L {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= log::Level::Info
        }
        fn log(&self, r: &log::Record) {
            if self.enabled(r.metadata()) {
                eprintln!("[proxy-channels-daemon {} {}] {}", r.level(), r.target(), r.args());
            }
        }
        fn flush(&self) {}
    }
    static LOG: L = L;
    let _ = log::set_logger(&LOG);
    log::set_max_level(log::LevelFilter::Info);
}

#[tokio::main]
async fn main() {
    setup_logger();
    if let Err(e) = run().await {
        eprintln!("proxy-channels-daemon: {}", e);
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let args = parse_args()?;
    let data_dir = match args.data_dir {
        Some(d) => d,
        None => core_state::default_data_dir()?,
    };
    let state = state::DaemonState::new(data_dir, args.port.unwrap_or(DEFAULT_PORT))?;
    if args.print_token {
        println!("{}", state.token);
        return Ok(());
    }
    // Сироты прошлых сессий (aether/pt) не должны переживать старт демона.
    psiphon::cleanup_stale_sidecar();
    let addr: SocketAddr = ([127, 0, 0, 1], state.port).into();
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("bind {}: {}", addr, e))?;
    state.write_server_record()?;
    log::info!(
        "слушаю http://{} (data_dir={}, pid={})",
        addr,
        state.data_dir.display(),
        std::process::id()
    );
    // Автоподъём enabled-каналов mihomo-семейства (paid/pawg/wg/warp/awg):
    // стартуем в фоне, чтобы HTTP отвечал сразу; ошибки каналов логируются
    // и не роняют демон. dpi пропускается (его запускает desktop-приложение).
    if args.no_restore {
        log::info!("[RESTORE] автоподъём отключён (--no-restore/PROXY_CHANNELS_NO_RESTORE)");
    } else {
        let st = Arc::clone(&state);
        tokio::task::spawn_blocking(move || {
            let report = st.restore_enabled_channels();
            log::info!("[RESTORE] автоподъём завершён: {}", report);
        });
    }
    let app = server::router(Arc::clone(&state));
    let res = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    let _ = state.stop_all_mihomo();
    let _ = state.stop_combo("combo");
    let _ = psiphon::stop_sidecar(&state.psiphon);
    let _ = std::fs::remove_file(state.data_dir.join("server.json"));
    res.map_err(|e| format!("axum serve: {}", e))
}
