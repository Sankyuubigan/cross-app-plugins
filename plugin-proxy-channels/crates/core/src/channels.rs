//! Реестр каналов v2 (ячейки) — чистый домен без файловых глобалов.
//! Файловое хранилище и живое состояние живут в daemon/state.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::combo_policy::MemberKind;

pub const PAID: &str = "paid";
pub const DPI: &str = "dpi";
pub const WG: &str = "wg";
pub const WARP: &str = "warp";
pub const AWG: &str = "awg";
pub const PAWG: &str = "pawg";
pub const PSIPHON: &str = "psiphon";
pub const COMBO: &str = "combo";

pub const MULTI: [&str; 4] = [PAID, WG, PAWG, COMBO];
pub const LEGACY_CANONICAL_SLOTS: u16 = 7;
pub const MAX_SLOTS: u16 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressScope {
    UniversalTunnel,
    HostlistDesync,
}

impl EgressScope {
    pub fn as_str(self) -> &'static str {
        match self {
            EgressScope::UniversalTunnel => "tunnel",
            EgressScope::HostlistDesync => "hostlist_desync",
        }
    }
}

pub struct Descriptor {
    pub id: &'static str,
    pub title: &'static str,
    pub kind: &'static str,
    pub has_socks_port: bool,
    pub has_mihomo_api: bool,
    pub supports_pac: bool,
    pub supports_intercept: bool,
    pub needs: &'static str,
    pub egress_scope: EgressScope,
}

pub const CHANNELS: [Descriptor; 8] = [
    Descriptor { id: PAID, title: "Платный", kind: "paid", has_socks_port: true, has_mihomo_api: true, supports_pac: true, supports_intercept: true, needs: "profile", egress_scope: EgressScope::UniversalTunnel },
    Descriptor { id: DPI, title: "DPI-обход", kind: "dpi", has_socks_port: true, has_mihomo_api: false, supports_pac: false, supports_intercept: true, needs: "dpi_profile", egress_scope: EgressScope::HostlistDesync },
    Descriptor { id: WG, title: "WG через WARP MASQUE", kind: "wg", has_socks_port: true, has_mihomo_api: true, supports_pac: true, supports_intercept: true, needs: "wg_creds", egress_scope: EgressScope::UniversalTunnel },
    Descriptor { id: WARP, title: "WARP (Cloudflare)", kind: "warp", has_socks_port: true, has_mihomo_api: true, supports_pac: true, supports_intercept: true, needs: "warp_account", egress_scope: EgressScope::UniversalTunnel },
    Descriptor { id: AWG, title: "WARP AWG", kind: "awg", has_socks_port: true, has_mihomo_api: true, supports_pac: true, supports_intercept: true, needs: "awg_account", egress_scope: EgressScope::UniversalTunnel },
    Descriptor { id: PAWG, title: "AWG Proton WARP", kind: "pawg", has_socks_port: true, has_mihomo_api: true, supports_pac: true, supports_intercept: true, needs: "pawg", egress_scope: EgressScope::UniversalTunnel },
    Descriptor { id: PSIPHON, title: "Psiphon", kind: "psiphon", has_socks_port: true, has_mihomo_api: true, supports_pac: true, supports_intercept: true, needs: "psiphon", egress_scope: EgressScope::UniversalTunnel },
    Descriptor { id: COMBO, title: "Комбо", kind: "combo", has_socks_port: true, has_mihomo_api: false, supports_pac: false, supports_intercept: true, needs: "combo_members", egress_scope: EgressScope::UniversalTunnel },
];

pub fn descriptor(kind: &str) -> Option<&'static Descriptor> {
    CHANNELS.iter().find(|d| d.id == kind)
}

pub fn is_multi(kind: &str) -> bool {
    MULTI.contains(&kind)
}

pub fn title_of(kind: &str) -> &'static str {
    descriptor(kind).map(|d| d.title).unwrap_or("Канал")
}

pub const DPI_DEFAULT_SOCKS_PORT: u16 = 7903;
pub const COMBO_DEFAULT_PORT: u16 = 7904;

pub fn canonical_slot(kind: &str) -> Option<u16> {
    CHANNELS
        .iter()
        .take(LEGACY_CANONICAL_SLOTS as usize)
        .position(|d| d.id == kind)
        .map(|i| i as u16)
}

pub fn default_port(kind: &str) -> u16 {
    if kind == DPI {
        return DPI_DEFAULT_SOCKS_PORT;
    }
    if kind == COMBO {
        return COMBO_DEFAULT_PORT;
    }
    const ORDER: [&str; 6] = [PAID, WARP, AWG, PAWG, WG, PSIPHON];
    ORDER
        .iter()
        .position(|x| *x == kind)
        .map(|i| 7897 + i as u16)
        .unwrap_or(7897)
}

pub fn api_port(port: u16) -> u16 {
    port.saturating_add(1200)
}

