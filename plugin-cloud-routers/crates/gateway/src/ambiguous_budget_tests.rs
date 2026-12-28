//! Тесты P0 (спец B37/R73): per-combo бюджет повторов и запрет повтора
//! после неоднозначной доставки.
//!
//! Проверяются ровно пять контрактов ТЗ:
//! 1. Per-combo `attempt_hard_cap_secs` поднимает потолок попытки выше 60 с,
//!    не трогая глобальный `retry.max_total_secs` и без скрытого деления.
//! 2. `ambiguous_retry = fail_fast` останавливает запрос без вызова второго
//!    ключа/слота и отдаёт структурированный 504.
//! 3. Тяжёлое тело (`>= ambiguous_no_retry_above_bytes`) не повторяется даже
//!    с политикой по умолчанию.
//! 4. Исчерпанный бюджет не обещает «следующий слот/ключ».
//! 5. Мёртвый SOCKS-прокси отказывает за connect-таймаут 2–4 с и
//!    классифицируется как `SafeSameKey` (неоднозначности доставки нет).

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{json, Value};

use cloud_routers_core::config::{AmbiguousRetryPolicy, ComboRetryOverrides, RetryConfig};

use crate::app;
use crate::integration_tests::{
    all_event_messages, body_string, key, ok_chat_behavior, post_chat, start_mock, state_combo,
    state_combo_with_attempts,
};
use crate::proxy;
use crate::upstream::ProxySpec;

#[tokio::test]
async fn sole_ambiguous_504_reports_sole_budget_and_null_left_without_limit() {
    // P0 (спец B23 WP4): у одиночного пути потолок — sole_max_total_secs
    // (0 — без лимита), а не COMBO_ATTEMPT_HARD_CAP; budget_left_secs при
    // выключенном лимите — null («без лимита»), не путать с «исчерпан».
    let mut config = cloud_routers_core::config::GatewayConfig::default();
    config.retry.sole_max_total_secs = 0;
    let budget = proxy::RouteBudget::Sole { deadline: None };
    let r = proxy::ambiguous_timeout_response(
        "solo",
        "ожидание заголовков",
        Duration::from_secs(12),
        budget,
        &["k1".to_string()],
        "исчерпан лимит ожидания одиночного пути (`sole_max_total_secs` = 0 с)",
        &config,
    );
    assert_eq!(r.status(), StatusCode::GATEWAY_TIMEOUT);
    let text = body_string(r).await;
    let body: Value = serde_json::from_str(&text).expect("структурированный JSON");
    let err = &body["error"];
    assert_eq!(err["code"], "request_timeout");
    assert_eq!(err["delivery_status"], "ambiguous");
    assert_eq!(
        err["attempt_cap_secs"], 0,
        "Sole: потолок = sole_max_total_secs (0), а не 60: {text}"
    );
    assert!(
        err["budget_left_secs"].is_null(),
        "без лимита — null, а не 0: {text}"
    );

    // С живым лимитом остаток отдаётся числом секунд (не null).
    config.retry.sole_max_total_secs = 600;
    let budget = proxy::RouteBudget::Sole {
        deadline: Some(Instant::now() + Duration::from_secs(200)),
    };
    let r = proxy::ambiguous_timeout_response(
        "solo",
        "ожидание заголовков",
        Duration::from_secs(12),
        budget,
        &["k1".to_string()],
        "причина",
        &config,
    );
    let text = body_string(r).await;
    let body: Value = serde_json::from_str(&text).expect("структурированный JSON");
    let err = &body["error"];
    assert_eq!(err["attempt_cap_secs"], 600, "Sole: потолок = sole_max_total_secs");
    let left = err["budget_left_secs"].as_u64().expect("остаток числом");
    assert!((190..=200).contains(&left), "остаток ~200 с: {left}");
}

