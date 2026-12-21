//! CRUD комбо релеев (`/api/relay/combos*`).
//!
//! Пространство имён релеев единое: слоты (`relays`) ∪ комбо (`relay_combos`)
//! ∪ зарезервированное `__default__`. Комбо — упорядоченная цепочка слотов с
//! failover; вложенность запрещена. Состав проверяет
//! [`RelayComboConfig::validate`] тем же кодом, что и загрузка конфига, поэтому
//! второй правды о валидности нет.
//!
//! ## Повисшие/битые ссылки
//!
//! Дверь пользователя строже барьера конфига: сохранить комбо, в котором слот
//! отсутствует, воркер без корректного URL или прокси с битой спекой, нельзя —
//! это почти всегда опечатка/недостройка, а не осознанное состояние.
//!
//! ## TOCTOU
//!
//! Ранняя проверка по снимку даёт быстрый 400, но **решающая** проверка идёт
//! внутри [`AppState::update_config`] по актуальному конфигу: иначе слот мог
//! исчезнуть между чтением и записью.

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use cloud_routers_core::config::{relay_base_url, GatewayConfig, RelayComboConfig};

use crate::admin::{bad_request, internal, not_found, notify_host};
use crate::app::AppState;

/// Статус одного шага комбо релеев. Считается ТОЛЬКО здесь: дашборд не
/// пересобирает здоровье маршрутов и не угадывает, какой шаг работает.
#[derive(Debug, Serialize)]
pub struct RelayComboStepDto {
    pub slot_id: String,
    /// Позиция в цепочке, счёт с единицы.
    pub position: usize,
    /// Вид слота (`vercel`/`cloudflare`/`proxy`); `None` — слот исчез.
    pub kind: Option<String>,
    pub missing: bool,
    /// Слот существует и его маршрут не в Degraded-паузе.
    pub available: bool,
    pub degraded: bool,
    /// Остаток Degraded-паузы (0 — не деградирован).
    pub remaining_sec: u64,
    pub reason: Option<String>,
    /// Запрос этого комбо прямо сейчас обслуживает этот шаг.
    pub active_now: bool,
    /// Когда этот шаг последним отдал ответ клиенту (мс эпохи).
    pub last_served_at_ms: Option<u64>,
}

/// Комбо релеев для панели (SSOT — и для `/api/relay/slots`, и для
/// `/api/relay/combos`).
#[derive(Debug, Serialize)]
pub struct RelayComboDto {
    pub name: String,
    pub members: Vec<String>,
    pub active: bool,
    pub steps: Vec<RelayComboStepDto>,
    /// Позиция, обслуживающая запрос прямо сейчас (может быть несколько при
    /// параллельных запросах — здесь первая).
    pub active_position: Option<usize>,
    /// Первый доступный шаг: именно он будет использован следующим запросом.
    pub next_position: Option<usize>,
    pub available_count: usize,
    pub total_count: usize,
    /// Позиция, последней отдавшая ответ, и когда.
    pub last_served_position: Option<usize>,
    pub last_served_at_ms: Option<u64>,
}

