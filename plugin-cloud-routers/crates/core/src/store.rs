//! Хранение конфигурации шлюза и идентичности процесса.
//!
//! ## Раскладка в каталоге данных
//!
//! ```text
//! <data_dir>/
//!   gateway.json          конфигурация (провайдеры, ключи, модели, релей)
//!   presets_cache.json    кэш каталога провайдеров (см. [`crate::presets`])
//!   oauth_sessions.json   OAuth-сессии (токены; см. [`crate::protocol`])
//!   server.json           pid/порт/версия живого процесса
//!   gateway.log           stdout+stderr шлюза
//! ```
//!
//! Все записи — через `json-store::write_atomic` (tmp → fsync → rename),
//! как требует `PLUGIN_STANDARD §2`: читатель никогда не увидит обрезанный JSON.
//! Собственный lock-файл здесь не нужен — файл принадлежит одному процессу
//! (шлюзу), читателей из хоста много, но они только читают.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::GatewayConfig;

/// Атомарная запись JSON (tmp + rename) — реэкспорт инфраструктурного крейта:
/// шлюз пишет свои файлы состояния тем же механизмом, что `gateway.json`
/// (free_usage.rs 27.10.26), и НЕ должен зависеть от `json-store` напрямую
/// минуя домен-слой.
pub use json_store::write_atomic;

/// Каталог данных роутера `gateway` внутри app-data хоста.
///
/// Хост передаёт свой `app_data_dir` (через `plugins.cloud-routers.data_dir_name`
/// либо значение по умолчанию), плагин добавляет подпапку роутера. Так каталоги
/// разных хостов, подключивших один и тот же плагин, не сшибаются.
pub fn resolve_data_dir(app_data_dir: &Path, dir_name: &str) -> PathBuf {
    app_data_dir.join("cloud_routers").join(dir_name)
}

/// Путь к файлу конфигурации.
pub fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join("gateway.json")
}

/// Путь к полному логу шлюза (`<data_dir>/gateway.log`).
///
/// SSOT: плагин (хост) открывает этот файл как stdout/stderr процесса шлюза
/// (`src/router/gateway_process.rs::log_stdio`), шлюз отдаёт его путь дашборду
/// (`admin.rs::status`). Одно место, чтобы путь не разъехался при правках.
pub fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("gateway.log")
}

/// Путь к кэшу каталога провайдеров.
pub fn presets_cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join("presets_cache.json")
}

/// Путь к OAuth-сессиям (`session_id → OAuthSession`, см. [`crate::protocol`]).
///
/// Отдельный файл, а не поле `gateway.json`: конфиг целиком отдаётся в
/// дашборд (с масками), а токены не должны покидать процесс шлюза.
pub fn oauth_sessions_path(data_dir: &Path) -> PathBuf {
    data_dir.join("oauth_sessions.json")
}

/// Прочитать OAuth-сессии. Отсутствие файла — пустая карта, битый файл —
/// пустая карта с `warn!` (тот же договор, что у конфига: не ронять шлюз).
pub fn load_oauth_sessions(
    data_dir: &Path,
) -> std::collections::BTreeMap<String, crate::protocol::OAuthSession> {
    let path = oauth_sessions_path(data_dir);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return std::collections::BTreeMap::new();
    };
    match serde_json::from_str(&raw) {
        Ok(map) => map,
        Err(e) => {
            log::warn!(
                "cloud-routers: {} не разобран ({}), сессии считаются отсутствующими",
                path.display(),
                e
            );
            std::collections::BTreeMap::new()
        }
    }
}

/// Сохранить OAuth-сессии атомарно.
pub fn save_oauth_sessions(
    data_dir: &Path,
    sessions: &std::collections::BTreeMap<String, crate::protocol::OAuthSession>,
) -> Result<(), String> {
    let json = serde_json::to_string_pretty(sessions).map_err(|e| e.to_string())?;
    json_store::write_atomic(&oauth_sessions_path(data_dir), &json).map_err(|e| {
        format!(
            "Не удалось записать {}: {}",
            oauth_sessions_path(data_dir).display(),
            e
        )
    })
}

/// Прочитать конфигурацию.
///
/// Битый/отсутствующий файл **не является ошибкой**: возвращается конфиг по
/// умолчанию, в лог пишется предупреждение. Смысл: недовольный пользователь
/// должен увидеть пустой список провайдеров и добавить их заново, а не
/// получить падение шлюза на старте из-за одного лишнего пробела в JSON.
pub fn load(data_dir: &Path) -> GatewayConfig {
    load_migrated(data_dir).0
}