#[test]
fn combo_override_raises_attempt_cap_above_60s_without_touching_global() {
    // Глобальный бюджет не трогается: per-combo потолок попытки — отдельный
    // слой поверх него.
    let global = RetryConfig::default();
    assert_eq!(global.max_total_secs, 120);

    let default_budget = proxy::effective_combo_budget(&global, None);
    assert_eq!(default_budget.attempt_hard_cap_secs, 60);
    assert!(!default_budget.attempt_cap_explicit);

    let combo = ComboRetryOverrides {
        max_total_secs: Some(600),
        attempt_hard_cap_secs: Some(300),
        probe_hard_cap_secs: Some(300),
        ambiguous_retry: Some(AmbiguousRetryPolicy::FailFast),
        ambiguous_no_retry_above_bytes: None,
    };
    let eff = proxy::effective_combo_budget(&global, Some(&combo));
    assert_eq!(eff.max_total_secs, 600, "per-combo бюджет failover");
    assert_eq!(eff.attempt_hard_cap_secs, 300);
    assert!(eff.attempt_cap_explicit);
    assert_eq!(eff.ambiguous_retry, AmbiguousRetryPolicy::FailFast);
    assert_eq!(
        global.max_total_secs, 120,
        "глобальный retry.max_total_secs не изменился"
    );

    let now = Instant::now();
    // Бюджет связки 400 с: попытка = min(400, 300) = 300 с, а не 60 с и не
    // скрытая половина остатка.
    let budget = proxy::RouteBudget::combo_member_with(Some(now + Duration::from_secs(400)), eff);
    assert_eq!(
        proxy::attempt_deadline_for(budget, now, false, 1, false),
        Some(now + Duration::from_secs(300)),
        "явный потолок попытки режет остаток без скрытых 60 с"
    );
    // Остаток меньше потолка — попытка получает весь остаток.
    let small = proxy::RouteBudget::combo_member_with(Some(now + Duration::from_secs(45)), eff);
    assert_eq!(
        proxy::attempt_deadline_for(small, now, false, 1, false),
        Some(now + Duration::from_secs(45))
    );
    // Проба с явным потолком 300 не делится пополам тайно: при остатке 100 с
    // она получает 100 с, а не 50.
    let probe_budget =
        proxy::RouteBudget::combo_member_with(Some(now + Duration::from_secs(100)), eff);
    let probe = proxy::probe_cap_for_budget(&global, "p", "m", probe_budget);
    assert!(
        probe > Duration::from_secs(99) && probe <= Duration::from_secs(100),
        "явный probe_hard_cap_secs не делится пополам: {probe:?}"
    );
}