/// DTO всех комбо релеев с вычисляемым признаком «по умолчанию» и живым
/// статусом каждого шага (RouteHealth + RelayActivity).
pub fn relay_combos_dto(
    config: &GatewayConfig,
    health: &crate::route_health::RouteHealth,
    activity: &crate::comboactivity::RelayActivity,
) -> Vec<RelayComboDto> {
    let snapshots = activity.snapshot();
    config
        .relay_combos
        .iter()
        .map(|c| {
            let snap = snapshots.iter().find(|s| s.combo == c.name);
            let active_ids: Vec<&str> = snap
                .map(|s| s.now.iter().map(|m| m.slot_id.as_str()).collect())
                .unwrap_or_default();
            let last_served = snap.and_then(|s| s.last_served.as_ref());
            let mut steps = Vec::with_capacity(c.members.len());
            let mut active_position = None;
            let mut next_position = None;
            let mut available_count = 0usize;
            for (i, member) in c.members.iter().enumerate() {
                let position = i + 1;
                let slot = config.relays.iter().find(|s| s.id == *member);
                let degraded = slot
                    .map(crate::route_health::route_key_for_slot)
                    .and_then(|key| health.degraded_info(&key));
                let available = slot.is_some() && degraded.is_none();
                if available {
                    available_count += 1;
                    if next_position.is_none() {
                        next_position = Some(position);
                    }
                }
                let active_now = active_ids.contains(&member.as_str());
                if active_now && active_position.is_none() {
                    active_position = Some(position);
                }
                let last_served_at_ms = last_served
                    .filter(|(m, _)| m.slot_id == member.as_str())
                    .map(|(_, at)| *at);
                steps.push(RelayComboStepDto {
                    slot_id: member.clone(),
                    position,
                    kind: slot.map(|s| s.kind.clone()),
                    missing: slot.is_none(),
                    available,
                    degraded: degraded.is_some(),
                    remaining_sec: degraded
                        .as_ref()
                        .map(|(d, _)| d.as_secs().max(1))
                        .unwrap_or(0),
                    reason: degraded.map(|(_, reason)| reason),
                    active_now,
                    last_served_at_ms,
                });
            }
            let last_served_position = last_served.and_then(|(m, _)| {
                c.members
                    .iter()
                    .position(|x| x == &m.slot_id)
                    .map(|i| i + 1)
            });
            RelayComboDto {
                name: c.name.clone(),
                members: c.members.clone(),
                active: config.active_relay.as_deref() == Some(c.name.as_str()),
                steps,
                active_position,
                next_position,
                available_count,
                total_count: c.members.len(),
                last_served_position,
                last_served_at_ms: last_served.map(|(_, at)| *at),
            }
        })
        .collect()
}

/// Причины, по которым комбо нельзя сохранить в `config` (пустая строка —
/// можно).
fn relay_combo_problems(config: &GatewayConfig, combo: &RelayComboConfig) -> String {
    let mut problems = combo.validate(&config.relays);
    if !combo.name.trim().is_empty() && config.relays.iter().any(|s| s.id == combo.name) {
        problems.push(format!(
            "имя комбо релеев «{}» совпадает с id слота релея",
            combo.name
        ));
    }
    for member in &combo.members {
        let Some(slot) = config.relays.iter().find(|s| s.id == *member) else {
            continue;
        };
        if slot.kind == cloud_routers_core::config::RELAY_KIND_PROXY {
            if let Err(e) = crate::upstream::proxy_spec_from_slot(slot) {
                problems.push(format!(
                    "комбо релеев «{}»: прокси-слот «{member}» некорректен: {e}",
                    combo.name
                ));
            }
        } else {
            let valid_url = slot
                .url
                .as_deref()
                .map(|u| relay_base_url(u).is_some())
                .unwrap_or(false);
            if !valid_url {
                problems.push(format!(
                    "комбо релеев «{}»: у воркер-слота «{member}» не задан корректный URL (http:// или https://)",
                    combo.name
                ));
            }
        }
    }
    problems.join("; ")
}

/// Тело `PUT /api/relay/combos/:name`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RelayComboBody {
    members: Vec<String>,
}

/// Список комбо релеев.
async fn list_relay_combos(State(state): State<AppState>) -> Response {
    let config = state.config();
    let health = state.route_health();
    let activity = state.relay_activity();
    Json(serde_json::json!({
        "combos": relay_combos_dto(&config, &health, &activity)
    }))
    .into_response()
}

