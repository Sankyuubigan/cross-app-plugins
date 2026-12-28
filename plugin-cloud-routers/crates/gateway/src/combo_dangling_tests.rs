//! Участники связок с повисшей ссылкой: модель исчезла у провайдера, провайдер
//! или ключ удалён.
//!
//! Дефект 13.12.2026: «Обновить модели» падал с 500, если свежий список
//! провайдера не содержал модель, на которую ссылалась связка. Барьер
//! сохранения (`store::save` → `GatewayConfig::validate`) считал повисшую
//! ссылку ошибкой конфигурации: свежий список отбрасывался, на диске оставался
//! прежний, и каждое следующее обновление падало так же.
//!
//! Правило: повисшая ссылка — состояние, а не ошибка. Сохранение конфига она
//! не блокирует, участник пропускается прокси, а вернувшаяся модель оживает
//! сама. Строже только дверь пользователя: новую повисшую ссылку ввести
//! нельзя, уже повисшую в той же связке — сохранить можно.
//!
//! И молчать нельзя: изменение, оборвавшее ссылку, предупреждает один раз —
//! только о новых повисших участниках; то же самое шлюз сообщает при старте.
//! Мок-апстрим — общий с [`crate::integration_tests`].

#![cfg(test)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use cloud_routers_core::config::{
    AccountKey, ComboConfig, ComboMember, DiscoveredModel, GatewayConfig, ProviderConfig,
};
use serde_json::json;
use tower::ServiceExt;

use crate::app::AppState;
use crate::integration_tests::{start_mock, tmp_dir, MockBehavior};
use crate::logbuf::Audience;

/// `mock` с обеими моделями связки и живой `other`.
const ALIVE: &[(&str, &[&str])] = &[("mock", &["m1", "m2"]), ("other", &["o1"])];
/// У `mock` осталась только `m2`: участник `mock/m1` повис.
const M1_GONE: &[(&str, &[&str])] = &[("mock", &["m2"]), ("other", &["o1"])];

/// Провайдер `id` с ключами `k1`, `k2` и обнаруженными моделями `models`.
fn provider(id: &str, base_url: &str, models: &[&str]) -> ProviderConfig {
    ProviderConfig {
        id: id.into(),
        name: id.into(),
        base_url: base_url.to_string(),
        is_enabled: true,
        relay_id: None,
        keys: ["k1", "k2"]
            .iter()
            .map(|k| AccountKey {
                uid: format!("uid-{k}"),
                id: (*k).to_string(),
                key: format!("sk-{k}"),
                is_active: true,
                name: None,
            })
            .collect(),
        models: models
            .iter()
            .map(|m| DiscoveredModel {
                id: (*m).to_string(),
                ..Default::default()
            })
            .collect(),
        visible_models: models.iter().map(|m| (*m).to_string()).collect(),
        ..Default::default()
    }
}

/// Связка `chain`: `mock/m1 → mock/m2`, ключи — все активные.
fn chain_combo() -> ComboConfig {
    ComboConfig {
        name: "chain".into(),
        members: ["m1", "m2"]
            .iter()
            .map(|id| ComboMember {
                provider_id: "mock".into(),
                model_id: (*id).to_string(),
                key_ids: None,
            })
            .collect(),
        retry: None,
    }
}

/// Связка `pinned`: один участник `mock/m1`, разрешён только ключ `k2`.
fn pinned_combo() -> ComboConfig {
    ComboConfig {
        name: "pinned".into(),
        members: vec![ComboMember {
            provider_id: "mock".into(),
            model_id: "m1".into(),
            key_ids: Some(vec!["k2".into()]),
        }],
        retry: None,
    }
}

/// Стенд: сохранённый конфиг «провайдеры `providers` (id → модели) + связки
/// `combos`». Возвращает роутер, состояние (его журнал читают тесты) и каталог.
fn stand(
    base_url: &str,
    tag: &str,
    providers: &[(&str, &[&str])],
    combos: Vec<ComboConfig>,
) -> (axum::Router, AppState, std::path::PathBuf) {
    let dir = tmp_dir(&format!("dangling_{tag}"));
    let mut cfg = GatewayConfig::default();
    for (id, models) in providers {
        cfg.providers.push(provider(id, base_url, models));
    }
    cfg.combos = combos;
    std::fs::create_dir_all(&dir).expect("mkdir");
    cloud_routers_core::save_config(&dir, &cfg).expect("save config");
    let state = AppState::new(&dir).expect("state");
    (crate::server::build(state.clone()), state, dir)
}