/// Прочитать конфигурацию и сообщить, применились ли миграции формата.
///
/// `true` во втором элементе — файл на диске в старом формате, миграции
/// применены только в памяти. **Владелец файла (шлюз) обязан записать
/// результат** через [`save`]: иначе следующая загрузка выполнит миграции
/// заново, и выданные `uid` ключей будут другими. Живой случай 20.12.2026:
/// `migrate_key_identities` выдавал новый uid на каждой загрузке (десятки раз
/// за сессию) — идентичность ключей не была стабильной, потому что миграцию
/// никто не персистил. Читатели (хост) зовут [`load`] и файл не пишут.
pub fn load_migrated(data_dir: &Path) -> (GatewayConfig, bool) {
    let path = config_path(data_dir);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return (GatewayConfig::default(), false);
    };
    match serde_json::from_str::<GatewayConfig>(&raw) {
        Ok(mut cfg) => {
            let mut changed = cfg.extra.contains_key("presets_sync_url");
            migrate_legacy_presets_sync_url(&mut cfg, &path);
            // 23.10.2026: vercel_relay_url/vercel_relay_token → слоты релея
            // (`relays` + `active_relay`). В памяти, идемпотентно: файл
            // переписывает владелец при старте (`load_migrated` → `save`).
            if cfg.migrate_relay_slots() {
                changed = true;
                log::info!(
                    "cloud-routers: {}: релей перенесён из vercel_relay_* в слоты (relays)",
                    path.display()
                );
            }
            // 27.10.2026: булев use_relay каждого провайдера → relay_id (слот).
            // В памяти, идемпотентно: файл переписывает владелец при старте.
            if cfg.migrate_provider_relay_ids() {
                changed = true;
                log::info!(
                    "cloud-routers: {}: булев use_relay перенесён в relay_id провайдеров",
                    path.display()
                );
            }
            // 11.11.2026 (v5): blocklist `hidden_models` → allowlist
            // `visible_models`. В памяти, идемпотентно; отложенный случай
            // (каталог пуст, hidden жив) дозасеивается в refresh_models.
            for p in &mut cfg.providers {
                if p.migrate_hidden_to_visible() {
                    changed = true;
                    log::info!(
                        "cloud-routers: {}: hidden_models провайдера «{}» перенесён в visible_models",
                        path.display(),
                        p.id
                    );
                }
            }
            // 12.11.2026: идентичность ключей. Ключам без `uid` выдаётся uid,
            // дубли `id` внутри провайдера переименовываются (`k4` + `k4` →
            // `k4` + `k5`). Без этого старый конфиг продолжал бы сливать ключи
            // при удалении/включении. В памяти, идемпотентно: файл переписывает
            // владелец при старте — иначе uid менялся бы на каждой загрузке.
            if cfg.migrate_key_identities() {
                changed = true;
                log::info!(
                    "cloud-routers: {}: идентичность ключей мигрирована (uid выдан, дубли id переименованы)",
                    path.display()
                );
            }
            (cfg, changed)
        }
        Err(e) => {
            log::warn!(
                "cloud-routers: {} не разобран ({}), используется конфиг по умолчанию",
                path.display(),
                e
            );
            (GatewayConfig::default(), false)
        }
    }
}

/// Миграция `presets_sync_url` (строка) → `presets_sources` (список).
///
/// Старое поле после замены попадает в `extra` (flatten) — здесь оно
/// разбирается один раз при загрузке:
///
/// - пустое → молча удаляется (поле заменено, значения не было);
/// - равно мёртвому [`crate::presets::LEGACY_SYNC_URL`] (404 с 2026-10) →
///   удаляется, используются источники по умолчанию;
/// - чужое (пользовательское) → становится первым элементом `presets_sources`,
///   если список пуст; если список уже задан — старое игнорируется с `warn!`
///   (два хозяина у одного смысла недопустимы).
fn migrate_legacy_presets_sync_url(cfg: &mut GatewayConfig, path: &Path) {
    let Some(legacy) = cfg.extra.remove("presets_sync_url") else {
        return;
    };
    let url = legacy
        .as_str()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if url.is_empty() {
        log::info!(
            "cloud-routers: {}: пустой presets_sync_url удалён (поле заменено presets_sources)",
            path.display()
        );
        return;
    }
    if url == crate::presets::LEGACY_SYNC_URL {
        log::info!(
            "cloud-routers: {}: мёртвый presets_sync_url удалён, используются источники по умолчанию",
            path.display()
        );
        return;
    }
    if cfg.presets_sources.is_empty() {
        log::info!(
            "cloud-routers: {}: presets_sync_url перенесён в presets_sources первым элементом",
            path.display()
        );
        cfg.presets_sources.push(url);
    } else {
        log::warn!(
            "cloud-routers: {}: presets_sync_url «{}» проигнорирован — задан presets_sources",
            path.display(),
            url
        );
    }
}

