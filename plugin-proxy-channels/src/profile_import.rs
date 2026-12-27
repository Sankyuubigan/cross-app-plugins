//! Тикет 4b (3/3): Android-приёмник переноса настроек Windows→Android.
//!
//! На Android у приложения зарегистрирован только плагин `plugin-proxy-channels`
//! (команд приложения нет), поэтому импорт бандла `kopt.bundle.v1` живёт в фасаде.
//! Семантика слияния повторяет `merge_bundle`/`open_bundle` из dpi_gui
//! (`src-tauri/src/profile_transfer.rs`), но работает на реестре каналов фасада
//! (`channels.json` в `data_dir`). Расхождение с dpi_gui: `app_settings`
//! (config.json приложения) на Android не переносится — фасад не владеет
//! настройками приложения; об этом сообщается в `warnings` отчёта.

use std::path::Path;

use base64::Engine as _;
use serde_json::{Map, Value};

use profile_transfer_core as ptc;

use crate::registry;
use crate::store;

/// Схема бандла (SSOT с dpi_gui).
pub const SCHEMA_V1: &str = "kopt.bundle.v1";
/// Приложение-источник бандла (SSOT с dpi_gui).
pub const APP_TAG: &str = "proxyhydra";
/// Лимит декодированных байтов файла/бандла переноса.
pub const MAX_FILE_BYTES: usize = 64 * 1024;
/// Фолбэк-пароль файла без пароля (SSOT с dpi_gui `open_bundle`).
const FILE_PASSPHRASE_FALLBACK: &str = "proxyhydra-profile-file-v1";
/// Магический префикс зашифрованного файла (`export_encrypted`).
const MAGIC: &[u8] = b"KOPT001\0";
/// Поддерживаемые схемы QR-ссылок.
const QR_SCHEMES: [&str; 2] = [ptc::NEUTRAL_SCHEME, ptc::KINGORCH_SCHEME];

/// Отчёт слияния бандла (поля — SSOT для UI `mobile/index.html`).
#[derive(Debug, Default, serde::Serialize)]
pub struct MergeReport {
    pub added: Vec<String>,
    pub skipped_same: Vec<String>,
    pub skipped_conflict: Vec<String>,
    pub skipped_invalid: Vec<String>,
    pub warnings: Vec<String>,
}

impl MergeReport {
    fn to_value(&self) -> Value {
        serde_json::json!({
            "added": self.added,
            "skipped_same": self.skipped_same,
            "skipped_conflict": self.skipped_conflict,
            "skipped_invalid": self.skipped_invalid,
            "warnings": self.warnings,
        })
    }
}

/// `profile_import_uri`: забрать бандл по QR-ссылке `localpair://…` /
/// `kingorch://…`, разобрать и влить в реестр каналов фасада.
pub fn import_uri(data_dir: &Path, uri: &str) -> Result<Value, String> {
    let uri = uri.trim();
    let scheme = uri.split("://").next().unwrap_or("").to_lowercase();
    if !QR_SCHEMES.contains(&scheme.as_str()) {
        return Err(format!(
            "неверная qr-ссылка: нужна {}://… или {}://… (недопустимая схема uri «{scheme}»)",
            ptc::NEUTRAL_SCHEME, ptc::KINGORCH_SCHEME
        ));
    }
    // Тексты ошибок ядра уже содержат подстроки маппинга UI:
    // «уже выдан», «срок жизни», «qr-ссылка», «схема uri», «ошибка сети»,
    // «timeout», «refused».
    let bytes = ptc::fetch_lan_handoff_with_scheme(uri, &scheme).map_err(|e| e.to_string())?;
    let bundle = parse_bundle(&bytes)?;
    merge_bundle(data_dir, &bundle)
}

/// `profile_import_file_b64`: декодировать base64-файл переноса (лимит 64 КБ),
/// расшифровать и влить в реестр каналов фасада.
pub fn import_file_b64(
    data_dir: &Path,
    b64: &str,
    password: Option<&str>,
) -> Result<Value, String> {
    let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|_| "не удалось декодировать файл переноса: битый base64".to_string())?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "файл переноса {:.1} КБ превышает лимит 64 КБ",
            bytes.len() as f64 / 1024.0
        ));
    }
    let bundle = open_bundle(&bytes, password)?;
    merge_bundle(data_dir, &bundle)
}

