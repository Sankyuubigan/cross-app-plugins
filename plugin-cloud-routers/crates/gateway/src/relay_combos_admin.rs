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

/// Комбо релеев для панели (SSOT — и для `/api/relay/slots`, и для
/// `/api/relay/combos`).
#[derive(Debug, Serialize)]
pub struct RelayComboDto {
    pub name: String,
    pub members: Vec<String>,
    pub active: bool,
}

/// DTO всех комбо релеев с вычисляемым признаком «по умолчанию».
pub fn relay_combos_dto(config: &GatewayConfig) -> Vec<RelayComboDto> {
    config
        .relay_combos
        .iter()
        .map(|c| RelayComboDto {
            name: c.name.clone(),
            members: c.members.clone(),
            active: config.active_relay.as_deref() == Some(c.name.as_str()),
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
    Json(serde_json::json!({ "combos": relay_combos_dto(&config) })).into_response()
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