/// Сохранить конфигурацию атомарно.
pub fn save(data_dir: &Path, cfg: &GatewayConfig) -> Result<(), String> {
    let problems = cfg.validate();
    if !problems.is_empty() {
        return Err(format!(
            "Конфигурация не прошла проверку: {}",
            problems.join("; ")
        ));
    }
    let json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    json_store::write_atomic(&config_path(data_dir), &json).map_err(|e| {
        format!(
            "Не удалось записать {}: {}",
            config_path(data_dir).display(),
            e
        )
    })
}

/// Запись о живом процессе шлюза (`server.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerRecord {
    /// PID процесса шлюза.
    pub pid: u32,
    /// Порт, который он слушает.
    pub port: u16,
    /// Версия бинаря шлюза (для честного предупреждения «работает старая версия»).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Каталог данных, из которого запущен (диагностика при рассинхроне).
    #[serde(default)]
    pub data_dir: String,
    /// Unix-время старта.
    #[serde(default)]
    pub started_at_unix: u64,
}

pub fn server_record_path(data_dir: &Path) -> PathBuf {
    data_dir.join("server.json")
}

/// Прочитать запись о процессе. Отсутствие/битое значение — `None`, не ошибка.
pub fn read_server_record(data_dir: &Path) -> Option<ServerRecord> {
    let raw = std::fs::read_to_string(server_record_path(data_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Записать запись о процессе.
pub fn write_server_record(data_dir: &Path, pid: u32, port: u16, version: Option<String>) {
    let record = ServerRecord {
        pid,
        port,
        version,
        data_dir: data_dir.to_string_lossy().to_string(),
        started_at_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default(),
    };
    match serde_json::to_string_pretty(&record) {
        Ok(json) => {
            if let Err(e) = json_store::write_atomic(&server_record_path(data_dir), &json) {
                log::warn!("cloud-routers: не удалось записать server.json: {}", e);
            }
        }
        Err(e) => log::warn!("cloud-routers: server.json не сериализуется: {}", e),
    }
}

/// Удалить запись о процессе (шлюз остановлен).
pub fn clear_server_record(data_dir: &Path) {
    let p = server_record_path(data_dir);
    if p.exists() {
        if let Err(e) = std::fs::remove_file(&p) {
            log::warn!("cloud-routers: не удалось удалить server.json: {}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AccountKey, ComboConfig, ComboMember, DiscoveredModel, ProviderConfig};

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cr_core_store_{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("create tmp");
        d
    }

    fn sample() -> GatewayConfig {
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            is_enabled: true,
            use_relay: false,
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk_test".into(),
                is_active: true,
                name: None,
            }],
            models: vec![DiscoveredModel {
                id: "llama-3.3-70b-versatile".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        cfg
    }

    #[test]
    fn resolve_data_dir_nests_under_cloud_routers() {
        let p = resolve_data_dir(Path::new("/appdata/com.example.app"), "gateway");
        assert!(p.ends_with("cloud_routers/gateway"), "{}", p.display());
    }

    /// SSOT пути лога: шлюз (stdout/stderr) и дашборд («Файл: …») обязаны
    /// ссылаться на один и тот же `gateway.log`, иначе пользователь искал бы
    /// лог там, где его нет.
    #[test]
    fn log_path_is_gateway_log_in_data_dir() {
        let p = log_path(Path::new("/data/gw"));
        assert_eq!(p, PathBuf::from("/data/gw/gateway.log"));
    }

    #[test]
    fn load_returns_default_when_file_absent() {
        let d = tmp_dir("absent");
        let cfg = load(&d);
        assert_eq!(cfg.port, crate::config::DEFAULT_PORT);
        assert!(cfg.providers.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn load_returns_default_and_survives_corrupt_file() {
        let d = tmp_dir("corrupt");
        std::fs::write(config_path(&d), "{ this is not json").expect("write");
        let cfg = load(&d);
        assert_eq!(cfg.port, crate::config::DEFAULT_PORT);
        // Файл НЕ перетирается: пользователь может починить его руками.
        assert!(config_path(&d).exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn load_migrated_reports_migration_and_owner_persists_key_identity() {
        let d = tmp_dir("migrated_uid");
        let mut cfg = sample();
        cfg.providers[0].keys[0].uid = String::new();
        // Старый конфиг: `save` такой не пропустит (uid обязателен), поэтому
        // пишем файл напрямую — ровно так выглядит gateway.json до 12.11.2026.
        std::fs::write(
            config_path(&d),
            serde_json::to_string_pretty(&cfg).expect("json"),
        )
        .expect("write");

        // Читатель без записи: каждая загрузка выдаёт НОВЫЙ uid — дефект
        // 20.12.2026 (десятки миграций за сессию, идентичность нестабильна).
        let (first, changed) = load_migrated(&d);
        assert!(changed, "миграция обязана быть видна владельцу файла");
        let uid = first.providers[0].keys[0].uid.clone();
        assert!(!uid.is_empty());
        let (second, changed_again) = load_migrated(&d);
        assert!(changed_again);
        assert_ne!(
            second.providers[0].keys[0].uid, uid,
            "без записи uid нестабилен — именно это чинит владелец"
        );

        // Владелец записал миграцию — дальше загрузка стабильна и без миграций.
        save(&d, &first).expect("save migrated");
        let (stable, changed_stable) = load_migrated(&d);
        assert!(!changed_stable, "после записи миграций быть не должно");
        assert_eq!(stable.providers[0].keys[0].uid, uid);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn save_then_load_roundtrip() {        let d = tmp_dir("roundtrip");
        let cfg = sample();
        save(&d, &cfg).expect("save");
        let back = load(&d);
        assert_eq!(back.port, cfg.port);
        assert_eq!(back.providers.len(), 1);
        assert_eq!(back.providers[0].id, "groq");
        assert_eq!(back.providers[0].keys[0].key, "gsk_test");
        assert_eq!(back.providers[0].models[0].id, "llama-3.3-70b-versatile");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn save_rejects_invalid_config_and_does_not_write() {
        let d = tmp_dir("invalid");
        let mut cfg = sample();
        cfg.providers[0].id = "bad/id".into();
        let err = save(&d, &cfg).expect_err("must reject");
        assert!(err.contains("разделитель"), "{err}");
        assert!(
            !config_path(&d).exists(),
            "невалидный конфиг не должен попасть на диск"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn save_keeps_combo_whose_member_model_vanished() {
        // Регрессия 13.12.2026: «Обновить модели» получал 500 из-за связки,
        // ссылающейся на исчезнувшую модель, — свежий список не доходил до диска.
        let d = tmp_dir("vanished");
        let mut cfg = sample();
        cfg.combos.push(ComboConfig {
            name: "chain".into(),
            members: vec![ComboMember {
                provider_id: "groq".into(),
                model_id: "gone-model".into(),
                key_ids: None,
            }],
            retry: None,
        });
        save(&d, &cfg).expect("повисший участник не мешает сохранить");
        let back = load(&d);
        assert_eq!(back.combos.len(), 1, "{:?}", back.combos);
        assert_eq!(back.combos[0].name, "chain");
        assert_eq!(
            back.combos[0].members[0].model_id, "gone-model",
            "участника не удаляем: связка сохранена как была"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn save_leaves_no_tmp_files_behind() {
        let d = tmp_dir("notmp");
        save(&d, &sample()).expect("save");
        let leftovers: Vec<String> = std::fs::read_dir(&d)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "остались tmp-файлы: {:?}", leftovers);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn server_record_roundtrip_includes_version() {
        let d = tmp_dir("server");
        assert!(read_server_record(&d).is_none());
        write_server_record(&d, 4242, 20131, Some("0.1.0".into()));
        let rec = read_server_record(&d).expect("record");
        assert_eq!(rec.pid, 4242);
        assert_eq!(rec.port, 20131);
        assert_eq!(rec.version.as_deref(), Some("0.1.0"));
        assert!(!rec.data_dir.is_empty());
        assert!(rec.started_at_unix > 0);
        clear_server_record(&d);
        assert!(read_server_record(&d).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn server_record_tolerates_old_shape_without_version() {
        // Запись, написанная прошлой версией шлюза, не должна ломать чтение.
        let d = tmp_dir("old");
        std::fs::write(server_record_path(&d), r#"{"pid":7,"port":20131}"#).expect("write");
        let rec = read_server_record(&d).expect("record");
        assert_eq!(rec.pid, 7);
        assert_eq!(rec.version, None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn clear_server_record_is_idempotent() {
        let d = tmp_dir("clear");
        clear_server_record(&d); // файла нет — не паника
        clear_server_record(&d);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn write_raw(d: &std::path::Path, raw: &str) {
        std::fs::write(config_path(d), raw).expect("write");
    }

    #[test]
    fn migration_moves_custom_legacy_url_first() {
        let d = tmp_dir("mig1");
        write_raw(
            &d,
            r#"{"port":20131,"providers":[],"presets_sync_url":"https://example.com/mine.json"}"#,
        );
        let cfg = load(&d);
        assert_eq!(
            cfg.presets_sources,
            vec!["https://example.com/mine.json".to_string()]
        );
        assert!(
            !cfg.extra.contains_key("presets_sync_url"),
            "legacy-поле обязано исчезнуть"
        );
        // Повторная загрузка идемпотентна: поле уже в списке, миграции нечего делать.
        let cfg2 = load(&d);
        assert_eq!(cfg2.presets_sources, cfg.presets_sources);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn migration_drops_dead_legacy_url() {
        let d = tmp_dir("mig2");
        write_raw(
            &d,
            &format!(
                "{{\"port\":20131,\"providers\":[],\"presets_sync_url\":\"{}\"}}",
                crate::presets::LEGACY_SYNC_URL
            ),
        );
        let cfg = load(&d);
        assert!(
            cfg.presets_sources.is_empty(),
            "мёртвый URL не должен попасть в список"
        );
        assert_eq!(
            cfg.effective_presets_sources()[0],
            crate::presets::sources::MODELS_DEV_API,
            "пустой список = дефолтные источники"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn migration_prefers_explicit_sources_list() {
        let d = tmp_dir("mig3");
        write_raw(
            &d,
            r#"{"port":20131,"providers":[],"presets_sources":["https://example.com/a.json"],"presets_sync_url":"https://example.com/old.json"}"#,
        );
        let cfg = load(&d);
        assert_eq!(
            cfg.presets_sources,
            vec!["https://example.com/a.json".to_string()]
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn effective_sources_default_when_empty() {
        let cfg = GatewayConfig::default();
        let eff = cfg.effective_presets_sources();
        assert_eq!(eff.len(), crate::presets::sources::DEFAULT_SOURCES.len());
        assert_eq!(eff[0], crate::presets::sources::MODELS_DEV_API);
    }

    #[test]
    fn load_migrates_legacy_relay_fields_into_slots() {
        // 23.10.2026: старый конфиг с vercel_relay_* при загрузке получает
        // слот «vercel» — и перестраивается каждый раз одинаково (миграция
        // идемпотентна, write на диск произойдёт при очередном сохранении).
        let d = tmp_dir("relmig");
        write_raw(
            &d,
            r#"{"port":20131,"providers":[],"vercel_relay_url":"https://my-relay.vercel.app","vercel_relay_token":"tok"}"#,
        );
        let cfg = load(&d);
        assert_eq!(cfg.relays.len(), 1, "{:?}", cfg.relays);
        let slot = &cfg.relays[0];
        assert_eq!(slot.id, "vercel");
        assert_eq!(slot.kind, crate::config::RELAY_KIND_VERCEL);
        assert_eq!(slot.url.as_deref(), Some("https://my-relay.vercel.app"));
        assert_eq!(slot.relay_secret.as_deref(), Some("tok"));
        assert_eq!(cfg.active_relay.as_deref(), Some("vercel"));
        // Идемпотентность повторной загрузки того же файла.
        let cfg2 = load(&d);
        assert_eq!(cfg2.relays, cfg.relays);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn load_migrates_use_relay_flag_into_provider_relay_id() {
        // 27.10.2026: старый конфиг с булевым use_relay при загрузке привязывает
        // провайдера к активному слоту и снимает флаг — релей назначается
        // на провайдера, а не глобально.
        let d = tmp_dir("relflag");
        write_raw(
            &d,
            r#"{"port":20131,"providers":[{"id":"groq","name":"Groq","base_url":"https://a.dev","use_relay":true}],"relays":[{"id":"vercel","kind":"vercel","url":"https://r.vercel.app","relay_secret":"tok"}],"active_relay":"vercel"}"#,
        );
        let cfg = load(&d);
        assert_eq!(
            cfg.providers[0].relay_id.as_deref(),
            Some("vercel"),
            "{:?}",
            cfg.providers[0]
        );
        assert!(!cfg.providers[0].use_relay, "флаг снят миграцией");
        // Идемпотентность повторной загрузки того же файла.
        let cfg2 = load(&d);
        assert_eq!(cfg2.providers[0].relay_id, cfg.providers[0].relay_id);
        assert!(!cfg2.providers[0].use_relay);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn sample_session() -> crate::protocol::OAuthSession {
        crate::protocol::OAuthSession {
            provider_id: "kiro".into(),
            access_token: "tok".into(),
            ..Default::default()
        }
    }

    #[test]
    fn oauth_sessions_roundtrip() {
        let d = tmp_dir("oauth1");
        std::fs::create_dir_all(&d).expect("mkdir");
        let mut map = std::collections::BTreeMap::new();
        map.insert("s1".to_string(), sample_session());
        save_oauth_sessions(&d, &map).expect("save");
        let back = load_oauth_sessions(&d);
        assert_eq!(back.get("s1").map(|s| s.access_token.as_str()), Some("tok"));
        assert!(oauth_sessions_path(&d).exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn oauth_sessions_missing_file_is_empty_not_error() {
        let d = tmp_dir("oauth2");
        std::fs::create_dir_all(&d).expect("mkdir");
        assert!(load_oauth_sessions(&d).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn oauth_sessions_corrupt_file_is_empty_and_kept() {
        let d = tmp_dir("oauth3");
        std::fs::create_dir_all(&d).expect("mkdir");
        std::fs::write(oauth_sessions_path(&d), "{oops").expect("write");
        assert!(
            load_oauth_sessions(&d).is_empty(),
            "битый файл — не падение"
        );
        assert!(oauth_sessions_path(&d).exists(), "битый файл не перетираем");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// (в) Старый `gateway.json` с двумя ключами `k4` и без `uid` при загрузке
    /// мигрирует: дубль переименовывается в `k5`, обоим выдаётся uid, и
    /// результат сохраняется на диск без потери идентичности.
    #[test]
    fn legacy_duplicate_key_ids_migrate_on_load_and_persist() {
        let d = tmp_dir("legacydup");
        std::fs::create_dir_all(&d).expect("mkdir");
        let raw = r#"{
            "providers": [{
                "id": "sandbase",
                "name": "Sandbase",
                "base_url": "https://api.sandbase.dev/v1",
                "keys": [
                    {"id": "k4", "key": "sk-mihael", "is_active": true},
                    {"id": "k4", "key": "sk-smart", "is_active": true}
                ]
            }]
        }"#;
        std::fs::write(config_path(&d), raw).expect("write legacy");

        let cfg = load(&d);
        let keys = &cfg.providers[0].keys;
        assert_eq!(keys.len(), 2, "оба ключа на месте");
        assert_eq!(keys[0].id, "k4", "первый сохраняет id");
        assert_eq!(keys[1].id, "k5", "дубль переименован детерминированно");
        assert!(!keys[0].uid.is_empty(), "uid выдан первому");
        assert!(!keys[1].uid.is_empty(), "uid выдан второму");
        assert_ne!(keys[0].uid, keys[1].uid, "uid уникальны");
        assert!(
            cfg.validate().is_empty(),
            "после миграции конфиг валиден: {:?}",
            cfg.validate()
        );

        // Сохранение обязано пройти (validate) и зафиксировать uid на диске.
        save(&d, &cfg).expect("save migrated");
        let reloaded = load(&d);
        let rk = &reloaded.providers[0].keys;
        assert_eq!(rk[0].uid, keys[0].uid, "uid первого пережил save/load");
        assert_eq!(rk[1].uid, keys[1].uid, "uid второго пережил save/load");
        assert_eq!(rk[1].id, "k5", "переименование сохранилось");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// (д) uid переживает сохранение и загрузку без изменений.
    #[test]
    fn uid_survives_save_and_load() {
        let d = tmp_dir("uidsurvive");
        std::fs::create_dir_all(&d).expect("mkdir");
        let cfg = sample();
        let uid = cfg.providers[0].keys[0].uid.clone();
        save(&d, &cfg).expect("save");
        let back = load(&d);
        assert_eq!(back.providers[0].keys[0].uid, uid, "uid не меняется");
        let _ = std::fs::remove_dir_all(&d);
    }
}
