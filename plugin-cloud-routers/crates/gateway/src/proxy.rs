//! Прокси инференса: `POST /v1/chat/completions`.
//!
//! ## Инвариант «нет ретрая после первого байта»
//!
//! Это единственное место, где легко сделать тихую ошибку. Когда шлюз отдаёт
//! SSE-поток, байты уходят клиенту (IDE) непрерывно. Если апстрим оборвался на
//! середине, повтор запроса другим ключом дал бы клиенту **второй** ответ,
//! склеенный с первым: две строки, два `finish_reason`, оборванный JSON.
//!
//! Поэтому ретрай живёт **строго вокруг** `send()` и проверки статуса, а как
//! только получен неретраибельный ответ, управление уходит в
//! [`build_passthrough_response`] и обратно не возвращается. Структурная
//! гарантия, а не проверка «если что» — её нельзя случайно сломать добавлением
//! `if` в другом месте.
//!
//! ## Что считается ретраибельным
//!
//! Только отказы, где виноват ключ или канал, а не запрос:
//! транспорт, `429`, `5xx`, `401/403`. Ошибки самого запроса (`400`, `404`,
//! `422`) возвращаются клиенту как есть: повтор с другим ключом дал бы тот же
//! ответ и только задержал ошибку.
//!
//! ## Порядок ключей
//!
//! `KeyRotation::candidates` отдаёт ключи в round-robin порядке, уже без
//! кулдаунов. Если живых ключей не осталось, делается **один** сброс кулдаунов
//! (иначе шлюз деградирует в вечный 503), и только потом — ошибка.

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use cloud_routers_core::config::{ComboConfig, GatewayConfig, ProviderConfig, trim_base_url};
use cloud_routers_core::keys::{busy_kind_for_code, parse_retry_after, FailureKind};
use cloud_routers_core::models::{resolve_combo, resolve_user_combo};
use futures_util::StreamExt;
use serde_json::json;
use std::time::Instant;

use crate::app::AppState;

/// Максимальный размер тела запроса.
///
/// Стандартный лимит axum — 2 МБ, чего не хватает: запросы с картинками приходят
/// как base64 внутри JSON и легко переваливают за мегабайт. Обрезать такой
/// запрос молча нельзя — клиент получил бы внятную ошибку вместо работы.
pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Тело ошибки в формате OpenAI API.
///
/// Формат обязателен: IDE (Cursor, Cline, Roo) парсят тело ошибки и показывают
/// пользователю `error.message`. Наша произвольная строка превратилась бы в
/// «неизвестная ошибка».
pub fn openai_error(status: StatusCode, message: impl Into<String>, kind: &str) -> Response {
    let body = json!({
        "error": {
            "message": message.into(),
            "type": kind,
            "param": serde_json::Value::Null,
            "code": serde_json::Value::Null,
        }
    });
    (status, axum::Json(body)).into_response()
}

/// Ошибка 404 для неизвестной модели.
///
/// В тексте перечислены известные комбо: клиенту полезно знать, что список
/// пуст из-за неверного id, а не из-за пустой конфигурации.
fn unknown_model(model: &str, known: &[String]) -> Response {
    let hint = if known.is_empty() {
        "в шлюзе нет ни одного настроенного провайдера с обнаруженными моделями".to_string()
    } else {
        format!("доступные модели: {}", known.join(", "))
    };
    openai_error(
        StatusCode::NOT_FOUND,
        format!("Модель «{}» не найдена. {}", model, hint),
        "invalid_request_error",
    )
}

/// Точка входа обработчика `POST /v1/chat/completions`.
pub async fn chat_completions(state: axum::extract::State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let payload: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                format!("Тело запроса не является корректным JSON: {}", e),
                "invalid_request_error",
            )
        }
    };
    let Some(model) = payload.get("model").and_then(|v| v.as_str()).map(|s| s.to_string()) else {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "В запросе отсутствует поле \"model\"",
            "invalid_request_error",
        );
    };
    if model.trim().is_empty() {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "Поле \"model\" пустое",
            "invalid_request_error",
        );
    }

    let config = state.config();
    let known: Vec<String> = cloud_routers_core::models::list_all_combos(&config)
        .into_iter()
        .map(|c| c.name)
        .collect();

    // Пользовательская связка проверяется первой: имя без `/` не пересекается
    // с форматом «провайдер/модель» (инвариант валидации конфига), а сама
    // связка — явное намерение пользователя, а не выведенный каталог.
    if let Some(combo) = resolve_user_combo(&config, &model) {
        return route_user_combo(&state, &headers, &payload, &config, combo).await;
    }

    let resolved = resolve_combo(&config.providers, &model);

    // Клонируем провайдера сразу: дальше цикл ретрая работает без блокировки
    // конфигурации, иначе деактивация ключа внутри цикла встала бы в deadlock
    // на RwLock.
    let provider: ProviderConfig = match resolved.as_ref() {
        Some((p, _)) => (*p).clone(),
        None => return unknown_model(&model, &known),
    };
    // `resolve_combo` вернул id модели из списка обнаруженных — тот же самый,
    // что прислал клиент, но с тем же временем жизни, что и конфигурация.
    let upstream_model = match resolved {
        Some((_, m)) => m.to_string(),
        None => return unknown_model(&model, &known),
    };

    // Одиночный провайдер переходить «дальше» не может: любой исход — ответ.
    match route_provider(&state, &headers, &payload, &config, provider, upstream_model, None, &model)
        .await
    {
        AttemptOutcome::Final(r) | AttemptOutcome::Exhausted(r) | AttemptOutcome::Broken(r) => r,
    }
}

/// Итог одной попытки маршрутизации на провайдера (по набору его ключей).
///
/// Различает «ответ отдан клиенту» от «участник исчерпан»: цепочка связки
/// переходит к следующему участнику только при исчерпании ключей и при
/// конфигурационной ошибке провайдера. Повтор после передачи байтов клиенту
/// невозможен по определению (инвариант модуля), а 4xx-ошибки запроса легли бы
/// одинаково на любого участника — переход к нему только задержал бы честный
/// ответ.
enum AttemptOutcome {
    /// Ответ апстрима передан клиенту (успех или честная ошибка запроса).
    Final(Response),
    /// Все кандидаты ключей отказали — связка идёт к следующему участнику;
    /// ответ здесь — последняя ошибка (её же получает клиент, если участников
    /// больше нет).
    Exhausted(Response),
    /// Провайдер не готов маршрутизировать (ошибка построения запроса —
    /// конфигурация провайдера, а не запроса) — связка идёт дальше.
    Broken(Response),
}

