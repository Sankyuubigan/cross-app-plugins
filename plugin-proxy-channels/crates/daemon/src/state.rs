//! Состояние демона: реестр каналов (json-store), combo SOCKS5, server.json,
//! stability/node_stability/settings с `.bak`, drain-гейт, psiphon-ing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proxy_channels_core::channels::{Registry, AWG, COMBO, DPI, PAID, PAWG, PSIPHON, WG, WARP};
use proxy_channels_core::combo_socks::ComboServer;
use crate::guards::GuardRuntime;
use crate::win::win::TreeChild;
use proxy_channels_core::client::{EndpointEntry, EndpointsResponse};
use proxy_channels_core::drain::DrainState;
use proxy_channels_core::mihomo_api::{
    api_get, api_get_err, api_put, enc, match_group, secret_from_yaml,
};
use proxy_channels_core::node_stability::{NodeStabilityStore, INGEST_TIMEOUT};
use proxy_channels_core::paid_countries::{build_state, parse_group_delay};
use proxy_channels_core::psiphon::{
    check_psiphon_text, render_psiphon_profile, LISTENER_PORT,
};
use proxy_channels_core::stability::StabilityStore;
use proxy_channels_core::state;
use proxy_channels_core::update::{install_with_bak, rollback_from_bak};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Каналы автоподъёма при старте демона: mihomo-семейство с enabled=true.
/// dpi не входит (его запускает desktop-приложение), psiphon требует
/// aether sidecar, combo собирается из участников.
pub const RESTORE_KINDS: [&str; 5] = [PAID, PAWG, WG, WARP, AWG];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Автообновление бинаря — выбор пользователя; сам бинарь подменяет
    /// внешний установщик, демон только чтит флаг и умеет drain/откат.
    pub auto_update: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { auto_update: false }
    }
}

