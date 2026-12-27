//! Реестр каналов (`channels.json`) и операции импорта/включения/удаления.
//!
//! Фасад работает с теми же файлами `data_dir`, что демон и Android-хост:
//! - `channels.json` — реестр v2 (`proxy_channels_core::channels::Registry`);
//! - `paid_channels/<id>.yaml` — профиль mihomo канала;
//! - `paid_channels/<id>.json` — метаданные источника (единственное место, где
//!   может лежать URL подписки: наружу он НЕ отдаётся);
//! - `active.yaml` — явный активный профиль (Android proxy-only);
//! - `instances/<id>/byedpi_args.txt` + `hostlist.txt` — стратегия DPI-канала.
//!
//! Наружу (ответы команд, логи) не уходят URL подписок, пароли и содержимое
//! профилей: только id/kind/name/enabled/port/engine/running и предупреждения.

use std::path::{Path, PathBuf};

use proxy_channels_core::channels::{self, Registry};
use proxy_channels_core::subscription::{self, DecodedBody};
use serde::Serialize;
use serde_json::{json, Value};

use crate::mobile_profile_candidates;
use crate::store;

/// Валидация входа и импорт профилей (YAML/URI/base64/DPI) — вынесено в
/// отдельный файл, чтобы модуль реестра оставался обозримым.
#[path = "registry_import.rs"]
mod import;

pub use import::import_profile;
use import::{disable_others, validate_byedpi_args, validate_hostlist, write_byedpi_files};

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;

pub const REGISTRY_FILE: &str = "channels.json";
pub const ACTIVE_YAML: &str = "active.yaml";
const MAX_NAME_CHARS: usize = 80;

/// Живое состояние каналов (заполняет вызывающий слой: демон или JNI).
#[derive(Debug, Clone, Default)]
pub struct RunningSnapshot {
    /// id каналов, которые сейчас реально запущены.
    pub ids: Vec<String>,
    /// Активный канал in-process сессии (Android proxy-only/VPN).
    pub active: Option<String>,
}