/// Маршрутизация запроса по пользовательской связке: участники в порядке
/// приоритета конфига, при исчерпании участника — переход к следующему, с
/// журналом до и после каждого перехода (тишина между переходами = ложь).
///
/// Участник пропускается с `warn`-записью, если его провайдер удалён/выключен
/// или модель больше не обнаружена: конфиг мог измениться после сохранения
/// связки, и молча отправить запрос «в никуда» нельзя, но и ронять всю связку
/// из-за одного участника не нужно — на это и fallback.
async fn route_user_combo(
    state: &AppState,
    headers: &HeaderMap,
    payload: &serde_json::Value,
    config: &GatewayConfig,
    combo: &ComboConfig,
) -> Response {
    state.events().info(format!(
        "связка «{}»: цепочка {}",
        combo.name,
        combo
            .members
            .iter()
            .map(|m| format!("{}/{}", m.provider_id, m.model_id))
            .collect::<Vec<_>>()
            .join(" → ")
    ));
    let total = combo.members.len();
    let mut last: Option<Response> = None;
    for (idx, member) in combo.members.iter().enumerate() {
        let Some(provider) = config.provider(&member.provider_id).cloned() else {
            state.events().warn(format!(
                "связка «{}»: участник {}/{} — провайдера «{}» нет в конфигурации, пропущен",
                combo.name, member.provider_id, member.model_id, member.provider_id
            ));
            continue;
        };
        if !provider.is_enabled {
            state.events().warn(format!(
                "связка «{}»: участник {}/{} — провайдер «{}» выключен, пропущен",
                combo.name, member.provider_id, member.model_id, member.provider_id
            ));
            continue;
        }
        if !provider.models.iter().any(|m| m.id == member.model_id) {
            state.events().warn(format!(
                "связка «{}»: участник {}/{} — модель «{}» больше не обнаружена у провайдера «{}», пропущен",
                combo.name, member.provider_id, member.model_id, member.model_id, member.provider_id
            ));
            continue;
        }
        // Разрешённое подмножество ключей — ДО первой попытки: диагностика
        // «какие ключи были разрешены» не должна восстанавливаться по косвенным
        // признакам после отказа.
        state.events().info(format!(
            "связка «{}»: попытка {}/{} — провайдер «{}» модель «{}», разрешённые ключи: {}",
            combo.name,
            idx + 1,
            total,
            member.provider_id,
            member.model_id,
            member
                .key_ids
                .as_ref()
                .map(|ids| ids.join(", "))
                .unwrap_or_else(|| "все активные".to_string())
        ));
        let outcome = route_provider(
            state,
            headers,
            payload,
            config,
            provider,
            member.model_id.clone(),
            member.key_ids.as_deref(),
            &combo.name,
        )
        .await;
        match outcome {
            AttemptOutcome::Final(r) => return r,
            AttemptOutcome::Exhausted(r) | AttemptOutcome::Broken(r) => {
                if idx + 1 < total {
                    state.events().warn(format!(
                        "связка «{}»: участник {}/{} («{}») не принял запрос — переход к следующему",
                        combo.name,
                        idx + 1,
                        total,
                        member.provider_id
                    ));
                }
                last = Some(r);
            }
        }
    }
    state.events().error(format!(
        "запрос «{}» по связке «{}» не выполнен: отказали все пригодные участники",
        combo.name, combo.name
    ));
    last.unwrap_or_else(|| {
        openai_error(
            StatusCode::BAD_GATEWAY,
            format!(
                "У связки «{}» нет ни одного пригодного участника: все ссылаются на отсутствующих или выключенных провайдеров",
                combo.name
            ),
            "configuration_error",
        )
    })
}

