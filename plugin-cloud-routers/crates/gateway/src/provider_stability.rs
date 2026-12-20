//! Серия одинаковых запросов к одной модели — SSOT замера стабильности.
//!
//! ## Зачем модуль, а не только CLI
//!
//! Один и тот же замер нужен двум потребителям: консольному
//! `provider-stability` (отладка, сравнение маршрутов) и кнопке «Стабильность»
//! в дашборде. Две копии классификации разъехались бы при первой правке,
//! поэтому вся логика живёт здесь, а потребители только разбирают аргументы и
//! рисуют [`StabilityReport`].
//!
//! ## Что измеряется
//!
//! Дашборд «Проверить модели» делает ОДИН запрос и отвечает «жива сейчас».
//! Здесь — N одинаковых запросов **в обход внутренних ретраев шлюза**: каждая
//! попытка честная. Для каждого вида ошибки считается, был ли успешен следующий
//! запрос — это и есть ответ «лечится ли ошибка повтором».
//!
//! Живой пример 04.12.2026: `foglare/deepseek-v4.1-flash` на 8 запросов дал
//! `4×200, 2×404 model_unavailable, 1×502, 1×400`; 404 сменялся успехом, то
//! есть транзиентен. Одиночная проверка увидела бы только случайный срез.
//!
//! ## Ключи
//!
//! Секрет берётся тем же резолвом, что у боевого шлюза
//! ([`crate::proxy::credential_with_label`]), в отчёт попадает только метка
//! (id/имя ключа либо id OAuth-сессии). Текст ответа апстрима дополнительно
//! чистится от точного значения секрета.

use std::time::{Duration, Instant};

use cloud_routers_core::config::ProviderConfig;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};

use crate::app::AppState;
use crate::protocol::{adapter_for, UpstreamRequest};

/// Сколько символов текста ответа храним для разбора и печати.
const BODY_KEEP_CHARS: usize = 4096;
/// Сколько символов сообщения об ошибке показываем в детали строки.
const DETAIL_KEEP_CHARS: usize = 200;
/// Общий бюджет серии по умолчанию: защита от «8 × 60 с» в синхронном API.
pub const DEFAULT_TOTAL_BUDGET_SECS: u64 = 120;

/// Параметры серии. Дефолты — рабочие для консоли и кнопки.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StabilityParams {
    pub requests: u32,
    pub pause_ms: u64,
    pub timeout_secs: u64,
    pub max_tokens: u32,
    /// Потолок всей серии, секунды. `None` — [`DEFAULT_TOTAL_BUDGET_SECS`].
    pub total_budget_secs: Option<u64>,
}

impl Default for StabilityParams {
    fn default() -> Self {
        Self {
            requests: 8,
            pause_ms: 1000,
            timeout_secs: 60,
            max_tokens: 8,
            total_budget_secs: None,
        }
    }
}

impl StabilityParams {
    /// Проверка границ. Ошибка — текст для пользователя, не паника.
    pub fn validate(&self) -> Result<(), String> {
        if self.requests == 0 || self.requests > 200 {
            return Err("requests: должно быть от 1 до 200".to_string());
        }
        if self.timeout_secs == 0 || self.timeout_secs > 600 {
            return Err("timeout_secs: должно быть от 1 до 600".to_string());
        }
        if self.pause_ms > 60_000 {
            return Err("pause_ms: не больше 60000".to_string());
        }
        if self.max_tokens == 0 || self.max_tokens > 4096 {
            return Err("max_tokens: должно быть от 1 до 4096".to_string());
        }
        if let Some(budget) = self.total_budget_secs {
            if budget == 0 || budget > 3600 {
                return Err("total_budget_secs: должно быть от 1 до 3600".to_string());
            }
        }
        Ok(())
    }

    pub fn budget(&self) -> Duration {
        Duration::from_secs(self.total_budget_secs.unwrap_or(DEFAULT_TOTAL_BUDGET_SECS))
    }
}

