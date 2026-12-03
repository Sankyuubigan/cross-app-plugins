//! Здоровье моделей провайдера по его health-каталогу.
//!
//! ## Зачем
//!
//! Синтетическая проба (`model_check`) отвечает на вопрос «эта модель прямо
//! сейчас приняла chat-запрос». Для мета-роутеров этого мало: у foglare одна
//! модель маршрутизируется в десяток upstream-провайдеров с разной
//! доступностью, и проба видит только тот бэкенд, на который попала. Сам
//! провайдер при этом публикует **бесплатный каталог здоровья** (`GET
//! /api/models`): статус каждой модели, uptime и p50 по каждому бэкенду из
//! реального трафика. Один запрос даёт картину по всем моделям сразу — это
//! дешевле и честнее сотни проб.
//!
//! ## Без хардкода провайдера
//!
//! Модуль не знает имён провайдеров. Каталог распознаётся **по форме ответа**:
//! объект с массивом `models`, у элементов строковые `id`/`status` и массив
//! `providers` с `codename` и `uptime_24h`. Форма совпала — каталог наш;
//! нет (404/403/другая схема) — запоминаем «каталога нет» и проверка падает
//! на обычную пробу. Адрес по умолчанию — `<origin base_url>/api/models`;
//! нестандартный адрес задаётся полем `ProviderConfig::health_url`.
//!
//! ## Кэш
//!
//! Каталог — снимок, а не поток: держим его 10 минут (включая отрицательный
//! ответ), чтобы кнопка проверки не дёргала провайдера на каждый клик.
//! Кэш — только диагностика: маршрутизацию и ретраи он не меняет.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use cloud_routers_core::config::ProviderConfig;
use cloud_routers_core::protocol::VendorProtocol;
use serde::Serialize;

use crate::app::AppState;

/// Сколько живёт снимок каталога (и положительный, и отрицательный).
const CACHE_TTL: Duration = Duration::from_secs(600);

/// Потолок запроса каталога. Не 10 с: каталог foglare — 579 КБ JSON, живой
/// замер 2.6–8.4 с (gzip: 24 КБ/≈1 с). 10 с обрывали загрузку на медленной
/// сети, и «каталога нет» включалось ошибочно; 30 с — запас без подвешивания
/// кнопки проверки (сам запрос стартует по клику и кэшируется на 10 минут).
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Здоровье одной модели по данным каталога провайдера.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderHealth {
    pub model: String,
    /// Статус из каталога: `operational` / `degraded` / `down` / `unknown`.
    pub status: String,
    /// Uptime лучшего бэкенда за 24 часа, доля 0..1.
    pub uptime_24h: Option<f64>,
    /// p50 лучшего бэкенда, мс.
    pub latency_p50_ms: Option<u64>,
    /// Codename лучшего бэкенда (foglare: `theta`, `gamma`, ...).
    pub best_provider: Option<String>,
    /// Успешные/неуспешные запросы за 24 часа по всем бэкендам (из history).
    pub ok_24h: u64,
    pub fail_24h: u64,
}

impl ProviderHealth {
    /// Мёртвая модель: каталог прямо говорит `down` либо реальный трафик
    /// показал ноль успехов при ненулевом числе отказов.
    pub fn is_dead(&self) -> bool {
        self.status == "down" || (self.ok_24h == 0 && self.fail_24h > 0)
    }

    /// Данных нет вовсе: статус `unknown` и ни одного запроса в истории —
    /// единственный случай, когда нужна живая проба.
    pub fn needs_probe(&self) -> bool {
        self.status == "unknown" && self.ok_24h == 0 && self.fail_24h == 0
    }
}

/// Разобранный каталог здоровья: id модели → здоровье.
#[derive(Debug, Clone, Default)]
pub struct HealthCatalog {
    models: HashMap<String, ProviderHealth>,
}

impl HealthCatalog {
    pub fn get(&self, model: &str) -> Option<&ProviderHealth> {
        self.models.get(model)
    }

    pub fn len(&self) -> usize {
        self.models.len()
    }

    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    /// Все модели каталога (порядок не определён — вызывающий сортирует сам).
    pub fn models(&self) -> impl Iterator<Item = &ProviderHealth> {
        self.models.values()
    }
}

