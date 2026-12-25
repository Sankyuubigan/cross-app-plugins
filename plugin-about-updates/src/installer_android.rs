//! Android-установка APK: скачивание → бэкап (для отката) → отчёт → системный
//! PackageInstaller через ACTION_VIEW.
//!
//! ## Почему установка идёт через content:// URI, а не `file://`
//!
//! Начиная с Android 7 (`FileUriExposedException`) передавать `file://` в другое
//! приложение запрещено. APK лежит в приватном кэше приложения, поэтому он
//! отдаётся системе через `custom-file-provider` (`tauri-plugin-android-fs`):
//! провайдер открывает файл по запросу установщика и закрывает дескриптор сам.
//!
//! ## Почему приложение НЕ закрывается
//!
//! Установку выполняет системный PackageInstaller в своём процессе. Приложение
//! лишь отдаёт ему APK и остаётся жить; факт установки проверяется на следующем
//! старте по `install_report` (сравнение фактической версии с запрошенной).
//! Закрывать приложение здесь нечем и незачем — в отличие от NSIS, который
//! перезапускает хост сам (`/R`).
//!
//! ## Откат и versionCode
//!
//! Android разрешает установку поверх только при `versionCode` не ниже
//! установленного (`PackageManagerServiceUtils::checkDowngrade`). Поэтому все
//! релизы от baseline (`android_rollback_min_version`) собираются с ОДНИМ
//! замороженным `versionCode` (`tauri.android.conf.json`), а откат — это
//! установка APK с тем же кодом и меньшим `versionName`. Проверка baseline
//! живёт в `commands::install_release` (fail-closed), здесь — только механика.

use std::path::{Path, PathBuf};

use about_updates_core::install_report::InstallKind;
use downloader_core::DownloadOptions;
use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_android_fs::{AndroidFsExt, CustomFile};

use crate::install_report;
use crate::updater_rollback;
use crate::{InstallOutcome, PluginState};

/// MIME APK: по нему система выбирает установщик пакетов для ACTION_VIEW.
const APK_MIME: &str = "application/vnd.android.package-archive";

/// Каталог кэша APK внутри `app_cache_dir`.
const APK_CACHE_DIR: &str = "apk_update";

/// Имя APK из URL ассета. Query/fragment отбрасываются, `..`/`\` отклоняются
/// (SSOT разбора URL — `about_updates_core::installer::installer_file_name`).
/// Если ассет назван без `.apk`, имя собирается из идентификатора приложения и
/// версии: установщик системы распознаёт пакет по расширению. Хардкода имени
/// хоста здесь нет — плагин общий (`fallback_prefix` = identifier приложения).
fn apk_file_name(url: &str, version: &str, fallback_prefix: &str) -> Result<String, String> {
    let raw = about_updates_core::installer::installer_file_name(url)
        .map_err(|e| format!("Некорректный URL APK: {}", e))?;
    if raw.to_lowercase().ends_with(".apk") {
        return Ok(raw);
    }
    let safe_version: String = version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let prefix: String = fallback_prefix
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let prefix = if prefix.is_empty() { "app" } else { &prefix };
    Ok(format!("{}_{}.apk", prefix, safe_version))
}