/// Цепочка связок конфига на диске: `(имя, [(провайдер, модель)])`.
fn disk_chains(dir: &std::path::Path) -> Vec<(String, Vec<(String, String)>)> {
    cloud_routers_core::load_config(dir)
        .combos
        .iter()
        .map(|c| {
            (
                c.name.clone(),
                c.members
                    .iter()
                    .map(|m| (m.provider_id.clone(), m.model_id.clone()))
                    .collect(),
            )
        })
        .collect()
}

/// Связка `chain` в том виде, в каком лежит на диске после настройки стенда.
fn stored_chain() -> Vec<(String, Vec<(String, String)>)> {
    vec![(
        "chain".to_string(),
        vec![
            ("mock".to_string(), "m1".to_string()),
            ("mock".to_string(), "m2".to_string()),
        ],
    )]
}

fn disk_provider_ids(dir: &std::path::Path) -> Vec<String> {
    cloud_routers_core::load_config(dir)
        .providers
        .iter()
        .map(|p| p.id.clone())
        .collect()
}

/// Предупреждения для хоста, записанные в журнал после отметки `mark`.
fn host_warnings_since(state: &AppState, mark: u64) -> Vec<String> {
    state
        .events()
        .since_for(mark, Some(Audience::Host))
        .iter()
        .filter(|e| e.level == "warn")
        .map(|e| e.message.clone())
        .collect()
}