/// Разобрать ответ health-каталога. `None` — ответ не той формы.
///
/// Схема (foglare, проверено 03.12.2026):
/// ```json
/// {"models":[{"id":"m","status":"degraded",
///   "providers":[{"codename":"theta","uptime_24h":0.37,
///                 "latency_p50_ms":12128,"history":[{"ok":222,"fail":529}]}]}]}
/// ```
/// Посторонние поля игнорируются; обязательны `models[].id`,
/// `models[].status` и хотя бы один провайдер с `codename` + `uptime_24h`.
pub fn parse_catalog(body: &str) -> Option<HealthCatalog> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let models = value.get("models")?.as_array()?;
    if models.is_empty() {
        return None;
    }
    let mut out = HashMap::new();
    let mut shaped = 0usize;
    for item in models {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let (Some(id), Some(status)) = (
            obj.get("id").and_then(|v| v.as_str()),
            obj.get("status").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        let Some(providers) = obj.get("providers").and_then(|v| v.as_array()) else {
            continue;
        };
        // Маркер схемы: у бэкендов есть codename и поле uptime_24h. Чужой
        // каталог (sandbase: `code/data`) сюда не пройдёт.
        if !providers
            .iter()
            .any(|p| p.get("codename").is_some() && p.get("uptime_24h").is_some())
        {
            continue;
        }
        shaped += 1;

        let mut best: Option<(f64, Option<u64>, String)> = None;
        let mut ok = 0u64;
        let mut fail = 0u64;
        for p in providers {
            let uptime = p.get("uptime_24h").and_then(|v| v.as_f64());
            let p50 = p.get("latency_p50_ms").and_then(|v| v.as_u64());
            let codename = p
                .get("codename")
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string();
            if let Some(history) = p.get("history").and_then(|v| v.as_array()) {
                for h in history {
                    ok += h.get("ok").and_then(|v| v.as_u64()).unwrap_or(0);
                    fail += h.get("fail").and_then(|v| v.as_u64()).unwrap_or(0);
                }
            }
            if let Some(u) = uptime {
                let better = match &best {
                    None => true,
                    Some((bu, bp50, _)) => {
                        u > *bu || (u == *bu && p50.unwrap_or(u64::MAX) < bp50.unwrap_or(u64::MAX))
                    }
                };
                if better {
                    best = Some((u, p50, codename));
                }
            }
        }
        let (uptime_24h, latency_p50_ms, best_provider) = match best {
            Some((u, p50, code)) => (Some(u), p50, Some(code)),
            // Каталог уровня модели иногда кладёт uptime в саму модель —
            // берём его, только если ни один бэкенд не дал своего.
            None => (obj.get("uptime_24h").and_then(|v| v.as_f64()), None, None),
        };
        out.insert(
            id.to_string(),
            ProviderHealth {
                model: id.to_string(),
                status: status.to_string(),
                uptime_24h,
                latency_p50_ms,
                best_provider,
                ok_24h: ok,
                fail_24h: fail,
            },
        );
    }
    if shaped == 0 {
        return None;
    }
    Some(HealthCatalog { models: out })
}

/// Адрес health-каталога провайдера: явный `health_url` либо конвенция
/// `<origin>/api/models`. `None` — протокол не OpenAI-совместимый.
pub fn health_url(provider: &ProviderConfig) -> Option<String> {
    if provider.protocol != VendorProtocol::Openai {
        return None;
    }
    if let Some(url) = provider
        .health_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        return Some(url.to_string());
    }
    let base = provider.base_url.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(base).ok()?;
    let host = parsed.host_str()?;
    let mut origin = format!("{}://{}", parsed.scheme(), host);
    if let Some(port) = parsed.port() {
        origin.push_str(&format!(":{port}"));
    }
    Some(format!("{origin}/api/models"))
}

fn cache() -> &'static Mutex<HashMap<String, (Instant, Option<HealthCatalog>)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, Option<HealthCatalog>)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Каталог здоровья провайдера (из кэша или сети). `None` — каталога нет.
///
/// Ошибки сети/схемы не пробрасываются: для вызывающего «каталога нет» —
/// штатный результат, означающий «проверяй пробой». Причина видна в журнале
/// на уровне `debug` (не засоряет события).
pub async fn catalog(state: &AppState, provider: &ProviderConfig) -> Option<HealthCatalog> {
    let url = health_url(provider)?;
    let key = format!("{}|{}", provider.id, url);
    {
        let guard = cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, cached)) = guard.get(&key) {
            if at.elapsed() < CACHE_TTL {
                return cached.clone();
            }
        }
    }
    let fetched = fetch(state, provider, &url).await;
    cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key, (Instant::now(), fetched.clone()));
    fetched
}

