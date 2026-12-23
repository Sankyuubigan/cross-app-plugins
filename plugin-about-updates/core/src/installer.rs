//! Подготовка установщика релиза: разбор URL, скачивание (downloader-core),
//! запуск NSIS. Перенос из Tauri-фасада: AppHandle заменён на `data_dir: &Path`
//! + `previous_version: &str`; `app.exit(0)` остаётся на стороне фасада —
//! ядру некого закрывать.
//!
//! ## Почему установщик запускается напрямую, а НЕ через `cmd /c`
//!
//! Прежняя реализация собирала строку `start "" /wait "<exe>" /S & start "" "<app>"` и
//! передавала её в `cmd /c`. Это ломалось: `std::process::Command` экранирует кавычки по
//! правилам C-runtime (`\"`), а `cmd.exe` по этим правилам не разбирает — `\` становится
//! частью имени файла, путь вида `\\...` трактуется как UNC и Windows выдаёт
//! `ERROR_BAD_NETPATH` («Не найден сетевой путь»). Оболочка здесь не нужна.
//!
//! ## Что NSIS делает сам (шаблон `installer.nsi` Tauri, начиная с 2.0.0)
//!
//! - `/P` — passive: окно прогресса, авто-убийство ещё живой копии приложения,
//!   видимые ошибки (в `/S` неудача заканчивается тихим `Abort`);
//! - `/UPDATE` — установка поверх: без uninstall-диалога и без удаления данных
//!   приложения;
//! - `/R` — функция `.onInstSuccess` запускает `nsis_tauri_utils::RunAsUser
//!   "$INSTDIR\<main>.exe"`, то есть приложение перезапускает сам инсталлер.
//!
//! ## Почему нужен ещё `/D=<каталог запущенной копии>` (инцидент 29.11.2026)
//!
//! Без явного `/D` шаблон Tauri берёт `$INSTDIR` из реестра
//! (`RestorePreviousInstallLocation` → `ReadRegStr ... MANUPRODUCTKEY`). Если
//! приложение запущено НЕ из реестровой папки (ярлык на standalone-копию),
//! `/UPDATE` обновляет реестровую папку, `/R` перезапускает её, а ярлык
//! продолжает запускать старую копию — «после обновления всё равно старая
//! версия». `/D` выставляет `$INSTDIR` до `.onInit`, поэтому подмена из реестра
//! не срабатывает: обновляется ровно та папка, из которой запущено приложение.
//!
//! NSIS требует, чтобы `/D=` был ПОСЛЕДНИМ и БЕЗ кавычек, поэтому он не входит
//! в `NSIS_ARGS`: кавычки добавляет std-квотирование `Command::args`, а
//! `raw_arg` дописывает аргумент в командную строку как есть.
//!
//! Эталон — официальный `tauri-plugin-updater`: `ShellExecuteW(installer, "/P /UPDATE /R")`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use downloader_core::DownloadOptions;

use crate::install_report::{self, InstallKind};
use crate::minisign;

/// Аргументы запуска NSIS-инсталлера. Единственный источник правды (SSOT):
/// и плагин, и хост запускают установщик одинаково.
pub const NSIS_ARGS: [&str; 3] = ["/P", "/UPDATE", "/R"];

/// Имя файла установщика из URL ассета GitHub Releases.
///
/// Query/fragment (`?download=1`, `#frag`) отбрасываются: иначе имя файла
/// содержало бы `?`/`#`, а на Windows такие имена запрещены. Пустой путь,
/// завершающий слэш и `..` считаются некорректным URL — имя файла не должно
/// уводить запись за пределы temp-каталога.
pub fn installer_file_name(download_url: &str) -> Result<String, String> {
    let without_query = download_url
        .split(|c| c == '?' || c == '#')
        .next()
        .unwrap_or(download_url);
    let name = without_query
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Некорректный URL установщика: {}", download_url))?;
    if name == "." || name == ".." || name.contains('\\') || name.chars().any(|c| c.is_control()) {
        return Err(format!("Некорректное имя файла установщика: {}", name));
    }
    Ok(name.to_string())
}

/// Путь установщика в системном temp. Имя берётся из URL — единственный
/// источник правды, чтобы не рассчитывать его дважды.
pub fn installer_path(download_url: &str) -> Result<(String, PathBuf), String> {
    let file_name = installer_file_name(download_url)?;
    let path = std::env::temp_dir().join(&file_name);
    Ok((file_name, path))
}