/// v2-состояние реестра.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Registry {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub instances: serde_json::Map<String, Value>,
    #[serde(default)]
    pub order: Vec<String>,
    #[serde(default)]
    pub pac_instance: String,
}

fn default_version() -> u32 {
    2
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            version: 2,
            instances: serde_json::Map::new(),
            order: Vec::new(),
            pac_instance: String::new(),
        }
    }
}

impl Registry {
    pub fn from_value(v: &Value) -> Result<Self, String> {
        let reg: Registry = serde_json::from_value(v.clone())
            .map_err(|e| format!("channels.json: {}", e))?;
        if reg.version > 2 {
            return Err(format!(
                "channels.json версии {} новее поддерживаемой (2)",
                reg.version
            ));
        }
        Ok(reg)
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({ "version": 2, "instances": {}, "order": [] }))
    }

    pub fn kind_of(&self, id: &str) -> Option<String> {
        self.instances
            .get(id)
            .and_then(|v| v.get("kind"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| descriptor(id).map(|d| d.id.to_string()))
    }

    pub fn descriptor_of(&self, id: &str) -> Option<&'static Descriptor> {
        descriptor(&self.kind_of(id)?)
    }

    pub fn member_kind(&self, id: &str) -> Option<MemberKind> {
        let kind = self.kind_of(id)?;
        match kind.as_str() {
            COMBO => Some(MemberKind::Combo),
            DPI => Some(MemberKind::Dpi),
            _ => match descriptor(&kind)?.egress_scope {
                EgressScope::UniversalTunnel => Some(MemberKind::Universal),
                EgressScope::HostlistDesync => Some(MemberKind::Dpi),
            },
        }
    }

    /// Первый свободный слот начиная с LEGACY_CANONICAL_SLOTS.
    pub fn allocate_slot(&self, id: &str, kind: &str) -> Result<u16, String> {
        if let Some(slot) = self
            .instances
            .get(id)
            .and_then(|v| v.get("slot"))
            .and_then(|v| v.as_u64())
        {
            if slot < MAX_SLOTS as u64 {
                return Ok(slot as u16);
            }
        }
        if !is_multi(kind) {
            if let Some(slot) = canonical_slot(kind) {
                return Ok(slot);
            }
        }
        let used: std::collections::HashSet<u16> = self
            .instances
            .iter()
            .filter(|(k, _)| k.as_str() != id)
            .filter_map(|(_, v)| v.get("slot").and_then(|s| s.as_u64()).map(|s| s as u16))
            .collect();
        (LEGACY_CANONICAL_SLOTS..MAX_SLOTS)
            .find(|s| !used.contains(s))
            .ok_or_else(|| "свободных relay-слотов не осталось".to_string())
    }

    pub fn validate_port(&self, id: &str, port: u16) -> Result<(), String> {
        let desc = self
            .descriptor_of(id)
            .ok_or_else(|| format!("неизвестный канал «{}»", id))?;
        crate::ports::is_reserved_port(port, desc.has_mihomo_api)?;
        for (other_id, inst) in &self.instances {
            if other_id == id {
                continue;
            }
            if inst.get("port").and_then(|v| v.as_u64()) == Some(port as u64) {
                return Err(format!("порт {} уже занят каналом «{}»", port, other_id));
            }
            if desc.has_mihomo_api
                && inst.get("port").and_then(|v| v.as_u64()) == Some(api_port(port) as u64)
            {
                return Err(format!("API-порт {} уже занят каналом «{}»", api_port(port), other_id));
            }
            if let Some(other_port) = inst.get("port").and_then(|v| v.as_u64()) {
                let other_has_api = inst
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .and_then(descriptor)
                    .map(|d| d.has_mihomo_api)
                    .unwrap_or(false);
                if other_has_api && api_port(other_port as u16) == port {
                    return Err(format!("порт {} — API-порт канала «{}»", port, other_id));
                }
            }
        }
        Ok(())
    }

    pub fn combo_members_from_config(config: &Value) -> Result<Vec<String>, String> {
        let arr = config
            .get("members")
            .ok_or_else(|| "комбо: в config нет списка members".to_string())?
            .as_array()
            .ok_or_else(|| "комбо: config.members должен быть массивом id каналов".to_string())?;
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            let s = v
                .as_str()
                .ok_or_else(|| "комбо: каждый элемент members должен быть строкой id".to_string())?;
            out.push(s.trim().to_string());
        }
        Ok(out)
    }

    pub fn validate_combo_config(
        &self,
        owner_id: Option<&str>,
        config: &Value,
    ) -> Result<Vec<String>, String> {
        let members = Self::combo_members_from_config(config)?;
        if let Some(owner) = owner_id {
            if members.iter().any(|m| m == owner) {
                return Err("комбо: канал не может быть участником самого себя".into());
            }
        }
        crate::combo_policy::validate_combo_members(&members, |id| self.member_kind(id))?;
        Ok(members)
    }

    /// Валидные универсальные участники combo (без требования живости).
    pub fn valid_universal_members(&self, owner_id: &str, config: &Value) -> Vec<String> {
        let Some(arr) = config.get("members").and_then(|v| v.as_array()) else {
            return Vec::new();
        };
        let mut out: Vec<String> = Vec::new();
        for m in arr.iter().filter_map(|v| v.as_str().map(str::trim)) {
            if m.is_empty() || m == owner_id || out.iter().any(|x| x == m) {
                continue;
            }
            if self.member_kind(m) == Some(MemberKind::Universal) {
                out.push(m.to_string());
            }
        }
        out
    }
}