/// Прогнать запрос через одного провайдера: сборка кандидатов, цикл попыток,
/// честная ошибка в конце.
///
/// Единая точка логики попыток для обоих форматов запросов: per-provider комбо
/// (`resolve_combo`) и участники пользовательской связки (`route_user_combo`).
/// Двух копий цикла быть не должно — правила ретраев разъехались бы при
/// первой же правке.
///
/// `allowed_keys` — подмножество ключей участника связки: `Some(ids)` — только
/// эти ключи в **порядке массива** (детерминированный порядок попыток; неактивные
/// и спящие в кулдауне пропускаются), `None` — обычная round-robin ротация всех
/// активных ключей провайдера со сбросом кулдаунов при полном сне.
#[allow(clippy::too_many_arguments)]
async fn route_provider(
    state: &AppState,
    headers: &HeaderMap,
    payload: &serde_json::Value,
    config: &GatewayConfig,
    provider: ProviderConfig,
    upstream_model: String,
    allowed_keys: Option<&[String]>,
    requested_model: &str,
) -> AttemptOutcome {
    let adapter = match crate::protocol::adapter_for(provider.protocol) {
        Ok(a) => a,
        // Конфигурация этого провайдера сломана (нет URL релея, сломан
        // маршрут) — запрос ни при чём: другой участник связки может быть
        // настроен верно. У одиночного провайдера Broken — просто ответ.
        Err(e) => return AttemptOutcome::Broken(openai_error(StatusCode::BAD_GATEWAY, e, "configuration_error")),
    };

    // ── Кандидаты ────────────────────────────────────────────────────────────
    // API-ключи: ротация с кулдаунами (прежнее поведение). OAuth: сессия одна,
    // ретраить нечего — один кандидат с id сессии для журнала и диагностики.
    let provider_id = provider.id.clone();
    let oauth_credential: Option<String> = match &provider.auth {
        cloud_routers_core::protocol::ProviderAuth::ApiKeys => None,
        cloud_routers_core::protocol::ProviderAuth::OAuth { .. } => {
            match credential_for(&state, &provider).await {
                Ok(c) => Some(c),
                Err(e) => return AttemptOutcome::Exhausted(openai_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    e,
                    "insufficient_quota",
                )),
            }
        }
    };
    // Пары (id_для_журнала, секрет). Для OAuth секрет один на всех.
    let mut attempts: Vec<(String, String)> = Vec::new();
    if let Some(cred) = oauth_credential {
        attempts.push(("oauth".to_string(), cred));
    } else {
        // Кандидаты: явное подмножество участника связки (порядок массива,
        // календарь кулдаунов только читается — сама выборка попыток в него
        // ничего не добавляет) либо обычная ротация всех активных ключей.
        let key_ids: Vec<String> = match allowed_keys {
            Some(ids) => ids
                .iter()
                .filter(|id| {
                    provider.keys.iter().any(|k| {
                        &k.id == *id
                            && k.is_active
                            && !k.key.trim().is_empty()
                            && state.rotation().is_available(&provider_id, &k.id)
                    })
                })
                .cloned()
                .collect(),
            None => {
                let mut key_ids = state.rotation().candidates(&provider_id, &provider.keys);
                if key_ids.is_empty()
                    && state.rotation().reset_if_all_sleeping(&provider_id, &provider.keys)
                {
                    state.events().warn(format!(
                        "провайдер «{}»: все ключи были в кулдауне — сброшены кулдауны, пробуем снова",
                        provider_id
                    ));
                    key_ids = state.rotation().candidates(&provider_id, &provider.keys);
                }
                key_ids
            }
        };
        for key_id in key_ids {
            let Some(key) = provider.keys.iter().find(|k| k.id == key_id) else {
                continue;
            };
            attempts.push((key.id.clone(), key.key.clone()));
        }
    }
    if attempts.is_empty() {
        let total = provider.keys.len();
        let active = provider.keys.iter().filter(|k| k.is_active).count();
        let reason = match allowed_keys {
            Some(ids) => format!(
                "У участника «{}» связки «{}» нет доступных ключей из разрешённого подмножества ({}): неактивны или в кулдауне. У провайдера всего {}, включено {}.",
                provider_id,
                requested_model,
                if ids.is_empty() { "список пуст".to_string() } else { ids.join(", ") },
                total,
                active
            ),
            None => format!(
                "У провайдера «{}» нет доступных ключей (всего {}, включено {}). Добавьте ключ или включите его в настройках шлюза.",
                provider_id, total, active
            ),
        };
        return AttemptOutcome::Exhausted(openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            reason,
            "insufficient_quota",
        ));
    }

    let mut last: Option<Response> = None;
    let mut attempted: Vec<String> = Vec::new();
    // Тело запроса в дамп — один раз на запрос (первая попытка): между
    // попытками ключей тело не меняется, дублирование сделало бы файл враньём.
    let mut request_dumped = false;

    for (key_id, api_key) in attempts {
        attempted.push(key_id.clone());

        let up = match adapter.chat_request(
            &provider,
            &config,
            &api_key,
            &headers,
            &payload,
            &upstream_model,
        ) {
            Ok(u) => u,
            // Построение запроса упало на серверной конфигурации (нет URL
            // релея, сломан маршрут), а не на запросе клиента: конфигурация
            // провайдера не починится следующим ключом — выход из цикла.
            Err(e) => {
                return AttemptOutcome::Broken(openai_error(
                    StatusCode::BAD_GATEWAY,
                    e,
                    "configuration_error",
                ))
            }
        };
        let req = match build_reqwest(&state, &up) {
            Ok(r) => r,
            // Сборка запроса упала на конфигурации сервера (битый прокси-клиент),
            // а не на запросе клиента: ретраи другим ключом не починят её.
            Err(e) => {
                return AttemptOutcome::Broken(openai_error(
                    StatusCode::BAD_GATEWAY,
                    e,
                    "configuration_error",
                ))
            }
        };
        if !request_dumped {
            request_dumped = true;
            // Query не пишется: у части провайдеров ключ живёт в query-параметре
            // (срезает сам дампер, см. bodydump::strip_query).
            let url = up.route.request_url();
            let stream = payload.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
            state.dump().request(requested_model, &provider_id, &key_id, url, stream, &up.body);
        }
        let route_note = up.route.describe(provider.relay_id.as_deref());
        state.events().info(format!(
            "запрос {} → провайдер «{}» модель «{}» ключ {} ({})",
            requested_model, provider_id, upstream_model, key_id, route_note
        ));

        let attempt_started = Instant::now();
        let response = match state.http().execute(req).await {
            Ok(r) => r,
            Err(e) => {
                state.dump().transport_error(
                    requested_model,
                    &provider_id,
                    &key_id,
                    &crate::neterr::describe(&e),
                    attempt_started.elapsed().as_millis() as u64,
                );
                state.rotation().mark_failure(&provider_id, &key_id, FailureKind::Transport, None);
                // Транспортный отказ — реальная ошибка (не 429-лимит): красный
                // уровень, чтобы «релей нестабилен / работает через раз» было
                // видно (запрос владельца 24.11.2026).
                state.events().error(format!(
                    "ключ {} провайдера «{}» ({}): транспортная ошибка ({}), пробуем следующий",
                    key_id, provider_id, route_note, crate::neterr::describe(&e)
                ));
                last = Some(openai_error(
                    StatusCode::BAD_GATEWAY,
                    format!("Не удалось связаться с провайдером «{}»: {}", provider_id, crate::neterr::describe(&e)),
                    "upstream_connection_error",
                ));
                continue;
            }
        };

        let status = response.status();
        match FailureKind::from_status(status.as_u16()) {
            Some(kind) => {
                // ── Отказ, который имеет смысл повторить ────────────────────
                let retry_after = parse_retry_after(response.headers().get("retry-after").and_then(|v| v.to_str().ok()));
                let detail = response.text().await.unwrap_or_default();
                // Уточнение по телу: «занято» приходит не только кадром внутри
                // SSE, но и обычным статусом (`503` + `{"error":{"code":
                // "upstream_busy"}}` — живой случай 100milionseek 26.11.2026).
                // Тело уже прочитано, разбор бесплатен, а семантика другая:
                // короткий кулдаун и 429 наружу вместо 15 с и 5xx.
                let kind = busy_code_in_body(&detail, &provider.busy_error_codes).unwrap_or(kind);
                // Отказ ключа — тоже факт о провайдере: тело ответа (текст квоты,
                // причина 401) в дампе, чтобы разбирать ротацию по файлам.
                state.dump().response(
                    requested_model,
                    &provider_id,
                    &key_id,
                    status.as_u16(),
                    attempt_started.elapsed().as_millis() as u64,
                    false,
                    detail.as_bytes(),
                    detail.len() as u64,
                    true,
                );
                let is_oauth = key_id == "oauth";
                if !is_oauth {
                    state.rotation().mark_failure(&provider_id, &key_id, kind, retry_after);
                }
                let cooldown = kind.cooldown(retry_after);

                if kind.deactivates_key() && !is_oauth {
                    deactivate_key(&state, &provider_id, &key_id);
                    state.events().error(format!(
                        "ключ {} провайдера «{}» ({}) отклонён апстримом (HTTP {}) — ключ выключен",
                        key_id, provider_id, route_note, status.as_u16()
                    ));
                } else if kind.deactivates_key() && is_oauth {
                    // OAuth-сессию деактивацией ключа не лечат: 401/403 здесь —
                    // протухший access-токен, а не мёртвый секрет. Сессия
                    // помечается протухшей проактивным рефрешем (шаг 4), а не
                    // выключением несуществующего ключа.
                    state.events().error(format!(
                        "OAuth-сессия провайдера «{}» ({}) отклонена апстримом (HTTP {}) — нужен рефреш токена",
                        provider_id, route_note, status.as_u16()
                    ));
                } else if kind == FailureKind::Busy {
                    // «Занято» статусом (503/529 с busy-кодом в теле): ключ не
                    // виноват, апстрим просит подождать — жёлтый уровень, как у
                    // 429, а не красный «провайдер сломался».
                    state.events().warn(format!(
                        "ключ {} провайдера «{}» ({}): апстрим занят (HTTP {}), пауза {} с, пробуем следующий",
                        key_id,
                        provider_id,
                        route_note,
                        status.as_u16(),
                        cooldown.as_secs()
                    ));
                } else if status.as_u16() == 429 {
                    // 429 — лимит провайдера, а не отказ релея: жёлтый уровень
                    // (владелец 24.11.2026: «429 — это понятно, лимит»).
                    state.events().warn(format!(
                        "ключ {} провайдера «{}» ({}): HTTP 429, пауза {} с, пробуем следующий",
                        key_id, provider_id, route_note, cooldown.as_secs()
                    ));
                } else {
                    // 5xx (в т.ч. 502 из воркера релея) — реальный отказ
                    // апстрима/канала: красный уровень, не 429-ный жёлтый.
                    state.events().error(format!(
                        "ключ {} провайдера «{}» ({}): HTTP {}, пауза {} с, пробуем следующий",
                        key_id, provider_id, route_note, status.as_u16(), cooldown.as_secs()
                    ));
                }

                // Наружу: для «занято» — 429 независимо от того, пришёл отказ
                // статусом или кадром в потоке (клиент должен видеть один и тот
                // же ретраибельный ответ). Остальные отказы — как пришли.
                last = Some(if kind == FailureKind::Busy {
                    match crate::protocol::error_from_value(
                        &serde_json::from_str(&detail).unwrap_or(serde_json::Value::Null),
                    ) {
                        Some(error) => upstream_busy_response(&provider_id, &key_id, &error),
                        None => openai_error(
                            StatusCode::TOO_MANY_REQUESTS,
                            format!(
                                "[провайдер {}, ключ {}] апстрим занят (HTTP {})",
                                provider_id,
                                key_id,
                                status.as_u16()
                            ),
                            openai_error_type(kind),
                        ),
                    }
                } else {
                    upstream_error_response(status, &provider_id, &key_id, &detail, kind)
                });
                continue;
            }
            None => {
                // ── Окно «передумать»: ответ получен, но клиенту не отдан ────
                // Апстрим умеет сообщать об отказе внутри успешного потока:
                // HTTP 200 + `data: {"error":{...,"code":"upstream_busy"}}`. По
                // статусу это неотличимо от здорового ответа, поэтому решает
                // проба начала потока. Пока клиенту не ушёл ни один байт,
                // повтор другим ключом не создаёт склейки двух ответов —
                // инвариант модуля соблюдён. Как только префикс отдан, возврата
                // нет: ниже ни одного `continue` по ключу.
                let final_status = status;
                let content_type = response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                // Проба — только для потоков, размеченных кадрами, которые
                // адаптер умеет разбирать. Kiro (бинарный EventStream) сюда не
                // попадает: поиск `\n\n` в нём бессмыслен и добавил бы задержку.
                let inspectable = adapter.is_stream_response(&content_type)
                    && adapter.stream_frames_are_inspectable();

                let dump_ctx = crate::bodydump::DumpCtx {
                    dumper: state.dump(),
                    model: requested_model.to_string(),
                    provider: provider_id.clone(),
                    key: key_id.clone(),
                    started: attempt_started,
                };

                let passthrough = if inspectable {
                    match crate::streamprobe::probe_stream(
                        Box::pin(response.bytes_stream()),
                        adapter.as_ref(),
                        crate::streamprobe::ProbeLimits::default(),
                    )
                    .await
                    {
                        crate::streamprobe::ProbeOutcome::Pass { prefix, rest, reason } => {
                            // Сдача пробы по тишине/потолку — не ошибка, но и не
                            // норма: поздняя ошибка апстрима уйдёт клиенту как
                            // есть, и failover не сработает. Без этой строки
                            // такой случай неотличим от здорового потока —
                            // именно на этом разбор 27.11.2026 и застрял.
                            if matches!(
                                reason,
                                crate::streamprobe::PassReason::HardCap
                            ) {
                                state.events().warn(format!(
                                    "ключ {} провайдера «{}» ({}): проба не дождалась контента за {} с (потолок ожидания), отдаём поток как есть — поздняя ошибка апстрима клиенту не будет заменена",
                                    key_id,
                                    provider_id,
                                    route_note,
                                    attempt_started.elapsed().as_secs(),
                                ));
                            }
                            build_stream_passthrough(
                                final_status,
                                content_type,
                                prefix,
                                rest,
                                Some(dump_ctx),
                                Some((
                                    provider.protocol,
                                    std::sync::Arc::from(provider.busy_error_codes.clone()),
                                )),
                            )
                        }
                        crate::streamprobe::ProbeOutcome::Broken(e) => {
                            // Обрыв до первого содержательного кадра: клиенту не
                            // ушло ни байта — попытку можно повторить.
                            state.dump().transport_error(
                                requested_model,
                                &provider_id,
                                &key_id,
                                &crate::neterr::describe(&e),
                                attempt_started.elapsed().as_millis() as u64,
                            );
                            state.rotation().mark_failure(
                                &provider_id,
                                &key_id,
                                FailureKind::Transport,
                                None,
                            );
                            state.events().warn(format!(
                                "ключ {} провайдера «{}» ({}): поток оборвался до первого кадра ({}), пробуем следующий",
                                key_id,
                                provider_id,
                                route_note,
                                crate::neterr::describe(&e)
                            ));
                            last = Some(openai_error(
                                StatusCode::BAD_GATEWAY,
                                format!(
                                    "Провайдер «{}» оборвал поток до первого кадра: {}",
                                    provider_id,
                                    crate::neterr::describe(&e)
                                ),
                                "upstream_read_error",
                            ));
                            continue;
                        }
                        crate::streamprobe::ProbeOutcome::Error { error, prefix, rest } => {
                            let busy = error.code.as_deref().and_then(|code| {
                                busy_kind_for_code(code, &provider.busy_error_codes)
                            });
                            match busy {
                                Some(kind) => {
                                    // «Занято»: ключ не виноват, апстрим просит
                                    // подождать. Короткий кулдаун, ключ не
                                    // выключаем, наружу — 429 (ретраибелен для
                                    // любого клиента, включая ZCode).
                                    state.rotation().mark_failure(
                                        &provider_id,
                                        &key_id,
                                        kind,
                                        None,
                                    );
                                    state.dump().response(
                                        requested_model,
                                        &provider_id,
                                        &key_id,
                                        final_status.as_u16(),
                                        attempt_started.elapsed().as_millis() as u64,
                                        false,
                                        &prefix,
                                        prefix.len() as u64,
                                        true,
                                    );
                                    state.events().warn(format!(
                                        "ключ {} провайдера «{}» ({}): апстрим занят ({}), пауза {} с, пробуем следующий",
                                        key_id,
                                        provider_id,
                                        route_note,
                                        error.code.as_deref().unwrap_or("busy"),
                                        kind.cooldown(None).as_secs()
                                    ));
                                    last =
                                        Some(upstream_busy_response(&provider_id, &key_id, &error));
                                    continue;
                                }
                                // Код не из таблицы «занято»: это не наш случай —
                                // поток отдаётся клиенту как есть, поведение
                                // прежнее.
                                None => build_stream_passthrough(
                                    final_status,
                                    content_type,
                                    prefix,
                                    rest,
                                    Some(dump_ctx),
                                    Some((
                                        provider.protocol,
                                        std::sync::Arc::from(provider.busy_error_codes.clone()),
                                    )),
                                ),
                            }
                        }
                    }
                } else {
                    build_passthrough_response(response, adapter.as_ref(), Some(dump_ctx)).await
                };
                let body_hint = summarize(passthrough.body_hint.as_deref());
                state.events().info(format!(
                    "ответ {} от провайдера «{}» ключ {} (HTTP {}){}",
                    requested_model,
                    provider_id,
                    key_id,
                    final_status.as_u16(),
                    body_hint
                ));
                if attempted.len() > 1 {
                    state.events().warn(format!(
                        "запрос {} выполнен с ретраем по ключам: {}",
                        requested_model,
                        attempted.join(" → ")
                    ));
                }
                return AttemptOutcome::Final(passthrough.response);
            }
        }
    }

    // ── Все ключи провайдера отказали ───────────────────────────────────────
    state.events().error(format!(
        "запрос {} не выполнен: отказали все ключи провайдера «{}» ({})",
        requested_model,
        provider_id,
        attempted.join(", ")
    ));
    AttemptOutcome::Exhausted(last.unwrap_or_else(|| {
        openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("У провайдера «{}» не осталось ключей для запроса", provider_id),
            "insufficient_quota",
        )
    }))
}

