//! 📦 plugin-about-updates — тонкий Tauri-фасад над `about-updates-core` (ядро без Tauri).
//!
//! Вся логика (история релизов, проверка обновлений latest.json→GitHub,
//! скачивание/запуск NSIS-инсталлера, отчёт об установке, бэкап) живёт в
//! `about-updates-core` (`core/`). Здесь: регистрация плагина, команды и
//! AppHandle-мосты — ОБЕ сигнатуры: с AppHandle для Tauri-хостов (этот модуль),
//! чистые с `data_dir: &Path` для GPUI-хостов (ядро).
//!
//! ## Подключение в хосте
//!
//! `Cargo.toml`:
//! ```toml
//! plugin-about-updates = { path = "../../cross-app-plugins/plugin-about-updates" }
//! ```
//!
//! `main.rs`: `.plugin(plugin_about_updates::init())`
//! `tauri.conf.json`:
//! ```json
//! "plugins": { "about-updates": { "repo": "owner/repo" } }
//! ```
//! Опционально: `"pubkey"` — minisign-публичный ключ (plain minisign-текст или
//! Base64-обёртка Tauri); задан → Fallback-установка проверяет подпись скачанного
//! установщика. `"support_url"` — кнопка «Поддержать автора».
//!
//! ## Rust API (для других крейтов/плагинов) — прежние пути
//! ```ignore
//! plugin_about_updates::backup_before_rollback(&app)?;
//! plugin_about_updates::installer::run_install(
//!     &app, plugin_about_updates::install_report::InstallKind::Update, "1.2.3", &url,
//! ).await?; // после успешного запуска инсталлера приложение закрывается само
//! ```

pub mod commands;
pub mod install_report;
#[cfg(not(target_os = "android"))]
pub mod installer;
#[cfg(target_os = "android")]
pub mod installer_android;
pub mod models;
mod updater_rollback;

pub use models::ReleaseInfo;
/// Бэкап данных перед понижением/обновлением версии — общий для хоста и плагина
/// (SSOT: хост не держит копию этого кода у себя).
pub use updater_rollback::backup_before_rollback;

use serde::{Deserialize, Serialize};
use tauri::plugin::{Builder, TauriPlugin};
use tauri::{AppHandle, Manager, Runtime};

/// Чем закончился запуск установки.
///
/// `Restart` — приложение закрывается, NSIS перезапустит его сам (`/R`).
/// `InstallerOpened` — Android: системный установщик открыт, приложение живёт;
/// факт установки станет известен на следующем старте по `install_report`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstallOutcome {
    Restart,
    InstallerOpened,
}

/// Конфиг плагина. Задаётся в `tauri.conf.json` хоста:
/// ```json
/// "plugins": {
///   "about-updates": { "repo": "ВАШ_USER/ВАШ_РЕПО" }
/// }
/// ```
#[derive(Deserialize, Clone)]
pub struct Config {
    /// GitHub-репозиторий в формате "owner/repo".
    pub repo: String,
    /// Опциональная ссылка «Поддержать автора» (открывается в браузере).
    /// Если не задана — кнопка не показывается.
    #[serde(default)]
    pub support_url: Option<String>,
    /// Опциональный minisign-публичный ключ (plain minisign-текст «untrusted
    /// comment: …» или Base64-обёртка Tauri). Задан → Fallback-установка
    /// проверяет подпись скачанного установщика перед запуском.
    #[serde(default)]
    pub pubkey: Option<String>,
    /// Минимальная versionName, которую Android разрешает ставить поверх
    /// текущей. Релизы ниже неё собраны со старым (меньшим) versionCode и будут
    /// отклонены системой — в истории отката их быть не должно.
    #[serde(default)]
    pub android_rollback_min_version: Option<String>,
    /// URL latest.json (Primary-канал проверки обновлений). Если не задан —
    /// берётся из `plugins.updater.endpoints[0]` хоста.
    #[serde(default)]
    pub latest_json_url: Option<String>,
    /// Список данных для бэкапа перед откатом. `None` — дефолт ядра
    /// (`app_config.json`, `sessions`).
    #[serde(default)]
    pub backup_items: Option<Vec<String>>,
    /// SHA-256 DER-сертификата подписи APK (hex, двоеточия/регистр не важны).
    /// Android перед открытием установщика сверяет подпись скачанного APK с
    /// этим пином (fail-closed: без пина установка APK отказывает). Пин
    /// обязателен для self-update: без него подменённый APK на чужом устройстве
    /// или при откате не отличить от нашего.
    #[serde(default, alias = "signingCertSha256")]
    pub signing_cert_sha256: Option<String>,
}

