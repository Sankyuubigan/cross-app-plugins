//! Tauri-команды плагина (тонкий слой → about-updates-core).
//!
//! Один набор команд на все платформы: десктоп ставит NSIS, Android — APK через
//! системный PackageInstaller. Ветвление живёт здесь и в `installer_android`,
//! а не в хосте: хост не держит второй адаптер обновлений.

use about_updates_core::install_report::{InstallKind, InstallReport};
use about_updates_core::models::ReleaseInfo;
use about_updates_core::UpdateConfig;
use serde::Serialize;
use tauri::{AppHandle, Manager, Runtime};

use crate::install_report;
#[cfg(not(target_os = "android"))]
use crate::updater_rollback;
use crate::{InstallOutcome, PluginState};

#[cfg(not(target_os = "android"))]
use crate::installer;
#[cfg(target_os = "android")]
use crate::installer_android;

/// Найденное обновление (контракт для UI панели «О приложении»).
#[derive(Serialize)]
pub struct UpdateInfo {
    pub version: String,
    pub url: String,
    pub notes: String,
}

/// Список доступных релизов через GitHub Releases REST API.
///
/// Android: только `baseline <= version < current` — релизы ниже baseline
/// собраны со старым versionCode и будут отклонены системой. Если baseline не
/// настроен, история не отдаётся вовсе (fail-closed): обещать невыполнимый
/// откат хуже, чем честно сказать «настроен неверно».
#[tauri::command]
pub async fn get_release_history<R: Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<ReleaseInfo>, String> {
    let (repo, baseline) = {
        let state = app.state::<PluginState>();
        (state.repo.clone(), state.android_rollback_min_version.clone())
    };
    let current = app.package_info().version.to_string();

    #[cfg(target_os = "android")]
    {
        let baseline = baseline.ok_or_else(|| {
            "в tauri.conf.json не настроен plugins.about-updates.android_rollback_min_version — \
             список отката недоступен"
                .to_string()
        })?;
        about_updates_core::fetch_release_history_with_baseline(&repo, &current, Some(&baseline))
            .await
    }

    #[cfg(not(target_os = "android"))]
    {
        let _ = baseline;
        about_updates_core::fetch_release_history(&repo, &current).await
    }
}

/// Откат к конкретной версии.
///
/// Единственный источник правды — GitHub Releases. Фронтенд передаёт реальный
/// URL ассета (`download_url` из `get_release_history`) и версию.
///
/// Android: перед скачиванием проверяется `baseline <= version < current`
/// (fail-closed). Затем APK скачивается, данные бэкапятся, отчёт фиксируется,
/// системный установщик открывается. Приложение НЕ закрывается: установку
/// ведёт система, факт станет известен на следующем старте.
///
/// Десктоп: бэкап → NSIS `/P /UPDATE /R` → `app.exit(0)`.
#[tauri::command]
pub async fn install_release<R: Runtime>(
    app: AppHandle<R>,
    download_url: String,
    version: String,
) -> Result<InstallOutcome, String> {
    log::info!(
        "[about-updates] откат: запрос на установку {} ({})",
        version,
        download_url
    );

    #[cfg(target_os = "android")]
    {
        let baseline = app
            .state::<PluginState>()
            .android_rollback_min_version
            .clone()
            .ok_or_else(|| {
                "в tauri.conf.json не настроен plugins.about-updates.android_rollback_min_version — \
                 откат недоступен"
                    .to_string()
            })?;
        let current = app.package_info().version.to_string();
        if about_updates_core::compare_versions(&version, &baseline) == std::cmp::Ordering::Less {
            return Err(format!(
                "Версия {} ниже минимальной для отката {}: её APK собран со старым versionCode, \
                 Android отклонит установку поверх {}.",
                version, baseline, current
            ));
        }
        if about_updates_core::compare_versions(&version, &current) != std::cmp::Ordering::Less {
            return Err(format!(
                "Откат возможен только на версию ниже текущей {} (запрошена {}).",
                current, version
            ));
        }
        return installer_android::install_apk(
            &app,
            InstallKind::Rollback,
            &version,
            &download_url,
        )
        .await;
    }

    #[cfg(not(target_os = "android"))]
    {
        // 1. Бэкап данных перед понижением версии. Для отката это обязательно:
        //    после даунгрейда старая версия может не прочитать конфиг/сессии новее.
        let items = app.state::<PluginState>().backup_items.clone();
        updater_rollback::backup_before_rollback_with_items(&app, items.as_deref()).map_err(|e| {
            log::error!("[about-updates] бэкап перед откатом не удался: {}", e);
            format!("Не удалось создать бэкап перед откатом: {}", e)
        })?;

        // 2. Скачивание, отчёт, запуск инсталлера, выход приложения.
        installer::run_install(&app, InstallKind::Rollback, &version, &download_url).await?;
        Ok(InstallOutcome::Restart)
    }
}