/// Что-то, что удалось отдать клиенту, плюс короткая выжимка для журнала.
struct Passthrough {
    response: Response,
    /// Первые символы тела, если оно не потоковое — попадают в журнал.
    body_hint: Option<String>,
}

/// Превратить ответ апстрима в ответ клиенту без буферизации потока.
///
/// Потоковость определяет адаптер по content-type (`text/event-stream` у
/// OpenAI, бинарный EventStream у Kiro): тело переносится чанками через
/// `Body::from_stream(reqwest_stream)` — ни байта не копится в памяти, задержка
/// между токенами определяется только сетью. Иначе тело читается целиком — там
/// буферизация обязательна, иначе клиент не узнает длину ответа.
///
/// `dump` — контекст файлового дампа тел ([`crate::bodydump`]): стрим
/// оборачивается в tee-обёртку (клиенту — тот же поток, копия капится в дамп
/// и записывается один раз на завершении/обрыве), нестримовое тело дампится
/// целиком из уже прочитанных байтов.
async fn build_passthrough_response(
    upstream: reqwest::Response,
    adapter: &dyn crate::protocol::VendorProtocol,
    dump: Option<crate::bodydump::DumpCtx>,
) -> Passthrough {
    let status = upstream.status();
    let content_type = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if adapter.is_stream_response(&content_type) {
        let body = match dump {
            Some(ctx) => Body::from_stream(crate::bodydump::TeeBody::new(
                upstream.bytes_stream(),
                status.as_u16(),
                ctx,
            )),
            None => Body::from_stream(upstream.bytes_stream()),
        };
        let response = Response::builder()
            .status(status)
            // Content-Type берём у апстрима: он знает, что именно прислал.
            .header("content-type", content_type)
            // Без content-length: длина потока неизвестна заранее. Любой
            // пересчитанный content-length «схлопнул» бы поток.
            .header("cache-control", "no-cache")
            .header("x-accel-buffering", "no")
            .body(body)
            // Ошибка сборки возможна только при невалидном статус-коде, которого
            // здесь быть не может (status пришёл из reqwest). Отдаём 502, чтобы
            // клиент не увидел панику.
            .unwrap_or_else(|_| {
                openai_error(StatusCode::BAD_GATEWAY, "Не удалось собрать ответ", "gateway_error")
            });
        return Passthrough { response, body_hint: None };
    }

    match upstream.bytes().await {
        Ok(bytes) => {
            let hint = String::from_utf8_lossy(&bytes[..bytes.len().min(400)]).to_string();
            if let Some(ctx) = dump {
                ctx.dumper.response(
                    &ctx.model,
                    &ctx.provider,
                    &ctx.key,
                    status.as_u16(),
                    ctx.started.elapsed().as_millis() as u64,
                    false,
                    &bytes,
                    bytes.len() as u64,
                    true,
                );
            }
            let response = Response::builder()
                .status(status)
                .header(
                    "content-type",
                    if content_type.is_empty() { "application/json".to_string() } else { content_type },
                )
                .header("content-length", bytes.len())
                .body(Body::from(bytes))
                .unwrap_or_else(|_| {
                    openai_error(StatusCode::BAD_GATEWAY, "Не удалось собрать ответ", "gateway_error")
                });
            Passthrough { response, body_hint: Some(hint) }
        }
        Err(e) => {
            if let Some(ctx) = dump {
                ctx.dumper.transport_error(
                    &ctx.model,
                    &ctx.provider,
                    &ctx.key,
                    &format!("Не удалось прочитать ответ апстрима: {}", crate::neterr::describe(&e)),
                    ctx.started.elapsed().as_millis() as u64,
                );
            }
            Passthrough {
                response: openai_error(
                    StatusCode::BAD_GATEWAY,
                    format!("Не удалось прочитать ответ апстрима: {}", crate::neterr::describe(&e)),
                    "upstream_read_error",
                ),
                body_hint: None,
            }
        }
    }
}

