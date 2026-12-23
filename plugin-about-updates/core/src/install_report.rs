//! Отчёт о запуске установщика: переживает перезапуск процесса.
//!
//! После запуска NSIS приложение закрывается, и записать в лог «чем закончилось»
//! уже некому — процесс мёртв. Поэтому до запуска фиксируется намерение в
//! `<data_dir>/install_report.json`, а на старте следующей сессии оно сверяется
//! с **фактически установленной** версией (`current_version`, у Tauri —
//! `app.package_info().version`) и вердикт пишется в общий лог. Так «откат
//! сработал / не сработал» — проверяемый факт, а не надежда на флаги.
//!
//! Запись — только через `json-store` (PLUGIN_STANDARD §2): tmp → sync → rename.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Имя файла отчёта в каталоге данных приложения.
const REPORT_FILE: &str = "install_report.json";

/// Что инициировало установку.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallKind {
    /// Откат на предыдущий релиз.
    Rollback,
    /// Установка более нового релиза.
    Update,
}

impl InstallKind {
    pub fn as_str(self) -> &'static str {
        match self {
            InstallKind::Rollback => "откат",
            InstallKind::Update => "обновление",
        }
    }
}

/// Состояние отчёта.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallState {
    /// Установщик запущен, результат ещё неизвестен.
    Pending,
    /// Версия на месте — установка состоялась.
    Done,
    /// Установщик не отработал: версия не изменилась либо запуск не удался.
    Failed,
}

/// Чем запускалась установка. Нужен, чтобы вердикт на следующем старте
/// объяснял провал на языке платформы: NSIS «не отработал», Android —
/// «отменено пользователем или отклонено системой».
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum InstallMechanism {
    /// Windows NSIS-инсталлер (`/P /UPDATE /R`).
    #[default]
    Nsis,
    /// Android PackageInstaller через ACTION_VIEW.
    AndroidPackageInstaller,
}

impl InstallMechanism {
    pub fn as_str(self) -> &'static str {
        match self {
            InstallMechanism::Nsis => "NSIS",
            InstallMechanism::AndroidPackageInstaller => "Android PackageInstaller",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallReport {
    pub kind: InstallKind,
    /// Версия, которую устанавливали.
    #[serde(alias = "target_version")]
    pub target_version: String,
    /// Версия, которая работала до установки.
    #[serde(alias = "previous_version")]
    pub previous_version: String,
    pub installer: String,
    #[serde(alias = "installer_bytes")]
    pub installer_bytes: u64,
    /// Аргументы запуска — чтобы по логу было видно, что именно запускалось.
    /// Для NSIS это `/P /UPDATE /R`; для Android — ACTION_VIEW + MIME.
    #[serde(default, alias = "nsis_args", alias = "nsisArgs")]
    pub launch_args: String,
    #[serde(alias = "started_at")]
    pub started_at: String,
    pub state: InstallState,
    #[serde(default, alias = "finished_at")]
    pub finished_at: Option<String>,
    /// Фактическая версия на момент проверки.
    #[serde(default, alias = "current_version")]
    pub current_version: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
    /// Механизм установки. Старые отчёты (до Android-отката) — NSIS.
    #[serde(default)]
    pub mechanism: InstallMechanism,
}

/// Путь к файлу отчёта (`data_dir`, тот же каталог, что и `rollback_backup`).
pub fn report_path(data_dir: &Path) -> PathBuf {
    data_dir.join(REPORT_FILE)
}

fn now_iso() -> String {
    chrono::Local::now().to_rfc3339()
}

fn write_report(data_dir: &Path, report: &InstallReport) -> Result<(), String> {
    // Каталог данных может ещё не существовать (например, у хоста с Local
    // AppData, тогда как Tauri app_data_dir() указывает на Roaming). Отчёт —
    // вспомогательный: создаём каталог перед записью, а ошибку пробрасываем
    // наверх, где запуск установки обязан остаться fail-open.
    if let Err(e) = std::fs::create_dir_all(data_dir) {
        let msg = format!(
            "Не удалось создать каталог отчёта {}: {}",
            data_dir.display(),
            e
        );
        log::error!("[about-updates] {}", msg);
        return Err(msg);
    }
    let path = report_path(data_dir);
    let json = serde_json::to_string_pretty(report)
        .map_err(|e| format!("Не удалось сериализовать отчёт об установке: {}", e))?;
    json_store::write_atomic(&path, &json).map_err(|e| {
        log::error!(
            "[about-updates] не удалось записать отчёт {}: {}",
            path.display(),
            e
        );
        format!("Не удалось записать отчёт об установке: {}", e)
    })
}

/// Прочитать отчёт. Отсутствие или повреждение файла — не ошибка установки:
/// тихо отдаём `None` с предупреждением в лог (core rules §2.2 — молчать нельзя).
pub fn read(data_dir: &Path) -> Option<InstallReport> {
    let path = report_path(data_dir);
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            log::warn!(
                "[about-updates] не удалось прочитать отчёт об установке: {}",
                e
            );
            return None;
        }
    };
    match serde_json::from_str::<InstallReport>(&content) {
        Ok(r) => Some(r),
        Err(e) => {
            log::warn!(
                "[about-updates] отчёт об установке {} не разобран ({}), игнорируем",
                path.display(),
                e
            );
            None
        }
    }
}