/// Запросить каталог. Ключ отправляем best-effort: публичные каталоги
/// (foglare) отвечают без него, а закрытые — с ним.
async fn fetch(state: &AppState, provider: &ProviderConfig, url: &str) -> Option<HealthCatalog> {
    let mut req = state.http().get(url).timeout(FETCH_TIMEOUT);
    if let Ok(credential) = crate::proxy::credential_for(state, provider).await {
        if !credential.is_empty() {
            req = req.bearer_auth(credential);
        }
    }
    let response = req.send().await.ok()?;
    if !response.status().is_success() {
        log::debug!(
            "health-каталог провайдера «{}»: HTTP {} на {}",
            provider.id,
            response.status().as_u16(),
            url
        );
        return None;
    }
    let text = response.text().await.ok()?;
    let parsed = parse_catalog(&text);
    if parsed.is_none() {
        log::debug!(
            "health-каталог провайдера «{}»: ответ на {} не той схемы",
            provider.id,
            url
        );
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> &'static str {
        r#"{
          "models": [
            {"id":"live","status":"degraded",
             "uptime_24h":0.0,
             "providers":[
               {"codename":"theta","uptime_24h":0.375,"latency_p50_ms":12128,
                "history":[{"ok":222,"fail":529},{"ok":100,"fail":200}]},
               {"codename":"alpha","uptime_24h":0.0,"latency_p50_ms":14403,
                "history":[{"ok":0,"fail":28}]}
             ]},
            {"id":"dead","status":"down",
             "providers":[
               {"codename":"theta","uptime_24h":0.0,"latency_p50_ms":null,
                "history":[{"ok":0,"fail":176}]}
             ]},
            {"id":"nodata","status":"unknown",
             "providers":[{"codename":"iota","uptime_24h":null}]}
          ]
        }"#
    }

    #[test]
    fn parses_health_catalog_schema() {
        let cat = parse_catalog(sample()).expect("схема foglare обязана распознаваться");
        assert_eq!(cat.len(), 3);
        let live = cat.get("live").expect("live");
        assert_eq!(live.status, "degraded");
        assert_eq!(live.best_provider.as_deref(), Some("theta"));
        assert_eq!(live.uptime_24h, Some(0.375));
        assert_eq!(live.latency_p50_ms, Some(12128));
        assert_eq!(live.ok_24h, 322);
        assert_eq!(live.fail_24h, 757);
        assert!(!live.is_dead());
        assert!(!live.needs_probe());

        let dead = cat.get("dead").expect("dead");
        assert!(dead.is_dead());
        assert!(!dead.needs_probe());

        let nodata = cat.get("nodata").expect("nodata");
        assert!(!nodata.is_dead());
        assert!(nodata.needs_probe());
    }

    #[test]
    fn foreign_catalog_is_rejected() {
        // sandbase: свой каталог без статусов/бэкендов.
        assert!(parse_catalog(r#"{"code":0,"data":[{"id":"m"}]}"#).is_none());
        // OpenAI-каталог: только id.
        assert!(parse_catalog(r#"{"object":"list","data":[{"id":"m"}]}"#).is_none());
        assert!(parse_catalog("not json").is_none());
        assert!(parse_catalog(r#"{"models":[]}"#).is_none());
    }

    #[test]
    fn health_url_is_origin_based_without_v1() {
        let provider = ProviderConfig {
            id: "p".into(),
            base_url: "https://api.foglare.com/v1".into(),
            ..Default::default()
        };
        assert_eq!(
            health_url(&provider).as_deref(),
            Some("https://api.foglare.com/api/models")
        );
        let explicit = ProviderConfig {
            health_url: Some("https://example.test/health".into()),
            ..provider.clone()
        };
        assert_eq!(
            health_url(&explicit).as_deref(),
            Some("https://example.test/health")
        );
        let kiro = ProviderConfig {
            protocol: VendorProtocol::Kiro,
            ..provider
        };
        assert!(health_url(&kiro).is_none());
    }
}