/// Код «апстрим занят» из тела ответа со статусом (не из потока).
///
/// Ошибка «занято» приходит двумя путями: кадром внутри SSE при HTTP 200 и
/// обычным статусом (`503` + `{"error":{"code":"upstream_busy"}}` — живой
/// случай 100milionseek 26.11.2026, 5 из 29 busy-ответов). Второй путь уже
/// прочитан в `detail`, поэтому распознать его бесплатно — и важно: иначе
/// «занято» лечится как поломка (кулдаун 15 с, наружу 5xx) вместо просьбы
/// подождать (5 с, наружу 429).
///
/// `None` — код не про занятость; вызывающий оставляет исходную классификацию
/// по статусу.
fn busy_code_in_body(detail: &str, extra: &[String]) -> Option<FailureKind> {
    let value: serde_json::Value = serde_json::from_str(detail).ok()?;
    let error = crate::protocol::error_from_value(&value)?;
    busy_kind_for_code(error.code.as_deref()?, extra)
}

/// Собрать потоковый ответ из уже прочитанного префикса и продолжения потока.
///
/// Проба начала потока ([`crate::streamprobe`]) забирает первые байты себе —
/// их нельзя выбросить: клиент должен получить исходную последовательность
/// байт. Поэтому префикс уходит первым чанком, дальше идёт `rest`. Для дампа
/// поток оборачивается в tee целиком (префикс + остаток) — файл видит то же,
/// что клиент.
fn build_stream_passthrough<S>(
    status: StatusCode,
    content_type: String,
    prefix: Bytes,
    rest: S,
    dump: Option<crate::bodydump::DumpCtx>,
    rewriter: Option<(
        cloud_routers_core::protocol::VendorProtocol,
        std::sync::Arc<[String]>,
    )>,
) -> Passthrough
where
    S: futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send + Unpin + 'static,
{
    let stream = futures_util::stream::iter(std::iter::once(Ok::<Bytes, reqwest::Error>(prefix)))
        .chain(rest);
    let stream: std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send>> =
        match rewriter {
            Some((protocol, busy_extra)) => Box::pin(
                crate::streamrewrite::StreamFrameRewriter::new(stream, protocol, busy_extra),
            ),
            None => Box::pin(stream),
        };
    let body = match dump {
        Some(ctx) => {
            Body::from_stream(crate::bodydump::TeeBody::new(stream, status.as_u16(), ctx))
        }
        None => Body::from_stream(stream),
    };
    let response = Response::builder()
        .status(status)
        .header("content-type", content_type)
        // Без content-length: длина потока неизвестна заранее.
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(body)
        .unwrap_or_else(|_| {
            openai_error(StatusCode::BAD_GATEWAY, "Не удалось собрать ответ", "gateway_error")
        });
    Passthrough { response, body_hint: None }
}