/// Зафиксировать намерение установить `version` через NSIS. Вызывается до
/// запуска инсталлера. `previous_version` — версия, которая работает сейчас
/// (у Tauri-фасада — `app.package_info().version`).
pub fn begin(
    data_dir: &Path,
    kind: InstallKind,
    version: &str,
    previous_version: &str,
    installer: &Path,
    install_dir: Option<&Path>,
) -> Result<(), String> {
    // Аргументы берём из того же плана, по которому реально запускаем инсталлер,
    // чтобы в отчёте не могло оказаться не то, что было запущено. `/D=` живёт
    // в `raw_install_dir` (без кавычек по требованию NSIS) — печатаем его так же.
    let plan = crate::installer::nsis_launch_plan(installer, install_dir);
    let mut rendered: Vec<String> = plan
        .args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if let Some(dir) = &plan.raw_install_dir {
        rendered.push(format!("/D={}", dir.display()));
    }
    begin_with(
        data_dir,
        kind,
        version,
        previous_version,
        installer,
        InstallMechanism::Nsis,
        &rendered.join(" "),
    )
}

/// Зафиксировать намерение установить APK через системный PackageInstaller.
/// `launch_args` — описание ACTION_VIEW (MIME), чтобы отчёт объяснял, чем
/// открывался установщик.
pub fn begin_android(
    data_dir: &Path,
    kind: InstallKind,
    version: &str,
    previous_version: &str,
    installer: &Path,
    launch_args: &str,
) -> Result<(), String> {
    begin_with(
        data_dir,
        kind,
        version,
        previous_version,
        installer,
        InstallMechanism::AndroidPackageInstaller,
        launch_args,
    )
}

fn begin_with(
    data_dir: &Path,
    kind: InstallKind,
    version: &str,
    previous_version: &str,
    installer: &Path,
    mechanism: InstallMechanism,
    launch_args: &str,
) -> Result<(), String> {
    let installer_bytes = std::fs::metadata(installer).map(|m| m.len()).unwrap_or(0);
    let report = InstallReport {
        kind,
        target_version: version.to_string(),
        previous_version: previous_version.to_string(),
        installer: installer.display().to_string(),
        installer_bytes,
        launch_args: launch_args.to_string(),
        started_at: now_iso(),
        state: InstallState::Pending,
        finished_at: None,
        current_version: None,
        detail: None,
        mechanism,
    };
    log::info!(
        "[about-updates] отчёт об установке: {} {} (было {}), механизм {}, установщик {} ({} байт), аргументы {}",
        kind.as_str(),
        report.target_version,
        report.previous_version,
        report.mechanism.as_str(),
        report.installer,
        report.installer_bytes,
        report.launch_args
    );
    write_report(data_dir, &report)
}

/// Отметить, что установщик даже не запустился.
pub fn fail(data_dir: &Path, detail: &str) {
    let Some(mut report) = read(data_dir) else {
        return;
    };
    report.state = InstallState::Failed;
    report.detail = Some(detail.to_string());
    report.finished_at = Some(now_iso());
    if let Err(e) = write_report(data_dir, &report) {
        log::error!(
            "[about-updates] не удалось сохранить отчёт о неудаче: {}",
            e
        );
    }
}