/// Расшифровать и разобрать файл бандла: зашифрованный (`KOPT001\0` +
/// `import_encrypted`) или открытый JSON. Пустой/отсутствующий пароль у
/// зашифрованного файла — фолбэк-пароль (как в dpi_gui `open_bundle`).
fn open_bundle(bytes: &[u8], password: Option<&str>) -> Result<Value, String> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "файл переноса {:.1} КБ превышает лимит 64 КБ",
            bytes.len() as f64 / 1024.0
        ));
    }
    if bytes.starts_with(MAGIC) {
        let pass = password
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .unwrap_or(FILE_PASSPHRASE_FALLBACK);
        // Ошибки ядра: «не удалось расшифровать профиль (неверный пароль или
        // повреждённые данные)», «неверный формат зашифрованного профиля».
        let plain = ptc::import_encrypted(bytes, pass).map_err(|e| e.to_string())?;
        parse_bundle(&plain)
    } else if bytes.first() == Some(&b'{') {
        parse_bundle(bytes)
    } else {
        Err("неверный формат зашифрованного профиля или файла переноса".to_string())
    }
}

/// Разобрать открытый JSON-бандл: схема `kopt.bundle.v1`, приложение
/// `proxyhydra`, лимит 64 КБ.
fn parse_bundle(bytes: &[u8]) -> Result<Value, String> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "бандл переноса {:.1} КБ превышает лимит 64 КБ",
            bytes.len() as f64 / 1024.0
        ));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "неверный формат зашифрованного профиля: бандл не UTF-8".to_string())?;
    let value: Value = serde_json::from_str(text)
        .map_err(|e| format!("неверный формат зашифрованного профиля: не JSON ({e})"))?;
    let schema = value.get("schema").and_then(|v| v.as_str()).unwrap_or("");
    if schema != SCHEMA_V1 {
        return Err(format!("неизвестная схема бандла: {schema}"));
    }
    let app = value.get("app").and_then(|v| v.as_str()).unwrap_or("");
    if app != APP_TAG {
        return Err(format!("бандл другого приложения: {app}"));
    }
    Ok(value)
}

/// Влить бандл в `data_dir` фасада. Порядок как в dpi_gui `merge_bundle`:
/// каналы → платные каналы → wg-ключи → профили движков; `app_settings`
/// на Android не переносится (facade не владеет config.json приложения).
pub fn merge_bundle(data_dir: &Path, bundle: &Value) -> Result<Value, String> {
    let mut report = MergeReport::default();
    if let Some(channels) = bundle.get("channels") {
        merge_channels(data_dir, channels, &mut report)?;
    }
    if let Some(paid) = bundle.get("paid_channels").and_then(|v| v.as_array()) {
        merge_paid_channels(data_dir, paid, &mut report)?;
    }
    if let Some(wg) = bundle.get("wg_creds") {
        merge_kv_file(&data_dir.join("wg_creds.json"), "wg_creds", wg, &mut report)?;
    }
    if let Some(profiles) = bundle.get("profiles") {
        merge_profile_files(data_dir, profiles, &mut report)?;
    }
    if let Some(settings) = bundle.get("app_settings") {
        if settings.as_object().is_some_and(|o| !o.is_empty()) {
            report
                .warnings
                .push("настройки приложения (app_settings) на Android не переносятся".into());
        }
    }
    Ok(report.to_value())
}

/// Слияние `channels.json`: одинаковый канал → `skipped_same`, конфликт по
/// имени с другим содержимым → `skipped_conflict`, невалидный →
/// `skipped_invalid`, новый → `added`. Включённым остаётся только один канал.
fn merge_channels(data_dir: &Path, channels: &Value, report: &mut MergeReport) -> Result<(), String> {
    let Some(instances) = channels.get("instances").and_then(|v| v.as_object()) else {
        return Ok(());
    };
    let mut reg = registry::load_registry(data_dir)?;
    for (id, inst) in instances {
        let tag = inst
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or(id)
            .to_string();
        let portable = match portable_instance(inst) {
            Ok(p) => p,
            Err(e) => {
                report.skipped_invalid.push(format!("{tag}: {e}"));
                continue;
            }
        };
        if let Some(existing) = reg.instances.get(id) {
            if same_instance(existing, &portable) {
                report.skipped_same.push(tag);
            } else {
                report.skipped_conflict.push(tag);
            }
            continue;
        }
        let name = portable
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let name_dup = reg.instances.iter().any(|(other_id, other)| {
            other_id != id
                && other
                    .get("name")
                    .and_then(|n| n.as_str())
                    .map(|n| n.trim().to_lowercase())
                    .as_deref()
                    == Some(name.as_str())
        });
        if name_dup {
            report.skipped_conflict.push(tag);
            continue;
        }
        if !reg.order.iter().any(|o| o == id) {
            reg.order.push(id.clone());
        }
        reg.instances.insert(id.clone(), portable);
        report.added.push(tag);
    }
    keep_single_enabled(&mut reg);
    registry::save_registry(data_dir, &reg)
}

