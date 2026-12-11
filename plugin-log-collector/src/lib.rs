//! 🪵 plugin-log-collector — переиспользуемая вкладка «Логи» + единый `log::Log` +
//! опциональная отправка ошибок/аналитики в облако (Aptabase).
//!
//! ## Подключение в хосте
//!
//! `Cargo.toml`:
//! ```toml
//! plugin-log-collector = { path = "../../cross-app-plugins/plugin-log-collector" }
//! ```
//!
//! `main.rs`:
//! ```ignore
//! fn main() {
//!     plugin_log_collector::early_init("king_orch.log"); // краш-лог с 1-й миллисекунды
//!     plugin_log_collector::early_log("INFO", "запуск…");
//!     tauri::Builder::default()
//!         .plugin(plugin_log_collector::init())
//!         .setup(|app| {
//!             // отключение облачной отправки по настройке хоста:
//!             // plugin_log_collector::set_reporting_enabled(false);
//!             Ok(())
//!         })
//!         .run(tauri::generate_context!())
//!         .expect("error while running tauri application");
//! }
//! ```
//!
//! `tauri.conf.json`:
//! ```json
//! "plugins": {
//!   "logs": {
//!     "last_logs": true,
//!     "log_file_name": "king_orch.log",
//!     "reporting": {
//!       "enabled": true,
//!       "project": "my-app",
//!       "app_key": "A-EU-xxxxxxxxxxxxxxxx",
//!       "events": true
//!     }
//!   }
//! }
//! ```
//!
//! `capabilities/default.json`: добавить `"logs:default"`.

use serde::Deserialize;
use serde_json::Value;
use tauri::plugin::{Builder, TauriPlugin};
use tauri::Wry;

mod commands;
// pub: egui/GPUI-хосты без WebView читают лог-хвост напрямую из Rust
// (plugin_log_collector::logger::read_tail) — вкладка «Логи» без JS-канала.
pub mod logger;
// Чистое ядро (SSOT): logger/path/flight/error_reporting живут в log-collector-core;
// здесь только Tauri-обвязка (emit-хук + команды).
use log_collector_core::{error_reporting, flight};

pub use error_reporting::ReportingConfig;

/// Установка единого логгера без Tauri-хоста (нативные фронтенды,
/// например GPUI): тот же `log::Log` без emit-канала.
/// См. `logger::install_standalone`.
pub use logger::install_standalone;
// Каталог лог-файла для песочниц без exe-соседства (Android, PRP 261128_0153
// C5): хост вызывает ДО early_init — резолв лога ставит override первым.
pub use log_collector_core::path::set_log_dir;
// Точный путь dev-зеркала от хоста: общий кэш сборки давал чужой test/
// (все приложения писали в один last_logs.txt, инцидент 02.12.26).
pub use log_collector_core::path::set_last_logs_file;

/// Конфиг плагина (`plugins.logs` в `tauri.conf.json` хоста).
#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct Config {
    /// Писать dev-зеркало `test/last_logs.txt` (только если есть каталог `test/`).
    pub last_logs: bool,
    /// Имя exe-файла лога (например `king_orch.log`); `None` — файла нет.
    pub log_file_name: Option<String>,
    /// Опциональная облачная отправка ошибок/аналитики.
    pub reporting: Option<ReportingConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            last_logs: true,
            log_file_name: None,
            reporting: None,
        }
    }
}

/// Инициализация плагина: `.plugin(plugin_log_collector::init())`.
pub fn init() -> TauriPlugin<Wry, Config> {
    Builder::<Wry, Config>::new("logs")
        .setup(|app, api| {
            let cfg = api.config();
            logger::install(app, cfg.last_logs, cfg.log_file_name.as_deref());
            let version = app.package_info().version.to_string();
            error_reporting::init(cfg.reporting.clone(), version);
            Ok(())
        })
        .on_event(|_app, event| {
            match event {
                tauri::RunEvent::ExitRequested { .. } => error_reporting::flush_on_exit(),
                tauri::RunEvent::Exit => {
                    logger::write_regular("INFO", "=== стоп процесса (штатный выход) ===");
                }
                // Различение сценариев смерти: CloseRequested+Destroyed = штатно;
                // Destroyed без CloseRequested = смерть webview; ни того ни другого
                // перед концом процесса = внешний kill/fail-fast (смотреть WER-дамп).
                tauri::RunEvent::WindowEvent { label, event, .. } => match event {
                    tauri::WindowEvent::CloseRequested { .. } => {
                        logger::write_regular(
                            "INFO",
                            &format!("пользователь закрывает окно (label: {label})"),
                        );
                    }
                    tauri::WindowEvent::Destroyed => {
                        logger::write_regular(
                            "WARN",
                            &format!("окно уничтожено (label: {label}) — если CloseRequested не было, похоже на смерть webview"),
                        );
                    }
                    _ => {}
                },
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_last_logs_path,
            commands::get_log_file_path,
            commands::read_log_tail,
            commands::log_frontend_event,
            commands::track_event,
            commands::track_error,
            commands::dump_frontend_error,
            commands::set_reporting_enabled,
            commands::save_logs_file,
            commands::share_logs_file,
            commands::share_text_file,
            commands::logs_share_supported
        ])
        .build()
}

/// Ранняя (pre-Tauri) инициализация краш-лога. Вызывать первой строкой `main()`.
/// Устанавливает panic-hook и начинает писать в `test/last_logs.txt` и
/// в exe-файл лога.
pub fn early_init(log_file_name: &str) {
    logger::early_init(log_file_name);
}

/// Ранняя запись строки лога (строки запуска до старта Tauri).
pub fn early_log(level: &str, msg: &str) {
    logger::early_log(level, msg);
}

/// Запись строки «снаружи» логгера (backend-код) через единый конвейер.
pub fn log_line(level: &str, msg: &str) {
    logger::write_regular(level, msg);
}

/// Рантайм-флаг облачной отправки (настройка хоста — единственный источник правды).
pub fn set_reporting_enabled(enabled: bool) {
    error_reporting::set_enabled(enabled);
}

/// Аналитическое событие (например `app_started`).
pub fn track_event(name: &str, props: Option<Value>) {
    error_reporting::track_event(name, props);
}