/// Создать или заменить комбо релеев с именем из пути.
///
/// Имя — адрес ресурса (из пути), тело — содержимое. Замена одноимённого комбо
/// разрешена осознанно (PUT); переименование — нет: привязки провайдеров и
/// `active_relay` хранят имя строкой и потерялись бы.
async fn put_relay_combo(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(body): Json<RelayComboBody>,
) -> Result<Response, Response> {
    let combo = RelayComboConfig {
        name: name.trim().to_string(),
        members: body.members,
    };
    let problems = relay_combo_problems(&state.config(), &combo);
    if !problems.is_empty() {
        return Err(bad_request(problems));
    }
    let saved = combo.clone();
    state
        .update_config(|c| {
            let problems = relay_combo_problems(c, &combo);
            if !problems.is_empty() {
                return Err(format!("relay_combo:{problems}"));
            }
            c.relay_combos.retain(|x| x.name != combo.name);
            c.relay_combos.push(combo.clone());
            let problems = c.validate();
            if !problems.is_empty() {
                return Err(format!("relay_combo:{}", problems.join("; ")));
            }
            Ok(())
        })
        .map_err(|e| match e.strip_prefix("relay_combo:") {
            Some(reason) => bad_request(reason.to_string()),
            None => internal(e),
        })?;

    // Смена цепочки — смена канала для всех, кто на неё смотрит: старые
    // CDN/member-карантины к новому пути отношения не имеют.
    let affected: Vec<String> = state
        .config()
        .providers_affected_by_relay(&saved.name)
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut cdn_cleared = 0usize;
    let mut member_cleared = 0usize;
    for pid in &affected {
        cdn_cleared += state.rotation().clear_cdn_blocked(pid);
        member_cleared += state.member_health().clear_provider(pid);
    }
    state.events().host_info(format!(
        "сохранено комбо релеев «{}» (шагов: {}; затронуто провайдеров: {}; снято CDN-кулдаунов: {}, карантинов участников: {})",
        saved.name,
        saved.members.len(),
        affected.len(),
        cdn_cleared,
        member_cleared
    ));
    notify_host(&state, "relay-combo-saved");
    Ok(Json(serde_json::json!({
        "ok": true,
        "name": saved.name,
        "members": saved.members,
        "affected_providers": affected,
    }))
    .into_response())
}