/// Ответ клиенту, когда апстрим «занят» (ошибка пришла внутри потока).
///
/// Наружу — **429**, а не исходный статус: 429 понимают и ретраят все клиенты
/// (Cursor, Cline, Roo, ZCode), тогда как 200 с error-кадром или нестандартный
/// 529 — нет. Исходный код апстрима (`upstream_busy`) сохраняется в теле:
/// диагностика не теряется, а `type` приведён к OpenAI-форме.
fn upstream_busy_response(
    provider_id: &str,
    key_id: &str,
    error: &crate::protocol::StreamError,
) -> Response {
    let body = json!({
        "error": {
            "message": format!("[провайдер {}, ключ {}] {}", provider_id, key_id, error.message),
            "type": "rate_limit_error",
            "param": serde_json::Value::Null,
            "code": error.code,
        }
    });
    (StatusCode::TOO_MANY_REQUESTS, axum::Json(body)).into_response()
}

/// Собрать `reqwest::Request` из запроса адаптера — тонкая склейка.
///
/// Вся политика (метод, путь, заголовки, `content-type` только при непустом
/// теле) живёт в адаптерах (`protocol.rs`). Здесь только перенос в `reqwest`:
/// дублировать политику в двух местах запрещено. Клиент берётся по маршруту:
/// прокси-маршрут идёт выделенным клиентом (`AppState::http_for`), остальные —
/// общим.
///
/// `accept-encoding` намеренно не пересылается: клиентский клиент сжатия не
/// должен влиять на то, что получит шлюз. Ответ приходит без сжатия, и поток
/// читается без распаковки на лету.
fn build_reqwest(
    state: &AppState,
    up: &crate::protocol::UpstreamRequest,
) -> Result<reqwest::Request, String> {
    let client = state.http_for(up.route.proxy())?;
    let mut req = client.request(up.method.clone(), up.route.request_url());
    for (name, value) in up.headers.iter() {
        req = req.header(name, value);
    }
    // Тело — `Vec<u8>`, ошибка сборки при этом не ожидается; на всякий случай
    // она конвертируется честно (panic в сервере — не вариант).
    req.body(up.body.clone()).build().map_err(|e| {
        format!(
            "не собрался запрос к {}: {}",
            up.route.request_url(),
            crate::neterr::chain_text(&e)
        )
    })
}