/// План запуска внешней программы: исполняемый файл + аргументы.
/// Отдельная структура, чтобы план можно было проверить в тестах, не запуская
/// ничего, и чтобы нельзя было случайно протащить в запуск оболочку.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Явный каталог установки (`/D=`). Передаётся отдельно от `args`, потому
    /// что NSIS требует последний аргумент без кавычек, а `Command::args`
    /// квотит значения с пробелами. Запускается через `CommandExt::raw_arg`.
    pub raw_install_dir: Option<PathBuf>,
}

/// План запуска NSIS-инсталлера в пассивном режиме с перезапуском приложения.
///
/// `install_dir` — каталог запущенной копии приложения. `None` оставляет
/// прежнее поведение (путь из реестра) — только для не-Windows/стендов.
pub fn nsis_launch_plan(installer: &Path, install_dir: Option<&Path>) -> LaunchPlan {
    LaunchPlan {
        program: installer.to_path_buf(),
        args: NSIS_ARGS.iter().map(OsString::from).collect(),
        raw_install_dir: install_dir.map(Path::to_path_buf),
    }
}

/// Опции полного цикла установки — то, что раньше бралось из AppHandle.
#[derive(Debug, Clone, Copy)]
pub struct InstallOptions<'a> {
    /// Каталог данных приложения (у Tauri — app_data_dir; GPUI-хосты — своя папка).
    pub data_dir: &'a Path,
    /// Версия, которая работает сейчас (для отчёта: previous_version).
    pub previous_version: &'a str,
    /// Каталог запущенной копии приложения → NSIS `/D=`. `None` — старое
    /// поведение (InstallLocation из реестра).
    pub install_dir: Option<&'a Path>,
    /// Текст подписи (.sig) — проверка выполняется, если заданы подпись И pubkey.
    pub signature: Option<&'a str>,
    /// minisign-публичный ключ (plain minisign-текст или Base64-обёртка Tauri).
    pub pubkey: Option<&'a str>,
}

/// Скачивает установщик выбранного релиза в temp через единый движок
/// `downloader-core`. Возвращает (имя файла, путь к скачанному файлу).
pub async fn download_installer(download_url: &str) -> Result<(String, PathBuf), String> {
    let (file_name, installer_path) = installer_path(download_url)?;
    log::info!(
        "[about-updates] скачивание установщика: {} -> {}",
        download_url,
        installer_path.display()
    );

    downloader_core::download(
        download_url,
        &installer_path,
        DownloadOptions {
            label: format!("Установщик {}", file_name),
            kind: "app".into(),
            ..Default::default()
        },
        None,
    )
    .await
    .map_err(|e| {
        log::error!(
            "[about-updates] не удалось скачать установщик {}: {}",
            download_url,
            e
        );
        format!("Ошибка загрузки установщика: {}", e)
    })?;

    log::info!(
        "[about-updates] установщик скачан: {}",
        installer_path.display()
    );
    Ok((file_name, installer_path))
}

/// Запустить подготовленный план. Windows-only: NSIS-установщик существует
/// только для Windows, мёртвый `sh -c "*.exe"` на других ОС удалён.
#[cfg(windows)]
pub fn spawn_installer(plan: &LaunchPlan) -> Result<u32, String> {
    use std::os::windows::process::CommandExt;

    // Правило §6.8 desktop_rust_tauri_rules.md (global_ai_docs): любой Command на Windows задаёт CREATE_NO_WINDOW.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    log::info!(
        "[about-updates] запуск установщика: {} {:?} install_dir={:?}",
        plan.program.display(),
        plan.args,
        plan.raw_install_dir
    );

    let mut cmd = std::process::Command::new(&plan.program);
    cmd.args(&plan.args);
    if let Some(dir) = &plan.raw_install_dir {
        // `/D=` обязан быть последним и без кавычек (NSIS Reference): raw_arg
        // дописывает значение в командную строку verbatim, args() — квотит.
        cmd.raw_arg(format!("/D={}", dir.display()));
    }

    let child = cmd.creation_flags(CREATE_NO_WINDOW).spawn().map_err(|e| {
        log::error!(
            "[about-updates] не удалось запустить установщик {}: {}",
            plan.program.display(),
            e
        );
        format!("Не удалось запустить установщик: {}", e)
    })?;

    let pid = child.id();
    log::info!("[about-updates] установщик запущен, PID {}", pid);
    Ok(pid)
}