async fn call(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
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

fn error_text(v: &serde_json::Value) -> String {
    v["error"].as_str().unwrap_or_default().to_string()
}

fn assert_mentions(text: &str, needles: &[&str]) {
    for needle in needles {
        assert!(text.contains(needle), "в «{text}» нет «{needle}»");
    }
}

// ───────────────────── Барьер сохранения и дверь ─────────────────────

#[tokio::test]
async fn refresh_keeps_fresh_list_when_combo_member_model_vanished() {
    let (base, mock) = start_mock(MockBehavior::with_models(&["m1", "m2"])).await;
    let (app, _state, dir) = stand(&base, "refresh", ALIVE, vec![chain_combo()]);

    // У провайдера осталась только `m2`: участник `mock/m1` повис.
    mock.set(MockBehavior::with_models(&["m2"]));

    let (status, v) = call(app, "POST", "/api/providers/mock/models/refresh", None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        v["vanished"],
        json!(["связка «chain» → m1"]),
        "в ответе ровно один исчезнувший участник"
    );
    let cfg = cloud_routers_core::load_config(&dir);
    let models: Vec<String> = cfg.providers[0]
        .models
        .iter()
        .map(|m| m.id.clone())
        .collect();
    assert_eq!(
        models,
        vec!["m2".to_string()],
        "свежий список обязан попасть на диск"
    );
    assert_eq!(
        disk_chains(&dir),
        stored_chain(),
        "связку не трогаем: участник помечается, а не удаляется"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn refresh_reports_only_members_vanished_by_this_update() {
    let (base, mock) = start_mock(MockBehavior::with_models(&["m1", "m2"])).await;
    // Участник другого провайдера повис ещё до всякого обновления.
    let ghost = ComboConfig {
        name: "ghost".into(),
        members: vec![ComboMember {
            provider_id: "other".into(),
            model_id: "gone".into(),
            key_ids: None,
        }],
        retry: None,
    };
    let combos = vec![chain_combo(), pinned_combo(), ghost];
    let (app, state, dir) = stand(&base, "refresh_delta", ALIVE, combos.clone());

    // Обычное обновление: ничего не исчезло — поле пустое.
    let (status, v) = call(
        app.clone(),
        "POST",
        "/api/providers/mock/models/refresh",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["vanished"], json!([]), "без исчезновений: {v}");

    // Пропала `m1`: её ждут обе связки этого провайдера — по строке на каждую.
    // Давно повисший участник другого провайдера — не дело этого обновления.
    mock.set(MockBehavior::with_models(&["m2"]));
    let (status, v) = call(
        app.clone(),
        "POST",
        "/api/providers/mock/models/refresh",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        v["vanished"],
        json!(["связка «chain» → m1", "связка «pinned» → m1"]),
        "по строке на каждого потерпевшего: {v}"
    );

    // То же состояние обновили снова: об одном и том же не повторяем.
    let (status, v) = call(
        app.clone(),
        "POST",
        "/api/providers/mock/models/refresh",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["vanished"], json!([]), "уже повисшего не повторяем: {v}");

    // Модель вернулась: участники ожили сами, связки никто не трогал.
    mock.set(MockBehavior::with_models(&["m1", "m2"]));
    let (status, v) = call(app, "POST", "/api/providers/mock/models/refresh", None).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["vanished"], json!([]), "{v}");
    let cfg = state.config();
    assert!(
        cfg.combos[0].members[0].model_discovered(&cfg.providers),
        "вернувшаяся модель оживает без правки связки"
    );
    let untouched: Vec<(String, Vec<(String, String)>)> = combos
        .iter()
        .map(|c| {
            (
                c.name.clone(),
                c.members
                    .iter()
                    .map(|m| (m.provider_id.clone(), m.model_id.clone()))
                    .collect(),
            )
        })
        .collect();
    assert_eq!(disk_chains(&dir), untouched, "связки не менялись");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn put_resaves_combo_with_already_vanished_member() {
    let (base, _mock) = start_mock(MockBehavior::with_models(&["m2"])).await;
    let (app, _state, dir) = stand(&base, "resave", M1_GONE, vec![chain_combo()]);

    // Связку с исчезнувшим `mock/m1` можно сохранить снова — как была…
    let same = json!({"members": [
        {"provider_id": "mock", "model_id": "m1"},
        {"provider_id": "mock", "model_id": "m2"},
    ]});
    let (status, v) = call(app.clone(), "PUT", "/api/combos/config/chain", Some(same)).await;
    assert_eq!(status, StatusCode::OK, "{v}");

    // …и вместе с новым живым участником: исчезнувший остаётся на месте.
    let extended = json!({"members": [
        {"provider_id": "mock", "model_id": "m1"},
        {"provider_id": "other", "model_id": "o1"},
    ]});
    let (status, v) = call(app, "PUT", "/api/combos/config/chain", Some(extended)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        disk_chains(&dir),
        vec![(
            "chain".to_string(),
            vec![
                ("mock".to_string(), "m1".to_string()),
                ("other".to_string(), "o1".to_string()),
            ]
        )],
        "связка перезаписана целиком, исчезнувший участник сохранён"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn put_rejects_new_dangling_member_and_keeps_disk_clean() {
    let (base, _mock) = start_mock(MockBehavior::with_models(&["m2"])).await;
    let (app, _state, dir) = stand(&base, "new_dead", M1_GONE, vec![chain_combo()]);

    // Новый мёртвый участник — запрещено; уже повисший `m1` в отчёт не попадает.
    let with_dead = json!({"members": [
        {"provider_id": "mock", "model_id": "m1"},
        {"provider_id": "mock", "model_id": "m3"},
    ]});
    let (status, v) = call(
        app.clone(),
        "PUT",
        "/api/combos/config/chain",
        Some(with_dead),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    let err = error_text(&v);
    assert_mentions(&err, &["модель «m3» не обнаружена у провайдера «mock»"]);
    assert!(
        !err.contains("«m1»"),
        "уже повисший участник не мешает: {err}"
    );

    // В новой связке даже известная повисшая ссылка запрещена: это не «та же» связка.
    let copy = json!({"members": [{"provider_id": "mock", "model_id": "m1"}]});
    let (status, v) = call(app, "PUT", "/api/combos/config/copy", Some(copy)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
    assert_mentions(&error_text(&v), &["модель «m1» не обнаружена"]);

    assert_eq!(
        disk_chains(&dir),
        stored_chain(),
        "отклонённые попытки не меняют конфиг на диске"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ───────────────── Не молчать: кто потерял цель ─────────────────

#[tokio::test]
async fn deleting_provider_keeps_referencing_combo_and_warns_once() {
    let (base, _mock) = start_mock(MockBehavior::with_models(&["m1", "m2"])).await;
    let (app, state, dir) = stand(&base, "del_provider", ALIVE, vec![chain_combo()]);
    let mark = state.events().last_seq();

    let (status, v) = call(app, "DELETE", "/api/providers/mock", None).await;
    assert_eq!(status, StatusCode::OK, "{v}");

    assert_eq!(disk_provider_ids(&dir), vec!["other".to_string()]);
    assert_eq!(disk_chains(&dir), stored_chain(), "связку не трогаем");
    let warnings = host_warnings_since(&state, mark);
    assert_eq!(
        warnings.len(),
        1,
        "одно предупреждение на операцию: {warnings:?}"
    );
    // Оба участника ссылались на удалённого провайдера — оба в одной записи.
    assert_mentions(&warnings[0], &["повисших ссылок — 2", "«chain»", "«mock»"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn deleting_key_allowed_for_combo_member_warns_once() {
    let (base, _mock) = start_mock(MockBehavior::with_models(&["m1"])).await;
    let (app, state, dir) = stand(&base, "del_key", &[("mock", &["m1"])], vec![pinned_combo()]);
    let mark = state.events().last_seq();

    let (status, v) = call(app, "DELETE", "/api/providers/mock/keys/k2", None).await;
    assert_eq!(status, StatusCode::OK, "{v}");

    let cfg = cloud_routers_core::load_config(&dir);
    assert_eq!(cfg.providers[0].keys.len(), 1, "ключ удалён");
    assert_eq!(
        cfg.combos[0].members[0].key_ids.clone().unwrap_or_default(),
        vec!["k2".to_string()],
        "ссылку на ключ из участника не вычищаем: участник помечается"
    );
    let warnings = host_warnings_since(&state, mark);
    assert_eq!(
        warnings.len(),
        1,
        "одно предупреждение на операцию: {warnings:?}"
    );
    assert_mentions(&warnings[0], &["«pinned»", "«k2»"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn changing_base_url_keeps_referencing_combo_and_warns_once() {
    let (base, _mock) = start_mock(MockBehavior::with_models(&["m1", "m2"])).await;
    let (app, state, dir) = stand(&base, "base_url", ALIVE, vec![chain_combo()]);
    let mark = state.events().last_seq();

    // Смена адреса обесценивает список моделей — оба участника теряют цель.
    let patch = json!({"base_url": "http://127.0.0.1:9/v1"});
    let (status, v) = call(app, "PATCH", "/api/providers/mock", Some(patch)).await;
    assert_eq!(status, StatusCode::OK, "{v}");

    assert_eq!(disk_chains(&dir), stored_chain(), "связку не трогаем");
    let warnings = host_warnings_since(&state, mark);
    assert_eq!(
        warnings.len(),
        1,
        "одно предупреждение на операцию: {warnings:?}"
    );
    assert_mentions(&warnings[0], &["повисших ссылок — 2", "«chain»"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn only_newly_dangling_members_are_reported() {
    let (base, mock) = start_mock(MockBehavior::with_models(&["m1", "m2"])).await;
    let (app, state, dir) = stand(&base, "only_new", ALIVE, vec![chain_combo()]);

    mock.set(MockBehavior::with_models(&["m2"]));
    let (status, v) = call(
        app.clone(),
        "POST",
        "/api/providers/mock/models/refresh",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let warnings = host_warnings_since(&state, 0);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_mentions(&warnings[0], &["повисших ссылок — 1", "«m1»"]);

    // Повторное обновление того же состояния и правка, не задевающая связки, молчат.
    let mark = state.events().last_seq();
    let (status, v) = call(
        app.clone(),
        "POST",
        "/api/providers/mock/models/refresh",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let rename = json!({"name": "Renamed"});
    let (status, v) = call(app, "PATCH", "/api/providers/other", Some(rename)).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert!(
        host_warnings_since(&state, mark).is_empty(),
        "об одном и том же участнике — одна запись"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn startup_reports_dangling_members_once() {
    let (base, _mock) = start_mock(MockBehavior::with_models(&["m2"])).await;

    // Конфиг на диске уже содержит повисшего участника: сказать об этом при старте.
    let (_app, state, dir) = stand(&base, "startup", M1_GONE, vec![chain_combo()]);
    let warnings = host_warnings_since(&state, 0);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_mentions(&warnings[0], &["повисших ссылок — 1", "«chain»", "«m1»"]);
    let _ = std::fs::remove_dir_all(&dir);

    // Нечего сообщать — молчит.
    let (_app, state, dir) = stand(&base, "startup_clean", ALIVE, vec![chain_combo()]);
    assert!(host_warnings_since(&state, 0).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