/// Каналы равны, если совпадают `kind`, `name` и `config` (рантайм-поля
/// демона — `slot`, `running` и т.п. — не сравниваются).
fn same_instance(a: &Value, b: &Value) -> bool {
    for key in ["kind", "name", "config"] {
        if a.get(key) != b.get(key) {
            return false;
        }
    }
    true
}

/// Включённым остаётся только один канал (правило фасада): первый включённый
/// по `order`, остальные выключаются.
fn keep_single_enabled(reg: &mut proxy_channels_core::channels::Registry) {
    let mut seen_enabled = false;
    for id in reg.order.clone() {
        let Some(inst) = reg.instances.get_mut(&id) else {
            continue;
        };
        let enabled = inst
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if enabled {
            if seen_enabled {
                if let Some(obj) = inst.as_object_mut() {
                    obj.insert("enabled".into(), Value::Bool(false));
                }
            } else {
                seen_enabled = true;
            }
        }
    }
}

/// Слияние платных каналов: `paid_channels/<id>.yaml` + `<id>.json` (мета).
fn merge_paid_channels(data_dir: &Path, paid: &[Value], report: &mut MergeReport) -> Result<(), String> {
    for entry in paid {
        let Some(id) = entry.get("id").and_then(|v| v.as_str()) else {
            report
                .skipped_invalid
                .push("платный канал без id".into());
            continue;
        };
        let tag = entry
            .get("meta")
            .and_then(|m| m.get("name"))
            .and_then(|n| n.as_str())
            .unwrap_or(id)
            .to_string();
        if !is_safe_name(id) {
            report.skipped_invalid.push(tag);
            continue;
        }
        let yaml = entry.get("yaml").and_then(|y| y.as_str()).unwrap_or("");
        let yaml_path = data_dir.join("paid_channels").join(format!("{id}.yaml"));
        match store::read_text(&yaml_path)? {
            Some(existing) if existing == yaml => report.skipped_same.push(tag),
            Some(_) => report.skipped_conflict.push(tag),
            None => {
                store::write_text(&yaml_path, yaml)?;
                if let Some(meta) = entry.get("meta") {
                    store::write_json(
                        &data_dir.join("paid_channels").join(format!("{id}.json")),
                        meta,
                    )?;
                }
                report.added.push(tag);
            }
        }
    }
    Ok(())
}

/// Слияние ключ-значение файла (`wg_creds.json`): по ключу — same/conflict/new.
fn merge_kv_file(path: &Path, tag: &str, incoming: &Value, report: &mut MergeReport) -> Result<(), String> {
    let Some(incoming) = incoming.as_object() else {
        return Ok(());
    };
    let mut dest = match store::read_json(path)? {
        Some(v) => v.as_object().cloned().unwrap_or_default(),
        None => Map::new(),
    };
    for (key, value) in incoming {
        let label = format!("{tag}/{key}");
        match dest.get(key) {
            Some(existing) if existing == value => report.skipped_same.push(label),
            Some(_) => report.skipped_conflict.push(label),
            None => {
                dest.insert(key.clone(), value.clone());
                report.added.push(label);
            }
        }
    }
    if !incoming.is_empty() {
        store::write_json(path, &Value::Object(dest))?;
    }
    Ok(())
}

/// Слияние профилей движков (`profiles.files`: warp_profile.yaml и т.п.) —
/// файлы в `data_dir`, тот же формат, что читает ядро фасада.
fn merge_profile_files(data_dir: &Path, profiles: &Value, report: &mut MergeReport) -> Result<(), String> {
    let Some(files) = profiles.get("files").and_then(|v| v.as_object()) else {
        return Ok(());
    };
    for (name, value) in files {
        let Some(text) = value.as_str() else {
            report.skipped_invalid.push(name.clone());
            continue;
        };
        if !is_safe_name(name) {
            report.skipped_invalid.push(name.clone());
            continue;
        }
        let path = data_dir.join(name);
        match store::read_text(&path)? {
            Some(existing) if existing == text => report.skipped_same.push(name.clone()),
            Some(_) => report.skipped_conflict.push(name.clone()),
            None => {
                store::write_text(&path, text)?;
                report.added.push(name.clone());
            }
        }
    }
    Ok(())
}

