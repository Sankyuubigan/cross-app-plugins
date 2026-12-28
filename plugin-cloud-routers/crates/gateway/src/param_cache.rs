//! Кэш неподдерживаемых параметров пары `(провайдер, модель)` — P11 (спец B37, D2).
//!
//! ## Зачем
//!
//! Провайдер отвечает `400 Unsupported parameter(s): `enable_thinking`,
//! `reasoning`` — раньше шлюз снимал поля и повторял ТОТ ЖЕ запрос (до двух
//! раундов), но знание никуда не сохранялось: следующий запрос клиента снова
//! получал 400 и снова тратил лишний сетевой круг. Кэш запоминает пару
//! `(provider_id, model_id) → {поля}` на [`TTL`] и позволяет срезать их ДО
//! отправки.
//!
//! ## Границы
//!
//! - RAM-only (как метрики): перезапуск шлюза кэш не переживает — первый
//!   запрос после старта снова узнает поля из живого 400;
//! - список полей закрытый ([`UNSUPPORTED_PARAM_WHITELIST`]): текст ошибки —
//!   данные провайдера, снимать по нему `messages`/`tools`/`model` нельзя;
//! - статический список из конфига провайдера (`unsupported_params`) —
//!   источник владельца, добавляется к выученным полям.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Время жизни записи кэша: за сутки валидатор апстрима может смениться.
pub const TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Поля запроса, которые безопасно снять, если провайдер назвал их
/// неподдерживаемыми в `400 Unsupported parameter(s): …`.
///
/// Список закрытый намеренно: текст ошибки — данные провайдера. Снять по нему
/// `messages`, `tools` или `model` значило бы молча отправить другой запрос
/// (например, без инструментов) и получить «успешный» ответ не на тот вопрос.
pub(crate) const UNSUPPORTED_PARAM_WHITELIST: &[&str] = &[
    "enable_thinking",
    "reasoning",
    "reasoning_effort",
    "thinking",
];

/// Критичные поля запроса (P11, спец B23 WP4): снимать их нельзя НИКОГДА —
/// ни по выученному из 400, ни по статическому списку провайдера из конфига.
///
/// Снять `model`/`messages`/`tools`/`stream` значило бы молча отправить
/// другой запрос (без модели, без текста, без инструментов, без стрима) и
/// получить «успешный» ответ не на тот вопрос.
pub(crate) const PROTECTED_PARAMS: &[&str] = &["model", "messages", "tools", "stream"];