/// Публичное описание канала для UI: без URL, паролей и содержимого профиля.
#[derive(Debug, Clone, Serialize)]
pub struct ChannelEntry {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    pub port: Option<u16>,
    pub engine: String,
    pub slot: Option<u16>,
    pub running: bool,
    pub has_profile: bool,
    /// Человеческое имя источника («YAML-текст», «ссылка подписки (не скачана)»…).
    pub source: String,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChannelsList {
    pub supported: bool,
    pub data_dir: String,
    pub registry_present: bool,
    pub active_channel: Option<String>,
    pub channels: Vec<ChannelEntry>,
    pub warnings: Vec<String>,
}

/// Вход `channel_import_profile` (все поля — из UI).
#[derive(Debug, Clone, Default)]
pub struct ImportRequest {
    pub name: String,
    pub input: Option<String>,
    pub yaml_text: Option<String>,
    pub byedpi_args: Option<String>,
    pub hostlist: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportOutcome {
    pub supported: bool,
    pub id: String,
    pub kind: String,
    pub name: String,
    pub enabled: bool,
    pub port: u16,
    pub nodes: usize,
    /// Скачан ли профиль. `false` — сохранена только ссылка подписки.
    pub fetched: bool,
    pub source: String,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToggleOutcome {
    pub id: String,
    pub kind: String,
    pub enabled: bool,
    pub active_channel: Option<String>,
    pub has_profile: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteOutcome {
    pub id: String,
    pub deleted: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ByedpiProfileOutcome {
    pub id: String,
    pub kind: String,
    pub args: usize,
    pub hostlist_lines: usize,
    pub warnings: Vec<String>,
}

// ===================== Файловые пути =====================

fn registry_path(data_dir: &Path) -> PathBuf {
    data_dir.join(REGISTRY_FILE)
}

fn yaml_path(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join("paid_channels").join(format!("{id}.yaml"))
}

fn meta_path(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join("paid_channels").join(format!("{id}.json"))
}

fn dpi_dir(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join("instances").join(id)
}

// ===================== Реестр =====================

/// Прочитать `channels.json`. Отсутствие файла — пустой реестр (не ошибка).
pub fn load_registry(data_dir: &Path) -> Result<Registry, String> {
    let path = registry_path(data_dir);
    match store::read_json(&path)? {
        Some(value) => Registry::from_value(&value),
        None => Ok(Registry::default()),
    }
}

/// Атомарно сохранить `channels.json`.
pub fn save_registry(data_dir: &Path, reg: &Registry) -> Result<(), String> {
    store::write_json(&registry_path(data_dir), &reg.to_value())
}

fn inst_str(inst: &Value, key: &str) -> Option<String> {
    inst.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

fn engine_of(kind: &str) -> &'static str {
    match kind {
        "dpi" => "byedpi",
        "combo" => "combo",
        "paid" | "wg" | "warp" | "awg" | "pawg" | "psiphon" => "mihomo",
        _ => "unknown",
    }
}

/// Есть ли у канала готовый профиль в `data_dir`.
fn has_profile(data_dir: &Path, id: &str, kind: &str) -> bool {
    if kind == "dpi" {
        // У DPI-канала всегда есть стратегия: файл или дефолт ciadpi.
        return true;
    }
    mobile_profile_candidates(data_dir, id, kind)
        .iter()
        .any(|p| std::fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
}

/// Человеческое имя источника профиля (URL и содержимое не раскрываются).
fn source_label(data_dir: &Path, id: &str, kind: &str) -> String {
    if kind == "dpi" {
        return String::from("ByeDPI-аргументы");
    }
    let kind_tag = store::read_json(&meta_path(data_dir, id))
        .ok()
        .flatten()
        .and_then(|m| m.get("type").and_then(|t| t.as_str()).map(str::to_string));
    match kind_tag.as_deref() {
        Some("yaml") => String::from("YAML-текст"),
        Some("uri") => String::from("URI-список"),
        Some("subscription") => String::from("ссылка подписки (не скачана)"),
        Some(other) => other.to_string(),
        None => String::from("нет"),
    }
}

/// Упорядоченный список id: сначала `order`, затем остальные по алфавиту.
fn ordered_ids(reg: &Registry) -> Vec<String> {
    let mut ids = reg.order.clone();
    let mut rest: Vec<String> = reg
        .instances
        .keys()
        .filter(|k| !ids.contains(k))
        .cloned()
        .collect();
    rest.sort();
    ids.extend(rest);
    ids
}

// ===================== channels_list =====================

/// Реестр каналов для UI: без секретов и URL.
pub fn channels_list(data_dir: &Path, running: &RunningSnapshot) -> Result<ChannelsList, String> {
    let registry_present = registry_path(data_dir).is_file();
    let reg = load_registry(data_dir)?;
    let mut warnings: Vec<String> = Vec::new();
    let mut channels: Vec<ChannelEntry> = Vec::new();

    for id in ordered_ids(&reg) {
        let Some(inst) = reg.instances.get(&id) else {
            continue;
        };
        let kind = inst_str(inst, "kind")
            .or_else(|| reg.kind_of(&id))
            .unwrap_or_default();
        let name = inst_str(inst, "name").unwrap_or_else(|| channels::title_of(&kind).to_string());
        let enabled = inst
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let port = inst
            .get("port")
            .and_then(|v| v.as_u64())
            .and_then(|p| u16::try_from(p).ok());
        let slot = inst
            .get("slot")
            .and_then(|v| v.as_u64())
            .and_then(|s| u16::try_from(s).ok());
        let profile = has_profile(data_dir, &id, &kind);
        let is_running = running.ids.iter().any(|r| r == &id)
            || running.active.as_deref() == Some(id.as_str());

        let mut ch_warnings: Vec<String> = Vec::new();
        if kind == "dpi" {
            ch_warnings.push(String::from(
                "ByeDPI: обход DPI только для перечисленных доменов, трафик не шифруется",
            ));
        }
        if kind == "combo" {
            ch_warnings.push(String::from(
                "тип combo не поддерживается Android in-process (нужен отдельный движок)",
            ));
        }
        if channels::descriptor(&kind).is_none() && !kind.is_empty() {
            ch_warnings.push(format!("неизвестный тип канала «{kind}»"));
        }
        if !profile {
            ch_warnings.push(String::from(
                "профиль не найден — канал не запустится, импортируй профиль заново",
            ));
        }
        if enabled && !profile {
            ch_warnings.push(String::from(
                "канал включён, но профиля нет — запуск завершится ошибкой",
            ));
        }
        if enabled && port.is_none() {
            ch_warnings.push(String::from("у включённого канала не задан порт"));
        }
        if let Some(w) = inst.get("warnings").and_then(|v| v.as_array()) {
            for item in w.iter().filter_map(|v| v.as_str()) {
                ch_warnings.push(item.to_string());
            }
        }

        channels.push(ChannelEntry {
            id: id.clone(),
            kind: kind.clone(),
            name,
            enabled,
            port,
            engine: engine_of(&kind).to_string(),
            slot,
            running: is_running,
            has_profile: profile,
            source: source_label(data_dir, &id, &kind),
            warnings: ch_warnings,
        });
    }

    if !registry_present {
        warnings.push(String::from(
            "реестр channels.json ещё не создан — каналов нет",
        ));
    }
    if channels.is_empty() && registry_present {
        warnings.push(String::from("в реестре нет ни одного канала"));
    }

    Ok(ChannelsList {
        supported: true,
        data_dir: data_dir.display().to_string(),
        registry_present,
        active_channel: running.active.clone(),
        channels,
        warnings,
    })
}

// ===================== Валидация входа импорта =====================

/// `channel_enable_mobile`: сделать канал активным (или выключить его).
pub fn set_enabled(data_dir: &Path, id: &str, enabled: bool) -> Result<ToggleOutcome, String> {
    let mut reg = load_registry(data_dir)?;
    if !reg.instances.contains_key(id) {
        return Err(format!("канал «{id}» не найден в реестре"));
    }
    let kind = reg.kind_of(id).unwrap_or_default();

    if !enabled {
        if let Some(inst) = reg.instances.get_mut(id) {
            inst["enabled"] = json!(false);
        }
        // active.yaml — зеркало профиля включённого канала; убираем, только
        // если он действительно наш (сверяем содержимое), чужой файл не трогаем.
        let active = data_dir.join(ACTIVE_YAML);
        if kind != "dpi" && active.is_file() {
            let ch_yaml = std::fs::read_to_string(yaml_path(data_dir, id)).unwrap_or_default();
            let act = std::fs::read_to_string(&active).unwrap_or_default();
            if !ch_yaml.is_empty() && ch_yaml == act {
                remove_if_exists(&active)?;
            }
        }
        save_registry(data_dir, &reg)?;
        return Ok(ToggleOutcome {
            id: id.to_string(),
            kind: kind.clone(),
            enabled: false,
            active_channel: None,
            has_profile: has_profile(data_dir, id, &kind),
            warnings: Vec::new(),
        });
    }

    if kind == "combo" {
        return Err(String::from(
            "канал combo не поддерживается Android in-process — включи платный канал или DPI",
        ));
    }
    let mut warnings: Vec<String> = Vec::new();
    if kind == "dpi" {
        remove_if_exists(&data_dir.join(ACTIVE_YAML))?;
        warnings.push(String::from(
            "ByeDPI: обход DPI только для перечисленных доменов, трафик не шифруется",
        ));
    } else {
        let candidates = mobile_profile_candidates(data_dir, id, &kind);
        let Some(path) = candidates.iter().find(|p| p.is_file()) else {
            return Err(format!(
                "у канала «{id}» нет профиля — импортируй профиль заново (искал: {})",
                candidates
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        let text = store::read_text(path)?
            .ok_or_else(|| format!("не удалось прочитать {}", path.display()))?;
        if text.trim().is_empty() {
            return Err(format!("профиль канала «{id}» пуст ({})", path.display()));
        }
        store::write_text(&data_dir.join(ACTIVE_YAML), &text)?;
    }

    if let Some(inst) = reg.instances.get_mut(id) {
        inst["enabled"] = json!(true);
    }
    disable_others(&mut reg, id);
    save_registry(data_dir, &reg)?;

    log::info!("channel_enable_mobile: активный канал {}", id);

    Ok(ToggleOutcome {
        id: id.to_string(),
        kind: kind.clone(),
        enabled: true,
        active_channel: Some(id.to_string()),
        has_profile: true,
        warnings,
    })
}

/// `channel_delete_mobile`: убрать канал из реестра и его файлы из `data_dir`.
pub fn delete_channel(data_dir: &Path, id: &str) -> Result<DeleteOutcome, String> {
    let mut reg = load_registry(data_dir)?;
    let Some(inst) = reg.instances.remove(id) else {
        return Err(format!("канал «{id}» не найден в реестре"));
    };
    reg.order.retain(|x| x != id);
    let kind = inst_str(&inst, "kind").unwrap_or_default();
    let was_enabled = inst
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let ch_yaml = yaml_path(data_dir, id);
    let active = data_dir.join(ACTIVE_YAML);
    if active.is_file() {
        let act = std::fs::read_to_string(&active).unwrap_or_default();
        let mine = std::fs::read_to_string(&ch_yaml).unwrap_or_default();
        if (!mine.is_empty() && mine == act) || (kind == "dpi" && was_enabled) {
            remove_if_exists(&active)?;
        }
    }
    remove_if_exists(&ch_yaml)?;
    remove_if_exists(&meta_path(data_dir, id))?;
    remove_dir_if_exists(&dpi_dir(data_dir, id))?;

    save_registry(data_dir, &reg)?;

    log::info!("channel_delete_mobile: канал {} удалён", id);

    Ok(DeleteOutcome {
        id: id.to_string(),
        deleted: true,
        warnings: Vec::new(),
    })
}

/// `channel_set_byedpi_profile`: обновить аргументы ciadpi и hostlist DPI-канала.
pub fn set_byedpi_profile(
    data_dir: &Path,
    id: &str,
    byedpi_args: &str,
    hostlist: &str,
) -> Result<ByedpiProfileOutcome, String> {
    let reg = load_registry(data_dir)?;
    if !reg.instances.contains_key(id) {
        return Err(format!("канал «{id}» не найден в реестре"));
    }
    let kind = reg.kind_of(id).unwrap_or_default();
    if kind != "dpi" {
        return Err(format!(
            "канал «{id}» имеет тип «{kind}», а ByeDPI-профиль применим только к DPI-каналу"
        ));
    }
    let args = validate_byedpi_args(byedpi_args)?;
    let hosts = validate_hostlist(hostlist)?;
    write_byedpi_files(data_dir, id, &args, &hosts)?;

    log::info!(
        "channel_set_byedpi_profile: канал {}, аргументов {}, доменов {}",
        id,
        args.len(),
        hosts.len()
    );

    let mut warnings = Vec::new();
    if args.is_empty() {
        warnings.push(String::from(
            "аргументы ByeDPI пусты — при запуске применится дефолтная стратегия ciadpi",
        ));
    }
    if hosts.is_empty() {
        warnings.push(String::from(
            "hostlist пуст — десинк применится ко всему трафику канала",
        ));
    }
    Ok(ByedpiProfileOutcome {
        id: id.to_string(),
        kind,
        args: args.len(),
        hostlist_lines: hosts.len(),
        warnings,
    })
}

// ===================== Файловые помощники =====================

fn remove_if_exists(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("не удалось удалить {}: {}", path.display(), e)),
    }
}

fn remove_dir_if_exists(path: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("не удалось удалить каталог {}: {}", path.display(), e)),
    }
}

