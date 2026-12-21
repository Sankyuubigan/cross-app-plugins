//! История релизов GitHub Releases (для панели «О программе» и отката).

use std::cmp::Ordering;

use crate::models::ReleaseInfo;
use crate::version::compare_versions;

/// Является ли имя ассета артефактом обновления для платформы `android`
/// (параметром, а не `cfg!` — чтобы обе ветки были проверяемы тестом на любой ОС).
pub fn is_platform_asset_for(name: &str, android: bool) -> bool {
    if android {
        name.to_lowercase().ends_with(".apk")
    } else {
        name.ends_with("-setup.exe") && !name.ends_with(".sig")
    }
}

/// Является ли имя ассета артефактом обновления ДЛЯ ТЕКУЩЕЙ платформы.
///
/// Один предикат на весь проект: на Android обновление — `.apk`, на десктопе —
/// NSIS `-setup.exe` (его `.sig` не артефакт). Без этой развилки Fallback-канал
/// на телефоне искал бы в релизе setup.exe, не находил и возвращал
/// «обновлений нет» при живом APK — ложный вердикт.
pub fn is_platform_asset(name: &str) -> bool {
    is_platform_asset_for(name, cfg!(target_os = "android"))
}

/// Человеческое имя ассета для лога — без хардкода `-setup.exe` на Android.
fn platform_asset_label() -> &'static str {
    if cfg!(target_os = "android") {
        "APK"
    } else {
        "-setup.exe"
    }
}

/// URL ассета обновления текущей платформы (`.apk` на Android, `-setup.exe`
/// на десктопе). None — подходящего ассета нет.
pub fn setup_asset_url(rel: &serde_json::Value) -> Option<String> {
    let assets = rel.get("assets")?.as_array()?;
    for a in assets {
        let n = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if is_platform_asset(n) {
            let url = a
                .get("browser_download_url")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !url.is_empty() {
                return Some(url.to_string());
            }
        }
    }
    None
}

/// Оставить только релизы, которые можно поставить поверх текущей версии:
/// `baseline <= version < current`.
///
/// Android разрешает установку поверх только при `after.versionCode >= before`
/// (AOSP `checkDowngrade`). При замороженном versionCode это значит: любая
/// versionName ниже baseline собрана со СТАРЫМ (меньшим) versionCode и будет
/// отклонена системой. Показывать её в списке отката — обещать невозможное.
/// `baseline = None` — десктопное поведение (фильтра нет).
pub fn filter_rollback_candidates(
    releases: Vec<ReleaseInfo>,
    current: &str,
    baseline: Option<&str>,
) -> Vec<ReleaseInfo> {
    let mut out: Vec<ReleaseInfo> = releases
        .into_iter()
        .filter(|r| {
            if compare_versions(&r.version, current) != Ordering::Less {
                return false;
            }
            match baseline {
                Some(base) => compare_versions(&r.version, base) != Ordering::Less,
                None => true,
            }
        })
        .collect();
    // Новые версии сверху: GitHub отдаёт релизы по дате создания, а не по
    // versionName — при переиздании/хотфиксе порядок в списке отката врал бы.
    out.sort_by(|a, b| compare_versions(&b.version, &a.version));
    out
}

/// Список релизов с ассетами платформы через GitHub Releases REST API.
/// `current_version` помечает релиз как текущий (is_current).
///
/// Десктопное поведение не меняется: отдаются ВСЕ релизы (включая более новые),
/// фильтрация кандидатов отката — забота вызывающего.
pub async fn fetch_release_history(
    repo: &str,
    current_version: &str,
) -> Result<Vec<ReleaseInfo>, String> {
    fetch_all_releases(repo, current_version).await
}

/// То же, но с нижней границей отката (Android baseline). Релизы ниже baseline
/// не попадают в историю: их установка поверх текущей версии невозможна.
/// `baseline = None` — фильтр только `version < current` (D4).
pub async fn fetch_release_history_with_baseline(
    repo: &str,
    current_version: &str,
    baseline: Option<&str>,
) -> Result<Vec<ReleaseInfo>, String> {
    let out = fetch_all_releases(repo, current_version).await?;
    let out = filter_rollback_candidates(out, current_version, baseline);
    log::info!("[about-updates] история релизов: {} шт.", out.len());
    Ok(out)
}