/// Одна попытка в отчёте — то, что рисует UI и печатает консоль.
#[derive(Debug, Clone, Serialize)]
pub struct StabilityAttempt {
    pub index: u32,
    /// Время от старта серии до начала этой попытки.
    pub at_ms: u64,
    pub latency_ms: u64,
    pub ok: bool,
    pub status: Option<u16>,
    pub code: Option<String>,
    /// Вид ошибки для группировки: `HTTP 404 model_unavailable`, `сеть: …`.
    pub signature: String,
    /// `ok` / `empty` / `http` / `transport` / `timeout`.
    pub kind: String,
    /// Текст ошибки апстрима (уже без секрета).
    pub detail: Option<String>,
}

/// Сводка по одному виду ошибки.
#[derive(Debug, Clone, Serialize)]
pub struct StabilityErrorKind {
    pub signature: String,
    pub count: u32,
    /// Эвристический совет по статусу (серия важнее совета).
    pub advice: String,
    /// Сколько отказов этого вида имели следующий запрос.
    pub failures_with_next: u32,
    /// В скольких из них следующий запрос был успешен.
    pub cured_by_next: u32,
}

/// Грубая оценка шанса при независимых попытках (для решения о числе повторов).
#[derive(Debug, Clone, Serialize)]
pub struct StabilityEstimate {
    pub one_pct: f64,
    pub after_one_pct: f64,
    pub after_two_pct: f64,
}

/// Полный отчёт: его отдаёт API и из него печатает консоль.
#[derive(Debug, Clone, Serialize)]
pub struct StabilityReport {
    pub provider: String,
    pub protocol: String,
    pub model: String,
    /// id/имя ключа либо id OAuth-сессии. Секрета здесь нет.
    pub key_label: String,
    pub route: String,
    pub requests: u32,
    pub pause_ms: u64,
    pub timeout_secs: u64,
    pub max_tokens: u32,
    pub attempts: Vec<StabilityAttempt>,
    pub total: u32,
    pub ok_count: u32,
    pub success_pct: f64,
    pub errors: Vec<StabilityErrorKind>,
    pub estimate: Option<StabilityEstimate>,
    pub failures_with_next: u32,
    pub cured_by_next: u32,
    /// Серия оборвана общим бюджетом, а не закончилась сама.
    pub truncated: bool,
    pub duration_ms: u64,
    /// `stable` / `dead` / `transient` / `partial` / `no_cure` / `insufficient`.
    pub verdict_code: String,
    /// Готовый текст вывода для человека.
    pub verdict: String,
}

/// Один исход одной попытки (внутренний тип, наружу — [`StabilityAttempt`]).
#[derive(Clone)]
enum Outcome {
    Ok,
    EmptyBody,
    Http {
        status: u16,
        code: Option<String>,
        message: String,
    },
    Transport {
        kind: String,
        detail: String,
    },
    Timeout,
}

impl Outcome {
    fn is_ok(&self) -> bool {
        matches!(self, Outcome::Ok)
    }

    fn kind(&self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::EmptyBody => "empty",
            Outcome::Http { .. } => "http",
            Outcome::Transport { .. } => "transport",
            Outcome::Timeout => "timeout",
        }
    }

    fn signature(&self) -> String {
        match self {
            Outcome::Ok => "ok".to_string(),
            Outcome::EmptyBody => "HTTP 2xx пустое тело".to_string(),
            Outcome::Http { status, code, .. } => match code {
                Some(c) if !c.is_empty() => format!("HTTP {status} {c}"),
                _ => format!("HTTP {status}"),
            },
            Outcome::Transport { kind, .. } => format!("сеть: {kind}"),
            Outcome::Timeout => "таймаут".to_string(),
        }
    }

    fn status(&self) -> Option<u16> {
        match self {
            Outcome::EmptyBody => Some(200),
            Outcome::Http { status, .. } => Some(*status),
            Outcome::Ok => Some(200),
            Outcome::Transport { .. } | Outcome::Timeout => None,
        }
    }

    fn code(&self) -> Option<String> {
        match self {
            Outcome::Http { code, .. } => code.clone(),
            _ => None,
        }
    }

    fn detail(&self) -> Option<String> {
        match self {
            Outcome::Http { message, .. } if !message.is_empty() => Some(message.clone()),
            Outcome::Http { .. } => None,
            Outcome::Transport { detail, .. } => Some(detail.clone()),
            _ => None,
        }
    }
}