/// Вытащить имена параметров из тела `400` вида
/// `Validation: Unsupported parameter(s): `enable_thinking`, `reasoning``.
///
/// Возвращает только известные безопасные thinking-поля: порядок и набор
/// задаёт провайдер, фильтр — мы. Если обратных кавычек нет (другой формат
/// ошибки), разбираем список через запятую/точку с запятой.
pub(crate) fn extract_unsupported_parameters(detail: &str) -> Vec<String> {
    let lower = detail.to_ascii_lowercase();
    let marker = "unsupported parameter(s):";
    let Some(pos) = lower.find(marker) else {
        return Vec::new();
    };
    let rest = &detail[pos + marker.len()..];
    let rest = rest.split(['\n', '\r']).next().unwrap_or(rest);
    let mut raw: Vec<String> = if rest.contains('`') {
        rest.split('`')
            .skip(1)
            .step_by(2)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        rest.split([',', ';'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };
    let mut seen = Vec::new();
    for name in raw.drain(..) {
        let name = name.to_ascii_lowercase();
        if UNSUPPORTED_PARAM_WHITELIST.contains(&name.as_str()) && !seen.contains(&name) {
            seen.push(name);
        }
    }
    seen
}

/// Снять с копии payload поля, которые провайдер назвал неподдерживаемыми.
///
/// `None` — в теле нет `Unsupported parameter(s)` либо ни одно из названных
/// полей не найдено в запросе/не входит в whitelist: повторять нечего.
pub(crate) fn strip_unsupported_parameters(
    payload: &serde_json::Value,
    detail: &str,
) -> Option<(serde_json::Value, Vec<String>)> {
    let names = extract_unsupported_parameters(detail);
    strip_named_fields(payload, &names)
}

/// Снять с копии payload уже ИЗВЕСТНЫЕ неподдерживаемые поля (P11, до
/// отправки: из кэша пары и статического списка провайдера).
///
/// `None` — ни одно из полей в запросе не присутствует.
pub(crate) fn strip_known_unsupported(
    payload: &serde_json::Value,
    fields: &HashSet<String>,
) -> Option<(serde_json::Value, Vec<String>)> {
    if fields.is_empty() {
        return None;
    }
    let names: Vec<String> = fields.iter().cloned().collect();
    strip_named_fields(payload, &names)
}

/// Общий шаг снятия: копия объекта без названных полей (порядок — как в
/// запросе, стабильный для журнала).
///
/// Инвариант: входной список `names` обязан быть **lowercase** (OpenAI
/// JSON-поля приходят в lowercase; `known_for`/`extract_unsupported_parameters`
/// нормализуют перед вызовом).
fn strip_named_fields(
    payload: &serde_json::Value,
    names: &[String],
) -> Option<(serde_json::Value, Vec<String>)> {
    if names.is_empty() {
        return None;
    }
    let mut cleaned = payload.as_object()?.clone();
    let mut removed = Vec::new();
    for name in names {
        if cleaned.remove(name).is_some() {
            removed.push(name.clone());
        }
    }
    (!removed.is_empty()).then(|| (serde_json::Value::Object(cleaned), removed))
}

/// Запись кэша: поля + момент истечения.
struct Entry {
    fields: HashSet<String>,
    expires_at: Instant,
}

/// RAM-кэш неподдерживаемых полей по паре `(provider_id, model_id)`.
#[derive(Default)]
pub struct ParamCapabilityCache {
    entries: Mutex<HashMap<(String, String), Entry>>,
}

impl ParamCapabilityCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Известные на сейчас неподдерживаемые поля пары: неистёкший кэш плюс
    /// статический список провайдера из конфига (`ProviderConfig::unsupported_params`).
    ///
    /// Критичные поля ([`PROTECTED_PARAMS`]) фильтруются из статического
    /// списка всегда (P11, спец B23 WP4): конфиг — данные владельца, но снять
    /// `model`/`messages`/`tools`/`stream` нельзя и по его просьбе.
    pub fn known_for(
        &self,
        provider_id: &str,
        model_id: &str,
        static_list: &[String],
    ) -> HashSet<String> {
        let mut out: HashSet<String> = HashSet::new();
        for raw in static_list {
            let name = raw.trim().to_ascii_lowercase();
            if name.is_empty() {
                continue;
            }
            if PROTECTED_PARAMS.contains(&name.as_str()) {
                log::warn!(
                    "провайдер «{provider_id}»/{model_id}: статический список \
                     unsupported_params просит снять критичное поле `{name}` — игнорирую \
                     (снять model/messages/tools/stream нельзя)"
                );
                continue;
            }
            out.insert(name);
        }
        let key = (provider_id.to_string(), model_id.to_string());
        let Ok(mut entries) = self.entries.lock() else {
            // Отравленный лок: кэш — оптимизация, не истина; работаем без него.
            return out;
        };
        let now = Instant::now();
        match entries.get(&key) {
            Some(entry) if entry.expires_at > now => out.extend(entry.fields.iter().cloned()),
            Some(_) => {
                entries.remove(&key);
            }
            None => {}
        }
        out
    }

    /// Запомнить названия полей (уже отфильтрованные по whitelist при разборе
    /// ошибки). Возвращает, что добавилось к уже известному.
    pub fn learn(
        &self,
        provider_id: &str,
        model_id: &str,
        fields: impl IntoIterator<Item = String>,
    ) -> Vec<String> {
        let key = (provider_id.to_string(), model_id.to_string());
        let now = Instant::now();
        let Ok(mut entries) = self.entries.lock() else {
            return Vec::new();
        };
        let entry = entries.entry(key).or_insert_with(|| Entry {
            fields: HashSet::new(),
            expires_at: now + TTL,
        });
        if entry.expires_at <= now {
            // Истёкшую запись обновляем: свежий факт от апстрима.
            entry.fields.clear();
            entry.expires_at = now + TTL;
        }
        let mut added = Vec::new();
        for field in fields {
            let field = field.trim().to_ascii_lowercase();
            if field.is_empty() {
                continue;
            }
            if entry.fields.insert(field.clone()) {
                added.push(field);
            }
        }
        added
    }

    /// Разобрать тело `400 Unsupported parameter(s): …` и внести названия в
    /// кэш пары. Возвращает, что реально добавилось.
    pub fn learn_from_detail(&self, provider_id: &str, model_id: &str, detail: &str) -> Vec<String> {
        let names = extract_unsupported_parameters(detail);
        if names.is_empty() {
            return Vec::new();
        }
        self.learn(provider_id, model_id, names)
    }

    /// Очистить кэш (тесты и смена конфигурации).
    pub fn clear(&self) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_entry_expires_and_is_dropped() {
        let cache = ParamCapabilityCache::new();
        cache.learn("p", "m", ["reasoning".to_string()]);
        assert!(cache.known_for("p", "m", &[]).contains("reasoning"));
        // Искусственно состарим запись: истёкшая — не известна.
        {
            let mut entries = cache.entries.lock().expect("lock");
            let key = ("p".to_string(), "m".to_string());
            if let Some(entry) = entries.get_mut(&key) {
                entry.expires_at = Instant::now() - Duration::from_secs(1);
            }
        }
        assert!(cache.known_for("p", "m", &[]).is_empty());
        // Свежий факт снова учится.
        let added = cache.learn("p", "m", ["thinking".to_string()]);
        assert_eq!(added, vec!["thinking".to_string()]);
        assert!(cache.known_for("p", "m", &[]).contains("thinking"));
    }

    #[test]
    fn static_list_cannot_strip_protected_fields() {
        // P11 (спец B23 WP4): даже явный статический список провайдера не
        // имеет права снимать критичные поля запроса.
        let cache = ParamCapabilityCache::new();
        let static_list = ["model".to_string(), "messages".to_string(), "tools".to_string(),
            "stream".to_string(), "REASONING".to_string(), String::new()];
        let known = cache.known_for("p", "m", &static_list);
        assert_eq!(
            known,
            std::iter::once("reasoning".to_string()).collect(),
            "критичные поля отфильтрованы, reasoning остался"
        );
        // Выученные из живого 400 поля whitelist тоже не пробивают защиту:
        // whitelist не содержит критичных, но защита одна на оба источника.
        let payload = serde_json::json!({"model": "m", "stream": true, "reasoning": {}});
        let (cleaned, removed) =
            strip_known_unsupported(&payload, &known).expect("reasoning снят");
        assert_eq!(removed, vec!["reasoning".to_string()]);
        assert!(cleaned.get("model").is_some());
        assert!(cleaned.get("stream").is_some());
    }

    #[test]
    fn whitelist_blocks_dangerous_fields_and_unknown_marker_is_ignored() {
        let detail = "Unsupported parameter(s): `messages`, `model`, `reasoning`";
        assert_eq!(extract_unsupported_parameters(detail), vec!["reasoning"]);
        assert!(extract_unsupported_parameters("bad request").is_empty());
        let cache = ParamCapabilityCache::new();
        let learned = cache.learn_from_detail("p", "m", detail);
        assert_eq!(learned, vec!["reasoning"]);
        let payload = serde_json::json!({"model": "m", "messages": [], "reasoning": {}});
        let known = cache.known_for("p", "m", &[]);
        let (cleaned, removed) = strip_known_unsupported(&payload, &known).expect("снято");
        assert_eq!(removed, vec!["reasoning".to_string()]);
        assert!(cleaned.get("model").is_some(), "model не снимается");
        assert!(cleaned.get("messages").is_some(), "messages не снимается");
        assert!(cleaned.get("reasoning").is_none());
    }
}