/// Удалить прошлые APK/`.part` из кэша, кроме текущего файла.
///
/// Сбой чистки не отменяет установку (файл уже скачан), но обязан быть виден
/// в логе: иначе кэш тихо растёт на сотни мегабайт.
fn cleanup_stale_apks(cache_dir: &Path, keep: &Path) {
    let entries = match std::fs::read_dir(cache_dir) {
        Ok(e) => e,
        Err(e) => {
            log::warn!(
                "[about-updates] не удалось прочитать кэш APK {}: {}",
                cache_dir.display(),
                e
            );
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep || !path.is_file() {
            continue;
        }
        if let Err(e) = std::fs::remove_file(&path) {
            log::warn!(
                "[about-updates] не удалось удалить старый APK {}: {}",
                path.display(),
                e
            );
        }
    }
}

/// Скачать APK и открыть системный установщик.
///
/// `kind == Rollback` → перед установкой копируются данные (список — из
/// `plugins.about-updates.backup_items`, иначе дефолт ядра). Ошибка бэкапа
/// отменяет откат: обещать сохранность данных, не сохранив их, нельзя.
pub async fn install_apk<R: Runtime>(
    app: &AppHandle<R>,
    kind: InstallKind,
    version: &str,
    url: &str,
) -> Result<InstallOutcome, String> {
    let cache_dir = app
        .path()
        .app_cache_dir()
        .map_err(|e| format!("Не удалось получить каталог кэша приложения: {}", e))?
        .join(APK_CACHE_DIR);
    std::fs::create_dir_all(&cache_dir)
        .map_err(|e| format!("Не удалось создать каталог для APK: {}", e))?;

    let name = apk_file_name(url, version, &app.config().identifier)?;
    let path = cache_dir.join(&name);

    // Прошлый файл того же имени удаляем: downloader видит min_size и может
    // решить «уже скачано», хотя это другая версия.
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| {
            format!(
                "Не удалось удалить прошлый APK {}: {}",
                path.display(),
                e
            )
        })?;
    }
    cleanup_stale_apks(&cache_dir, &path);

    log::info!(
        "[about-updates] скачивание APK {} ({}) -> {}",
        version,
        url,
        path.display()
    );
    downloader_core::download(
        url,
        &path,
        DownloadOptions {
            label: format!("{} {}", kind.as_str(), version),
            kind: "app".to_string(),
            // APK меньше 1 МБ — точно не пакет (HTML-страница-заглушка/ошибка).
            min_size: Some(1024 * 1024),
            ..Default::default()
        },
        None,
    )
    .await
    .map_err(|e| {
        log::error!("[about-updates] не удалось скачать APK {}: {}", url, e);
        format!("Ошибка загрузки APK: {}", e)
    })?;

    let len = std::fs::metadata(&path)
        .map(|m| m.len())
        .map_err(|e| format!("Не удалось прочитать размер APK: {}", e))?;

    // Подпись APK проверяем ДО бэкапа и открытия установщика: неподписанный
    // нашим release-ключом пакет не должен ни запускаться системой, ни
    // оставлять после себя бэкап/отчёт как состоявшаяся попытка установки.
    let expected_pin = app
        .state::<PluginState>()
        .signing_cert_sha256
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "в tauri.conf.json не настроен plugins.about-updates.signingCertSha256 —              установка APK без проверки подписи запрещена"
                .to_string()
        })?;
    let verified_fp = match about_updates_core::apk_signature::verify_apk_signing_cert(
        &path,
        &expected_pin,
    ) {
        Ok(fp) => fp,
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            log::error!("[about-updates] проверка подписи APK не пройдена: {}", e);
            return Err(format!("Проверка подписи APK не пройдена: {}", e));
        }
    };
    log::info!(
        "[about-updates] подпись APK подтверждена: SHA-256 сертификата {}",
        verified_fp
    );

    // Бэкап — только для отката: обновление не понижает схему данных.
    if kind == InstallKind::Rollback {
        let items = app.state::<PluginState>().backup_items.clone();
        updater_rollback::backup_before_rollback_with_items(app, items.as_deref()).map_err(|e| {
            log::error!("[about-updates] бэкап перед откатом не удался: {}", e);
            format!("Не удалось создать бэкап перед откатом: {}", e)
        })?;
    }

    let fs = app.android_fs_async();
    let open_path = path.clone();
    let uri = fs
        .register_simple_readonly_custom_file(
            name.clone(),
            Some(APK_MIME.to_string()),
            Some(len),
            None,
            move || std::fs::File::open(&open_path).map(CustomFile::from_file),
        )
        .map_err(|e| format!("Не удалось подготовить APK к установке: {}", e))?;

    // Отчёт пишется ДО открытия установщика: после ACTION_VIEW приложение может
    // быть выгружено системой, и записать намерение будет нечем.
    let launch_args = format!("ACTION_VIEW {} {}", APK_MIME, uri.uri);
    if let Err(e) = install_report::begin_android(app, kind, version, &path, &launch_args) {
        // Отчёт — диагностика, а не условие установки: ошибка записи не
        // должна отменять уже подготовленный APK (fail-open, как и на NSIS).
        log::warn!(
            "[about-updates] отчёт об установке не записан ({}), установка продолжается",
            e
        );
    }

    if let Err(e) = fs.opener().open_file(&uri).await {
        // Установщик не открылся — освобождаем регистрацию провайдера, чтобы
        // повторная попытка не копила висячие URI, и честно фиксируем провал.
        let _ = fs.unregister_simple_custom_file(&uri);
        let detail = format!("Не удалось открыть системный установщик: {}", e);
        install_report::fail(app, &detail);
        log::error!("[about-updates] {}", detail);
        return Err(detail);
    }

    log::info!(
        "[about-updates] системный установщик открыт для {} ({} байт)",
        name,
        len
    );
    Ok(InstallOutcome::InstallerOpened)
}

/// Путь к скачанному APK в кэше (для диагностики/тестов).
pub fn apk_cache_path<R: Runtime>(app: &AppHandle<R>, name: &str) -> Result<PathBuf, String> {
    Ok(app
        .path()
        .app_cache_dir()
        .map_err(|e| format!("Не удалось получить каталог кэша приложения: {}", e))?
        .join(APK_CACHE_DIR)
        .join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apk_name_comes_from_url_and_strips_query() {
        assert_eq!(
            apk_file_name(
                "https://github.com/o/r/releases/download/v26.12.9/King.Orch_26.12.9_arm64.apk?raw=true",
                "26.12.9",
                "com.example.app"
            )
            .unwrap(),
            "King.Orch_26.12.9_arm64.apk"
        );
    }

    #[test]
    fn non_apk_asset_falls_back_to_identifier_and_version() {
        assert_eq!(
            apk_file_name("https://x/download/asset", "26.12.9", "com.example.app").unwrap(),
            "com.example.app_26.12.9.apk"
        );
        assert_eq!(
            apk_file_name("https://x/download/asset", "26.12.9/beta", "com.example.app").unwrap(),
            "com.example.app_26.12.9_beta.apk"
        );
        // Пустой идентификатор не даёт имени из одного расширения.
        assert_eq!(
            apk_file_name("https://x/download/asset", "26.12.9", "").unwrap(),
            "app_26.12.9.apk"
        );
    }

    #[test]
    fn traversal_names_are_rejected() {
        assert!(apk_file_name("https://x/..", "26.12.9", "com.example.app").is_err());
        assert!(apk_file_name("https://x/..\\evil.apk", "26.12.9", "com.example.app").is_err());
    }
}