#[cfg(not(windows))]
pub fn spawn_installer(_plan: &LaunchPlan) -> Result<u32, String> {
    let err = "Запуск NSIS-инсталлера поддерживается только на Windows".to_string();
    log::error!("[about-updates] {}", err);
    Err(err)
}

/// Полный цикл установки релиза: скачать → (проверить подпись) → зафиксировать
/// намерение в отчёте → запустить инсталлер. Единственная точка, которой
/// пользуются и откат (плагин), и резервное обновление (хост) — иначе эти пути
/// разъезжаются по флагам и логированию.
///
/// Перезапуск приложения после установки выполняет сам NSIS (`/R`), поэтому
/// здесь НЕ нужен выход: он освобождает exe приложения для замены, и его
/// делает фасад (`app.exit(0)`) после успешного запуска инсталлера.
pub async fn run_install(
    kind: InstallKind,
    version: &str,
    download_url: &str,
    opts: &InstallOptions<'_>,
) -> Result<(), String> {
    log::info!(
        "[about-updates] установка релиза {} ({}) из {}",
        version,
        kind.as_str(),
        download_url
    );

    let (_file_name, installer_path) = download_installer(download_url).await?;

    // Подпись проверяется ДО фиксирования намерения в отчёте: битый/подменённый
    // файл не должен превращаться в «отчёт: установка начата».
    if let (Some(sig), Some(pk)) = (opts.signature, opts.pubkey) {
        minisign::verify_installer_file(&installer_path, sig, pk)?;
        log::info!("[about-updates] подпись установщика подтверждена");
    }

    launch_after_report(kind, version, &installer_path, opts, spawn_installer)?;
    Ok(())
}