/// Вердикт по факту: совпала фактически установленная версия с запрошенной —
/// установка состоялась, иначе установщик не отработал. Единственное место,
/// где выносится решение (тестируется без Tauri — см. `tests::verdict_*`).
///
/// Сравнение — через [`crate::version::compare_versions`], а не `==`: версии
/// могут отличаться ведущим `v`/ведущими нулями (`v26.12.9` ≡ `26.12.9`).
fn decide(
    target: &str,
    current: &str,
    mechanism: InstallMechanism,
) -> (InstallState, String) {
    if crate::version::compare_versions(target, current) == std::cmp::Ordering::Equal {
        (
            InstallState::Done,
            format!("версия {} установлена", current),
        )
    } else {
        let reason = match mechanism {
            InstallMechanism::AndroidPackageInstaller => {
                "установка отменена пользователем или отклонена системой"
            }
            InstallMechanism::Nsis => "установщик не отработал",
        };
        (
            InstallState::Failed,
            format!(
                "запрошена {}, работает {} — {}",
                target, current, reason
            ),
        )
    }
}

/// Сверить отчёт с фактически установленной версией и записать вердикт в лог.
///
/// Вызывается на старте приложения. Если отчёта нет или он уже не `Pending` —
/// ничего не делает. Иначе сверяет текущую версию с запрошенной:
/// совпало → `Done` + `info!`, не совпало → `Failed` (+ `warn!` на Android,
/// где отказ штатный: пользователь мог нажать «Отмена»; `error!` на NSIS).
pub fn resolve_pending(data_dir: &Path, current_version: &str) -> Option<InstallReport> {
    let mut report = read(data_dir)?;
    if report.state != InstallState::Pending {
        return None;
    }

    let (state, detail) = decide(&report.target_version, current_version, report.mechanism);
    report.state = state;
    report.detail = Some(detail);
    report.current_version = Some(current_version.to_string());
    report.finished_at = Some(now_iso());

    match (state, report.mechanism) {
        (InstallState::Done, _) => log::info!(
            "[about-updates] {} завершён: {} (установщик {})",
            report.kind.as_str(),
            report.detail.as_deref().unwrap_or_default(),
            report.installer
        ),
        (InstallState::Failed, InstallMechanism::AndroidPackageInstaller) => log::warn!(
            "[about-updates] {} НЕ завершён: {} (APK {}, запуск {})",
            report.kind.as_str(),
            report.detail.as_deref().unwrap_or_default(),
            report.installer,
            report.started_at
        ),
        (InstallState::Failed, InstallMechanism::Nsis) => log::error!(
            "[about-updates] {} НЕ завершён: {} (установщик {}, запуск {})",
            report.kind.as_str(),
            report.detail.as_deref().unwrap_or_default(),
            report.installer,
            report.started_at
        ),
        (InstallState::Pending, _) => {}
    }

    if let Err(e) = write_report(data_dir, &report) {
        log::error!(
            "[about-updates] не удалось сохранить вердикт по установке: {}",
            e
        );
    }
    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(kind: InstallKind, target: &str, state: InstallState) -> InstallReport {
        InstallReport {
            kind,
            target_version: target.to_string(),
            previous_version: "26.9.224".to_string(),
            installer: r"C:\Temp\App_26.9.177_x64-setup.exe".to_string(),
            installer_bytes: 14_464_328,
            launch_args: "/P /UPDATE /R".to_string(),
            started_at: "2026-10-01T00:04:40+03:00".to_string(),
            state,
            finished_at: None,
            current_version: None,
            detail: None,
            mechanism: InstallMechanism::Nsis,
        }
    }

    #[test]
    fn round_trip_json_keeps_all_fields() {
        let report = sample(InstallKind::Rollback, "26.9.177", InstallState::Pending);
        let json = serde_json::to_string(&report).expect("сериализация");
        let back: InstallReport = serde_json::from_str(&json).expect("десериализация");
        assert_eq!(back.kind, InstallKind::Rollback);
        assert_eq!(back.state, InstallState::Pending);
        assert_eq!(back.target_version, "26.9.177");
        assert_eq!(back.installer_bytes, 14_464_328);
        assert_eq!(back.launch_args, "/P /UPDATE /R");
        assert_eq!(back.mechanism, InstallMechanism::Nsis);
    }

    /// Новый JSON — camelCase (его читает TS-панель), старый snake_case —
    /// через alias. Оба обязаны читаться: отчёт переживает обновление версии.
    #[test]
    fn json_is_camel_case_and_old_snake_case_is_tolerated() {
        let report = sample(InstallKind::Update, "26.12.0", InstallState::Pending);
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"targetVersion\""));
        assert!(json.contains("\"launchArgs\""));
        assert!(json.contains("\"startedAt\""));
        assert!(!json.contains("\"nsis_args\""));

        let old = r#"{
            "kind": "update",
            "target_version": "26.9.230",
            "previous_version": "26.9.224",
            "installer": "C:/Temp/App.exe",
            "installer_bytes": 1,
            "nsis_args": "/P /UPDATE /R",
            "started_at": "2026-10-01T00:00:00+03:00",
            "state": "pending"
        }"#;
        let parsed: InstallReport = serde_json::from_str(old).expect("старый отчёт читается");
        assert_eq!(parsed.launch_args, "/P /UPDATE /R");
        assert_eq!(parsed.mechanism, InstallMechanism::Nsis);
    }

    #[test]
    fn missing_optional_fields_are_tolerated() {
        let json = r#"{
            "kind": "update",
            "target_version": "26.9.230",
            "previous_version": "26.9.224",
            "installer": "C:/Temp/App.exe",
            "installer_bytes": 1,
            "nsis_args": "/P /UPDATE /R",
            "started_at": "2026-10-01T00:00:00+03:00",
            "state": "pending"
        }"#;
        let report: InstallReport = serde_json::from_str(json).expect("старый отчёт читается");
        assert_eq!(report.state, InstallState::Pending);
        assert!(report.finished_at.is_none());
        assert!(report.detail.is_none());
    }

    /// Итог установки определяется сравнением версий — единственный проверяемый
    /// критерий: доверять флагам NSIS нельзя, после выхода их некому проверить.
    #[test]
    fn verdict_is_done_only_when_installed_version_matches() {
        let (state, detail) = decide("26.9.177", "26.9.177", InstallMechanism::Nsis);
        assert_eq!(state, InstallState::Done);
        assert!(detail.contains("26.9.177"));

        // Инсталлер не отработал: версия не сменилась.
        let (state, detail) = decide("26.9.177", "26.9.224", InstallMechanism::Nsis);
        assert_eq!(state, InstallState::Failed);
        assert!(
            detail.contains("26.9.177"),
            "причина называет запрошенную версию: {}",
            detail
        );
        assert!(
            detail.contains("26.9.224"),
            "причина называет текущую версию: {}",
            detail
        );

        // Установилась другая версия (гонка с параллельной установкой) — тоже провал.
        assert_eq!(
            decide("26.9.177", "26.9.230", InstallMechanism::Nsis).0,
            InstallState::Failed
        );

        // Сравнение версий, а не строк: ведущий v и нули не делают установку провалом.
        assert_eq!(
            decide("v26.12.9", "26.12.9", InstallMechanism::Nsis).0,
            InstallState::Done
        );
        assert_eq!(
            decide("26.09.1", "26.9.1", InstallMechanism::Nsis).0,
            InstallState::Done
        );
    }

    /// Android-провал объясняется отменой/отказом системы, а не «NSIS не отработал».
    #[test]
    fn android_failure_names_user_cancellation() {
        let (state, detail) = decide(
            "26.12.9",
            "26.12.10",
            InstallMechanism::AndroidPackageInstaller,
        );
        assert_eq!(state, InstallState::Failed);
        assert!(detail.contains("отменена пользователем или отклонена системой"));
        assert!(!detail.contains("установщик не отработал"));
    }

    /// Провал всегда объяснён: пустой `detail` = ложь в UI/логе (core rules §2.2).
    #[test]
    fn verdict_never_leaves_detail_empty() {
        for (target, current) in [("26.9.177", "26.9.177"), ("26.9.177", "26.9.224")] {
            let (_, detail) = decide(target, current, InstallMechanism::Nsis);
            assert!(!detail.trim().is_empty(), "detail не должен быть пустым");
        }
    }

    #[test]
    fn kind_serializes_in_expected_form() {
        assert_eq!(
            serde_json::to_string(&InstallKind::Rollback).unwrap(),
            "\"rollback\""
        );
        assert_eq!(
            serde_json::to_string(&InstallKind::Update).unwrap(),
            "\"update\""
        );
        assert_eq!(InstallKind::Rollback.as_str(), "откат");
    }

    /// Отчёт фиксирует ровно тот запуск, который произойдёт: `/D=` последним
    /// и без кавычек, даже если в пути есть пробелы.
    #[test]
    fn report_records_explicit_install_dir() {
        let dir = std::env::temp_dir().join(format!(
            "about_updates_core_report_dir_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        begin(
            &dir,
            InstallKind::Update,
            "26.12.0",
            "26.11.11",
            Path::new("C:/nonexistent/setup.exe"),
            Some(Path::new(r"C:\Users\A B\Desktop\мама")),
        )
        .expect("намерение записано");
        let r = read(&dir).expect("отчёт читается");
        assert_eq!(r.launch_args, r"/P /UPDATE /R /D=C:\Users\A B\Desktop\мама");
        assert_eq!(r.mechanism, InstallMechanism::Nsis);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Android-отчёт: механизм и ACTION_VIEW-аргументы фиксируются, вердикт
    /// по совпадению версии — Done.
    #[test]
    fn android_report_records_mechanism_and_verdict() {
        let dir = std::env::temp_dir().join(format!(
            "about_updates_core_report_android_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        begin_android(
            &dir,
            InstallKind::Rollback,
            "26.12.9",
            "26.12.10",
            Path::new("C:/cache/King.Orch_26.12.9_arm64.apk"),
            "ACTION_VIEW application/vnd.android.package-archive",
        )
        .expect("намерение записано");
        let r = read(&dir).expect("отчёт читается");
        assert_eq!(r.mechanism, InstallMechanism::AndroidPackageInstaller);
        assert_eq!(
            r.launch_args,
            "ACTION_VIEW application/vnd.android.package-archive"
        );

        let verdict = resolve_pending(&dir, "26.12.9").expect("вердикт вынесен");
        assert_eq!(verdict.state, InstallState::Done);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Полный жизненный цикл отчёта через файлы: begin → read → resolve_pending.
    /// Проверяет именно `data_dir`-механику (у фасада её заменяет AppHandle).
    #[test]
    fn report_lifecycle_over_files() {
        let dir =
            std::env::temp_dir().join(format!("about_updates_core_report_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        begin(
            &dir,
            InstallKind::Update,
            "26.12.0",
            "26.11.5",
            Path::new("C:/nonexistent/setup.exe"),
            None,
        )
        .expect("намерение записано");
        let r = read(&dir).expect("отчёт читается");
        assert_eq!(r.state, InstallState::Pending);
        assert_eq!(r.previous_version, "26.11.5");
        assert_eq!(r.launch_args, "/P /UPDATE /R");

        // Версия не сменилась → вердикт Failed, повторный resolve — не Pending → None.
        let verdict = resolve_pending(&dir, "26.11.5").expect("вервикт вынесен");
        assert_eq!(verdict.state, InstallState::Failed);
        assert!(resolve_pending(&dir, "26.12.0").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Каталог данных может отсутствовать (Roaming vs Local AppData — кейс
    /// отката 23.12.26): begin обязан создать его и записать отчёт.
    #[test]
    fn begin_creates_missing_data_dir() {
        let dir = std::env::temp_dir().join(format!(
            "about_updates_core_report_missing_{}_nested",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!dir.exists());

        begin(
            &dir,
            InstallKind::Rollback,
            "26.12.8",
            "26.12.9",
            Path::new("C:/nonexistent/setup.exe"),
            None,
        )
        .expect("отчёт записан в созданный каталог");
        assert!(dir.is_dir());
        assert!(report_path(&dir).is_file());
        let r = read(&dir).expect("отчёт читается");
        assert_eq!(r.target_version, "26.12.8");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Если data_dir — файл (запись невозможна), begin возвращает честную
    /// ошибку (её обрабатывает fail-open в installer::run_install).
    #[test]
    fn begin_reports_error_when_data_dir_is_file() {
        let file = std::env::temp_dir().join(format!(
            "about_updates_core_report_is_file_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&file);
        std::fs::write(&file, "not a dir").unwrap();

        let res = begin(
            &file,
            InstallKind::Update,
            "26.12.10",
            "26.12.9",
            Path::new("C:/nonexistent/setup.exe"),
            None,
        );
        assert!(res.is_err(), "запись в файл-каталог должна вернуть ошибку");

        let _ = std::fs::remove_file(&file);
    }
}
