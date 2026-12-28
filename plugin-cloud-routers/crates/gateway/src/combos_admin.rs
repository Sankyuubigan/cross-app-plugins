//! CRUD пользовательских комбо-связок (`/api/combos/config*`).
//!
//! Вынесен в отдельный модуль по правилу размера файлов: `admin.rs` уже
//! перевалил за 3000 строк, и добавлять туда ещё один домен было бы
//! нельзя. Состав связки проверяет [`ComboConfig::validate`] — тем же кодом,
//! что и загрузка конфига, иначе появились бы две правды о «валидной связке».
//!
//! ## Повисшие ссылки
//!
//! Участник может ссылаться на то, чего больше нет: модель исчезла у
//! провайдера, провайдер или ключ удалён. Для сохранения конфига это
//! состояние, а не ошибка ([`cloud_routers_core::dangling`]) — иначе
//! «Обновить модели» отклонял бы собственный результат. Дверь пользователя
//! строже: **новую** повисшую ссылку ввести нельзя (почти всегда опечатка),
//! а уже повисшую в сохранённой версии той же связки — можно, иначе такую
//! связку нельзя было бы ни поправить, ни изменить порядок участников.
//!
//! ## Секреты
//!
//! Связки не содержат секретов: только id ключей (`key_ids`). Ответы отдают
//! конфигурацию связок как есть — маскировать нечего (маскирует ключи
//! `admin.rs::provider_dto`, здесь этого не требуется).

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

use cloud_routers_core::config::{ComboConfig, ComboMember, GatewayConfig};
use cloud_routers_core::dangling::appeared;

use crate::admin::{bad_request, internal, not_found, notify_host};
use crate::app::AppState;

/// Почему связку `combo` нельзя сохранить в конфиг `config`: перечень проблем
/// одной строкой. Пустая строка — можно.
///
/// Дверь пользователя запрещает:
///
/// - неправильный состав — всегда (то же, что и барьер сохранения,
///   [`ComboConfig::validate`]);
/// - **новую** повисшую ссылку: модель не обнаружена, провайдера или ключа
///   нет. Повисшие ссылки сохранённой версии той же связки разрешены — иначе
///   связку с исчезнувшей моделью нельзя было бы сохранить снова, а значит,
///   поправить участников, их порядок или ключи.
fn combo_problems(config: &GatewayConfig, combo: &ComboConfig) -> String {
    let mut problems = combo.validate();
    let already_gone = config
        .combos
        .iter()
        .find(|c| c.name == combo.name)
        .map(|stored| stored.dangling(&config.providers))
        .unwrap_or_default();
    problems.extend(
        appeared(&already_gone, &combo.dangling(&config.providers))
            .iter()
            .map(|d| d.message()),
    );
    problems.join("; ")
}

/// Тело `PUT /api/combos/config/:name` — участники новой/заменяемой связки.
/// `rename_from` (необязательно) — старое имя при переименовании: бэкенд
/// удаляет его и сохраняет связку под именем из пути в одной транзакции.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ComboBody {
    members: Vec<ComboMember>,
    rename_from: Option<String>,
}

/// Список пользовательских связок в порядке конфига (он же порядок в списке
/// моделей). Секретов нет — id ключей не секрет.
async fn list_user_combos(State(state): State<AppState>) -> Response {
    let config = state.config();
    Json(serde_json::json!({ "combos": config.combos })).into_response()
}

