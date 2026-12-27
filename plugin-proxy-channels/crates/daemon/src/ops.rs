//! Операции каналов, добавленные для Тикета 6 (desktop ProxyHydra → тонкий
//! клиент демона): rename / delete / bind_config / intercept / pac /
//! paid create|replace|refresh / fix_system / reload реестра с диска.
//!
//! Семантика и тексты ошибок повторяют desktop-реализацию
//! (`dpi_gui/src-tauri/src/channels.rs`, `proxy_core.rs`), чтобы UI не заметил
//! переезда на демон. Формат ответа — как у существующих роутов демона:
//! `{"ok": true, ...поля операции}`; операции, которые в desktop возвращают
//! `channels::state()`, дополнительно несут `"state": public_state()`
//! (те же ключи, что `GET /api/state`) — клиенту не нужен второй запрос.

use serde_json::{json, Map, Value};
use std::path::Path;

use proxy_channels_core::channels as ch;
use proxy_channels_core::subscription;

use crate::state::{now_unix, DaemonState};

const MAX_NAME_LEN: usize = 48;

/// Проверка имени канала — дословно из dpi_gui `channels::validate_name`.
fn validate_name(instances: &Map<String, Value>, name: &str, except_id: Option<&str>) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("имя канала не может быть пустым".into());
    }
    if name.chars().count() > MAX_NAME_LEN {
        return Err(format!("имя канала длиннее {} символов", MAX_NAME_LEN));
    }
    for (id, inst) in instances {
        if Some(id.as_str()) == except_id {
            continue;
        }
        if inst.get("name").and_then(|v| v.as_str()).map(str::trim) == Some(name) {
            return Err(format!("имя «{}» уже занято каналом «{}»", name, id));
        }
    }
    Ok(name.to_string())
}

impl DaemonState {
    /// `POST /api/channels/reload` — перечитать channels.json (и связанные
    /// json-store файлы: settings/stability/node_stability) с диска в живой
    /// реестр. Идемпотентно; битый файл — честная ошибка, процесс не падает.
    pub fn reload_registry(&self) -> Result<Value, String> {
        let fresh = crate::state::load_registry(&self.data_dir)?;
        let mut reg = self
            .registry
            .lock()
            .map_err(|_| "registry lock poisoned".to_string())?;
        let count = fresh.instances.len();
        *reg = fresh;
        drop(reg);
        // Связанные json-store файлы: перечитываем теми же загрузчиками, что и
        // при старте демона — после миграции данных с диска подхватывается всё.
        let settings = crate::state::load_settings(&self.data_dir.join("settings.json"));
        if let Ok(mut s) = self.settings.lock() {
            *s = settings;
        }
        if let Ok(mut st) = self.stability.lock() {
            *st = proxy_channels_core::stability::StabilityStore::load(
                &self.data_dir.join("stability.json"),
            );
        }
        if let Ok(mut ns) = self.node_stability.lock() {
            *ns = proxy_channels_core::node_stability::NodeStabilityStore::load(
                &self.data_dir.join("node_stability.json"),
            );
        }
        Ok(json!({
            "ok": true,
            "reloaded": true,
            "channels": count,
            "state": self.public_state(),
        }))
    }

    /// `PUT /api/channels/:id/rename` — переименование (dpi_gui
    /// `rename_instance`).
    pub fn rename_channel(&self, id: &str, name: &str) -> Result<Value, String> {
        let name = {
            let mut reg = self
                .registry
                .lock()
                .map_err(|_| "registry lock poisoned".to_string())?;
            let name = validate_name(&reg.instances, name, Some(id))?;
            let inst = reg
                .instances
                .get_mut(id)
                .ok_or_else(|| format!("канал «{}» не найден", id))?;
            inst["name"] = json!(name);
            name
        };
        self.save_registry()?;
        Ok(json!({
            "ok": true,
            "id": id,
            "name": name,
            "state": self.public_state(),
        }))
    }