/// Переносимый вид канала: обязательные `kind` и `name`; рантайм-поля демона
/// выкидываются; строки с Windows-путями (`C:\…`, `\\…`) вычищаются.
fn portable_instance(inst: &Value) -> Result<Value, String> {
    let kind = inst.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let name = inst.get("name").and_then(|v| v.as_str()).unwrap_or("");
    if kind.trim().is_empty() {
        return Err("канал без kind".into());
    }
    if name.trim().is_empty() {
        return Err("канал без name".into());
    }
    let mut out = Map::new();
    for (key, value) in inst.as_object().into_iter().flatten() {
        if matches!(
            key.as_str(),
            "slot" | "running" | "last_error" | "started_at" | "pid" | "last_used"
        ) {
            continue;
        }
        out.insert(key.clone(), strip_windows_paths(value));
    }
    Ok(Value::Object(out))
}

/// Рекурсивно вычистить Windows-пути: строки вида `C:\…`/`\\…` удаляются из
/// массивов, а пары «ключ → путь» выкидываются целиком.
fn strip_windows_paths(value: &Value) -> Value {
    match value {
        Value::String(s) => {
            if is_windows_path(s) {
                Value::Null
            } else {
                value.clone()
            }
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(strip_windows_paths)
                .filter(|v| !v.is_null())
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), strip_windows_paths(v)))
                .filter(|(_, v)| !v.is_null())
                .collect(),
        ),
        other => other.clone(),
    }
}

fn is_windows_path(s: &str) -> bool {
    let t = s.trim();
    let b = t.as_bytes();
    b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/')
        || t.starts_with("\\\\")
}

