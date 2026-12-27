//! VPN-режим, allowlist приложений, автозапуск и батарея.
//!
//! Всё это существует только на Android (`VpnService`, `PackageManager`,
//! `SharedPreferences`). На desktop команды честно отвечают `supported: false`
//! с причиной — как и остальные платформенные команды фасада.

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct VpnState {
    pub supported: bool,
    pub platform: &'static str,
    pub vpn_active: bool,
    pub proxy_only_active: bool,
    pub active_channel: Option<String>,
    pub allowed_packages: Vec<String>,
    pub autostart: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VpnStartOutcome {
    pub supported: bool,
    pub vpn_active: bool,
    pub allowed_packages: Vec<String>,
    pub warnings: Vec<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VpnStopOutcome {
    pub supported: bool,
    pub vpn_active: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppInfo {
    pub package: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstalledApps {
    pub supported: bool,
    pub apps: Vec<AppInfo>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BatteryExemption {
    pub supported: bool,
    pub granted: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutostartOutcome {
    pub supported: bool,
    pub enabled: bool,
    pub reason: Option<String>,
}

#[cfg(target_os = "android")]
const PLATFORM: &str = "android";
#[cfg(not(target_os = "android"))]
const PLATFORM: &str = "desktop";

#[cfg(not(target_os = "android"))]
const DESKTOP_REASON: &str =
    "доступно только на Android: VpnService/PackageManager/SharedPreferences в desktop-сборке нет";

/// Ключи SharedPreferences("proxy_channels"), которые читает BootReceiver.
/// На desktop не используются (только Android), поэтому allow(dead_code).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const PREF_ALLOWED_PACKAGES: &str = "allowed_packages";
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const PREF_AUTOSTART: &str = "autostart";
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const PREF_ACTIVE_CHANNEL: &str = "active_channel";
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const PREF_ENGINE: &str = "engine";
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const PREF_ARGS: &str = "args";

/// `vpn_get_state`: состояние VPN, proxy-only сессии, allowlist и автозапуска.
pub fn vpn_get_state() -> VpnState {
    #[cfg(target_os = "android")]
    {
        let mut reasons: Vec<String> = Vec::new();
        let vpn_active = match crate::android::is_vpn_active() {
            Ok(v) => v,
            Err(e) => {
                log::warn!("vpn_get_state: ProxyVpnService.active недоступен: {e}");
                reasons.push(format!("не удалось прочитать состояние VPN: {e}"));
                false
            }
        };
        let proxy_only_active = match crate::android::is_proxy_only_active() {
            Ok(v) => v,
            Err(e) => {
                log::warn!("vpn_get_state: isProxyOnlyActive недоступен: {e}");
                reasons.push(format!("не удалось прочитать proxy-only сессию: {e}"));
                false
            }
        };
        let active_channel = match crate::android::active_session_json() {
            Ok(Some(json)) => serde_json::from_str::<serde_json::Value>(&json)
                .ok()
                .and_then(|v| {
                    v.get("active_channel")
                        .and_then(|c| c.as_str())
                        .map(str::to_string)
                }),
            Ok(None) => None,
            Err(e) => {
                log::warn!("vpn_get_state: activeSessionJson недоступен: {e}");
                reasons.push(format!("не удалось прочитать активную сессию: {e}"));
                None
            }
        };
        let allowed_packages = match crate::android::prefs_get_string(PREF_ALLOWED_PACKAGES) {
            Ok(Some(csv)) => csv
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            Ok(None) => Vec::new(),
            Err(e) => {
                log::warn!("vpn_get_state: prefs {PREF_ALLOWED_PACKAGES}: {e}");
                reasons.push(format!("не удалось прочитать allowlist: {e}"));
                Vec::new()
            }
        };
        let autostart = match crate::android::prefs_get_bool(PREF_AUTOSTART) {
            Ok(Some(v)) => v,
            Ok(None) => false,
            Err(e) => {
                log::warn!("vpn_get_state: prefs {PREF_AUTOSTART}: {e}");
                reasons.push(format!("не удалось прочитать автозапуск: {e}"));
                false
            }
        };
        VpnState {
            supported: true,
            platform: PLATFORM,
            vpn_active,
            proxy_only_active,
            active_channel,
            allowed_packages,
            autostart,
            reason: if reasons.is_empty() {
                None
            } else {
                Some(reasons.join("; "))
            },
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        VpnState {
            supported: false,
            platform: PLATFORM,
            vpn_active: false,
            proxy_only_active: false,
            active_channel: None,
            allowed_packages: Vec::new(),
            autostart: false,
            reason: Some(String::from(DESKTOP_REASON)),
        }
    }
}

/// `vpn_start(allowed_packages)`: поднять VPN только для выбранных приложений.
pub fn vpn_start(allowed_packages: Vec<String>) -> Result<VpnStartOutcome, String> {
    #[cfg(target_os = "android")]
    {
        let mut clean: Vec<String> = Vec::new();
        for pkg in allowed_packages {
            let pkg = pkg.trim().to_string();
            if pkg.is_empty() || clean.contains(&pkg) {
                continue;
            }
            if pkg.chars().any(|c| c.is_control() || c.is_whitespace()) {
                return Err(format!(
                    "некорректное имя пакета «{pkg}»: пробелы и управляющие символы недопустимы"
                ));
            }
            clean.push(pkg);
        }
        if clean.is_empty() {
            return Err(String::from(
                "allowlist пуст: VPN работает fail-closed — выбери хотя бы одно приложение",
            ));
        }
        crate::android::start_vpn(&clean)?;
        let vpn_active = crate::android::is_vpn_active().unwrap_or(false);
        log::info!(
            "vpn_start: запрошен VPN для {} приложений, активен: {}",
            clean.len(),
            vpn_active
        );
        Ok(VpnStartOutcome {
            supported: true,
            vpn_active,
            allowed_packages: clean,
            warnings: vec![String::from(
                "VPN пропускает только выбранные приложения; остальной трафик идёт мимо VPN",
            )],
            reason: None,
        })
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = allowed_packages;
        Ok(VpnStartOutcome {
            supported: false,
            vpn_active: false,
            allowed_packages: Vec::new(),
            warnings: Vec::new(),
            reason: Some(String::from(DESKTOP_REASON)),
        })
    }
}

/// `vpn_stop`: остановить VPN-сервис.
pub fn vpn_stop() -> Result<VpnStopOutcome, String> {
    #[cfg(target_os = "android")]
    {
        crate::android::stop_vpn()?;
        let vpn_active = crate::android::is_vpn_active().unwrap_or(false);
        log::info!("vpn_stop: запрошена остановка VPN, активен: {}", vpn_active);
        Ok(VpnStopOutcome {
            supported: true,
            vpn_active,
            reason: None,
        })
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(VpnStopOutcome {
            supported: false,
            vpn_active: false,
            reason: Some(String::from(DESKTOP_REASON)),
        })
    }
}

/// `installed_apps_list`: приложения, доступные для allowlist VPN.
pub fn installed_apps_list() -> InstalledApps {
    #[cfg(target_os = "android")]
    {
        match crate::android::installed_apps_json() {
            Ok(Some(json)) => match parse_apps(&json) {
                Ok(apps) => InstalledApps {
                    supported: true,
                    apps,
                    reason: None,
                },
                Err(e) => {
                    log::warn!("installed_apps_list: разбор JSON не удался: {e}");
                    InstalledApps {
                        supported: false,
                        apps: Vec::new(),
                        reason: Some(format!("Kotlin вернул нечитаемый список приложений: {e}")),
                    }
                }
            },
            Ok(None) => InstalledApps {
                supported: false,
                apps: Vec::new(),
                reason: Some(String::from(
                    "в APK нет метода ChannelsController.installedAppsJson(Context) — список \
                     приложений должен отдавать Kotlin-хелпер через PackageManager",
                )),
            },
            Err(e) => {
                log::warn!("installed_apps_list: JNI-вызов не удался: {e}");
                InstalledApps {
                    supported: false,
                    apps: Vec::new(),
                    reason: Some(format!("не удалось получить список приложений: {e}")),
                }
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        InstalledApps {
            supported: false,
            apps: Vec::new(),
            reason: Some(String::from(DESKTOP_REASON)),
        }
    }
}

/// Разбор ответа Kotlin: массив объектов `{package, label}` (или строк-пакетов).
#[cfg(any(target_os = "android", test))]
fn parse_apps(json: &str) -> Result<Vec<AppInfo>, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("невалидный JSON: {e}"))?;
    let arr = value
        .as_array()
        .ok_or_else(|| String::from("ожидался JSON-массив приложений"))?;
    let mut apps = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(pkg) = item.as_str() {
            apps.push(AppInfo {
                package: pkg.to_string(),
                label: pkg.to_string(),
            });
            continue;
        }
        let package = item
            .get("package")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if package.is_empty() {
            continue;
        }
        let label = item
            .get("label")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&package)
            .to_string();
        apps.push(AppInfo { package, label });
    }
    apps.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));
    Ok(apps)
}

/// `request_battery_exemption`: запросить игнорирование оптимизации батареи.
pub fn request_battery_exemption() -> BatteryExemption {
    #[cfg(target_os = "android")]
    {
        match crate::android::request_battery_exemption() {
            Ok(Some(granted)) => BatteryExemption {
                supported: true,
                granted,
                reason: None,
            },
            Ok(None) => BatteryExemption {
                supported: false,
                granted: false,
                reason: Some(String::from(
                    "в APK нет метода ChannelsController.requestBatteryExemption(Context) — \
                     запрос должен делать Kotlin-хелпер (ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS)",
                )),
            },
            Err(e) => {
                log::warn!("request_battery_exemption: JNI-вызов не удался: {e}");
                BatteryExemption {
                    supported: false,
                    granted: false,
                    reason: Some(format!("не удалось запросить исключение батареи: {e}")),
                }
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        BatteryExemption {
            supported: false,
            granted: false,
            reason: Some(String::from(DESKTOP_REASON)),
        }
    }
}

/// `mobile_autostart_set(enabled)`: флаг автозапуска после перезагрузки.
/// Пишется в те же SharedPreferences("proxy_channels"), которые читает BootReceiver.
pub fn mobile_autostart_set(enabled: bool) -> Result<AutostartOutcome, String> {
    #[cfg(target_os = "android")]
    {
        crate::android::prefs_put_bool(PREF_AUTOSTART, enabled)?;
        log::info!("mobile_autostart_set: автозапуск {}", enabled);
        Ok(AutostartOutcome {
            supported: true,
            enabled,
            reason: None,
        })
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = enabled;
        Ok(AutostartOutcome {
            supported: false,
            enabled: false,
            reason: Some(String::from(DESKTOP_REASON)),
        })
    }
}

/// Записать в SharedPreferences активный канал/движок/аргументы — их читает
/// BootReceiver при автозапуске после перезагрузки.
#[cfg(target_os = "android")]
pub fn remember_active_channel(
    channel_id: &str,
    engine: &str,
    args: Option<&str>,
) -> Result<(), String> {
    crate::android::prefs_put_string(PREF_ACTIVE_CHANNEL, channel_id)?;
    crate::android::prefs_put_string(PREF_ENGINE, engine)?;
    crate::android::prefs_put_string(PREF_ARGS, args.unwrap_or(""))?;
    Ok(())
}

/// Сбросить активный канал в SharedPreferences (канал выключен/удалён —
/// автозапуск после перезагрузки не должен поднимать его).
#[cfg(target_os = "android")]
pub fn forget_active_channel() -> Result<(), String> {
    crate::android::prefs_put_string(PREF_ACTIVE_CHANNEL, "")?;
    crate::android::prefs_put_string(PREF_ENGINE, "")?;
    crate::android::prefs_put_string(PREF_ARGS, "")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_apps_accepts_objects_and_strings() {
        let apps = parse_apps(
            r#"[{"package":"com.b.app","label":"Браузер"},{"package":"com.a.app","label":""},"com.c.app"]"#,
        )
        .expect("разбор");
        assert_eq!(apps.len(), 3);
        assert_eq!(apps[0].package, "com.a.app");
        assert_eq!(apps[0].label, "com.a.app");
        assert_eq!(apps[1].package, "com.c.app");
        assert_eq!(apps[2].label, "Браузер");
    }

    #[test]
    fn parse_apps_rejects_non_array() {
        assert!(parse_apps("{}").is_err());
        assert!(parse_apps("не json").is_err());
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn desktop_commands_are_honest_unsupported() {
        let state = vpn_get_state();
        assert!(!state.supported);
        assert_eq!(state.platform, "desktop");
        assert!(state.reason.is_some());

        let start = vpn_start(vec![String::from("com.example")]).expect("desktop не падает");
        assert!(!start.supported);
        assert!(start.reason.is_some());

        let stop = vpn_stop().expect("desktop не падает");
        assert!(!stop.supported);

        let apps = installed_apps_list();
        assert!(!apps.supported);
        assert!(apps.apps.is_empty());

        let battery = request_battery_exemption();
        assert!(!battery.supported);

        let autostart = mobile_autostart_set(true).expect("desktop не падает");
        assert!(!autostart.supported);
    }
}
