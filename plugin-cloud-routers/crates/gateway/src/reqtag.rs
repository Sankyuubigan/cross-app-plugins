//! Метка запроса для журнала.
//!
//! Клиент может передать её заголовком `x-request-id` (`fleet-worker` шлёт id
//! задачи), и все события этого запроса уходят в `gateway.log` с префиксом
//! `[t_0057]`. Без метки построчный трафик нескольких параллельных задач в
//! файле неотличим: строка «пауза 15 с (попытка 2/20)» не говорит, чья она.
//!
//! Метка попадает только в строку файла (`log::`-фасад): событие дашборда не
//! меняется — у него время своей колонкой, а сообщения никто не разбирает.

use axum::http::HeaderMap;
use std::future::Future;

tokio::task_local! {
    static REQUEST_TAG: String;
}

/// Заголовок с меткой запроса.
pub const HEADER: &str = "x-request-id";

/// Максимум символов метки: id задачи или сессии длиннее не бывает.
const MAX_CHARS: usize = 64;

/// Метка из заголовков запроса: без пробелов по краям и управляющих символов
/// (журнал построчный, перевод строки в метке разбил бы запись на две),
/// обрезается до [`MAX_CHARS`].
pub fn from_headers(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(HEADER)?.to_str().ok()?;
    let tag: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_CHARS)
        .collect();
    (!tag.is_empty()).then_some(tag)
}

/// Выполнить обработку запроса с меткой: события, записанные внутри `fut`,
/// уходят в `gateway.log` с префиксом `[метка]`.
pub async fn with_tag<T>(tag: Option<String>, fut: impl Future<Output = T>) -> T {
    match tag {
        Some(tag) => REQUEST_TAG.scope(tag, fut).await,
        None => fut.await,
    }
}

/// Префикс `[метка] ` для строки журнала; пусто, если запрос без метки.
pub(crate) fn log_prefix() -> String {
    match REQUEST_TAG.try_with(|tag| format!("[{tag}] ")) {
        Ok(prefix) => prefix,
        Err(_) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(raw: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            HEADER,
            HeaderValue::from_str(raw).expect("значение заголовка"),
        );
        headers
    }

    #[test]
    fn tag_is_taken_from_the_header() {
        assert_eq!(from_headers(&headers("t_0057")).as_deref(), Some("t_0057"));
    }

    #[test]
    fn missing_or_blank_header_means_no_tag() {
        assert_eq!(from_headers(&HeaderMap::new()), None);
        assert_eq!(
            from_headers(&headers("   ")),
            None,
            "одни пробелы — не метка"
        );
    }

    #[test]
    fn tag_is_trimmed_and_cut() {
        assert_eq!(
            from_headers(&headers("  t_1 ")).as_deref(),
            Some("t_1"),
            "пробелы по краям срезаются"
        );
        let long = "x".repeat(100);
        assert_eq!(
            from_headers(&headers(&long)).map(|tag| tag.len()),
            Some(MAX_CHARS),
            "метка не длиннее лимита"
        );
    }

    #[tokio::test]
    async fn events_inside_the_scope_get_the_prefix() {
        let events = crate::logbuf::EventLog::new();
        with_tag(Some("t_0057".into()), async {
            events.warn("пауза 15 с");
            assert_eq!(log_prefix(), "[t_0057] ");
        })
        .await;
        with_tag(None, async {
            events.warn("без метки");
            assert_eq!(log_prefix(), "");
        })
        .await;
        let tail = events.tail(10);
        let lines: Vec<&str> = tail.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            lines,
            ["пауза 15 с", "без метки"],
            "события дашборда остаются без префикса"
        );
    }
}