/// Состояние плагина, доступное командам во время выполнения.
pub(crate) struct PluginState {
    pub repo: String,
    pub support_url: Option<String>,
    pub pubkey: Option<String>,
    pub android_rollback_min_version: Option<String>,
    pub latest_json_url: Option<String>,
    pub backup_items: Option<Vec<String>>,
    // Читается только Android-веткой (installer_android).
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub signing_cert_sha256: Option<String>,
    /// Каталог данных хоста, если он отличается от Tauri `app_data_dir()`
    /// (DPI_GUI хранит данные в LocalAppData\DPI_GUI, а app_data_dir — Roaming).
    /// `None` — прежнее поведение общего плагина (Roaming app_data_dir).
    pub data_dir_override: Option<std::path::PathBuf>,
}

/// Единый каталог данных для отчёта/бэкапа плагина (SSOT для всех фасадов).
/// Приоритет — override, переданный хостом через `init_with_data_dir`; иначе
/// стандартный Tauri `app_data_dir()` (Roaming). Ошибку логируем и отдаём
/// наверх: вызывающий решает, fail-open это (отчёт) или нет.
pub(crate) fn data_dir<R: Runtime>(app: &AppHandle<R>) -> Result<std::path::PathBuf, String> {
    if let Some(state) = app.try_state::<PluginState>() {
        if let Some(dir) = &state.data_dir_override {
            return Ok(dir.clone());
        }
    }
    app.path().app_data_dir().map_err(|e| {
        log::error!(
            "[about-updates] нет app_data_dir для данных плагина: {}",
            e
        );
        format!("Не удалось определить каталог данных приложения: {}", e)
    })
}

/// Инициализация плагина. Вызывается из хоста: `.plugin(plugin_about_updates::init())`.
///
/// Регистрируется на ВСЕХ платформах: Android-ветка команд — APK через
/// системный установщик, десктопная — NSIS. Хост не держит второй адаптер.
pub fn init<R: Runtime>() -> TauriPlugin<R, Config> {
    init_inner(None)
}

/// То же, но с явным каталогом данных хоста (например, DPI_GUI:
/// `config::get_app_dir()` → `%LOCALAPPDATA%\DPI_GUI`). Не ломает общий
/// Roaming-дефолт для остальных хостов.
pub fn init_with_data_dir<R: Runtime>(
    data_dir: std::path::PathBuf,
) -> TauriPlugin<R, Config> {
    init_inner(Some(data_dir))
}

fn init_inner<R: Runtime>(data_dir_override: Option<std::path::PathBuf>) -> TauriPlugin<R, Config> {
    Builder::<R, Config>::new("about-updates")
        .setup(move |app, api| {
            let cfg = api.config().clone();
            app.manage(PluginState {
                repo: cfg.repo,
                support_url: cfg.support_url,
                pubkey: cfg.pubkey,
                android_rollback_min_version: cfg.android_rollback_min_version,
                latest_json_url: cfg.latest_json_url,
                backup_items: cfg.backup_items,
                signing_cert_sha256: cfg.signing_cert_sha256,
                data_dir_override: data_dir_override.clone(),
            });

            // Вердикт по прошлой установке («откат состоялся / не состоялся»).
            // Вызываем напрямую: хост обязан регистрировать лог-плагин ДО этого
            // (King Orch: log-collector раньше about-updates), иначе сообщение
            // уйдёт в никуда. Фоновая задача здесь создавала гонку с logger'ом.
            install_report::resolve_pending(app);

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_release_history,
            commands::install_release,
            commands::get_install_report,
            commands::get_app_version,
            commands::get_support_url,
            commands::check_update,
            commands::install_update
        ])
        .build()
}