/// Проверить наличие обновления.
///
/// Та же цепочка каналов, что у десктопа: latest.json → GitHub → «нет
/// обновлений». Ключ платформы в latest.json — `android-aarch64` на Android
/// (SSOT ядра `latest::platform_key`).
#[tauri::command]
pub async fn check_update<R: Runtime>(
    app: AppHandle<R>,
) -> Result<Option<UpdateInfo>, String> {
    let (repo, configured_latest, configured_pubkey) = {
        let state = app.state::<PluginState>();
        (
            state.repo.clone(),
            state.latest_json_url.clone(),
            state.pubkey.clone(),
        )
    };
    let latest_json_url = configured_latest.or_else(|| host_updater_endpoint(&app));
    let pubkey = configured_pubkey.or_else(|| host_updater_pubkey(&app));

    if repo.is_empty() && latest_json_url.is_none() {
        return Err(
            "в tauri.conf.json не настроен канал обновлений (plugins.about-updates.repo / \
             plugins.updater.endpoints)"
                .to_string(),
        );
    }

    let cfg = UpdateConfig {
        repo,
        latest_json_url,
        pubkey,
    };
    let current = app.package_info().version.to_string();
    log::info!("[about-updates] проверка обновлений, текущая версия {}", current);

    let found = about_updates_core::check_for_update(&cfg, &current).await?;
    Ok(found.map(|c| UpdateInfo {
        version: c.version,
        url: c.download_url,
        notes: c.notes.unwrap_or_default(),
    }))
}

/// Скачать APK и открыть системный установщик (Android).
///
/// На десктопе установка обновления идёт через `tauri-plugin-updater`; эта
/// команда там честно отказывает, а не делает вид, что установила.
#[tauri::command]
pub async fn install_update<R: Runtime>(
    app: AppHandle<R>,
    url: String,
    version: String,
) -> Result<InstallOutcome, String> {
    #[cfg(target_os = "android")]
    {
        return installer_android::install_apk(&app, InstallKind::Update, &version, &url).await;
    }

    #[cfg(not(target_os = "android"))]
    {
        let _ = (app, url, version);
        Err("Установка APK доступна только на Android".to_string())
    }
}

/// Отчёт о последней установке (откат/обновление) с вердиктом.
///
/// Вызывается фронтендом или при диагностике; попутно разрешает «висящий» отчёт,
/// если приложение было запущено вручную после неудачной установки.
#[tauri::command]
pub fn get_install_report<R: Runtime>(app: AppHandle<R>) -> Option<InstallReport> {
    install_report::resolve_pending(&app).or_else(|| install_report::read(&app))
}

/// Версия хост-приложения (из его Cargo.toml / tauri.conf.json).
#[tauri::command]
pub fn get_app_version<R: Runtime>(app: AppHandle<R>) -> String {
    app.package_info().version.to_string()
}

/// Настроенная ссылка «Поддержать автора» (или null, если не задана).
#[tauri::command]
pub fn get_support_url<R: Runtime>(app: AppHandle<R>) -> Option<String> {
    app.state::<PluginState>().support_url.clone()
}

/// Primary-канал из конфига хоста (`plugins.updater.endpoints[0]`).
fn host_updater_endpoint<R: Runtime>(app: &AppHandle<R>) -> Option<String> {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|v| v.get("endpoints"))
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Публичный ключ updater'а из конфига хоста (для Fallback-канала).
fn host_updater_pubkey<R: Runtime>(app: &AppHandle<R>) -> Option<String> {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|v| v.get("pubkey"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}