pub struct DaemonState {
    pub data_dir: PathBuf,
    pub token: String,
    pub port: u16,
    pub started_at: u64,
    pub registry: Mutex<Registry>,
    pub combo: Mutex<Option<Arc<ComboServer>>>,
    pub mihomo: Mutex<HashMap<String, TreeChild>>,
    pub last_error: Mutex<Option<String>>,
    pub stability: Mutex<StabilityStore>,
    pub node_stability: Mutex<NodeStabilityStore>,
    pub drain: DrainState,
    pub psiphon: Mutex<Option<TreeChild>>,
    pub guards: Mutex<HashMap<String, GuardRuntime>>,
    pub settings: Mutex<Settings>,
    pub awg_busy: AtomicBool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerRecord {
    pub pid: u32,
    pub port: u16,
    pub version: String,
    pub data_dir: String,
    pub updated_at: u64,
}

impl DaemonState {
    pub fn new(data_dir: PathBuf, port: u16) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&data_dir)
            .map_err(|e| format!("создание {}: {}", data_dir.display(), e))?;
        if let Some(legacy) = state::legacy_proxy_dir() {
            let report = state::migrate_from_legacy(&legacy, &data_dir)?;
            if report.migrated {
                log::info!(
                    "миграция из {} выполнена: файлов {}, каталогов {}",
                    legacy.display(),
                    report.copied_files.len(),
                    report.copied_dirs.len()
                );
            }
        }
        let token = state::load_or_create_token(&data_dir)?;
        let registry = load_registry(&data_dir)?;
        let stability = StabilityStore::load(&data_dir.join("stability.json"));
        let node_stability = NodeStabilityStore::load(&data_dir.join("node_stability.json"));
        let settings = load_settings(&data_dir.join("settings.json"));
        Ok(Arc::new(Self {
            data_dir,
            token,
            port,
            started_at: now_unix(),
            registry: Mutex::new(registry),
            combo: Mutex::new(None),
            mihomo: Mutex::new(HashMap::new()),
            last_error: Mutex::new(None),
            stability: Mutex::new(stability),
            node_stability: Mutex::new(node_stability),
            drain: DrainState::new(),
            psiphon: Mutex::new(None),
            guards: Mutex::new(HashMap::new()),
            settings: Mutex::new(settings),
            awg_busy: AtomicBool::new(false),
        }))
    }

    pub fn registry_path(&self) -> PathBuf {
        self.data_dir.join("channels.json")
    }

    pub fn stability_path(&self) -> PathBuf {
        self.data_dir.join("stability.json")
    }

    pub fn node_stability_path(&self) -> PathBuf {
        self.data_dir.join("node_stability.json")
    }

    pub fn settings_path(&self) -> PathBuf {
        self.data_dir.join("settings.json")
    }

    pub fn save_registry(&self) -> Result<(), String> {
        let reg = self
            .registry
            .lock()
            .map_err(|_| "registry lock poisoned".to_string())?
            .to_value();
        let text = serde_json::to_string_pretty(&reg).map_err(|e| e.to_string())?;
        install_with_bak(
            &self.registry_path(),
            text.as_bytes(),
            Some(&validate_json_file),
        )
        .map(|_| ())
        .map_err(|e| format!("channels.json: {}", e))
    }

    /// Сохранение стабильности с `.bak`-резервом (тот же контракт update.rs).
    pub fn save_stability(&self) -> Result<(), String> {
        let store = self
            .stability
            .lock()
            .map_err(|_| "stability lock poisoned".to_string())?;
        let bytes = proxy_channels_core::stability::store_to_bytes(&store)?;
        drop(store);
        install_with_bak(&self.stability_path(), &bytes, Some(&validate_json_file))
            .map(|_| ())
            .map_err(|e| format!("stability.json: {}", e))
    }

    pub fn save_node_stability(&self) -> Result<(), String> {
        let store = self
            .node_stability
            .lock()
            .map_err(|_| "node_stability lock poisoned".to_string())?;
        let bytes = proxy_channels_core::node_stability::node_instances_to_bytes(&store.instances)?;
        drop(store);
        install_with_bak(
            &self.node_stability_path(),
            &bytes,
            Some(&validate_json_file),
        )
        .map(|_| ())
        .map_err(|e| format!("node_stability.json: {}", e))
    }

    pub fn save_settings(&self) -> Result<(), String> {
        let settings = self
            .settings
            .lock()
            .map_err(|_| "settings lock poisoned".to_string())?
            .clone();
        let text = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;
        install_with_bak(
            &self.settings_path(),
            text.as_bytes(),
            Some(&validate_json_file),
        )
        .map(|_| ())
        .map_err(|e| format!("settings.json: {}", e))
    }

    pub fn write_server_record(&self) -> Result<(), String> {
        let rec = ServerRecord {
            pid: std::process::id(),
            port: self.port,
            version: proxy_channels_core::VERSION.to_string(),
            data_dir: self.data_dir.to_string_lossy().to_string(),
            updated_at: now_unix(),
        };
        let text = serde_json::to_string_pretty(&rec).map_err(|e| e.to_string())?;
        json_store::write_atomic(&self.data_dir.join("server.json"), &text)
            .map_err(|e| format!("server.json: {}", e))
    }

    /// Создать ячейку канала (пока основной сценарий — combo; прочие
    /// kind сохраняются в реестр и получают честный 501 на start).
    pub fn create_channel(
        &self,
        id: &str,
        kind: &str,
        port: Option<u16>,
        name: Option<String>,
        config: Option<Value>,
    ) -> Result<Value, String> {
        let id = id.trim();
        if id.is_empty() || id.len() > 64 || id.chars().any(|c| c.is_whitespace() || c == '/') {
            return Err("некорректный id канала".into());
        }
        let desc = proxy_channels_core::channels::descriptor(kind)
            .ok_or_else(|| format!("неизвестный kind «{}»", kind))?;
        let mut reg = self
            .registry
            .lock()
            .map_err(|_| "registry lock poisoned".to_string())?;
        if reg.instances.contains_key(id) {
            return Err(format!("канал «{}» уже существует", id));
        }
        let port = port.unwrap_or_else(|| proxy_channels_core::channels::default_port(kind));
        let slot = reg.allocate_slot(id, kind)?;
        let config = if kind == COMBO {
            let cfg = config.unwrap_or_else(|| json!({ "members": [] }));
            let members = reg.validate_combo_config(Some(id), &cfg)?;
            if members.is_empty() {
                return Err("комбо: список участников пуст".into());
            }
            json!({ "members": members })
        } else {
            config.unwrap_or_else(|| json!({}))
        };
        let display = name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| desc.title.to_string());
        reg.instances.insert(
            id.to_string(),
            json!({
                "kind": kind,
                "name": display,
                "enabled": false,
                "port": port,
                "slot": slot,
                "intercept": false,
                "config": config,
            }),
        );
        if let Err(e) = reg.validate_port(id, port) {
            reg.instances.remove(id);
            return Err(e);
        }
        if !reg.order.iter().any(|x| x == id) {
            reg.order.push(id.to_string());
        }
        let value = json!({
            "ok": true,
            "id": id,
            "kind": kind,
            "port": port,
            "slot": slot,
            "config": public_config(Some(&reg.instances[id].get("config").cloned().unwrap_or(Value::Null))),
        });
        drop(reg);
        self.save_registry()?;
        Ok(value)
    }

    pub fn combo_port(&self, id: &str) -> Option<u16> {
        let reg = self.registry.lock().ok()?;
        reg.instances
            .get(id)
            .and_then(|v| v.get("port"))
            .and_then(|v| v.as_u64())
            .map(|p| p as u16)
    }

    /// Запуск combo-ячейки (остальные участники должны быть живы на своих портах).
    pub fn start_combo(&self, id: &str) -> Result<Value, String> {
        {
            let combo = self.combo.lock().map_err(|_| "combo lock poisoned".to_string())?;
            if let Some(srv) = combo.as_ref() {
                if srv.is_alive() {
                    return Ok(json!({
                        "id": id,
                        "port": srv.bound_port(),
                        "members": srv.members(),
                        "already_running": true
                    }));
                }
            }
        }
        let (port, members) = {
            let reg = self.registry.lock().map_err(|_| "registry lock poisoned".to_string())?;
            let inst = reg
                .instances
                .get(id)
                .ok_or_else(|| format!("канал «{}» не найден", id))?;
            let kind = inst.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            if kind != COMBO {
                return Err(format!("канал «{}» не combo (kind={})", id, kind));
            }
            let config = inst.get("config").cloned().unwrap_or_else(|| json!({}));
            let members = reg.validate_combo_config(Some(id), &config)?;
            let port = inst
                .get("port")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| format!("у канала «{}» не задан port", id))? as u16;
            crate::ports_check::validate_daemon_port(&reg, id, port)?;
            if members.is_empty() {
                return Err("комбо: список участников пуст".into());
            }
            (port, members)
        };
        let reg_for_resolver = self.registry_snapshot();
        let resolver = Arc::new(move |member_id: &str| -> Option<u16> {
            let inst = reg_for_resolver.get(member_id)?;
            let port = inst.get("port")?.as_u64()? as u16;
            // Живость участника: порт принимает TCP.
            std::net::TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                std::time::Duration::from_millis(250),
            )
            .ok()
            .map(|_| port)
        });
        let srv = ComboServer::bind(port, members.clone(), resolver)?;
        srv.clone().start()?;
        let bound = srv.bound_port();
        *self.combo.lock().map_err(|_| "combo lock poisoned".to_string())? = Some(srv);
        Ok(json!({
            "id": id,
            "port": bound,
            "members": members,
            "already_running": false
        }))
    }

    pub fn stop_combo(&self, id: &str) -> Result<Value, String> {
        let srv = self
            .combo
            .lock()
            .map_err(|_| "combo lock poisoned".to_string())?
            .take();
        match srv {
            Some(s) => {
                s.stop()?;
                Ok(json!({"id": id, "stopped": true}))
            }
            None => Ok(json!({"id": id, "stopped": false, "running": false})),
        }
    }

    /// Запуск mihomo-инстанса (paid/wg/warp/awg/pawg). Psiphon идёт только
    /// через `start_psiphon` (mihomo + aether одной цепочкой). Требует
    /// `config.config_path`/`config_yaml` или готовый профиль в data_dir.
    pub fn start_mihomo_instance(&self, id: &str) -> Result<Value, String> {
        let kind = self
            .registry
            .lock()
            .ok()
            .and_then(|r| r.instances.get(id).and_then(|i| i.get("kind")).and_then(|v| v.as_str()).map(String::from))
            .unwrap_or_default();
        if kind == PSIPHON {
            return Err(format!(
                "канал «{}» — psiphon: запускай через start_psiphon (нужен aether sidecar)",
                id
            ));
        }
        self.start_mihomo_raw(id)
    }

    /// Сырой запуск mihomo-инстанса (внутренний: psiphon зовёт после
    /// генерации профиля и резолва aether).
    fn start_mihomo_raw(&self, id: &str) -> Result<Value, String> {
        let (port, config) = {
            let reg = self.registry.lock().map_err(|_| "registry lock poisoned".to_string())?;
            let inst = reg.instances.get(id).ok_or_else(|| format!("канал «{}» не найден", id))?;
            let kind = inst.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            if kind == COMBO {
                return Err(format!("канал «{}» — combo, не mihomo-инстанс", id));
            }
            let desc = proxy_channels_core::channels::descriptor(kind)
                .ok_or_else(|| format!("неизвестный kind «{}»", kind))?;
            if !desc.has_mihomo_api {
                return Err(format!("kind «{}» не использует mihomo", kind));
            }
            let port = inst.get("port").and_then(|v| v.as_u64()).ok_or_else(|| format!("у канала «{}» не задан port", id))? as u16;
            (port, inst.get("config").cloned().unwrap_or_else(|| serde_json::json!({})))
        };
        if self.is_mihomo_running(id) {
            return Ok(json!({"id": id, "port": port, "already_running": true}));
        }
        let api_port = proxy_channels_core::channels::api_port(port);
        let engine = crate::mihomo::resolve_engine(&self.data_dir, &config)?;
        let kind = {
            let reg = self.registry.lock().map_err(|_| "registry lock poisoned".to_string())?;
            reg.instances
                .get(id)
                .and_then(|v| v.get("kind"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let work_dir = self.data_dir.join("instances").join(id);
        std::fs::create_dir_all(&work_dir)
            .map_err(|e| format!("не создать {}: {}", work_dir.display(), e))?;
        let (text, source_path) = if let Some(yaml) = config.get("config_yaml").and_then(|v| v.as_str()) {
            (yaml.to_string(), None)
        } else {
            let explicit = config.get("config_path").and_then(|v| v.as_str()).map(PathBuf::from);
            let candidates: Vec<PathBuf> = match explicit {
                Some(p) if p.is_absolute() => vec![p],
                Some(p) => vec![self.data_dir.join(p)],
                None => crate::mihomo::profile_candidates(&self.data_dir, id, &kind),
            };
            let path = candidates
                .iter()
                .find(|p| p.is_file())
                .cloned()
                .ok_or_else(|| {
                    format!(
                        "у канала «{}» нет готового профиля (искали: {}); задай config.config_yaml/config_path или перенеси профиль",
                        id,
                        candidates
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                })?;
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("конфиг {} не прочитан: {}", path.display(), e))?;
            (text, Some(path))
        };
        let patched = crate::mihomo::patch_instance_yaml(&text, port, api_port)?;
        let inst_config = work_dir.join("instance.yaml");
        if let Some(src) = source_path {
            log::info!("mihomo «{}»: профиль {}", id, src.display());
        }
        std::fs::write(&inst_config, patched)
            .map_err(|e| format!("не записать {}: {}", inst_config.display(), e))?;

        let mut cmd = std::process::Command::new(&engine);
        cmd.arg("-d").arg(&work_dir).arg("-f").arg(&inst_config);
        cmd.current_dir(&work_dir);
        let mut child = TreeChild::spawn(&mut cmd)?;
        let child_pid = child.id();
        let mut up = false;
        for _ in 0..20 {
            if crate::mihomo::port_alive(port) {
                up = true;
                break;
            }
            if !child.is_alive() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        if !up {
            child.kill_tree();
            return Err(format!("порт {} не поднялся за 10с (mihomo pid {})", port, child_pid));
        }
        let mut map = self.mihomo.lock().map_err(|_| "mihomo lock poisoned".to_string())?;
        map.insert(id.to_string(), child);
        self.set_instance_enabled(id, true)?;
        log::info!("mihomo «{}» запущен: порт {}, api {}, pid {}", id, port, api_port, child_pid);
        Ok(json!({"id": id, "port": port, "api_port": api_port, "pid": child_pid, "already_running": false}))
    }

    /// Останов mihomo-инстанса (дерево через Job Object).
    pub fn stop_mihomo_instance(&self, id: &str) -> Result<Value, String> {
        let stopped = {
            let mut map = self.mihomo.lock().map_err(|_| "mihomo lock poisoned".to_string())?;
            match map.remove(id) {
                Some(mut c) => {
                    c.kill_tree();
                    true
                }
                None => false,
            }
        };
        if stopped {
            self.set_instance_enabled(id, false)?;
        }
        Ok(json!({"id": id, "stopped": stopped}))
    }

    /// Загасить все mihomo-инстансы (выход/шатдаун демона — сирот не оставляем).
    pub fn stop_all_mihomo(&self) -> usize {
        let stopped = {
            let mut map = match self.mihomo.lock() {
                Ok(m) => m,
                Err(_) => return 0,
            };
            let ids: Vec<String> = map.keys().cloned().collect();
            let mut n = 0;
            for id in ids {
                if let Some(mut c) = map.remove(&id) {
                    c.kill_tree();
                    n += 1;
                }
            }
            n
        };
        let reg_ids: Vec<String> = self
            .registry
            .lock()
            .map(|r| r.instances.keys().cloned().collect())
            .unwrap_or_default();
        for id in reg_ids {
            let _ = self.set_instance_enabled(&id, false);
        }
        // Aether sidecar живёт рядом с mihomo — гасим вместе, сирот не оставляем.
        crate::psiphon::stop_sidecar(&self.psiphon);
        stopped
    }

    /// Метаданные канала из реестра (kind, port, config).
    pub fn channel_meta(&self, id: &str) -> Option<(String, u16, Value)> {
        let reg = self.registry.lock().ok()?;
        let inst = reg.instances.get(id)?;
        let kind = inst.get("kind").and_then(|v| v.as_str())?.to_string();
        let port = inst.get("port").and_then(|v| v.as_u64())? as u16;
        let config = inst.get("config").cloned().unwrap_or_else(|| json!({}));
        Some((kind, port, config))
    }

    /// Текст профиля канала (config_yaml → config_path → стандартные файлы).
    /// Используется для secret/match_group живого ядра и для psiphon-генерации.
    pub fn profile_text(&self, id: &str, kind: &str, config: &Value) -> Result<String, String> {
        if let Some(yaml) = config.get("config_yaml").and_then(|v| v.as_str()) {
            return Ok(yaml.to_string());
        }
        let explicit = config
            .get("config_path")
            .and_then(|v| v.as_str())
            .map(PathBuf::from);
        let candidates: Vec<PathBuf> = match explicit {
            Some(p) if p.is_absolute() => vec![p],
            Some(p) => vec![self.data_dir.join(p)],
            None => crate::mihomo::profile_candidates(&self.data_dir, id, kind),
        };
        let path = candidates.iter().find(|p| p.is_file()).cloned().ok_or_else(|| {
            format!(
                "у канала «{}» нет готового профиля (искали: {})",
                id,
                candidates
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
        std::fs::read_to_string(&path)
            .map_err(|e| format!("конфиг {} не прочитан: {}", path.display(), e))
    }

    /// Секрет mihomo REST из профиля канала (в логи/API не отдаётся).
    pub fn channel_secret(&self, id: &str, kind: &str) -> Option<String> {
        let (_, _, config) = self.channel_meta(id)?;
        let text = self.profile_text(id, kind, &config).ok()?;
        secret_from_yaml(&text)
    }

    /// Psiphon-канал: гейт учётки/aether до старта, рендер профиля,
    /// mihomo (mixed-port → socks5 10818), затем aether sidecar. При ошибке
    /// sidecar mihomo гасится — полуживой цепочки не оставляем.
    pub fn start_psiphon(&self, id: &str) -> Result<Value, String> {
        let (kind, port, config) = self
            .channel_meta(id)
            .ok_or_else(|| format!("канал «{}» не найден", id))?;
        if kind != PSIPHON {
            return Err(format!("канал «{}» не psiphon (kind={})", id, kind));
        }
        let sidecar_alive = crate::psiphon::sidecar_running(&self.psiphon);
        let mihomo_alive = self.is_mihomo_running(id);
        if sidecar_alive && mihomo_alive {
            return Ok(json!({
                "id": id,
                "port": port,
                "already_running": true,
                "aether_ready": crate::psiphon::socks_alive(proxy_channels_core::psiphon::SOCKS_PORT),
            }));
        }
        if sidecar_alive || mihomo_alive {
            log::info!("[PSIPHON] найден частичный запуск «{}» — пересобираю цепочку", id);
            let _ = self.stop_mihomo_instance(id);
            crate::psiphon::stop_sidecar(&self.psiphon);
        }
        let acct = crate::awg::load_warp_account(&self.data_dir)?;
        let explicit_aether = config
            .get("aether_path")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        // Честная ошибка об отсутствии aether до поднятия mihomo.
        crate::psiphon::resolve_aether(&self.data_dir, explicit_aether.as_deref())?;
        let api_port = proxy_channels_core::channels::api_port(port);
        let text = render_psiphon_profile(&acct, port, api_port, LISTENER_PORT)?;
        let profile_path = self.data_dir.join("psiphon_profile.yaml");
        let display = profile_path.display().to_string();
        check_psiphon_text(&display, &text, port)?;
        std::fs::write(&profile_path, &text)
            .map_err(|e| format!("не записать {}: {}", profile_path.display(), e))?;

        let mihomo = self.start_mihomo_raw(id)?;
        match crate::psiphon::start_sidecar(
            &self.data_dir,
            explicit_aether.as_deref(),
            &self.psiphon,
        ) {
            Ok(pid) => {
                log::info!(
                    "[PSIPHON] канал «{}» готов: mihomo {} → socks {} → aether {}",
                    id,
                    port,
                    proxy_channels_core::psiphon::SOCKS_PORT,
                    pid
                );
                Ok(json!({
                    "id": id,
                    "port": port,
                    "api_port": api_port,
                    "pid": mihomo["pid"].clone(),
                    "aether_pid": pid,
                    "already_running": false,
                }))
            }
            Err(e) => {
                let _ = self.stop_mihomo_instance(id);
                Err(e)
            }
        }
    }

    pub fn stop_psiphon(&self, id: &str) -> Result<Value, String> {
        let m = self.stop_mihomo_instance(id)?;
        let aether_stopped = crate::psiphon::stop_sidecar(&self.psiphon);
        let mihomo_stopped = m.get("stopped").and_then(|v| v.as_bool()).unwrap_or(false);
        Ok(json!({
            "id": id,
            "stopped": mihomo_stopped || aether_stopped,
            "mihomo_stopped": mihomo_stopped,
            "aether_stopped": aether_stopped,
        }))
    }

    pub fn psiphon_status(&self) -> Value {
        crate::psiphon::status_json(&self.data_dir, &self.psiphon)
    }

    /// Перезапуск канала для гардов (combo/psiphon/mihomo-инстансы).
    pub fn restart_channel(&self, id: &str) -> Result<Value, String> {
        let (kind, _, _) = self
            .channel_meta(id)
            .ok_or_else(|| format!("канал «{}» не найден", id))?;
        log::info!("[Гард] перезапуск канала «{}» (kind={})", id, kind);
        let stop = match kind.as_str() {
            COMBO => self.stop_combo(id)?,
            PSIPHON => self.stop_psiphon(id)?,
            _ => self.stop_mihomo_instance(id)?,
        };
        let start = match kind.as_str() {
            COMBO => self.start_combo(id)?,
            PSIPHON => self.start_psiphon(id)?,
            _ => {
                let desc = proxy_channels_core::channels::descriptor(&kind)
                    .ok_or_else(|| format!("неизвестный kind «{}»", kind))?;
                if !desc.has_mihomo_api {
                    return Err(format!("kind «{}» не поддерживает перезапуск демоном", kind));
                }
                self.start_mihomo_instance(id)?
            }
        };
        Ok(json!({"id": id, "kind": kind, "stop": stop, "start": start}))
    }

    // ---- stability ----

    pub fn stability_all(&self) -> Value {
        let ids: Vec<(String, String)> = self
            .registry
            .lock()
            .map(|r| {
                r.instances
                    .iter()
                    .map(|(id, inst)| {
                        (
                            id.clone(),
                            inst.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let store = self.stability.lock().ok();
        let now = now_unix();
        let mut instances = serde_json::Map::new();
        for (id, kind) in ids {
            if let Some(store) = store.as_ref() {
                let mut v = store.snapshot(&id, &kind, now);
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("id".into(), json!(id));
                    obj.insert("kind".into(), json!(kind));
                }
                instances.insert(id, v);
            }
        }
        json!({"ok": true, "instances": instances})
    }

    pub fn stability_one(&self, id: &str) -> Result<Value, String> {
        let (kind, _, _) = self
            .channel_meta(id)
            .ok_or_else(|| format!("канал «{}» не найден", id))?;
        let store = self
            .stability
            .lock()
            .map_err(|_| "stability lock poisoned".to_string())?;
        let mut v = store.snapshot(id, &kind, now_unix());
        if let Some(obj) = v.as_object_mut() {
            obj.insert("ok".into(), json!(true));
            obj.insert("id".into(), json!(id));
            obj.insert("kind".into(), json!(kind));
        }
        Ok(v)
    }

    /// Записать пробу стабильности канала. Если передан HTTP-статус, вердикт
    /// по 204 строгий (`classify_204`), а не по флагу `ok`.
    pub fn stability_record_probe(
        &self,
        id: &str,
        ok: Option<bool>,
        status: Option<u16>,
        err: Option<String>,
        exit_group: Option<String>,
        exit_node: Option<String>,
        ts: Option<u64>,
    ) -> Result<Value, String> {
        self.channel_meta(id)
            .ok_or_else(|| format!("канал «{}» не найден", id))?;
        let (probe_ok, probe_err) = match status {
            Some(code) => {
                let (o, e) = proxy_channels_core::stability::classify_204(Some(code));
                let final_err = match err.filter(|s| !s.trim().is_empty()) {
                    Some(custom) => custom,
                    None => e,
                };
                (o, final_err)
            }
            None => {
                let o = ok.ok_or_else(|| {
                    "нужно поле ok (bool) или status (HTTP-код пробы)".to_string()
                })?;
                (o, err.unwrap_or_default())
            }
        };
        let ts = ts.unwrap_or_else(now_unix);
        {
            let mut store = self
                .stability
                .lock()
                .map_err(|_| "stability lock poisoned".to_string())?;
            store.record_probe_at(
                id,
                probe_ok,
                &probe_err,
                ts,
                &exit_group.unwrap_or_default(),
                &exit_node.unwrap_or_default(),
            );
        }
        if let Err(e) = self.save_stability() {
            return Err(e);
        }
        let snap = self.stability_one(id)?;
        Ok(json!({
            "ok": true,
            "id": id,
            "probe_ok": probe_ok,
            "probe_error": probe_err,
            "recorded_at": ts,
            "stability": snap,
        }))
    }

    pub fn stability_record_udp(
        &self,
        id: &str,
        ok: bool,
        err: Option<String>,
        ts: Option<u64>,
    ) -> Result<Value, String> {
        let (kind, _, _) = self
            .channel_meta(id)
            .ok_or_else(|| format!("канал «{}» не найден", id))?;
        if kind != DPI {
            return Err(format!(
                "udp-проба STUN применима только к каналу dpi (kind={})",
                kind
            ));
        }
        let ts = ts.unwrap_or_else(now_unix);
        {
            let mut store = self
                .stability
                .lock()
                .map_err(|_| "stability lock poisoned".to_string())?;
            store.record_probe_udp(id, ok, &err.unwrap_or_default(), ts);
        }
        if let Err(e) = self.save_stability() {
            return Err(e);
        }
        let snap = self.stability_one(id)?;
        Ok(json!({
            "ok": true,
            "id": id,
            "probe_ok": ok,
            "recorded_at": ts,
            "stability": snap,
        }))
    }

    pub fn stability_reset(&self, id: &str) -> Result<Value, String> {
        self.channel_meta(id)
            .ok_or_else(|| format!("канал «{}» не найден", id))?;
        let cleared = {
            let mut store = self
                .stability
                .lock()
                .map_err(|_| "stability lock poisoned".to_string())?;
            store.reset(id)
        };
        self.save_stability()?;
        Ok(json!({"ok": true, "id": id, "cleared": cleared}))
    }

    // ---- node_stability ----

    pub fn node_stability_one(&self, id: &str) -> Result<Value, String> {
        self.channel_meta(id)
            .ok_or_else(|| format!("канал «{}» не найден", id))?;
        let store = self
            .node_stability
            .lock()
            .map_err(|_| "node_stability lock poisoned".to_string())?;
        let mut v = store.snapshot(id, now_unix());
        if let Some(obj) = v.as_object_mut() {
            obj.insert("ok".into(), json!(true));
            obj.insert("id".into(), json!(id));
        }
        Ok(v)
    }

    /// Свежий `/proxies` → пассивная статистика нод → сохранение.
    pub fn refresh_node_stability(&self, id: &str) -> Result<Value, String> {
        let (kind, port, config) = self
            .channel_meta(id)
            .ok_or_else(|| format!("канал «{}» не найден", id))?;
        if !self.is_mihomo_running(id) {
            return Err(format!(
                "канал «{}» не запущен — статистика нод недоступна без живого ядра",
                id
            ));
        }
        let text = self.profile_text(id, &kind, &config)?;
        let mg = match_group(&text)?;
        let secret = secret_from_yaml(&text);
        let full = api_get(
            proxy_channels_core::channels::api_port(port),
            secret.as_deref(),
            "/proxies",
            INGEST_TIMEOUT,
        )?;
        let now = now_unix();
        let (updated, snap) = {
            let mut store = self
                .node_stability
                .lock()
                .map_err(|_| "node_stability lock poisoned".to_string())?;
            let updated = store.ingest_json(id, &full, mg.as_deref(), now);
            let snap = store.snapshot(id, now);
            (updated, snap)
        };
        self.save_node_stability()?;
        Ok(json!({
            "ok": true,
            "id": id,
            "updated": updated,
            "match_group": mg,
            "snapshot": snap,
        }))
    }

    pub fn node_stability_reset(&self, id: &str) -> Result<Value, String> {
        self.channel_meta(id)
            .ok_or_else(|| format!("канал «{}» не найден", id))?;
        {
            let mut store = self
                .node_stability
                .lock()
                .map_err(|_| "node_stability lock poisoned".to_string())?;
            store.reset(id);
        }
        self.save_node_stability()?;
        Ok(json!({"ok": true, "id": id, "cleared": true}))
    }

    // ---- paid_countries (живой выбор страны) ----

    fn live_mihomo_state(
        &self,
        id: &str,
    ) -> Result<(String, u16, Option<String>, Value, Option<String>), String> {
        let (kind, port, config) = self
            .channel_meta(id)
            .ok_or_else(|| format!("канал «{}» не найден", id))?;
        if !self.is_mihomo_running(id) {
            return Err(format!(
                "канал «{}» не запущен — выбор страны доступен только на живом канале",
                id
            ));
        }
        let text = self.profile_text(id, &kind, &config)?;
        let group = match_group(&text)?;
        let secret = secret_from_yaml(&text);
        let api_port = proxy_channels_core::channels::api_port(port);
        let full = api_get(
            api_port,
            secret.as_deref(),
            "/proxies",
            Duration::from_secs(proxy_channels_core::paid_countries::STATE_TIMEOUT_SECS),
        )?;
        let proxies = full
            .get("proxies")
            .cloned()
            .ok_or_else(|| "ответ /proxies без объекта proxies".to_string())?;
        Ok((kind, api_port, group, proxies, secret))
    }

    pub fn paid_countries_list(&self, id: &str) -> Result<Value, String> {
        let (kind, _, group, proxies, _) = self.live_mihomo_state(id)?;
        if kind != PAID {
            return Err(format!(
                "выбор стран реализован для канала paid (kind={})",
                kind
            ));
        }
        let group = group.ok_or_else(|| {
            "в профиле канала не найдено MATCH-правило — группа не определена".to_string()
        })?;
        let now = now_unix();
        let (verdicts, alive, active) = {
            let store = self
                .node_stability
                .lock()
                .map_err(|_| "node_stability lock poisoned".to_string())?;
            (store.node_verdicts(id, now), store.node_alive(id), store.active_node(id))
        };
        let mut st = build_state(&proxies, &group, &verdicts, &alive, active.as_deref())?;
        st["ok"] = json!(true);
        st["id"] = json!(id);
        Ok(st)
    }

    pub fn paid_countries_select(&self, id: &str, name: &str) -> Result<Value, String> {
        let (kind, api_port, group, proxies, secret) = self.live_mihomo_state(id)?;
        if kind != PAID {
            return Err(format!(
                "выбор стран реализован для канала paid (kind={})",
                kind
            ));
        }
        let group = group.ok_or_else(|| {
            "в профиле канала не найдено MATCH-правило — группа не определена".to_string()
        })?;
        let name = name.trim();
        if name.is_empty() {
            return Err("пустое имя страны/ноды".into());
        }
        let all = proxy_channels_core::mihomo_api::group_all(&proxies, &group);
        if !all.iter().any(|x| *x == name) {
            return Err(format!(
                "«{}» нет в списке группы «{}» — выбор отклонён",
                name, group
            ));
        }
        api_put(
            api_port,
            secret.as_deref(),
            &format!("/proxies/{}", enc(&group)),
            json!({"name": name}),
        )?;
        self.paid_countries_list(id)
    }

    pub fn paid_countries_probe(&self, id: &str, name: &str) -> Result<Value, String> {
        let (kind, api_port, group, proxies, secret) = self.live_mihomo_state(id)?;
        if kind != PAID {
            return Err(format!(
                "проба стран реализована для канала paid (kind={})",
                kind
            ));
        }
        let group = group.ok_or_else(|| {
            "в профиле канала не найдено MATCH-правило — группа не определена".to_string()
        })?;
        let name = name.trim();
        let all = proxy_channels_core::mihomo_api::group_all(&proxies, &group);
        if !all.iter().any(|x| *x == name) {
            return Err(format!("«{}» нет в списке группы «{}»", name, group));
        }
        let total = all.len();
        let timeout_ms = proxy_channels_core::paid_countries::PROBE_TIMEOUT_MS;
        let path = format!(
            "/group/{}/delay?url={}&timeout={}",
            enc(name),
            enc(proxy_channels_core::metrics_contract::CHANNEL_PROBE_URL),
            timeout_ms
        );
        let res = api_get_err(
            api_port,
            secret.as_deref(),
            &path,
            Duration::from_millis(timeout_ms as u64 + 5000),
        );
        let now = now_unix();
        let mut out = parse_group_delay(res, total, now);
        if let Some(obj) = out.as_object_mut() {
            obj.insert("ok".into(), json!(true));
            obj.insert("id".into(), json!(id));
            obj.insert("name".into(), json!(name));
        }
        Ok(out)
    }

    // ---- settings / update rollback ----

    pub fn settings_value(&self) -> Value {
        let auto_update = self
            .settings
            .lock()
            .map(|s| s.auto_update)
            .unwrap_or(false);
        json!({
            "ok": true,
            "auto_update": auto_update,
            "update_mode": "external-installer",
            "drain_endpoint": "/api/drain",
            "rollback_files": ["channels.json", "stability.json", "node_stability.json", "settings.json"],
        })
    }

    pub fn set_auto_update(&self, enabled: bool) -> Result<Value, String> {
        let old = {
            let mut s = self
                .settings
                .lock()
                .map_err(|_| "settings lock poisoned".to_string())?;
            let old = s.auto_update;
            s.auto_update = enabled;
            old
        };
        if let Err(e) = self.save_settings() {
            if let Ok(mut s) = self.settings.lock() {
                s.auto_update = old;
            }
            return Err(e);
        }
        Ok(self.settings_value())
    }

    /// Откат файла состояния из `.bak` (строгий whitelist) + перезагрузка
    /// соответствующего in-memory состояния. Живые процессы не трогает.
    pub fn rollback_state_file(&self, name: &str) -> Result<Value, String> {
        let target = match name {
            "channels.json" | "stability.json" | "node_stability.json" | "settings.json" => {
                self.data_dir.join(name)
            }
            other => {
                return Err(format!(
                    "откат файла «{}» запрещён (разрешены: channels.json, stability.json, node_stability.json, settings.json)",
                    other
                ));
            }
        };
        rollback_from_bak(&target)?;
        match name {
            "channels.json" => {
                let reg = load_registry(&self.data_dir)?;
                *self
                    .registry
                    .lock()
                    .map_err(|_| "registry lock poisoned".to_string())? = reg;
            }
            "stability.json" => {
                let st = StabilityStore::load(&target);
                *self
                    .stability
                    .lock()
                    .map_err(|_| "stability lock poisoned".to_string())? = st;
            }
            "node_stability.json" => {
                let st = NodeStabilityStore::load(&target);
                *self
                    .node_stability
                    .lock()
                    .map_err(|_| "node_stability lock poisoned".to_string())? = st;
            }
            "settings.json" => {
                let s = load_settings(&target);
                *self
                    .settings
                    .lock()
                    .map_err(|_| "settings lock poisoned".to_string())? = s;
            }
            _ => unreachable!(),
        }
        Ok(json!({
            "ok": true,
            "file": name,
            "rolled_back": true,
            "note": "живые процессы каналов не перезапускаются",
        }))
    }

    pub fn awg_status(&self) -> Value {
        crate::awg::status(&self.data_dir)
    }

    pub fn is_mihomo_running(&self, id: &str) -> bool {
        let mut map = match self.mihomo.lock() {
            Ok(m) => m,
            Err(_) => return false,
        };
        match map.get_mut(id) {
            Some(c) => c.is_alive(),
            None => false,
        }
    }

    /// Кандидаты автоподъёма при старте демона: enabled=true + kind из
    /// mihomo-семейства (RESTORE_KINDS). dpi/combo/psiphon не выбираются.
    pub fn restore_targets(&self) -> Vec<(String, String)> {
        let reg = match self.registry.lock() {
            Ok(r) => r.clone(),
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        for id in &reg.order {
            let Some(inst) = reg.instances.get(id) else { continue };
            let enabled = inst.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            let kind = inst.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if enabled && RESTORE_KINDS.contains(&kind.as_str()) {
                out.push((id.clone(), kind));
            }
        }
        out
    }

    /// Автоподъём enabled-каналов после старта демона: каждый стартует
    /// независимо, ошибка канала логируется и не роняет демон. dpi
    /// пропускается (его запускает desktop-приложение).
    pub fn restore_enabled_channels(&self) -> Value {
        let targets = self.restore_targets();
        let mut started: Vec<Value> = Vec::new();
        let mut failed: Vec<Value> = Vec::new();
        for (id, kind) in &targets {
            match self.start_mihomo_instance(id) {
                Ok(_) => {
                    log::info!("[RESTORE] канал «{}» (kind {}) поднят", id, kind);
                    started.push(json!({ "id": id, "kind": kind }));
                }
                Err(e) => {
                    log::warn!("[RESTORE] канал «{}» (kind {}) не поднят: {}", id, kind, e);
                    failed.push(json!({ "id": id, "kind": kind, "error": e }));
                }
            }
        }
        json!({
            "attempted": targets.len(),
            "started": started,
            "failed": failed,
        })
    }

    fn set_instance_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        {
            let mut reg = self.registry.lock().map_err(|_| "registry lock poisoned".to_string())?;
            if let Some(inst) = reg.instances.get_mut(id) {
                inst["enabled"] = json!(enabled);
            }
        }
        self.save_registry()
    }

    pub fn combo_status(&self) -> Option<Value> {
        // Arc клонируем под коротким локом и отпускаем его: методы сервера
        // берут собственные локи (policy/last_active) — не держим вложенно.
        let srv = self.combo.lock().ok()?.clone()?;
        if !srv.is_alive() {
            return Some(json!({"alive": false, "fatal": srv.fatal_error()}));
        }
        let st = srv.stats();
        Some(json!({
            "alive": true,
            "port": srv.bound_port(),
            "members": srv.members(),
            "last_active_member": srv.last_active_member(),
            "tcp_connections": st.tcp_connections,
            "udp_associations": st.udp_associations,
            "active_sessions": st.active_sessions,
            "dropped_over_limit": st.dropped_over_limit,
        }))
    }

    fn registry_snapshot(&self) -> serde_json::Map<String, Value> {
        self.registry
            .lock()
            .map(|r| r.instances.clone())
            .unwrap_or_default()
    }

    /// Публичное состояние без секретов.
    pub fn public_state(&self) -> Value {
        let reg = self.registry.lock().map(|r| r.clone()).unwrap_or_default();
        // Конфиги могут содержать личные данные — отдаём только метаданные.
        let mut instances = serde_json::Map::new();
        for (id, inst) in &reg.instances {
            let kind = inst.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            let mihomo_based = proxy_channels_core::channels::descriptor(kind)
                .map(|d| d.has_mihomo_api)
                .unwrap_or(false);
            instances.insert(
                id.clone(),
                json!({
                    "kind": inst.get("kind"),
                    "name": inst.get("name"),
                    "enabled": inst.get("enabled"),
                    "port": inst.get("port"),
                    "slot": inst.get("slot"),
                    "running": if mihomo_based { self.is_mihomo_running(id) } else { false },
                    "has_config": inst.get("config").map(|c| c.as_object().map(|o| !o.is_empty()).unwrap_or(false)).unwrap_or(false),
                    "config": public_config(inst.get("config")),
                }),
            );
        }
        json!({
            "version": reg.version,
            "instances": instances,
            "order": reg.order,
            "pac_instance": reg.pac_instance,
            "combo": self.combo_status(),
            "last_error": self.last_error.lock().ok().and_then(|g| g.clone()),
            "started_at": self.started_at,
            "draining": self.drain.is_draining(),
            "inflight": self.drain.inflight(),
            "auto_update": self.settings.lock().map(|s| s.auto_update).unwrap_or(false),
            "psiphon": self.psiphon_status(),
            "awg": self.awg_status(),
        })
    }

    /// Список адресов нод из живых конфигов (для channel-exclude.txt).
    pub fn endpoints(&self) -> EndpointsResponse {
        let mut entries = Vec::new();
        collect_endpoints(&self.data_dir, &mut entries);
        entries.sort_by(|a, b| (a.host.clone(), a.port, a.channel.clone()).cmp(&(b.host.clone(), b.port, b.channel.clone())));
        entries.dedup_by(|a, b| a.host == b.host && a.port == b.port && a.channel == b.channel);
        let updated = std::fs::metadata(self.data_dir.join("channels.json"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        EndpointsResponse {
            version: 1,
            updated_at: updated,
            endpoints: entries,
        }
    }
}

/// В публичный config отдаём только состав combo; прочие поля могут быть личными.
fn public_config(cfg: Option<&Value>) -> Value {
    match cfg {
        Some(v) => match v.get("members") {
            Some(m) => json!({ "members": m }),
            None => json!({}),
        },
        None => json!({}),
    }
}

fn validate_json_file(path: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("{} не прочитан: {}", path.display(), e))?;
    serde_json::from_str::<Value>(&text)
        .map_err(|e| format!("{} не JSON: {}", path.display(), e))?;
    Ok(())
}

pub(crate) fn load_settings(path: &Path) -> Settings {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            log::warn!(
                "settings.json повреждён ({}), беру дефолты (auto_update=false)",
                e
            );
            Settings::default()
        }),
        Err(_) => Settings::default(),
    }
}

pub(crate) fn load_registry(data_dir: &Path) -> Result<Registry, String> {
    let path = data_dir.join("channels.json");
    match json_store::read_text(&path) {
        Ok(Some(text)) => {
            let value: Value = serde_json::from_str(&text)
                .map_err(|e| format!("channels.json повреждён: {}", e))?;
            if value.get("version").and_then(|v| v.as_u64()).unwrap_or(2) <= 1 {
                let bak = data_dir.join("channels.v1.bak.json");
                let _ = json_store::write_atomic(&bak, &text);
                return Ok(proxy_channels_core::channels::migrate_v1_to_v2(&value));
            }
            Registry::from_value(&value)
        }
        Ok(None) => Ok(Registry::default()),
        Err(e) => Err(format!("{}: {}", path.display(), e)),
    }
}

/// Извлечение host:port из YAML/JSON конфигов каналов без секретов.
pub fn collect_endpoints(data_dir: &Path, out: &mut Vec<EndpointEntry>) {
    let candidates = [
        data_dir.join("proxy.yaml"),
        data_dir.join("reserve_profile.yaml"),
        data_dir.join("paid").join("profile.yaml"),
        data_dir.join("paid_profiles").join("profile.yaml"),
    ];
    for p in candidates {
        if let Ok(text) = std::fs::read_to_string(&p) {
            parse_endpoints_from_text(&text, "paid", out);
        }
    }
    if let Ok(entries) = std::fs::read_dir(data_dir.join("paid")) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file() {
                if let Ok(text) = std::fs::read_to_string(&p) {
                    parse_endpoints_from_text(&text, "paid", out);
                }
            }
        }
    }
}

/// Простой line-парсер `server:`/`host:` + port (YAML mihomo).
/// Публичные адреса, не ключи.
pub fn parse_endpoints_from_text(text: &str, channel: &str, out: &mut Vec<EndpointEntry>) {
    let mut node_hosts: Vec<String> = Vec::new();
    let mut last_port: Option<u16> = None;
    for line in text.lines() {
        let t = line.trim();
        let Some(colon) = t.find(':') else { continue };
        let key = t[..colon].trim().to_ascii_lowercase();
        let rest = &t[colon + 1..];
        match key.as_str() {
            "server" | "host" => {
                // Новый proxy-элемент: сбрасываем привязку предыдущего.
                node_hosts.clear();
                last_port = None;
                if let Some(h) = clean_scalar(rest) {
                    node_hosts.push(h);
                }
            }
            "sni" | "server-name" | "servername" => {
                if let Some(h) = clean_scalar(rest) {
                    if node_hosts.iter().any(|x| x == &h) {
                        continue;
                    }
                    if let Some(port) = last_port {
                        push_if_public(&h, port, channel, out);
                    }
                    node_hosts.push(h);
                }
            }
            "port" => {
                if let Some(port) = clean_scalar(rest).and_then(|p| p.parse::<u16>().ok()) {
                    last_port = Some(port);
                    for h in &node_hosts {
                        push_if_public(h, port, channel, out);
                    }
                }
            }
            _ => {}
        }
    }
}

fn clean_scalar(v: &str) -> Option<String> {
    let v = v.split('#').next()?.trim().trim_matches('"').trim_matches('\'').to_string();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

fn push_if_public(host: &str, port: u16, channel: &str, out: &mut Vec<EndpointEntry>) {
    let h = host.trim();
    if h.is_empty() || h.starts_with("__") || h.contains('{') {
        return;
    }
    if h == "127.0.0.1" || h == "localhost" || h == "::1" {
        return;
    }
    out.push(EndpointEntry {
        host: h.to_ascii_lowercase(),
        port,
        channel: channel.to_string(),
        kind: channel.to_string(),
    });
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_parser_finds_public_hosts_only() {
        let yaml = "proxies:\n  - name: n1\n    type: vless\n    server: 203.0.113.10\n    port: 443\n    uuid: secret\n  - name: n2\n    server: __PRIVATE_KEY__\n    port: 443\n  - name: local\n    server: 127.0.0.1\n    port: 7904\n";
        let mut out = Vec::new();
        parse_endpoints_from_text(yaml, "paid", &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].host, "203.0.113.10");
        assert_eq!(out[0].port, 443);
    }

    #[test]
    fn endpoints_include_sni_domain_from_yaml() {
        let yaml = "proxies:
  - name: n1
    server: 203.0.113.10
    port: 443
    sni: cdn.example.org
    servername: 'Edge.Example.net'
";
        let mut out = Vec::new();
        parse_endpoints_from_text(yaml, "paid", &mut out);
        let hosts: Vec<&str> = out.iter().map(|e| e.host.as_str()).collect();
        assert_eq!(hosts, vec!["203.0.113.10", "cdn.example.org", "edge.example.net"]);
        assert!(out.iter().all(|e| e.port == 443));
    }

    #[test]
    fn create_combo_validates_members_and_persists() {
        let dir = std::env::temp_dir().join(format!(
            "proxy-channels-daemon-create-{}-{}",
            std::process::id(),
            now_unix()
        ));
        // Свой data_dir с готовым токеном: живая миграция из LOCALAPPDATA в тестах не нужна.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("control.token"), "b".repeat(64)).unwrap();
        std::fs::write(dir.join(".migrated-from-dpi-gui"), "schema=2\n").unwrap();
        let st = DaemonState::new(dir.clone(), 20141).unwrap();
        {
            let mut reg = st.registry.lock().unwrap();
            reg.instances.insert("paid".into(), json!({"kind":"paid","port":6546,"config":{}}));
            reg.instances.insert("dpi".into(), json!({"kind":"dpi","port":7903,"config":{}}));
        }
        assert!(st.create_channel("bad", "combo", Some(44619), None, Some(json!({"members":["dpi"]}))).is_err());
        let ok = st.create_channel("combo", "combo", Some(44619), None, Some(json!({"members":["paid"]}))).unwrap();
        assert_eq!(ok["port"], 44619);
        assert_eq!(ok["config"]["members"], json!(["paid"]));
        assert_eq!(st.combo_port("combo"), Some(44619));
        let persisted = std::fs::read_to_string(dir.join("channels.json")).unwrap();
        assert!(persisted.contains("\"combo\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn public_config_strips_secrets() {
        let cfg = json!({"members":["paid"],"uuid":"secret","url":"https://sub?token=x"});
        assert_eq!(public_config(Some(&cfg)), json!({"members":["paid"]}));
    }

    fn restore_state(tag: &str) -> (Arc<DaemonState>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "proxy-channels-daemon-restore-{}-{}-{}",
            tag,
            std::process::id(),
            now_unix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("control.token"), "c".repeat(64)).unwrap();
        std::fs::write(dir.join(".migrated-from-dpi-gui"), "schema=2\n").unwrap();
        let st = DaemonState::new(dir.clone(), 20141).unwrap();
        (st, dir)
    }

    /// Автоподъём выбирает только enabled-каналы mihomo-семейства:
    /// dpi/combo/psiphon и выключенные каналы пропускаются.
    #[test]
    fn restore_targets_selects_enabled_mihomo_family_only() {
        let (st, dir) = restore_state("targets");
        {
            let mut reg = st.registry.lock().unwrap();
            reg.order = vec![
                "paid".into(),
                "pawg".into(),
                "wg".into(),
                "dpi".into(),
                "combo".into(),
                "psiphon".into(),
            ];
            reg.instances.insert("paid".into(), json!({"kind":"paid","port":6546,"enabled":true,"config":{}}));
            reg.instances.insert("pawg".into(), json!({"kind":"pawg","port":7897,"enabled":true,"config":{}}));
            reg.instances.insert("wg".into(), json!({"kind":"wg","port":7904,"enabled":false,"config":{}}));
            reg.instances.insert("dpi".into(), json!({"kind":"dpi","port":7903,"enabled":true,"config":{}}));
            reg.instances.insert("combo".into(), json!({"kind":"combo","port":44619,"enabled":true,"config":{}}));
            reg.instances.insert("psiphon".into(), json!({"kind":"psiphon","port":7905,"enabled":true,"config":{}}));
        }
        let targets = st.restore_targets();
        let ids: Vec<&str> = targets.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["paid", "pawg"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Полный автоподъём без реального mihomo: фейковый engine_path (.bat) +
    /// порт, уже поднятый тестом. paid поднимается, dpi не трогается.
    #[test]
    fn restore_starts_enabled_paid_and_skips_dpi() {
        let (st, dir) = restore_state("run");
        // Порт держит сам тест: заглушке mihomo не нужно реально слушать.
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let fake = dir.join("fake_mihomo.bat");
        std::fs::write(&fake, "@echo off\r\nexit /b 0\r\n").unwrap();
        {
            let mut reg = st.registry.lock().unwrap();
            reg.order = vec!["paid".into(), "dpi".into()];
            reg.instances.insert(
                "paid".into(),
                json!({
                    "kind": "paid",
                    "port": port,
                    "enabled": true,
                    "config": {
                        "engine_path": fake.to_string_lossy(),
                        "config_yaml": "proxies: []\n"
                    }
                }),
            );
            reg.instances.insert(
                "dpi".into(),
                json!({"kind":"dpi","port":7903,"enabled":true,"config":{}}),
            );
        }
        let report = st.restore_enabled_channels();
        assert_eq!(report["attempted"], 1, "отчёт: {}", report);
        assert_eq!(report["started"].as_array().unwrap().len(), 1, "отчёт: {}", report);
        assert_eq!(report["started"][0]["id"], "paid");
        assert!(report["failed"].as_array().unwrap().is_empty(), "отчёт: {}", report);
        assert!(!report.to_string().contains("dpi"), "dpi не должен подниматься: {}", report);
        // enabled-флаг канала сохранён.
        let enabled = st
            .registry
            .lock()
            .unwrap()
            .instances
            .get("paid")
            .and_then(|i| i.get("enabled"))
            .and_then(|v| v.as_bool());
        assert_eq!(enabled, Some(true));
        let _ = st.stop_all_mihomo();
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ошибка одного канала не роняет автоподъём: остальные всё равно стартуют.
    #[test]
    fn restore_logs_failure_and_continues() {
        let (st, dir) = restore_state("fail");
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let fake = dir.join("fake_mihomo.bat");
        std::fs::write(&fake, "@echo off\r\nexit /b 0\r\n").unwrap();
        {
            let mut reg = st.registry.lock().unwrap();
            reg.order = vec!["broken".into(), "paid".into()];
            // У broken нет ни профиля, ни engine_path — старт обязан упасть.
            reg.instances.insert(
                "broken".into(),
                json!({"kind":"paid","port":6546,"enabled":true,"config":{}}),
            );
            reg.instances.insert(
                "paid".into(),
                json!({
                    "kind": "paid",
                    "port": port,
                    "enabled": true,
                    "config": {
                        "engine_path": fake.to_string_lossy(),
                        "config_yaml": "proxies: []\n"
                    }
                }),
            );
        }
        let report = st.restore_enabled_channels();
        assert_eq!(report["attempted"], 2, "отчёт: {}", report);
        assert_eq!(report["failed"].as_array().unwrap().len(), 1, "отчёт: {}", report);
        assert_eq!(report["failed"][0]["id"], "broken");
        assert_eq!(report["started"].as_array().unwrap().len(), 1, "отчёт: {}", report);
        assert_eq!(report["started"][0]["id"], "paid");
        let _ = st.stop_all_mihomo();
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
