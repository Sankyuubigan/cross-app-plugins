//! Атрибуция входящих запросов по клиентскому ключу ([`crate::admin`] хранит
//! ключи в `GatewayConfig.clients`, статистика — `usage::clients`).
//!
//! ## Приоритет заголовков
//!
//! `Authorization: Bearer …` → `x-api-key` → `x-goog-api-key`. Порядок
//! повторяет привычные конвенции OpenAI-совместимых клиентов: все три шлюза
//! принимают, побеждает первый непустой.
//!
//! ## Не авторизация
//!
//! Незнакомый или отсутствующий ключ — НЕ отказ (`401`), а псевдо-uid
//! [`UNKNOWN_CLIENT_UID`]: статистика честно показывает «Без подписи», а
//! гости со старым/чужим ключом продолжают работать. Сырой ключ никогда не
//! пишется в журнал.

use axum::http::HeaderMap;
use cloud_routers_core::usage::UNKNOWN_CLIENT_UID;
use cloud_routers_core::GatewayConfig;

/// Заголовки с клиентским ключом, в порядке приоритета.
const KEY_HEADERS: [&str; 3] = ["authorization", "x-api-key", "x-goog-api-key"];

/// Префикс схемы `Authorization` (без учёта регистра).
const BEARER_PREFIX: &str = "bearer ";

/// Вытащить клиентский ключ из заголовков запроса.
///
/// `Bearer`-схема сравнивается без учёта регистра; значение — с обрезкой
/// краевых пробелов. Возвращается «сырое» значение ровно для одного вызова —
/// оно не сохраняется и не логируется.
pub fn extract_client_token(headers: &HeaderMap) -> Option<String> {
    for name in KEY_HEADERS {
        let Some(raw) = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            // Заголовка нет или он пуст — пробуем следующий по приоритету.
            continue;
        };
        let raw = raw.to_string();
        if name == "authorization" {
            let lower = raw.to_ascii_lowercase();
            if let Some(token) = lower.strip_prefix(BEARER_PREFIX) {
                let token = raw[raw.len() - token.len()..].trim();
                if !token.is_empty() {
                    return Some(token.to_string());
                }
                continue;
            }
            // `Authorization` без `Bearer` — не клиентский ключ (basic и прочие
            // схемы шлюза не касаются): смотрим следующие заголовки.
            continue;
        }
        return Some(raw);
    }
    None
}

/// Резолвить uid источника запроса.
///
/// Знакомый ключ → `ClientConfig::uid`; незнакомый/отсутствующий →
/// [`UNKNOWN_CLIENT_UID`] («Без подписи» в дашборде).
pub fn resolve_client_uid(config: &GatewayConfig, headers: &HeaderMap) -> String {
    match extract_client_token(headers)
        .and_then(|token| config.client_by_key(&token))
    {
        Some(client) => client.uid.clone(),
        None => UNKNOWN_CLIENT_UID.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderName, HeaderValue};
    use cloud_routers_core::{new_client_key, new_client_uid, ClientConfig};

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (name, value) in pairs {
            let name = HeaderName::from_bytes(name.as_bytes()).expect("имя заголовка валидно");
            h.insert(
                name,
                HeaderValue::from_str(value).expect("тестовый заголовок валиден"),
            );
        }
        h
    }

    fn config_with_key(key: &str) -> GatewayConfig {
        let mut cfg = GatewayConfig::default();
        cfg.clients.push(ClientConfig {
            uid: new_client_uid(),
            name: "тест".to_string(),
            key: key.to_string(),
            created_at_unix: 0,
        });
        cfg
    }

    #[test]
    fn bearer_header_wins_over_x_api_key() {
        let key = new_client_key();
        let cfg = config_with_key(&key);
        let h = headers(&[
            ("authorization", &format!("Bearer {key}")),
            ("x-api-key", "no-such-key"),
        ]);
        assert_eq!(resolve_client_uid(&cfg, &h), cfg.clients[0].uid);
    }

    #[test]
    fn bearer_prefix_is_case_insensitive() {
        let key = new_client_key();
        let cfg = config_with_key(&key);
        let h = headers(&[("authorization", &format!("bearer {key}"))]);
        assert_eq!(resolve_client_uid(&cfg, &h), cfg.clients[0].uid);
    }

    #[test]
    fn x_api_key_is_used_without_authorization() {
        let key = new_client_key();
        let cfg = config_with_key(&key);
        let h = headers(&[("x-api-key", key.as_str())]);
        assert_eq!(resolve_client_uid(&cfg, &h), cfg.clients[0].uid);
    }

    #[test]
    fn goog_api_key_is_third_in_priority() {
        let key = new_client_key();
        let cfg = config_with_key(&key);
        let h = headers(&[
            ("x-goog-api-key", key.as_str()),
            // Пустые значения пропускаются, а не завершают поиск.
            ("x-api-key", "   "),
        ]);
        assert_eq!(resolve_client_uid(&cfg, &h), cfg.clients[0].uid);
    }

    #[test]
    fn unknown_key_falls_back_to_unknown_uid() {
        let cfg = config_with_key(&new_client_key());
        let h = headers(&[("authorization", "Bearer someone-elses-key")]);
        assert_eq!(resolve_client_uid(&cfg, &h), UNKNOWN_CLIENT_UID);
    }

    #[test]
    fn no_headers_at_all_is_unknown_uid() {
        let cfg = config_with_key(&new_client_key());
        assert_eq!(
            resolve_client_uid(&cfg, &headers(&[])),
            UNKNOWN_CLIENT_UID,
            "запросы без ключа — тоже «Без подписи», а не ошибка"
        );
    }

    #[test]
    fn basic_authorization_scheme_is_not_a_client_key() {
        let cfg = config_with_key(&new_client_key());
        let h = headers(&[("authorization", "Basic dXNlcjpwYXNz")]);
        assert_eq!(resolve_client_uid(&cfg, &h), UNKNOWN_CLIENT_UID);
    }
}