/// Ответ клиенту по последней неуспешной попытке.
///
/// Тело апстрима возвращается как есть (там уже формат OpenAI), но с
/// добавленным указанием провайдера и ключа: пользователь должен видеть, чей
/// ключ отказал, иначе диагностика превращается в угадывание.
fn upstream_error_response(
    status: StatusCode,
    provider_id: &str,
    key_id: &str,
    detail: &str,
    kind: FailureKind,
) -> Response {
    let trimmed = detail.trim();
    if trimmed.is_empty() {
        return openai_error(
            status,
            format!(
                "Провайдер «{}» ответил HTTP {} (ключ {})",
                provider_id,
                status.as_u16(),
                key_id
            ),
            openai_error_type(kind),
        );
    }
    // Тело провайдера — JSON. Пытаемся разобрать и достроить наш ответ,
    // сохранив исходный текст в сообщении, если разбор не удался.
    let mut body: serde_json::Value = serde_json::from_str(trimmed)
        .unwrap_or_else(|_| json!({ "error": { "message": trimmed } }));
    let note = format!("[провайдер {}, ключ {}]", provider_id, key_id);
    if let Some(err) = body.get_mut("error").and_then(|e| e.as_object_mut()) {
        let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or(trimmed);
        err.insert("message".to_string(), json!(format!("{} {}", note, msg)));
        err.entry("type").or_insert_with(|| json!(openai_error_type(kind)));
    } else {
        body = json!({ "error": { "message": format!("{} {}", note, trimmed), "type": openai_error_type(kind) } });
    }
    (status, axum::Json(body)).into_response()
}

/// Тип ошибки в терминах OpenAI, понятный IDE.
fn openai_error_type(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::Auth => "authentication_error",
        FailureKind::RateLimit => "rate_limit_error",
        FailureKind::Server => "api_error",
        FailureKind::Transport => "api_connection_error",
        // «Занято» для клиента — тот же смысл, что лимит: подожди и повтори.
        FailureKind::Busy => "rate_limit_error",
    }
}

/// Навсегда выключить ключ (апстрим сказал 401/403).
///
/// Запись в конфиг обязательна: иначе после перезапуска шлюза тот же мёртвый
/// ключ снова станет кандидатом, и пользователь получит тот же отказ по кругу.
fn deactivate_key(state: &AppState, provider_id: &str, key_id: &str) {
    let result = state.update_config(|config| {
        if let Some(provider) = config.provider_mut(provider_id) {
            if let Some(key) = provider.keys.iter_mut().find(|k| k.id == key_id) {
                key.is_active = false;
            }
        }
        Ok(())
    });
    if let Err(e) = result {
        state.events().error(format!(
            "не удалось сохранить деактивацию ключа {} провайдера «{}»: {}",
            key_id, provider_id, e
        ));
    }
}

/// Короткая выжимка тела ответа для журнала (одной строкой).
fn summarize(body: Option<&str>) -> String {
    match body {
        None => String::new(),
        Some(s) => {
            let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
            let short: String = one_line.chars().take(160).collect();
            if short.is_empty() {
                String::new()
            } else {
                format!(" · {}", short)
            }
        }
    }
}

/// Реальный опрос списка моделей провайдера через его адаптер, без хардкода.
///
/// Ошибка возвращается пользователю как есть: молчаливый пустой список означал
/// бы «у провайдера нет моделей», хотя на деле сломался ключ или сеть.
pub async fn fetch_provider_models(
    state: &AppState,
    provider: &ProviderConfig,
    config: &GatewayConfig,
) -> Result<Vec<cloud_routers_core::config::DiscoveredModel>, String> {
    let adapter = crate::protocol::adapter_for(provider.protocol)?;
    let credential = credential_for(state, provider).await?;
    let up = adapter.models_request(provider, config, &credential)?;
    let req = build_reqwest(state, &up)?;
    let response = state.http().execute(req).await.map_err(|e| {
        format!("Не удалось получить список моделей у «{}»: {}", provider.name, crate::neterr::describe(&e))
    })?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "Провайдер «{}» ответил HTTP {} на запрос моделей: {}",
            provider.name,
            status.as_u16(),
            text.chars().take(300).collect::<String>()
        ));
    }
    adapter.parse_models(&text)
}

/// Секрет для апстрима: ключ из ротации либо access-токен OAuth-сессии.
///
/// OAuth-сессия обязана существовать (привязка в конфиге без файла сессии —
/// состояние, о котором пользователь должен узнать честно, а не 500).
/// Рефреш здесь не делаем: проактивный рефреш — задача OAuth-модуля (шаг 4);
/// здесь только читаем то, что есть.
async fn credential_for(state: &AppState, provider: &ProviderConfig) -> Result<String, String> {
    use cloud_routers_core::protocol::ProviderAuth;
    match &provider.auth {
        ProviderAuth::ApiKeys => provider
            .active_keys()
            .map(|k| k.key.clone())
            .next()
            .ok_or_else(|| format!("У провайдера «{}» нет включённых ключей", provider.id)),
        ProviderAuth::OAuth { session_id } => {
            // Проактивный рефреш до истечения: токен, умирающий во время
            // запроса, — та же ложь, что и протухший заранее.
            crate::kiro_oauth::ensure_fresh(state, session_id).await.map_err(|e| {
                format!("У провайдера «{}»: {e}", provider.id)
            })?;
            let sessions =
                cloud_routers_core::store::load_oauth_sessions(state.data_dir());
            let s = sessions.get(session_id).ok_or_else(|| {
                format!(
                    "У провайдера «{}» OAuth-сессия «{session_id}» не найдена: пройдите вход заново",
                    provider.id
                )
            })?;
            if s.access_token.trim().is_empty() {
                return Err(format!(
                    "У провайдера «{}» пустой access-токен в сессии «{session_id}»",
                    provider.id
                ));
            }
            Ok(s.access_token.clone())
        }
    }
}

/// Проверка связи с провайдером: замер латентности запроса моделей.
pub struct PingResult {
    pub latency_ms: u64,
    pub models_count: usize,
    pub via_relay: bool,
    pub target: String,
}