/// Убрать из текста секрет, если апстрим его эхом вернул.
fn redact(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    text.replace(secret, "<секрет скрыт>")
}

/// Схлопнуть переводы строк и обрезать длинный текст для одной строки вывода.
fn one_line(text: &str, keep: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= keep {
        return flat;
    }
    let cut: String = flat.chars().take(keep).collect();
    format!("{cut}…")
}

/// Достать (`code`, `message`) из тела ошибки. Формы:
/// `{"error":{"code","message"}}`, `{"error":"текст"}`, `{"code","message"}`.
fn extract_error(body: &str) -> (Option<String>, String) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return (None, one_line(body, DETAIL_KEEP_CHARS));
    };
    let error = value.get("error");
    let code = error
        .and_then(|e| e.get("code"))
        .or_else(|| error.and_then(|e| e.get("type")))
        .or_else(|| value.get("code"))
        .map(|c| match c {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .filter(|c| !c.is_empty());
    let message = error
        .and_then(|e| e.get("message").and_then(|m| m.as_str()))
        .or_else(|| error.and_then(|e| e.as_str()))
        .or_else(|| value.get("message").and_then(|m| m.as_str()))
        .map(|m| one_line(m, DETAIL_KEEP_CHARS))
        .unwrap_or_default();
    (code, message)
}

/// Есть ли в 2xx-теле объект `error` (некоторые релеи так отдают отказ).
fn body_has_error(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").cloned())
        .is_some()
}

fn classify(status: u16, body: &str) -> Outcome {
    if (200..300).contains(&status) {
        if body.trim().is_empty() {
            return Outcome::EmptyBody;
        }
        if body_has_error(body) {
            let (code, message) = extract_error(body);
            return Outcome::Http {
                status,
                code,
                message,
            };
        }
        return Outcome::Ok;
    }
    let (code, message) = extract_error(body);
    Outcome::Http {
        status,
        code,
        message,
    }
}

/// Повторить `build_reqwest` из `proxy.rs` на публичном API для конкретного
/// кандидата маршрута: заголовки воркера применяются к копии.
fn build_request(
    client: &reqwest::Client,
    up: &UpstreamRequest,
    route: &crate::upstream::ResolvedRoute,
) -> Result<reqwest::Request, String> {
    let mut req = client.request(up.method.clone(), route.request_url());
    let mut headers = up.headers.clone();
    crate::upstream::apply_route_headers(&route.route, &mut headers);
    for (name, value) in headers.iter() {
        req = req.header(name, value);
    }
    req.body(up.body.clone())
        .build()
        .map_err(|e| format!("не удалось собрать запрос: {e}"))
}

/// Прогнать серию одинаковых запросов к `model` провайдера `provider_id`.
///
/// `relay_override`: `Some("direct")` — напрямую, `Some(slot)` — указанный слот
/// релея, `None` — как в конфиге. Конфиг не меняется: переопределение живёт
/// только в этом вызове (диагностика маршрута из консоли).
pub async fn run_series(
    state: &AppState,
    provider_id: &str,
    model: &str,
    params: &StabilityParams,
    relay_override: Option<&str>,
) -> Result<StabilityReport, String> {
    params.validate()?;
    let model = model.trim();
    if model.is_empty() {
        return Err("не задана модель".to_string());
    }

    let config = state.config();
    let mut provider: ProviderConfig = config
        .providers
        .iter()
        .find(|p| p.id == provider_id)
        .cloned()
        .ok_or_else(|| format!("Провайдер «{provider_id}» не найден"))?;
    if let Some(slot) = relay_override {
        provider.relay_id = if slot.eq_ignore_ascii_case("direct") {
            None
        } else {
            Some(slot.to_string())
        };
    }

    let (credential, key_label) = crate::proxy::credential_with_label(state, &provider).await?;

    let payload = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": "Reply with exactly one word: ok"}],
        "max_tokens": params.max_tokens,
        "stream": false,
    });
    let adapter = adapter_for(provider.protocol)?;
    let up = adapter.chat_request(
        &provider,
        &config,
        &credential,
        &HeaderMap::new(),
        &payload,
        model,
    )?;
    let candidate = up.primary_route();
    let client = state
        .http_for(candidate.proxy())
        .map_err(|e| format!("не удалось создать HTTP-клиент: {e}"))?;
    // Собираем запрос сразу: ошибка конфигурации должна выйти до серии.
    build_request(&client, &up, candidate)?;

    let route = candidate.describe(provider.relay_id.as_deref());
    let budget = params.budget();
    let pause = Duration::from_millis(params.pause_ms);
    let per_attempt = Duration::from_secs(params.timeout_secs);

    let series_start = Instant::now();
    let mut attempts: Vec<StabilityAttempt> = Vec::with_capacity(params.requests as usize);
    let mut truncated = false;

    for index in 1..=params.requests {
        let elapsed = series_start.elapsed();
        if elapsed >= budget {
            truncated = true;
            break;
        }
        let remaining = budget.saturating_sub(elapsed);
        let timeout = per_attempt.min(remaining);
        if timeout < Duration::from_secs(1) {
            truncated = true;
            break;
        }
        let at_ms = elapsed.as_millis() as u64;
        let request = build_request(&client, &up, candidate)?;
        let started = Instant::now();
        let outcome = match tokio::time::timeout(timeout, async {
            let resp = client
                .execute(request)
                .await
                .map_err(|e| crate::neterr::describe(&e))?;
            let status = resp.status().as_u16();
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| crate::neterr::describe(&e))?;
            Ok::<_, String>((status, bytes))
        })
        .await
        {
            Err(_) => Outcome::Timeout,
            Ok(Err(desc)) => {
                let kind = desc.split(':').next().unwrap_or("ошибка сети").to_string();
                Outcome::Transport {
                    kind,
                    detail: redact(&desc, &credential),
                }
            }
            Ok(Ok((status, bytes))) => {
                let text = String::from_utf8_lossy(&bytes);
                let kept: String = text.chars().take(BODY_KEEP_CHARS).collect();
                classify(status, &kept)
            }
        };
        let latency_ms = started.elapsed().as_millis() as u64;
        attempts.push(StabilityAttempt {
            index,
            at_ms,
            latency_ms,
            ok: outcome.is_ok(),
            status: outcome.status(),
            code: outcome.code().map(|c| redact(&c, &credential)),
            signature: redact(&outcome.signature(), &credential),
            kind: outcome.kind().to_string(),
            detail: outcome.detail().map(|d| redact(&d, &credential)),
        });

        if index < params.requests {
            let left = budget.saturating_sub(series_start.elapsed());
            if left <= pause {
                truncated = true;
                break;
            }
            tokio::time::sleep(pause).await;
        }
    }

    let duration_ms = series_start.elapsed().as_millis() as u64;
    let report = build_report(
        &provider,
        model,
        key_label,
        route,
        params,
        attempts,
        truncated,
        duration_ms,
    );
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn build_report(
    provider: &ProviderConfig,
    model: &str,
    key_label: String,
    route: String,
    params: &StabilityParams,
    attempts: Vec<StabilityAttempt>,
    truncated: bool,
    duration_ms: u64,
) -> StabilityReport {
    let total = attempts.len() as u32;
    let ok_count = attempts.iter().filter(|a| a.ok).count() as u32;
    let success_pct = if total == 0 {
        0.0
    } else {
        ok_count as f64 * 100.0 / total as f64
    };

    // Виды ошибок в порядке первого появления.
    let mut errors: Vec<StabilityErrorKind> = Vec::new();
    for a in attempts.iter().filter(|a| !a.ok) {
        if let Some(kind) = errors.iter_mut().find(|k| k.signature == a.signature) {
            kind.count += 1;
        } else {
            errors.push(StabilityErrorKind {
                signature: a.signature.clone(),
                count: 1,
                advice: advice_for(&a.kind, a.status, a.code.as_deref()).to_string(),
                failures_with_next: 0,
                cured_by_next: 0,
            });
        }
    }
    for (i, a) in attempts.iter().enumerate() {
        if a.ok {
            continue;
        }
        let Some(next) = attempts.get(i + 1) else {
            continue;
        };
        if let Some(kind) = errors.iter_mut().find(|k| k.signature == a.signature) {
            kind.failures_with_next += 1;
            if next.ok {
                kind.cured_by_next += 1;
            }
        }
    }
    let failures_with_next: u32 = errors.iter().map(|e| e.failures_with_next).sum();
    let cured_by_next: u32 = errors.iter().map(|e| e.cured_by_next).sum();

    let estimate = if ok_count > 0 && ok_count < total {
        let p = ok_count as f64 / total as f64;
        Some(StabilityEstimate {
            one_pct: p * 100.0,
            after_one_pct: (1.0 - (1.0 - p).powi(2)) * 100.0,
            after_two_pct: (1.0 - (1.0 - p).powi(3)) * 100.0,
        })
    } else {
        None
    };

    let (verdict_code, verdict) = verdict(
        ok_count,
        total,
        cured_by_next,
        failures_with_next,
        errors.is_empty(),
        truncated,
    );

    StabilityReport {
        provider: provider.id.clone(),
        protocol: provider.protocol.display_name().to_string(),
        model: model.to_string(),
        key_label,
        route,
        requests: params.requests,
        pause_ms: params.pause_ms,
        timeout_secs: params.timeout_secs,
        max_tokens: params.max_tokens,
        attempts,
        total,
        ok_count,
        success_pct,
        errors,
        estimate,
        failures_with_next,
        cured_by_next,
        truncated,
        duration_ms,
        verdict_code: verdict_code.to_string(),
        verdict,
    }
}