#[tokio::test]
async fn ambiguous_timeout_fail_fast_stops_without_second_key_call() {
    // Политика ambiguous_retry=fail_fast: после таймаута заголовков повтор
    // запрещён — ни вторым ключом того же участника, ни следующим участником.
    let mut hang = ok_chat_behavior();
    hang.chat_delay_ms = 30_000;
    let (base_a, mock_a) = start_mock(hang).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo_with_attempts(
        &base_a,
        vec![key("ka1", "sk-a1", true), key("ka2", "sk-a2", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
        3,
    );
    state
        .update_config(|cfg| {
            let combo = cfg
                .combos
                .iter_mut()
                .find(|c| c.name == "fast")
                .ok_or_else(|| "нет комбо fast".to_string())?;
            combo.retry = Some(ComboRetryOverrides {
                max_total_secs: Some(30),
                attempt_hard_cap_secs: Some(1),
                ambiguous_retry: Some(AmbiguousRetryPolicy::FailFast),
                ..Default::default()
            });
            Ok(())
        })
        .expect("combo retry");

    let started = Instant::now();
    let r = post_chat(state.clone(), json!({"model":"fast","messages":[]})).await;
    let elapsed = started.elapsed();
    assert_eq!(r.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        elapsed < Duration::from_secs(5),
        "fail_fast не тянет вторую попытку: {elapsed:?}"
    );
    let text = body_string(r).await;
    let body: Value = serde_json::from_str(&text).expect("структурированный JSON");
    let err = &body["error"];
    assert_eq!(err["type"], "timeout_error");
    assert_eq!(err["code"], "request_timeout");
    assert_eq!(err["delivery_status"], "ambiguous");
    assert_eq!(err["phase"], "waiting_headers");
    assert_eq!(err["attempt_cap_secs"], 1);
    assert_eq!(err["retried_after_ambiguous"], false);
    assert_eq!(err["keys_tried"], json!(["ka1"]));
    assert!(
        err["message"]
            .as_str()
            .unwrap_or_default()
            .contains("fail_fast"),
        "причина запрета названа: {text}"
    );
    assert_eq!(
        mock_a.chat_count(),
        1,
        "повтор другим ключом не отправлялся"
    );
    assert_eq!(mock_b.chat_count(), 0, "следующий участник не вызывался");
    let logs = all_event_messages(&state);
    assert!(logs.contains("повтор не отправляется"), "{logs}");
    assert!(
        !logs.contains("переключаемся на другой ключ"),
        "ложного обещания другого ключа нет: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ambiguous_large_payload_skips_retry_and_returns_structured_504() {
    // Тяжёлое тело (>= порога) при неоднозначной доставке не повторяется
    // даже с дефолтной политикой AllowOtherKey: клиент получает структурный
    // 504, второй участник не вызывается.
    let mut hang = ok_chat_behavior();
    hang.chat_delay_ms = 30_000;
    let (base_a, mock_a) = start_mock(hang).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    state
        .update_config(|cfg| {
            let combo = cfg
                .combos
                .iter_mut()
                .find(|c| c.name == "fast")
                .ok_or_else(|| "нет комбо fast".to_string())?;
            combo.retry = Some(ComboRetryOverrides {
                max_total_secs: Some(30),
                attempt_hard_cap_secs: Some(1),
                ambiguous_no_retry_above_bytes: Some(16),
                ..Default::default()
            });
            Ok(())
        })
        .expect("combo retry");

    let content = "x".repeat(64);
    let r = post_chat(
        state.clone(),
        json!({
            "model": "fast",
            "messages": [{"role": "user", "content": content}],
        }),
    )
    .await;
    assert_eq!(r.status(), StatusCode::GATEWAY_TIMEOUT);
    let text = body_string(r).await;
    let body: Value = serde_json::from_str(&text).expect("структурированный JSON");
    let err = &body["error"];
    assert_eq!(err["code"], "request_timeout");
    assert_eq!(err["delivery_status"], "ambiguous");
    assert_eq!(err["retried_after_ambiguous"], false);
    assert_eq!(err["keys_tried"], json!(["ka1"]));
    assert!(
        err["message"]
            .as_str()
            .unwrap_or_default()
            .contains("порога 16 байт"),
        "причина — тяжёлое тело: {text}"
    );
    assert_eq!(mock_a.chat_count(), 1);
    assert_eq!(
        mock_b.chat_count(),
        0,
        "повтор на следующем участнике запрещён"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn exhausted_budget_logs_no_next_slot_promise() {
    // Исчерпанный бюджет связки + неоднозначная доставка: журнал обязан
    // честно назвать пропущенных участников и НЕ обещать переход/другой ключ.
    let mut hang = ok_chat_behavior();
    hang.chat_delay_ms = 30_000;
    let (base_a, mock_a) = start_mock(hang).await;
    let (base_b, mock_b) = start_mock(ok_chat_behavior()).await;
    let (state, dir) = state_combo(
        &base_a,
        vec![key("ka1", "sk-a1", true)],
        Some(&base_b),
        vec![key("kb1", "sk-b1", true)],
        None,
        None,
    );
    state
        .update_config(|cfg| {
            let combo = cfg
                .combos
                .iter_mut()
                .find(|c| c.name == "fast")
                .ok_or_else(|| "нет комбо fast".to_string())?;
            combo.retry = Some(ComboRetryOverrides {
                max_total_secs: Some(1),
                ..Default::default()
            });
            Ok(())
        })
        .expect("combo retry");

    let started = Instant::now();
    let r = post_chat(state.clone(), json!({"model":"fast","messages":[]})).await;
    assert_eq!(r.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "бюджет 1 с обязан остановить запрос: {:?}",
        started.elapsed()
    );
    let text = body_string(r).await;
    let body: Value = serde_json::from_str(&text).expect("структурированный JSON");
    assert_eq!(body["error"]["delivery_status"], "ambiguous");
    assert_eq!(body["error"]["budget_left_secs"], 0);
    assert_eq!(mock_a.chat_count(), 1);
    assert_eq!(mock_b.chat_count(), 0);

    let logs = all_event_messages(&state);
    assert!(logs.contains("повтор не отправляется"), "{logs}");
    assert!(
        logs.contains("бюджет failover 1 с исчерпан"),
        "исчерпание бюджета названо: {logs}"
    );
    assert!(
        logs.contains("участники 2/2–2/2 не вызываются"),
        "пропущенные участники перечислены: {logs}"
    );
    assert!(
        !logs.contains("переход к следующему") && !logs.contains("переключаемся на другой ключ"),
        "ложных обещаний перехода нет: {logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dead_socks_proxy_fails_fast_as_safe_same_key() {
    // ТЗ спеца B37/R73 (P0): connect-таймаут прокси 2–4 с. Прокси, который
    // принял TCP и молчит на SOCKS-рукопожатие, обязан упасть за этот таймаут,
    // а ошибка — классифицироваться как SafeSameKey (тело запроса наружу не
    // уходило, дубля доставки нет).
    assert!(
        app::PROXY_CONNECT_TIMEOUT >= Duration::from_secs(2)
            && app::PROXY_CONNECT_TIMEOUT <= Duration::from_secs(4),
        "connect-таймаут прокси в границах 2–4 с: {:?}",
        app::PROXY_CONNECT_TIMEOUT
    );

    // Молчащий SOCKS: принимаем соединение и держим, не отвечая.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind silent socks");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });

    let spec = ProxySpec {
        kind: cloud_routers_core::config::PROXY_TYPE_SOCKS5.into(),
        host: "127.0.0.1".into(),
        port,
        user: None,
        password: None,
    };
    let client = app::build_proxy_client(&spec).expect("прокси-клиент собирается без сети");

    let started = Instant::now();
    let attempt = tokio::time::timeout(
        Duration::from_secs(8),
        client.get("http://upstream.invalid/v1/models").send(),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(7),
        "мёртвый SOCKS обязан отказывать за connect-таймаут, а не висеть: {elapsed:?}"
    );
    let result = attempt.expect("запрос обязан упасть по connect-таймауту");
    let err = result.expect_err("молчащий прокси не может обслужить запрос");
    assert!(err.is_timeout(), "отказ по таймауту соединения: {err}");
    // Классификация в proxy.rs: `is_timeout() && !is_connect()` — неоднозначная
    // доставка; connect-таймаут обязан идти как SafeSameKey.
    let ambiguous = err.is_timeout() && !err.is_connect();
    assert!(
        !ambiguous,
        "connect-таймаут прокси — SafeSameKey, а не неоднозначная доставка: {err}"
    );
}