/// Создать или заменить связку с именем из пути.
///
/// Имя — из пути (не из тела): путь — адрес ресурса, тело — содержимое.
/// Замена одноимённой связки разрешена осознанно — это PUT, а не «только
/// создать». Что нельзя сохранить, решает [`combo_problems`]: ошибка
/// содержимого даёт 400 с конкретной причиной. Запись на диск идёт через
/// [`AppState::update_config`] (структурная проверка внутри — барьер на
/// случай гонки двух правок).
async fn put_combo(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(body): Json<ComboBody>,
) -> Result<Response, Response> {
    let name = name.trim().to_string();
    let rename_from = body
        .rename_from
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != &name);
    let combo = ComboConfig {
        name: name.clone(),
        members: body.members,
        retry: None,
    };
    // Быстрая проверка по снимку (ранний 400 без записи) — НО решающая проверка
    // ниже, ВНУТРИ update_config, по уже актуальному конфигу: иначе гонка
    // «снимок → запись» (TOCTOU) пропускала бы НОВУЮ висячую ссылку, появившуюся
    // между снимком и записью, когда провайдер/модель/ключ успели исчезнуть.
    let problems = combo_problems(&state.config(), &combo);
    if !problems.is_empty() {
        return Err(bad_request(problems));
    }
    let saved_combo = combo.clone();
    state
        .update_config(|c| {
            if let Some(old) = &rename_from {
                if !c.combos.iter().any(|x| &x.name == old) {
                    return Err(format!("combo:Связка «{old}» не найдена"));
                }
                if c.combos.iter().any(|x| x.name == combo.name) {
                    return Err(format!("combo:Связка «{}» уже есть", combo.name));
                }
            }
            c.combos
                .retain(|x| x.name != combo.name && rename_from.as_ref() != Some(&x.name));
            c.combos.push(combo.clone());
            let problems = combo_problems(c, &combo);
            if !problems.is_empty() {
                // Ошибка СОДЕРЖИМОГО связки, а не внутренний сбой конфига:
                // черновик выброшен, это 400 (см. map_err ниже — маркер текста).
                return Err(format!("combo:{problems}"));
            }
            let problems = c.validate();
            if !problems.is_empty() {
                // Черновик будет выброшен — файл и память не изменятся.
                return Err(problems.join("; "));
            }
            Ok(())
        })
        .map_err(|e| {
            // Текстовый префикс «combo:» из замыкания выше — это 400 с причиной;
            // прочее (io валидации конфига и т.п.) — честный 500.
            match e.strip_prefix("combo:") {
                Some(reason) => bad_request(reason.to_string()),
                None => internal(e),
            }
        })?;
    let combo = saved_combo;
    match &rename_from {
        Some(old) => state.events().host_info(format!(
            "связка «{old}» переименована в «{}» (участников: {})",
            combo.name,
            combo.members.len()
        )),
        None => state.events().host_info(format!(
            "сохранена комбо-связка «{}» (участников: {})",
            combo.name,
            combo.members.len()
        )),
    };
    notify_host(&state, "combo-saved");
    Ok(Json(combo).into_response())
}