/// Тот же совет, что у [`Outcome::retry_advice`], но по полям отчёта.
fn advice_for(kind: &str, status: Option<u16>, code: Option<&str>) -> &'static str {
    match kind {
        "ok" => "",
        "empty" => "пустой ответ — ретрай обычно лечит",
        "transport" | "timeout" => "транзиентный транспорт — кандидат на ретрай",
        _ => {
            let code = code.unwrap_or("");
            if code.contains("model_unavailable") {
                return "мета-роутер не нашёл живой бэкенд — кандидат на ретрай";
            }
            match status.unwrap_or(0) {
                401 | 403 => "доступ/ключ — ретрай не поможет",
                402 => "квота/биллинг — ретрай не поможет",
                429 => "лимит — ретрай только с паузой (Retry-After)",
                400 | 422 => {
                    "запрос/модель — ретрай обычно не помогает (мета-роутеры бывают транзиентны — смотрите серию)"
                }
                404 => "модель не найдена — ретрай не поможет (кроме мета-роутеров)",
                408 | 409 | 425 => "транзиентный статус — кандидат на ретрай",
                500..=599 => "ошибка апстрима — кандидат на ретрай",
                _ => "неоднозначный статус — смотреть серию",
            }
        }
    }
}

fn verdict(
    ok: u32,
    total: u32,
    cured: u32,
    evaluated: u32,
    no_errors: bool,
    truncated: bool,
) -> (&'static str, String) {
    let suffix = if truncated {
        " (серия прервана по общему бюджету — данных меньше запрошенного)"
    } else {
        ""
    };
    if no_errors {
        return (
            "stable",
            format!("✅ все {total} запросов успешны — модель стабильна, ретраи не нужны{suffix}"),
        );
    }
    if ok == 0 {
        return (
            "dead",
            format!(
                "💀 ни одного успеха за {total} запросов — модель/маршрут не работает; ретрай не спасёт, ищите причину (ключ, релей, модель){suffix}"
            ),
        );
    }
    if evaluated == 0 {
        return (
            "insufficient",
            format!(
                "данных мало: успешно {ok}/{total}, но у отказов не было следующей попытки — повторите замер{suffix}"
            ),
        );
    }
    if cured == evaluated {
        return (
            "transient",
            format!(
                "⚠ модель нестабильна, но каждый отказ лечился следующей попыткой ({cured}/{evaluated}) → ретраи лечат; ошибку стоит добавить в ретраи{suffix}"
            ),
        );
    }
    if cured > 0 {
        return (
            "partial",
            format!(
                "⚠ отказы лечатся повтором частично ({cured}/{evaluated}) → ретрай повышает шанс, но не гарантирует; смотрите виды ошибок{suffix}"
            ),
        );
    }
    (
        "no_cure",
        format!(
            "⛔ отказы не лечатся повтором (0/{evaluated}) — ретрай бесполезен, причина не транзиентная{suffix}"
        ),
    )
}