/// Однократная (идемпотентная) миграция channels.json v1 → v2 в памяти.
pub fn migrate_v1_to_v2(v1: &Value) -> Registry {
    let mut reg = Registry::default();
    if let Some(enabled) = v1.get("enabled").and_then(|v| v.as_object()) {
        for (kind, on) in enabled {
            if descriptor(kind).is_none() {
                continue;
            }
            let port = default_port(kind);
            reg.instances.insert(
                kind.clone(),
                json!({
                    "kind": kind,
                    "name": title_of(kind),
                    "enabled": on.as_bool().unwrap_or(false),
                    "port": port,
                    "intercept": false,
                    "slot": canonical_slot(kind).unwrap_or(LEGACY_CANONICAL_SLOTS),
                    "config": {}
                }),
            );
            reg.order.push(kind.clone());
        }
    }
    if let Some(active) = v1.get("active").and_then(|v| v.as_str()) {
        if reg.instances.contains_key(active) {
            reg.pac_instance = active.to_string();
        }
    }
    reg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors_and_defaults_match_contract() {
        let d = descriptor(COMBO).expect("combo");
        assert_eq!(d.kind, "combo");
        assert!(!d.has_mihomo_api);
        assert!(!d.supports_pac);
        assert_eq!(default_port(COMBO), 7904);
        assert_eq!(default_port(DPI), 7903);
        assert_eq!(default_port(PAID), 7897);
        assert_eq!(api_port(7897), 9097);
        assert_eq!(canonical_slot(COMBO), None);
        assert_eq!(canonical_slot(PAID), Some(0));
    }

    #[test]
    fn combo_gets_first_free_slot_from_7() {
        let mut reg = Registry::default();
        reg.instances.insert(
            "paid-2".into(),
            json!({"kind":"paid","port":7950,"slot":7,"config":{}}),
        );
        assert_eq!(reg.allocate_slot("combo", COMBO).unwrap(), 8);
    }

    #[test]
    fn combo_validation_is_strict() {
        let mut reg = Registry::default();
        reg.instances.insert("paid".into(), json!({"kind":"paid","port":7897,"slot":0,"config":{}}));
        reg.instances.insert("wg".into(), json!({"kind":"wg","port":7899,"slot":2,"config":{}}));
        reg.instances.insert("dpi".into(), json!({"kind":"dpi","port":7903,"slot":1,"config":{}}));
        reg.instances.insert("combo".into(), json!({"kind":"combo","port":7904,"slot":8,"config":{}}));

        let ok = reg.validate_combo_config(Some("combo"), &json!({"members":["paid","wg"]})).unwrap();
        assert_eq!(ok, vec!["paid", "wg"]);
        assert!(reg.validate_combo_config(Some("combo"), &json!({})).is_err());
        assert!(reg.validate_combo_config(Some("combo"), &json!({"members":"paid"})).is_err());
        assert!(reg.validate_combo_config(Some("combo"), &json!({"members":[]})).is_err());
        assert!(reg.validate_combo_config(Some("combo"), &json!({"members":["paid","paid"]})).is_err());
        assert!(reg.validate_combo_config(Some("combo"), &json!({"members":["combo"]})).is_err());
        assert!(reg.validate_combo_config(Some("combo"), &json!({"members":["dpi"]})).is_err());
        assert!(reg.validate_combo_config(None, &json!({"members":["paid"]})).is_ok());
    }

    #[test]
    fn port_conflicts_rejected() {
        let mut reg = Registry::default();
        reg.instances.insert("paid".into(), json!({"kind":"paid","port":7897,"config":{}}));
        assert!(reg.validate_port("combo", 7897).is_err());
        assert!(reg.validate_port("combo", 9097).is_err());
        assert!(reg.validate_port("combo", 7904).is_ok());
        assert!(reg.validate_port("combo", crate::ports::PAC_PORT).is_err());
    }

    #[test]
    fn v1_migration_produces_v2() {
        let v1 = json!({"enabled":{"paid":true,"combo":true},"active":"paid"});
        let reg = migrate_v1_to_v2(&v1);
        assert_eq!(reg.version, 2);
        assert_eq!(reg.instances.len(), 2);
        assert_eq!(reg.pac_instance, "paid");
        assert_eq!(reg.instances["paid"]["kind"], "paid");
    }
}