/// Удалить комбо релеев по имени (каскадно отвязать провайдеров и очистить
/// активный дефолт). Несуществующее имя — 404, в т.ч. при гонке (TOCTOU).
async fn delete_relay_combo(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Response, Response> {
    let name = name.trim().to_string();
    let name_for_err = name.clone();
    let outcome = state
        .update_config(|c| {
            if !c.relay_combos.iter().any(|x| x.name == name) {
                return Err(format!(
                    "relay_combo_not_found:комбо релеев «{name}» не найдено"
                ));
            }
            c.relay_combos.retain(|x| x.name != name);
            let cleared_active = c.active_relay.as_deref() == Some(name.as_str());
            if cleared_active {
                c.active_relay = None;
            }
            let mut unbound: Vec<String> = Vec::new();
            for p in &mut c.providers {
                if p.relay_id.as_deref() == Some(name.as_str()) {
                    p.relay_id = None;
                    unbound.push(p.id.clone());
                }
            }
            let problems = c.validate();
            if !problems.is_empty() {
                return Err(format!("relay_combo:{}", problems.join("; ")));
            }
            Ok((unbound, cleared_active))
        })
        .map_err(|e| {
            if let Some(reason) = e.strip_prefix("relay_combo_not_found:") {
                return not_found(reason.to_string());
            }
            if let Some(reason) = e.strip_prefix("relay_combo:") {
                return bad_request(reason.to_string());
            }
            internal(e)
        })?;
    let (unbound, cleared_active) = outcome;
    // Отвязанные провайдеры теперь идут напрямую другим путём: чистим их
    // карантины/CDN-кулдауны, иначе следующий запрос зря подождёт старую паузу.
    for pid in &unbound {
        state.rotation().clear_cdn_blocked(pid);
        state.member_health().clear_provider(pid);
    }
    let mut msg = format!("удалено комбо релеев «{name_for_err}»");
    if cleared_active {
        msg.push_str("; оно было по умолчанию — активный релей снят");
    }
    if !unbound.is_empty() {
        msg.push_str(&format!(
            "; отвязаны провайдеры {} — теперь идут напрямую",
            unbound.join(", ")
        ));
    }
    state.events().host_info(msg);
    notify_host(&state, "relay-combo-deleted");
    Ok(Json(serde_json::json!({
        "ok": true,
        "unbound_providers": unbound,
        "cleared_active": cleared_active,
    }))
    .into_response())
}

/// Роутер CRUD комбо релеев (axum 0.7-синтаксис `:name`, как в `admin.rs`).
pub fn router(state: AppState) -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/relay/combos", axum::routing::get(list_relay_combos))
        .route(
            "/api/relay/combos/:name",
            axum::routing::put(put_relay_combo).delete(delete_relay_combo),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::admin::log_admin_errors,
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cloud_routers_core::config::{RelayComboConfig, RelaySlot};

    fn slot(id: &str) -> RelaySlot {
        RelaySlot {
            id: id.into(),
            kind: "vercel".into(),
            url: Some(format!("https://{id}.example")),
            ..Default::default()
        }
    }

    /// SSOT статусов шагов: позиции, доступность, Degraded-пауза, живая
    /// активность и последний ответ — всё из одного снимка бэкенда.
    #[test]
    fn steps_report_positions_availability_activity_and_last_served() {
        let mut cfg = GatewayConfig::default();
        cfg.relays = vec![slot("s1"), slot("s2"), slot("s3")];
        cfg.relay_combos = vec![RelayComboConfig {
            name: "chain".into(),
            members: vec!["s1".into(), "s2".into(), "gone".into(), "s3".into()],
        }];
        let health = crate::route_health::RouteHealth::new();
        health.note_relay_platform_down("relay:s2", "p", "403 края Vercel");
        let activity = std::sync::Arc::new(crate::comboactivity::RelayActivity::new());
        activity.note_served(
            "chain",
            crate::comboactivity::RelaySlotRef {
                slot_id: "s1".into(),
                position: 1,
            },
        );
        let _guard = activity.begin_arc(
            "chain",
            crate::comboactivity::RelaySlotRef {
                slot_id: "s3".into(),
                position: 4,
            },
        );

        let dto = relay_combos_dto(&cfg, &health, &activity);
        assert_eq!(dto.len(), 1);
        let c = &dto[0];
        assert_eq!(c.name, "chain");
        assert_eq!(c.total_count, 4);
        assert_eq!(c.available_count, 2, "живые s1 и s3");
        assert_eq!(c.next_position, Some(1), "следующий запрос — первый живой");
        assert_eq!(c.active_position, Some(4), "сейчас работает s3");
        assert_eq!(c.last_served_position, Some(1));
        assert!(c.last_served_at_ms.is_some());

        assert_eq!(c.steps[0].slot_id, "s1");
        assert_eq!(c.steps[0].kind.as_deref(), Some("vercel"));
        assert!(c.steps[0].available && !c.steps[0].degraded && !c.steps[0].missing);
        assert!(!c.steps[0].active_now);
        assert!(c.steps[0].last_served_at_ms.is_some());

        assert_eq!(c.steps[1].slot_id, "s2");
        assert!(c.steps[1].degraded && !c.steps[1].available);
        assert!(c.steps[1].remaining_sec >= 1, "остаток паузы виден");
        assert_eq!(c.steps[1].reason.as_deref(), Some("403 края Vercel"));

        assert_eq!(c.steps[2].slot_id, "gone");
        assert!(c.steps[2].missing && !c.steps[2].available);
        assert_eq!(c.steps[2].kind, None);

        assert_eq!(c.steps[3].slot_id, "s3");
        assert!(c.steps[3].active_now, "живая активность шага из RelayActivity");
    }

    /// Активность удалённого/переименованного слота не воскресает под старым
    /// id: `forget_slot` чистит и «в работе», и «последний ответ».
    #[test]
    fn forget_slot_removes_activity_from_steps() {
        let mut cfg = GatewayConfig::default();
        cfg.relays = vec![slot("s1")];
        cfg.relay_combos = vec![RelayComboConfig {
            name: "chain".into(),
            members: vec!["s1".into()],
        }];
        let health = crate::route_health::RouteHealth::new();
        let activity = std::sync::Arc::new(crate::comboactivity::RelayActivity::new());
        activity.note_served(
            "chain",
            crate::comboactivity::RelaySlotRef {
                slot_id: "s1".into(),
                position: 1,
            },
        );
        activity.forget_slot("s1");
        let dto = relay_combos_dto(&cfg, &health, &activity);
        assert_eq!(dto[0].last_served_position, None);
        assert_eq!(dto[0].active_position, None);
    }
}