/// Безопасное имя файла/идентификатора: без путей, точек в начале и всего,
/// кроме `[A-Za-z0-9._-]`.
fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir()
            .join("plugin-proxy-channels-tests")
            .join(format!(
                "{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn bundle() -> Value {
        json!({
            "schema": SCHEMA_V1,
            "app": APP_TAG,
            "channels": {
                "version": 1,
                "instances": {
                    "ch1": {
                        "kind": "dpi",
                        "name": "Рабочий",
                        "enabled": true,
                        "config": { "byedpi_args": "--fake-dns" }
                    },
                    "ch2": {
                        "kind": "paid",
                        "name": "Платный",
                        "enabled": false,
                        "config": { "yaml": "port: 7890" }
                    }
                },
                "order": ["ch1", "ch2"]
            },
            "paid_channels": [
                { "id": "sub1", "yaml": "proxies: []", "meta": { "name": "Подписка" } }
            ],
            "wg_creds": { "wg1": { "private": "abc" } },
            "profiles": {
                "files": { "warp_profile.yaml": "warp: true" }
            },
            "app_settings": { "theme": "dark" }
        })
    }

    fn report_lists(v: &Value, key: &str) -> Vec<String> {
        v.get(key)
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn import_file_b64_success_plain_json() {
        let dir = temp_dir("import-ok");
        let plain = serde_json::to_vec(&bundle()).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&plain);
        let report = import_file_b64(&dir, &b64, None).unwrap();
        assert_eq!(report_lists(&report, "added"), ["Рабочий", "Платный", "Подписка", "wg_creds/wg1", "warp_profile.yaml"]);
        assert!(report_lists(&report, "skipped_same").is_empty());
        // Реестр записан, включён только один канал.
        let reg = registry::load_registry(&dir).unwrap();
        assert_eq!(reg.instances.len(), 2);
        let enabled: Vec<_> = reg
            .instances
            .values()
            .filter(|i| i.get("enabled").and_then(|e| e.as_bool()).unwrap_or(false))
            .collect();
        assert_eq!(enabled.len(), 1);
        assert!(dir.join("paid_channels").join("sub1.yaml").exists());
        assert!(dir.join("wg_creds.json").exists());
        assert!(dir.join("warp_profile.yaml").exists());
        assert!(report_lists(&report, "warnings")
            .iter()
            .any(|w| w.contains("app_settings")));
    }

    #[test]
    fn import_file_b64_duplicate_skipped_same() {
        let dir = temp_dir("import-dup");
        let plain = serde_json::to_vec(&bundle()).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&plain);
        import_file_b64(&dir, &b64, None).unwrap();
        let report = import_file_b64(&dir, &b64, None).unwrap();
        assert!(report_lists(&report, "added").is_empty());
        assert_eq!(report_lists(&report, "skipped_same").len(), 5);
        assert!(report_lists(&report, "skipped_conflict").is_empty());
    }

    #[test]
    fn import_file_b64_conflict_skipped_conflict() {
        let dir = temp_dir("import-conflict");
        let plain = serde_json::to_vec(&bundle()).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&plain);
        import_file_b64(&dir, &b64, None).unwrap();
        // Тот же id, другое содержимое → конфликт.
        let mut other = bundle();
        other["channels"]["instances"]["ch1"]["config"]["byedpi_args"] =
            json!("--other");
        let b64_other = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_vec(&other).unwrap());
        let report = import_file_b64(&dir, &b64_other, None).unwrap();
        assert!(report_lists(&report, "skipped_conflict").contains(&"Рабочий".to_string()));
        // Реестр не перезаписан конфликтующим содержимым.
        let reg = registry::load_registry(&dir).unwrap();
        assert_eq!(
            reg.instances["ch1"]["config"]["byedpi_args"],
            json!("--fake-dns")
        );
    }

    #[test]
    fn import_file_b64_encrypted_wrong_password_err() {
        let dir = temp_dir("import-badpass");
        let plain = serde_json::to_vec(&bundle()).unwrap();
        let sealed = ptc::export_encrypted(&plain, "secret").unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&sealed);
        let err = import_file_b64(&dir, &b64, Some("wrong")).unwrap_err();
        assert!(
            err.contains("расшифровать") || err.contains("неверный пароль") || err.contains("aead"),
            "текст ошибки не подходит маппингу UI: {err}"
        );
        // Правильный пароль — успех.
        let report = import_file_b64(&dir, &b64, Some("secret")).unwrap();
        assert_eq!(report_lists(&report, "added").len(), 5);
    }

    #[test]
    fn import_file_b64_over_limit_err() {
        let dir = temp_dir("import-limit");
        let big = vec![b'x'; MAX_FILE_BYTES + 1];
        let b64 = base64::engine::general_purpose::STANDARD.encode(&big);
        let err = import_file_b64(&dir, &b64, None).unwrap_err();
        assert!(err.contains("превышает лимит 64 КБ"), "нет текста лимита: {err}");
    }

    #[test]
    fn import_file_b64_broken_base64_err() {
        let dir = temp_dir("import-bad64");
        let err = import_file_b64(&dir, "!!!не-base64!!!", None).unwrap_err();
        assert!(err.contains("base64"), "нет упоминания base64: {err}");
    }

    #[test]
    fn import_uri_rejects_wrong_scheme() {
        let dir = temp_dir("uri-scheme");
        let err = import_uri(&dir, "https://example.com/x").unwrap_err();
        assert!(err.contains("qr-ссылка"), "нет «qr-ссылка»: {err}");
        assert!(err.contains("схема uri"), "нет «схема uri»: {err}");
    }

    #[test]
    fn parse_bundle_rejects_foreign_schema_and_app() {
        let mut b = bundle();
        b["schema"] = json!("other.v1");
        assert!(parse_bundle(&serde_json::to_vec(&b).unwrap()).is_err());
        let mut b = bundle();
        b["app"] = json!("not-proxyhydra");
        let err = parse_bundle(&serde_json::to_vec(&b).unwrap()).unwrap_err();
        assert!(err.contains("другого приложения"));
    }

    #[test]
    fn portable_instance_strips_runtime_and_windows_paths() {
        let inst = json!({
            "kind": "dpi",
            "name": "Канал",
            "slot": 7,
            "running": true,
            "config": {
                "byedpi_args": "--dpi-desync",
                "exe_path": "C:\\Tools\\app.exe",
                "list": ["ok", "D:\\data\\x.txt"]
            }
        });
        let portable = portable_instance(&inst).unwrap();
        assert!(portable.get("slot").is_none());
        assert!(portable.get("running").is_none());
        assert!(portable["config"].get("exe_path").is_none());
        let list = portable["config"]["list"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0], json!("ok"));
        // Канал без name невалиден.
        assert!(portable_instance(&json!({"kind": "dpi"})).is_err());
    }

    #[test]
    fn keep_single_enabled_disables_extra() {
        let mut reg = proxy_channels_core::channels::Registry::default();
        for (id, enabled) in [("a", true), ("b", true), ("c", false), ("d", true)] {
            reg.instances.insert(
                id.into(),
                json!({ "kind": "dpi", "name": id, "enabled": enabled }),
            );
            reg.order.push(id.into());
        }
        keep_single_enabled(&mut reg);
        let enabled: Vec<&str> = reg
            .order
            .iter()
            .filter(|id| {
                reg.instances[*id]
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            })
            .map(|id| reg.instances[id]["name"].as_str().unwrap())
            .collect();
        assert_eq!(enabled, ["a"]);
    }
}