/// Удалить связку по имени. Несуществующее имя — 404: «уже удалено» и «не
/// существовало» неразличимы только изнутри, пользователь должен знать правду.
async fn delete_combo(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Response, Response> {
    let name = name.trim().to_string();
    let existed = state.config().combos.iter().any(|c| c.name == name);
    if !existed {
        return Err(not_found(format!("комбо-связка «{}» не найдена", name)));
    }
    state
        .update_config(|c| {
            c.combos.retain(|x| x.name != name);
            Ok(())
        })
        .map_err(internal)?;
    state
        .events()
        .info(format!("удалена комбо-связка «{}»", name));
    notify_host(&state, "combo-deleted");
    Ok(Json(serde_json::json!({ "ok": true })).into_response())
}

/// Роутер CRUD связок. Синтаксис параметров — axum 0.7 (`:name`), как и в
/// `admin.rs` (см. регрессию `provider_param_routes_use_axum07_syntax`).
pub fn router(state: AppState) -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/combos/config", axum::routing::get(list_user_combos))
        .route(
            "/api/combos/config/:name",
            axum::routing::put(put_combo).delete(delete_combo),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::admin::log_admin_errors,
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use cloud_routers_core::config::{AccountKey, DiscoveredModel, GatewayConfig, ProviderConfig};
    use tower::ServiceExt;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cr_gw_combos_{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn provider(id: &str, models: &[&str], keys: &[&str]) -> ProviderConfig {
        ProviderConfig {
            id: id.into(),
            name: id.into(),
            base_url: format!("https://{id}.example.com/v1"),
            is_enabled: true,
            relay_id: None,
            keys: keys
                .iter()
                .map(|k| AccountKey {
                    uid: format!("uid-{k}"),
                    id: k.to_string(),
                    key: format!("sk-{k}"),
                    is_active: true,
                    name: None,
                })
                .collect(),
            models: models
                .iter()
                .map(|m| DiscoveredModel {
                    id: m.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn state_with(dir: &std::path::Path) -> AppState {
        std::fs::create_dir_all(dir).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(provider("groq", &["m1"], &["k1", "k2"]));
        cfg.providers.push(provider("deep", &["d1"], &["k3"]));
        cloud_routers_core::save_config(dir, &cfg).expect("save");
        AppState::new(dir).expect("state")
    }

    async fn call(
        app: axum::Router,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        let builder = Request::builder().method(method).uri(uri);
        let req = match body {
            Some(v) => builder
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&v).expect("ser")))
                .expect("req"),
            None => builder.body(Body::empty()).expect("req"),
        };
        let r = app.oneshot(req).await.expect("response");
        let status = r.status();
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    fn app(dir: &std::path::Path) -> axum::Router {
        crate::server::build(AppState::new(dir).expect("state"))
    }

    #[tokio::test]
    async fn put_creates_list_and_delete_removes() {
        let dir = tmp("crud");
        let st = state_with(&dir);
        let a = app(&dir);

        let (status, v) = call(
            a.clone(),
            "PUT",
            "/api/combos/config/fast",
            Some(serde_json::json!({
                "members": [
                    {"provider_id": "groq", "model_id": "m1", "key_ids": ["k2"]},
                    {"provider_id": "deep", "model_id": "d1"}
                ]
            })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{v}");
        assert_eq!(v["name"], "fast");
        assert_eq!(v["members"][0]["key_ids"][0], "k2");

        let (_, v) = call(a.clone(), "GET", "/api/combos/config", None).await;
        assert_eq!(v["combos"].as_array().expect("combos").len(), 1);
        assert_eq!(v["combos"][0]["name"], "fast");

        // Связка видна и в списке моделей (то же SSOT-построение).
        let (_, v) = call(a.clone(), "GET", "/api/combos", None).await;
        let names: Vec<&str> = v["combos"]
            .as_array()
            .expect("combos")
            .iter()
            .map(|c| c["name"].as_str().expect("name"))
            .collect();
        assert!(names.contains(&"fast"), "{names:?}");

        let (status, v) = call(a, "DELETE", "/api/combos/config/fast", None).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{v}");
        let (_, v) = call(app(&dir), "GET", "/api/combos/config", None).await;
        assert_eq!(v["combos"].as_array().expect("combos").len(), 0);
        // Конфиг на диске согласован с памятью.
        assert!(cloud_routers_core::load_config(&dir).combos.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = st;
    }

    #[tokio::test]
    async fn put_replaces_existing_combo_with_same_name() {
        let dir = tmp("replace");
        let _ = state_with(&dir);
        let a = app(&dir);
        let body = |members: serde_json::Value| serde_json::json!({ "members": members });
        let (s1, _) = call(
            a.clone(),
            "PUT",
            "/api/combos/config/fast",
            Some(body(
                serde_json::json!([{"provider_id": "groq", "model_id": "m1"}]),
            )),
        )
        .await;
        let (s2, v2) = call(
            a,
            "PUT",
            "/api/combos/config/fast",
            Some(body(
                serde_json::json!([{"provider_id": "deep", "model_id": "d1"}]),
            )),
        )
        .await;
        assert_eq!(s1, axum::http::StatusCode::OK);
        assert_eq!(s2, axum::http::StatusCode::OK, "{v2}");
        let cfg = cloud_routers_core::load_config(&dir);
        assert_eq!(
            cfg.combos.len(),
            1,
            "замена, а не дубликат: {:?}",
            cfg.combos
        );
        assert_eq!(cfg.combos[0].members[0].provider_id, "deep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn put_renames_combo_atomically() {
        let dir = tmp("rename");
        let _ = state_with(&dir);
        let a = app(&dir);
        let (s1, _) = call(
            a.clone(),
            "PUT",
            "/api/combos/config/fast",
            Some(serde_json::json!({
                "members": [{"provider_id": "groq", "model_id": "m1"}]
            })),
        )
        .await;
        assert_eq!(s1, axum::http::StatusCode::OK);
        let (s2, v2) = call(
            a,
            "PUT",
            "/api/combos/config/slow",
            Some(serde_json::json!({
                "members": [{"provider_id": "deep", "model_id": "d1"}],
                "rename_from": "fast"
            })),
        )
        .await;
        assert_eq!(s2, axum::http::StatusCode::OK, "{v2}");
        assert_eq!(v2["name"], "slow");
        let cfg = cloud_routers_core::load_config(&dir);
        assert_eq!(
            cfg.combos
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["slow"],
            "старое имя должно исчезнуть, новое — появиться"
        );
        assert_eq!(cfg.combos[0].members[0].provider_id, "deep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rename_rejects_taken_target_and_missing_source() {
        let dir = tmp("rename_reject");
        let _ = state_with(&dir);
        let a = app(&dir);
        for name in ["fast", "slow"] {
            let (status, v) = call(
                a.clone(),
                "PUT",
                &format!("/api/combos/config/{name}"),
                Some(serde_json::json!({
                    "members": [{"provider_id": "groq", "model_id": "m1"}]
                })),
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::OK, "{v}");
        }
        let (status, v) = call(
            a.clone(),
            "PUT",
            "/api/combos/config/slow",
            Some(serde_json::json!({
                "members": [{"provider_id": "groq", "model_id": "m1"}],
                "rename_from": "fast"
            })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{v}");
        assert!(
            v["error"].as_str().unwrap_or("").contains("уже есть"),
            "{v}"
        );
        let (status, v) = call(
            a,
            "PUT",
            "/api/combos/config/new",
            Some(serde_json::json!({
                "members": [{"provider_id": "groq", "model_id": "m1"}],
                "rename_from": "ghost"
            })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{v}");
        assert!(
            v["error"].as_str().unwrap_or("").contains("не найдена"),
            "{v}"
        );
        let cfg = cloud_routers_core::load_config(&dir);
        assert_eq!(
            cfg.combos
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["fast", "slow"],
            "неудачные переименования не должны менять конфиг"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn put_rejects_invalid_members_with_reason_and_keeps_disk_clean() {
        let dir = tmp("reject");
        let _ = state_with(&dir);
        let a = app(&dir);
        let cases: Vec<(&str, serde_json::Value, &str)> = vec![
            (
                "несуществующий провайдер",
                serde_json::json!([{"provider_id": "ghost", "model_id": "m1"}]),
                "ghost",
            ),
            (
                "не обнаруженная модель",
                serde_json::json!([{"provider_id": "groq", "model_id": "nope"}]),
                "не обнаружена",
            ),
            (
                "пустой список участников",
                serde_json::json!([]),
                "без участников",
            ),
            (
                "ключ-призрак",
                serde_json::json!([{"provider_id": "groq", "model_id": "m1", "key_ids": ["ghost"]}]),
                "не существует",
            ),
            (
                "пустой список ключей",
                serde_json::json!([{"provider_id": "groq", "model_id": "m1", "key_ids": []}]),
                "пустой список key_ids",
            ),
        ];
        for (what, members, needle) in cases {
            let (status, v) = call(
                a.clone(),
                "PUT",
                "/api/combos/config/fast",
                Some(serde_json::json!({ "members": members })),
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{what}: {v}");
            let msg = v["error"].as_str().unwrap_or_default();
            assert!(msg.contains(needle), "{what}: ожидали «{needle}» в «{msg}»");
        }
        // Слэш в имени структурно невозможен: параметр `:name` матчит ровно
        // один сегмент пути, поэтому «fast/llama» не доходит до обработчика и
        // честно отдаёт 404 (совпадений маршрута нет). Валидация имени
        // подстраховывает только URL-кодированный слэш (%2F), который
        // декодируется уже внутри параметра.
        let (status, _v) = call(
            a,
            "PUT",
            "/api/combos/config/fast/llama",
            Some(serde_json::json!({ "members": [{"provider_id": "groq", "model_id": "m1"}] })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        // Ни одна из попыток не изменила конфиг на диске.
        assert!(cloud_routers_core::load_config(&dir).combos.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn delete_unknown_combo_is_404_with_reason() {
        let dir = tmp("del404");
        let _ = state_with(&dir);
        let (status, v) = call(app(&dir), "DELETE", "/api/combos/config/nope", None).await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{v}");
        assert!(
            v["error"]
                .as_str()
                .unwrap_or_default()
                .contains("не найдена"),
            "{v}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