/// Зафиксировать отчёт (fail-open) и запустить установщик. Вынесено отдельно,
/// чтобы тестировать fail-open без реального скачивания/спавна.
fn launch_after_report(
    kind: InstallKind,
    version: &str,
    installer_path: &Path,
    opts: &InstallOptions<'_>,
    spawn: impl FnOnce(&LaunchPlan) -> Result<u32, String>,
) -> Result<bool, String> {
    // Отчёт — вспомогательная диагностика: его отсутствие/ошибка записи не
    // должны блокировать откат или обновление (инцидент 23.12.26: откат
    // падал os error 3 на отсутствующем каталоге ещё до запуска NSIS).
    let report_written = match install_report::begin(
        opts.data_dir,
        kind,
        version,
        opts.previous_version,
        installer_path,
        opts.install_dir,
    ) {
        Ok(()) => true,
        Err(e) => {
            log::warn!(
                "[about-updates] отчёт об установке не записан ({}), установка продолжается",
                e
            );
            false
        }
    };

    let plan = nsis_launch_plan(installer_path, opts.install_dir);
    if let Err(e) = spawn(&plan) {
        install_report::fail(opts.data_dir, &e);
        return Err(e);
    }

    let report_desc = if report_written {
        format!("{}", install_report::report_path(opts.data_dir).display())
    } else {
        "не записан".to_string()
    };
    log::info!(
        "[about-updates] приложение закрывается; перезапуск выполнит NSIS (/R), отчёт: {}",
        report_desc
    );
    Ok(report_written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_taken_from_url() {
        let (name, path) = installer_path(
            "https://github.com/o/r/releases/download/v1.2.3/App_1.2.3_x64-setup.exe",
        )
        .unwrap();
        assert_eq!(name, "App_1.2.3_x64-setup.exe");
        assert!(path.ends_with("App_1.2.3_x64-setup.exe"));
        assert_eq!(path.parent().unwrap(), std::env::temp_dir());
    }

    #[test]
    fn trailing_slash_is_invalid_url() {
        assert!(installer_file_name("https://github.com/o/r/releases/download/").is_err());
    }

    /// Query/fragment не должны попадать в имя файла (Windows запрещает `?`/`#`).
    #[test]
    fn query_and_fragment_are_stripped() {
        assert_eq!(
            installer_file_name("https://x/App_1.0_x64-setup.exe?download=1").unwrap(),
            "App_1.0_x64-setup.exe"
        );
        assert_eq!(
            installer_file_name("https://x/App_1.0_x64-setup.exe#frag").unwrap(),
            "App_1.0_x64-setup.exe"
        );
        assert_eq!(
            installer_file_name("https://x/King.Orch_26.12.9_arm64.apk?raw=true").unwrap(),
            "King.Orch_26.12.9_arm64.apk"
        );
    }

    /// Имя не должно уводить запись за пределы temp-каталога.
    #[test]
    fn path_traversal_names_are_rejected() {
        assert!(installer_file_name("https://x/..").is_err());
        assert!(installer_file_name("https://x/.").is_err());
        assert!(installer_file_name("https://x/..\\evil.exe").is_err());
    }

    /// План установки = сам установщик + ровно три флага NSIS.
    /// Никаких `cmd`, `/c`, `start`, `&` и экранирования кавычек: оболочка
    /// не участвует, а значит не может испортить команду (баг «Не найден сетевой путь»).
    #[test]
    fn nsis_plan_is_installer_plus_three_flags() {
        let plan = nsis_launch_plan(Path::new(r"C:\Temp\App_1.0_x64-setup.exe"), None);
        assert_eq!(plan.program, Path::new(r"C:\Temp\App_1.0_x64-setup.exe"));
        assert_eq!(
            plan.args,
            vec![
                OsString::from("/P"),
                OsString::from("/UPDATE"),
                OsString::from("/R")
            ]
        );
        assert_eq!(plan.raw_install_dir, None, "без каталога поведение прежнее");

        let rendered: Vec<String> = plan
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        for arg in rendered {
            assert!(
                !arg.contains('\\'),
                "аргумент не должен содержать экранирование: {}",
                arg
            );
            assert!(
                !arg.contains('"'),
                "аргумент не должен содержать кавычки: {}",
                arg
            );
        }
    }

    /// `/D=` — каталог запущенной копии, а не реестровый InstallLocation.
    /// Проверяем контракт плана: три флага неизменны, каталог отдельный и
    /// сохраняется как путь (для `raw_arg` без квотирования).
    #[test]
    fn nsis_plan_pins_install_dir_of_running_copy() {
        let dir = Path::new(r"C:\Users\A B\Desktop\мама");
        let plan = nsis_launch_plan(Path::new(r"C:\Temp\App_1.0_x64-setup.exe"), Some(dir));
        assert_eq!(
            plan.args,
            vec![
                OsString::from("/P"),
                OsString::from("/UPDATE"),
                OsString::from("/R")
            ]
        );
        assert_eq!(plan.raw_install_dir.as_deref(), Some(dir));
    }

    /// Строгая защита от возврата к `cmd /c ... start ...` (регрессия бага).
    #[test]
    fn nsis_plan_never_shells_out() {
        let plan = nsis_launch_plan(Path::new(r"C:\Temp\App_1.0_x64-setup.exe"), None);
        let program = plan.program.to_string_lossy().to_lowercase();
        for forbidden in ["cmd", "sh", "powershell", "start"] {
            assert!(
                !program.contains(forbidden),
                "исполняемый файл не должен быть оболочкой: {}",
                program
            );
        }
    }

    fn temp_file_data_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "about_updates_installer_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        std::fs::write(&p, "not a directory").unwrap();
        p
    }

    /// Ошибка записи отчёта (data_dir = файл) НЕ блокирует запуск установщика.
    #[test]
    fn report_write_failure_does_not_block_installer_launch() {
        let data_dir = temp_file_data_dir("failopen");
        let opts = InstallOptions {
            data_dir: &data_dir,
            previous_version: "26.12.9",
            install_dir: None,
            signature: None,
            pubkey: None,
        };
        let mut called = false;
        let res = launch_after_report(
            InstallKind::Rollback,
            "26.12.8",
            Path::new("C:/Temp/setup.exe"),
            &opts,
            |plan| {
                called = true;
                assert_eq!(plan.program, Path::new("C:/Temp/setup.exe"));
                Ok(1234)
            },
        );
        assert_eq!(res, Ok(false), "установка продолжена без отчёта");
        assert!(called, "spawn установщика обязан быть вызван");
        let _ = std::fs::remove_file(&data_dir);
    }

    /// При исправном каталоге отчёт пишется и установщик запускается.
    #[test]
    fn report_success_still_launches_installer() {
        let data_dir = std::env::temp_dir().join(format!(
            "about_updates_installer_ok_{}_nested",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&data_dir);
        let opts = InstallOptions {
            data_dir: &data_dir,
            previous_version: "26.12.9",
            install_dir: None,
            signature: None,
            pubkey: None,
        };
        let mut called = false;
        let res = launch_after_report(
            InstallKind::Update,
            "26.12.10",
            Path::new("C:/Temp/setup.exe"),
            &opts,
            |_| {
                called = true;
                Ok(42)
            },
        );
        assert_eq!(res, Ok(true));
        assert!(called);
        assert!(install_report::report_path(&data_dir).is_file());
        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