    /// `DELETE /api/channels/:id` — удаление канала: остановить движок, убрать
    /// из реестра, сохранить channels.json (dpi_gui `remove_instance`).
    /// Гварды как в desktop: PAC-канал и участник комбо не удаляются молча.
    pub fn delete_channel(&self, id: &str) -> Result<Value, String> {
        // 1. Останавливаем движок канала (если запущен) — до гвардов, чтобы
        //    повторный delete после сбоя не оставлял висячий процесс.
        if self.is_mihomo_running(id) {
            self.stop_mihomo_instance(id)?;
        }
        let mut reg = self
            .registry
            .lock()
            .map_err(|_| "registry lock poisoned".to_string())?;
        let kind = reg
            .kind_of(id)
            .ok_or_else(|| format!("канал «{}» не найден", id))?;
        if reg.pac_instance == id {
            return Err(format!(
                "канал «{}» назначен PAC-каналом — сначала снимите PAC",
                id
            ));
        }
        for (other_id, other) in &reg.instances {
            let members = other
                .get("config")
                .and_then(|c| c.get("members"))
                .and_then(|m| m.as_array())
                .cloned()
                .unwrap_or_default();
            if members.iter().any(|m| m.as_str() == Some(id)) {
                return Err(format!(
                    "канал «{}» используется комбо «{}» — сначала уберите его из комбо",
                    id, other_id
                ));
            }
        }
        reg.instances.remove(id);
        reg.order.retain(|x| x != id);
        drop(reg);
        // Платный канал: убираем его файлы профиля/меты, как
        // `remove_paid_channel_storage` в desktop.
        if kind == ch::PAID {
            let dir = self.data_dir.join("paid_channels");
            for ext in ["yaml", "json"] {
                let p = dir.join(format!("{}.{}", id, ext));
                match std::fs::remove_file(&p) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("не удалить {}: {}", p.display(), e)),
                }
            }
        }
        self.save_registry()?;
        Ok(json!({
            "ok": true,
            "id": id,
            "state": self.public_state(),
        }))
    }

    /// `PUT /api/channels/:id/bind_config` — привязка конфига
    /// (dpi_gui `bind_config`): `inst.config[key] = value`; для комбо
    /// members проходят валидацию `validate_combo_config`.
    pub fn bind_config(&self, id: &str, key: &str, value: Value) -> Result<Value, String> {
        let key = key.trim();
        if key.is_empty() {
            return Err("пустой ключ конфига".into());
        }
        {
            let mut reg = self
                .registry
                .lock()
                .map_err(|_| "registry lock poisoned".to_string())?;
            let kind = reg.kind_of(id).ok_or_else(|| format!("канал «{}» не найден", id))?;
            if kind == ch::COMBO && key == "members" {
                let cfg = json!({ "members": value });
                let members = reg.validate_combo_config(Some(id), &cfg)?;
                let inst = reg.instances.get_mut(id).unwrap();
                inst["config"]["members"] = json!(members);
            } else {
                let inst = reg
                    .instances
                    .get_mut(id)
                    .ok_or_else(|| format!("канал «{}» не найден", id))?;
                inst["config"][key] = value;
            }
        }
        self.save_registry()?;
        Ok(json!({
            "ok": true,
            "id": id,
            "key": key,
            "state": self.public_state(),
        }))
    }

    /// `PUT /api/channels/:id/intercept` — настройка перехвата
    /// (dpi_gui `set_intercept`): только существующий инстанс с
    /// `supports_intercept`. Проверки «сконфигурирован» НЕТ — как в оригинале
    /// (перехват можно включить заранее, до ввода данных канала).
    pub fn set_intercept(&self, id: &str, on: bool) -> Result<Value, String> {
        {
            let mut reg = self
                .registry
                .lock()
                .map_err(|_| "registry lock poisoned".to_string())?;
            let desc = reg
                .descriptor_of(id)
                .ok_or_else(|| format!("канал «{}» не найден", id))?;
            if !desc.supports_intercept {
                return Err(format!("канал «{}» не поддерживает перехват", id));
            }
            let inst = reg
                .instances
                .get_mut(id)
                .ok_or_else(|| format!("канал «{}» не найден", id))?;
            inst["intercept"] = json!(on);
        }
        self.save_registry()?;
        Ok(json!({
            "ok": true,
            "id": id,
            "intercept": on,
            "state": self.public_state(),
        }))
    }

    /// `PUT /api/channels/:id/pac` и `PUT /api/channels/pac` — назначить канал
    /// PAC-каналом (dpi_gui `set_pac`): только существующий инстанс с
    /// `supports_pac`. Проверки «сконфигурирован» НЕТ — как в оригинале
    /// (PAC можно назначить заранее, до ввода данных канала).
    ///
    /// Пустой id (после trim) — это штатный путь desktop-UI «выключить
    /// PAC-подхват» (`ChannelTab.tsx` → `channel_set_pac { id: "" }` →
    /// `channels::set_pac("")`): `pac_instance` сбрасывается в "" без
    /// валидации канала. В пути URL пустой id невыразим, поэтому для этого
    /// случая есть статический роут `PUT /api/channels/pac` с телом `{"id":""}`.
    pub fn set_pac(&self, id: &str) -> Result<Value, String> {
        let id = id.trim();
        if id.is_empty() {
            {
                let mut reg = self
                    .registry
                    .lock()
                    .map_err(|_| "registry lock poisoned".to_string())?;
                reg.pac_instance = String::new();
            }
            self.save_registry()?;
            return Ok(json!({
                "ok": true,
                "id": "",
                "pac_instance": "",
                "state": self.public_state(),
            }));
        }
        {
            let mut reg = self
                .registry
                .lock()
                .map_err(|_| "registry lock poisoned".to_string())?;
            let desc = reg
                .descriptor_of(id)
                .ok_or_else(|| format!("канал «{}» не найден", id))?;
            if !desc.supports_pac {
                return Err(format!("канал «{}» не может быть PAC-каналом", id));
            }
            if !reg.instances.contains_key(id) {
                return Err(format!("канал «{}» не найден", id));
            }
            reg.pac_instance = id.to_string();
        }
        self.save_registry()?;
        Ok(json!({
            "ok": true,
            "id": id,
            "pac_instance": id,
            "state": self.public_state(),
        }))
    }

    /// `POST /api/channels/:id/fix_system` — починка системных настроек
    /// (dpi_gui `channel_fix_system`): убить чужие mihomo.exe, снять
    /// осиротевшие fakeip-маршруты 198.18.0.0/15, сбросить DNS-кэш.
    /// Возвращает список строк-отчёт (как desktop `Vec<String>`).
    pub fn fix_system(&self, id: &str) -> Result<Value, String> {
        {
            let reg = self
                .registry
                .lock()
                .map_err(|_| "registry lock poisoned".to_string())?;
            if !reg.instances.contains_key(id) {
                return Err(format!("канал «{}» не найден", id));
            }
        }
        let mut lines: Vec<String> = Vec::new();

        // 1. Чужие mihomo.exe: наши дети живут в self.mihomo/self.psiphon —
        //    их не трогаем, остальных убиваем.
        let own: std::collections::HashSet<u32> = {
            let mut set = std::collections::HashSet::new();
            if let Ok(map) = self.mihomo.lock() {
                for c in map.values() {
                    set.insert(c.id());
                }
            }
            if let Ok(guard) = self.psiphon.lock() {
                if let Some(c) = guard.as_ref() {
                    set.insert(c.id());
                }
            }
            set
        };
        if let Ok(out) = run("tasklist", &["/FI", "IMAGENAME eq mihomo.exe", "/FO", "CSV", "/NH"]) {
            for line in out.lines() {
                let line = line.trim();
                if !line.contains("mihomo.exe") {
                    continue;
                }
                let pid = line
                    .split(',')
                    .nth(1)
                    .and_then(|p| p.trim_matches('"').parse::<u32>().ok());
                if let Some(pid) = pid {
                    if own.contains(&pid) {
                        continue;
                    }
                    if run("taskkill", &["/F", "/PID", &pid.to_string()]).is_ok() {
                        lines.push(format!("убит чужой процесс mihomo.exe (pid {})", pid));
                    }
                }
            }
        }

        // 2. Осиротевшие fakeip-маршруты (198.18.0.0/15) — как
        //    `cleanup_stale_fakeip` в desktop: route print → route delete.
        if let Ok(out) = run("route", &["print", "-4"]) {
            let mut seen = std::collections::HashSet::new();
            for line in out.lines() {
                let line = line.trim();
                if !line.starts_with("198.18.") {
                    continue;
                }
                let dest = line.split_whitespace().next().unwrap_or("");
                if dest.is_empty() || !seen.insert(dest.to_string()) {
                    continue;
                }
                if run("route", &["delete", dest]).is_ok() {
                    lines.push(format!("удалён осиротевший fakeip-маршрут {}", dest));
                }
            }
        }

        // 3. DNS-кэш.
        if run("ipconfig", &["/flushdns"]).is_ok() {
            lines.push("DNS-кэш сброшен".to_string());
        }

        if lines.is_empty() {
            lines.push("системных проблем не найдено".to_string());
        }
        Ok(json!({ "ok": true, "id": id, "lines": lines }))
    }

    /// `POST /api/paid/:id/create` — создать платный канал из подписки
    /// (dpi_gui `paid_channel_create`): id = базовый id канала, тело
    /// `{name?, input?, path?}`; input — URL или текст подписки, path — файл.
    pub fn paid_create(&self, id: &str, body: &Value) -> Result<Value, String> {
        let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("Платный");
        let (yaml, nodes, warnings, source) = self.subscription_payload(body)?;
        let dir = self.data_dir.join("paid_channels");
        std::fs::create_dir_all(&dir).map_err(|e| format!("paid_channels: {}", e))?;
        let yaml_path = dir.join(format!("{}.yaml", id));
        json_store::write_atomic(&yaml_path, &yaml).map_err(|e| format!("{}: {}", yaml_path.display(), e))?;
        let meta = json!({
            "name": name,
            "url": source,
            "nodes": nodes,
            "updated_at": now_unix(),
        });
        let meta_path = dir.join(format!("{}.json", id));
        json_store::write_atomic(&meta_path, &serde_json::to_string_pretty(&meta).unwrap())
            .map_err(|e| format!("{}: {}", meta_path.display(), e))?;
        let created = self.create_channel(id, ch::PAID, None, Some(name.to_string()), Some(json!({})))?;
        Ok(json!({
            "ok": true,
            "id": id,
            "name": name,
            "nodes": nodes,
            "warnings": warnings,
            "port": created.get("port").cloned().unwrap_or(Value::Null),
            "slot": created.get("slot").cloned().unwrap_or(Value::Null),
            "state": self.public_state(),
        }))
    }

    /// `POST /api/paid/:id/replace` — заменить подписку существующего
    /// платного канала (dpi_gui `paid_channel_replace`).
    pub fn paid_replace(&self, id: &str, body: &Value) -> Result<Value, String> {
        {
            let reg = self
                .registry
                .lock()
                .map_err(|_| "registry lock poisoned".to_string())?;
            let kind = reg.kind_of(id).ok_or_else(|| format!("канал «{}» не найден", id))?;
            if kind != ch::PAID {
                return Err(format!("канал «{}» не платный", id));
            }
        }
        let (yaml, nodes, warnings, source) = self.subscription_payload(body)?;
        let dir = self.data_dir.join("paid_channels");
        let yaml_path = dir.join(format!("{}.yaml", id));
        json_store::write_atomic(&yaml_path, &yaml).map_err(|e| format!("{}: {}", yaml_path.display(), e))?;
        let meta_path = dir.join(format!("{}.json", id));
        let mut meta = read_meta(&meta_path);
        meta["url"] = json!(source);
        meta["nodes"] = json!(nodes);
        meta["updated_at"] = json!(now_unix());
        json_store::write_atomic(&meta_path, &serde_json::to_string_pretty(&meta).unwrap())
            .map_err(|e| format!("{}: {}", meta_path.display(), e))?;
        Ok(json!({
            "ok": true,
            "id": id,
            "nodes": nodes,
            "warnings": warnings,
            "state": self.public_state(),
        }))
    }

    /// `POST /api/paid/:id/refresh` — обновить подписку по сохранённому URL
    /// (dpi_gui `paid_channel_refresh`).
    pub fn paid_refresh(&self, id: &str) -> Result<Value, String> {
        // Сначала реестр: чужой id — 404 «не найден», а не «нет URL».
        {
            let reg = self
                .registry
                .lock()
                .map_err(|_| "registry lock poisoned".to_string())?;
            let kind = reg.kind_of(id).ok_or_else(|| format!("канал «{}» не найден", id))?;
            if kind != ch::PAID {
                return Err(format!("канал «{}» не платный", id));
            }
        }
        let dir = self.data_dir.join("paid_channels");
        let meta_path = dir.join(format!("{}.json", id));
        let meta = read_meta(&meta_path);
        let url = meta
            .get("url")
            .and_then(|v| v.as_str())
            .filter(|u| !u.trim().is_empty())
            .ok_or_else(|| format!("у канала «{}» не сохранён URL подписки", id))?;
        let raw = self.fetch_subscription(url)?;
        let (yaml, nodes, warnings) = decode_profile(&raw)?;
        let yaml_path = dir.join(format!("{}.yaml", id));
        json_store::write_atomic(&yaml_path, &yaml).map_err(|e| format!("{}: {}", yaml_path.display(), e))?;
        let mut meta = meta;
        meta["nodes"] = json!(nodes);
        meta["updated_at"] = json!(now_unix());
        json_store::write_atomic(&meta_path, &serde_json::to_string_pretty(&meta).unwrap())
            .map_err(|e| format!("{}: {}", meta_path.display(), e))?;
        Ok(json!({
            "ok": true,
            "id": id,
            "nodes": nodes,
            "warnings": warnings,
            "state": self.public_state(),
        }))
    }

    /// Тело create/replace: `input` (URL или текст) либо `path` (файл) →
    /// валидный mihomo-профиль. URL качаем: сначала напрямую, затем через
    /// socks-порты живых каналов (как перебор прокси-кандидатов в desktop).
    fn subscription_payload(&self, body: &Value) -> Result<(String, usize, Vec<String>, String), String> {
        if let Some(path) = body.get("path").and_then(|v| v.as_str()).filter(|p| !p.trim().is_empty()) {
            let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {}", path, e))?;
            let (yaml, nodes, warnings) = decode_profile(&raw)?;
            return Ok((yaml, nodes, warnings, path.to_string()));
        }
        let input = body
            .get("input")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "нужен input (URL или текст подписки) либо path (файл)".to_string())?;
        let trimmed = input.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let raw = self.fetch_subscription(trimmed)?;
            let (yaml, nodes, warnings) = decode_profile(&raw)?;
            return Ok((yaml, nodes, warnings, trimmed.to_string()));
        }
        let (yaml, nodes, warnings) = decode_profile(trimmed)?;
        Ok((yaml, nodes, warnings, String::new()))
    }

    /// Скачивание подписки: прямой запрос, затем через socks живых каналов.
    fn fetch_subscription(&self, url: &str) -> Result<String, String> {
        let direct = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(25))
            .user_agent("clash-verge/1.7.7")
            .build()
            .map_err(|e| e.to_string())?;
        match fetch_with(&direct, url) {
            Ok(t) => return Ok(t),
            Err(e) => log::warn!("подписка напрямую не скачалась ({}), пробую через живые каналы", e),
        }
        let ports: Vec<u16> = {
            let reg = self
                .registry
                .lock()
                .map_err(|_| "registry lock poisoned".to_string())?;
            reg.instances
                .values()
                .filter_map(|v| v.get("port").and_then(|p| p.as_u64()).map(|p| p as u16))
                .collect()
        };
        let mut last = String::new();
        for port in ports {
            if !self.port_alive(port) {
                continue;
            }
            let proxy = format!("socks5://127.0.0.1:{}", port);
            let client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(25))
                .user_agent("clash-verge/1.7.7")
                .proxy(reqwest::Proxy::all(&proxy).map_err(|e| e.to_string())?)
                .build()
                .map_err(|e| e.to_string())?;
            match fetch_with(&client, url) {
                Ok(t) => return Ok(t),
                Err(e) => last = e,
            }
        }
        Err(format!("подписка не скачалась: {}", if last.is_empty() { "нет живых прокси-каналов".into() } else { last }))
    }

    fn port_alive(&self, port: u16) -> bool {
        std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            std::time::Duration::from_millis(300),
        )
        .is_ok()
    }
}

fn fetch_with(client: &reqwest::blocking::Client, url: &str) -> Result<String, String> {
    let resp = client.get(url).send().map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let bytes = resp.bytes().map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

/// Декодирование подписки (base64/uri-list/mihomo-yaml) в профиль.
/// happ://-ссылки (шифрованные) демоном не поддерживаются — честная ошибка.
fn decode_profile(raw: &str) -> Result<(String, usize, Vec<String>), String> {
    if raw.trim_start().starts_with("happ://") {
        return Err("happ://-ссылки не поддерживаются демоном — импортируйте её в desktop".into());
    }
    if subscription::looks_like_mihomo(raw) {
        return Ok((raw.trim().to_string(), 0, vec!["готовый mihomo-профиль использован как есть".into()]));
    }
    let decoded = subscription::decode_body(raw)?;
    let built = subscription::build_profile(&decoded)?;
    if built.nodes == 0 {
        return Err("в подписке не найдено ни одного узла".into());
    }
    Ok((built.yaml, built.nodes, built.warnings))
}

fn read_meta(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}))
}

fn run(exe: &str, args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new(exe)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("{} exit {}", exe, out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}
