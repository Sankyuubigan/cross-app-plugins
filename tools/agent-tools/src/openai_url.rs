//! SSOT сборки URL OpenAI-совместимого шлюза (`/v1/chat/completions`).
//!
//! Один и тот же шлюз задают по-разному: `http://host:port`,
//! `http://host:port/`, `http://host:port/v1`, `http://host:port/v1/`.
//! Все четыре обязаны давать `http://host:port/v1/chat/completions`: клиент,
//! который клеит `/v1/chat/completions` к базе как есть, шлёт `/v1/v1/...`,
//! получает 404 (или RST) и падает вместо ответа. Нормализация живёт здесь
//! одна на весь крейт — `consult` и `vision` обязаны звать эти функции, а не
//! собирать путь сами.

/// Канонический базовый URL шлюза: без хвостовых `/` и без завершающего `/v1`.
///
/// Это корень API: сегмент `/v1/...` добавляется ровно один раз при сборке
/// конкретного эндпоинта (см. [`chat_completions_url`]).
pub fn normalize_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    root.trim_end_matches('/').to_string()
}

/// Полный URL `POST <base>/v1/chat/completions`.
///
/// База принимается в любом виде (`host`, `host/`, `host/v1`, `host/v1/`).
/// Пустая база → относительный путь `/v1/chat/completions` (вызывающий обязан
/// подставить адрес шлюза по умолчанию, если ему нечего дать).
pub fn chat_completions_url(raw_base: &str) -> String {
    let base = normalize_base_url(raw_base);
    if base.is_empty() {
        return "/v1/chat/completions".to_string();
    }
    format!("{base}/v1/chat/completions")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_base_forms_give_single_v1_chat_completions() {
        let expected = "http://127.0.0.1:1234/v1/chat/completions";
        for raw in [
            "http://127.0.0.1:1234",
            "http://127.0.0.1:1234/",
            "http://127.0.0.1:1234/v1",
            "http://127.0.0.1:1234/v1/",
            "  http://127.0.0.1:1234/v1/  ",
        ] {
            assert_eq!(chat_completions_url(raw), expected, "база {raw:?}");
        }
    }

    #[test]
    fn normalize_strips_trailing_slash_and_v1_suffix() {
        assert_eq!(
            normalize_base_url("http://127.0.0.1:1234/v1/"),
            "http://127.0.0.1:1234"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:1234/"),
            "http://127.0.0.1:1234"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:1234/api/v1"),
            "http://127.0.0.1:1234/api"
        );
    }

    #[test]
    fn v11_suffix_is_not_v1() {
        assert_eq!(
            chat_completions_url("http://127.0.0.1:1234/v11"),
            "http://127.0.0.1:1234/v11/v1/chat/completions"
        );
    }

    #[test]
    fn empty_base_gives_relative_path() {
        assert_eq!(normalize_base_url("  /  "), "");
        assert_eq!(chat_completions_url(""), "/v1/chat/completions");
    }
}