/// Сырой список релизов GitHub (без фильтра отката).
async fn fetch_all_releases(
    repo: &str,
    current_version: &str,
) -> Result<Vec<ReleaseInfo>, String> {
    let client = reqwest::Client::builder()
        .user_agent("plugin-about-updates")
        .build()
        .map_err(|e| {
            log::error!("[about-updates] HTTP-клиент: {}", e);
            format!("Ошибка создания HTTP-клиента: {}", e)
        })?;

    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=100");
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| {
            log::error!("[about-updates] запрос истории релизов не удался: {}", e);
            format!("Ошибка запроса GitHub: {}", e)
        })?;

    if !resp.status().is_success() {
        log::error!("[about-updates] GitHub API вернул HTTP {}", resp.status());
        return Err(format!("GitHub API error: {}", resp.status()));
    }

    let releases: serde_json::Value = resp.json().await.map_err(|e| {
        log::error!("[about-updates] ответ GitHub API не распознан: {}", e);
        format!("Некорректный ответ GitHub API: {}", e)
    })?;

    let mut out: Vec<ReleaseInfo> = Vec::new();
    let arr = releases.as_array().ok_or_else(|| {
        log::error!("[about-updates] ответ GitHub API не массив");
        "Некорректный ответ GitHub API".to_string()
    })?;

    for rel in arr {
        // Черновики не являются опубликованными релизами: их нельзя ставить.
        if rel.get("draft").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let tag = rel
            .get("tag_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let version = tag.trim_start_matches('v').to_string();
        if version.is_empty() {
            continue;
        }

        let pub_date = rel
            .get("published_at")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let notes = rel
            .get("body")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let Some(download_url) = setup_asset_url(rel) else {
            log::warn!(
                "[about-updates] у релиза {} нет ассета {}, пропускаем",
                version,
                platform_asset_label()
            );
            continue;
        };

        out.push(ReleaseInfo {
            version: version.clone(),
            pub_date,
            notes,
            download_url,
            is_current: compare_versions(&version, current_version) == Ordering::Equal,
        });
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Выбирается именно ассет `-setup.exe`, а не его подпись и не архив.
    #[test]
    fn setup_asset_prefers_setup_exe() {
        let rel = serde_json::json!({
            "tag_name": "v26.11.5",
            "assets": [
                {"name": "App_26.11.5_x64-setup.exe.sig",
                 "browser_download_url": "https://github.com/o/r/releases/download/v26.11.5/App_26.11.5_x64-setup.exe.sig"},
                {"name": "App_26.11.5_x64-setup.exe",
                 "browser_download_url": "https://github.com/o/r/releases/download/v26.11.5/App_26.11.5_x64-setup.exe"},
                {"name": "App_26.11.5.zip",
                 "browser_download_url": "https://github.com/o/r/releases/download/v26.11.5/App_26.11.5.zip"}
            ]
        });
        let url = setup_asset_url(&rel).expect("ассет найден");
        assert!(url.ends_with("App_26.11.5_x64-setup.exe"));
    }

    #[test]
    fn release_without_setup_asset_is_none() {
        let rel = serde_json::json!({
            "tag_name": "v1.0.0",
            "assets": [{"name": "readme.txt", "browser_download_url": "https://x/readme.txt"}]
        });
        assert!(setup_asset_url(&rel).is_none());
        let no_assets = serde_json::json!({"tag_name": "v1.0.0"});
        assert!(setup_asset_url(&no_assets).is_none());
    }

    /// Android-ветка предиката: обновление — APK, setup.exe не считается.
    /// Проверяется параметром, а не `cfg!`, поэтому зелено на любой ОС.
    #[test]
    fn android_asset_is_apk_not_setup_exe() {
        assert!(is_platform_asset_for("King.Orch_26.11.19_arm64.apk", true));
        assert!(is_platform_asset_for("King.Orch_26.11.19_arm64.APK", true));
        assert!(!is_platform_asset_for("App_26.11.19_x64-setup.exe", true));
        assert!(!is_platform_asset_for(
            "App_26.11.19_x64-setup.exe.sig",
            true
        ));

        // Десктопная ветка не изменилась.
        assert!(!is_platform_asset_for(
            "King.Orch_26.11.19_arm64.apk",
            false
        ));
        assert!(is_platform_asset_for("App_26.11.19_x64-setup.exe", false));
    }

    fn rel(version: &str) -> ReleaseInfo {
        ReleaseInfo {
            version: version.to_string(),
            pub_date: None,
            notes: None,
            download_url: format!("https://x/{}.apk", version),
            is_current: false,
        }
    }

    /// Android-история: только `baseline <= v < current`. Релизы ниже baseline
    /// собраны со старым versionCode и будут отклонены системой — их нельзя
    /// показывать как доступный откат.
    #[test]
    fn rollback_candidates_are_between_baseline_and_current() {
        let all = vec![
            rel("26.12.11"),
            rel("26.12.10"),
            rel("26.12.9"),
            rel("26.12.8"),
            rel("26.11.19"),
        ];
        let got = filter_rollback_candidates(all, "26.12.10", Some("26.12.9"));
        let versions: Vec<&str> = got.iter().map(|r| r.version.as_str()).collect();
        assert_eq!(versions, vec!["26.12.9"]);
    }

    /// Без baseline (десктоп) фильтр только отсекает текущий и более новые.
    #[test]
    fn desktop_filter_keeps_all_older_releases() {
        let all = vec![rel("26.12.11"), rel("26.12.10"), rel("26.12.9"), rel("26.11.19")];
        let got = filter_rollback_candidates(all, "26.12.10", None);
        let versions: Vec<&str> = got.iter().map(|r| r.version.as_str()).collect();
        assert_eq!(versions, vec!["26.12.9", "26.11.19"]);
    }

    /// Baseline равен текущей версии — откатываться некуда (честный пустой список).
    #[test]
    fn baseline_equal_current_yields_empty_history() {
        let all = vec![rel("26.12.9"), rel("26.12.8")];
        assert!(filter_rollback_candidates(all, "26.12.9", Some("26.12.9")).is_empty());
    }

    /// Порядок — по versionName по убыванию, а не по порядку GitHub (дата
    /// создания): переизданный старый релиз не должен всплывать наверх.
    /// `v`-префикс и prerelease сравниваются версией, а не строкой.
    #[test]
    fn candidates_are_sorted_by_version_desc() {
        let all = vec![
            rel("v26.12.9"),
            rel("26.12.11"),
            rel("26.12.10-beta.1"),
            rel("26.12.10"),
        ];
        let got = filter_rollback_candidates(all, "26.12.12", None);
        let versions: Vec<&str> = got.iter().map(|r| r.version.as_str()).collect();
        assert_eq!(
            versions,
            vec!["26.12.11", "26.12.10", "26.12.10-beta.1", "v26.12.9"]
        );
    }
}