pub async fn ping_provider(
    state: &AppState,
    provider: &ProviderConfig,
    config: &GatewayConfig,
) -> Result<PingResult, String> {
    let adapter = crate::protocol::adapter_for(provider.protocol)?;
    let credential = credential_for(state, provider).await?;
    let up = adapter.models_request(provider, config, &credential)?;
    let started = std::time::Instant::now();
    let req = build_reqwest(state, &up)?;
    let response = state.http().execute(req).await.map_err(|e| {
        format!("Не удалось связаться с провайдером «{}»: {}", provider.name, crate::neterr::describe(&e))
    })?;
    let status = response.status();
    let latency_ms = started.elapsed().as_millis() as u64;
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "Провайдер «{}» ответил HTTP {} за {} мс",
            provider.name,
            status.as_u16(),
            latency_ms
        ));
    }
    let models_count = adapter.parse_models(&text).map(|m| m.len()).unwrap_or(0);
    Ok(PingResult {
        latency_ms,
        models_count,
        // Прокси тоже релей для пользователя: подпись «(через релей)» честна.
        via_relay: up.route.is_relay() || up.route.proxy().is_some(),
        target: trim_base_url(&provider.base_url),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use cloud_routers_core::config::AccountKey;

    #[tokio::test]
    async fn openai_error_shape_is_parseable_by_ides() {
        let r = openai_error(StatusCode::BAD_REQUEST, "плохой запрос", "invalid_request_error");
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["error"]["message"], "плохой запрос");
        assert_eq!(v["error"]["type"], "invalid_request_error");
        assert!(v["error"].get("param").is_some());
        assert!(v["error"].get("code").is_some());
    }

    #[tokio::test]
    async fn unknown_model_lists_available_combos() {
        let r = unknown_model("groq/nope", &["groq/m1".to_string(), "deepseek/m2".to_string()]);
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("groq/nope"));
        assert!(text.contains("groq/m1"), "{text}");
        assert!(text.contains("deepseek/m2"), "{text}");
    }

    #[tokio::test]
    async fn unknown_model_explains_empty_configuration() {
        let r = unknown_model("groq/m1", &[]);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("нет ни одного настроенного провайдера"), "{text}");
    }

    #[tokio::test]
    async fn upstream_error_annotates_provider_and_key() {
        let detail = r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#;
        let r = upstream_error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "groq",
            "k1",
            detail,
            FailureKind::RateLimit,
        );
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(v["error"]["message"].as_str().expect("msg").contains("провайдер groq"));
        assert!(v["error"]["message"].as_str().expect("msg").contains("ключ k1"));
        // Тип провайдера не затираем нашим.
        assert_eq!(v["error"]["type"], "rate_limit_error");
    }

    #[tokio::test]
    async fn upstream_error_survives_non_json_body() {
        let r = upstream_error_response(
            StatusCode::BAD_GATEWAY,
            "groq",
            "k1",
            "<html>502 Bad Gateway</html>",
            FailureKind::Server,
        );
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(v["error"]["message"].as_str().expect("msg").contains("Bad Gateway"));
        assert_eq!(v["error"]["type"], "api_error");
    }

    #[tokio::test]
    async fn upstream_error_handles_empty_body() {
        let r = upstream_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "groq",
            "k2",
            "   ",
            FailureKind::Server,
        );
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(v["error"]["message"].as_str().expect("msg").contains("HTTP 503"));
    }

    #[test]
    fn error_types_map_to_openai_vocabulary() {
        assert_eq!(openai_error_type(FailureKind::Auth), "authentication_error");
        assert_eq!(openai_error_type(FailureKind::RateLimit), "rate_limit_error");
        assert_eq!(openai_error_type(FailureKind::Server), "api_error");
        assert_eq!(openai_error_type(FailureKind::Transport), "api_connection_error");
    }

    #[test]
    fn summarize_keeps_log_single_line() {
        assert_eq!(summarize(None), "");
        assert_eq!(summarize(Some("   ")), "");
        let s = summarize(Some("{\"a\":1}\n   {\"b\": 2}"));
        assert!(s.starts_with(" · "), "{s}");
        assert!(!s.contains('\n'), "в журнале не должно быть переносов: {s:?}");
    }

    #[test]
    fn summarize_truncates_long_body() {
        let long = "x".repeat(5000);
        let s = summarize(Some(&long));
        assert!(s.chars().count() <= 165, "слишком длинно: {}", s.chars().count());
    }

    #[tokio::test]
    async fn missing_model_field_is_rejected_before_routing() {
        let state = AppState::new(&std::env::temp_dir().join("cr_gw_proxy_nomodel")).expect("state");
        let r = chat_completions(
            axum::extract::State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"messages":[]}"#),
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(v["error"]["message"].as_str().expect("msg").contains("model"));
    }

    #[tokio::test]
    async fn malformed_json_is_rejected_with_400() {
        let state = AppState::new(&std::env::temp_dir().join("cr_gw_proxy_badjson")).expect("state");
        let r = chat_completions(
            axum::extract::State(state),
            HeaderMap::new(),
            Bytes::from_static(b"{not json"),
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unknown_combo_is_404_before_any_network_call() {
        let state = AppState::new(&std::env::temp_dir().join("cr_gw_proxy_404")).expect("state");
        let r = chat_completions(
            axum::extract::State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"model":"groq/nope","messages":[]}"#),
        )
        .await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn provider_without_usable_keys_returns_503() {
        let dir = std::env::temp_dir().join("cr_gw_proxy_nokeys");
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = cloud_routers_core::GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            keys: vec![AccountKey { id: "k1".into(), key: "gsk-1".into(), is_active: false, name: None }],
            models: vec![cloud_routers_core::DiscoveredModel { id: "m1".into(), ..Default::default() }],
            ..Default::default()
        });
        std::fs::create_dir_all(&dir).expect("mkdir");
        cloud_routers_core::save_config(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = chat_completions(
            axum::extract::State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"model":"groq/m1","messages":[]}"#),
        )
        .await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(v["error"]["message"].as_str().expect("msg").contains("включено 0"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn relay_configured_without_url_surfaces_configuration_error() {
        let dir = std::env::temp_dir().join("cr_gw_proxy_relaycfg");
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = cloud_routers_core::GatewayConfig::default();
        // Провайдер привязан к слоту релея, у которого URL не задан (разворачивали
        // настройки, но воркер ещё не деплоился) — конфигурационная ошибка.
        cfg.relays.push(cloud_routers_core::config::RelaySlot {
            id: "vercel".into(),
            kind: cloud_routers_core::config::RELAY_KIND_VERCEL.into(),
            ..Default::default()
        });
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            relay_id: Some("vercel".into()),
            keys: vec![AccountKey { id: "k1".into(), key: "gsk-1".into(), is_active: true, name: None }],
            models: vec![cloud_routers_core::DiscoveredModel { id: "m1".into(), ..Default::default() }],
            ..Default::default()
        });
        std::fs::create_dir_all(&dir).expect("mkdir");
        cloud_routers_core::save_config(&dir, &cfg).expect("save");
        let state = AppState::new(&dir).expect("state");

        let r = chat_completions(
            axum::extract::State(state),
            HeaderMap::new(),
            Bytes::from_static(br#"{"model":"groq/m1","messages":[]}"#),
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        let bytes = to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v["error"]["type"], "configuration_error");
        let _ = std::fs::remove_dir_all(&dir);
    }
}