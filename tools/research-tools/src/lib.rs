//! SSOT-ядро вертикальных исследовательских тулов.
//!
//! Порт Deno MCP-серверов хост-приложения 1-в-1:
//! - `github_search.ts`   → [`github`] (`GithubSearch`)
//! - `academic_search.ts` → [`academic`] (`AcademicSearch`) — OpenAlex + Crossref
//! - `youtube_search.ts`  → [`youtube`] (`YoutubeSearch`)
//! - `knowledge_api.ts`   → [`knowledge`] (`WikipediaSearch`, `Weather`)
//!
//! Контракт модели (имя тула, описание, inputSchema, формат вывода) НЕ меняется —
//! меняется только исполнение: из процесса хоста, без Deno-рантайма и
//! без дочерних процессов (Android).
//!
//! HTTP-слой не дублируется: берём [`web_tools::http`] — тот же порт
//! `web_http.ts`, что используют движки поиска.

pub mod academic;
pub mod github;
pub mod knowledge;
pub mod youtube;

/// Ошибка исследовательского тула. Класс ошибки различает хост
/// (`Input` → Usage, `Network` → Io), текст несёт конкретную причину
/// для честного вывода модели.
#[derive(Debug, Clone, PartialEq)]
pub enum ResearchError {
    /// Ошибка ввода: нечего искать, неверный параметр.
    Input(String),
    /// Сеть или внешний сервис: недоступен, лимит, не-JSON, пусто.
    Network(String),
}

impl ResearchError {
    pub fn message(&self) -> &str {
        match self {
            ResearchError::Input(m) | ResearchError::Network(m) => m,
        }
    }
}

impl std::fmt::Display for ResearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ResearchError {}

/// Обрезка строки по СИМВОЛАМ (порт `String.slice(0, n)` из TS).
/// Rust-срезы по байтам паникуют на многобайтовых символах — здесь этого
/// структурно не случится.
pub(crate) fn clip(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

/// `serde_json::Value` → строка для формата вывода (порт `String(x || '')`).
pub(crate) fn as_text(value: Option<&serde_json::Value>) -> String {
    match value {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// Значение по ключу объекта как строка; отсутствие → пустая строка.
pub(crate) fn field<'a>(obj: &'a serde_json::Value, key: &str) -> String {
    as_text(obj.get(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_is_char_safe_for_multibyte() {
        // Кириллица и эмодзи: байтовый срез паниковал бы, символьный — нет.
        assert_eq!(clip("привет мир", 6), "привет");
        assert_eq!(clip("🚀🚀🚀", 2), "🚀🚀");
        assert_eq!(clip("abc", 10), "abc");
    }

    #[test]
    fn as_text_covers_scalars_and_objects() {
        assert_eq!(as_text(Some(&serde_json::json!("x"))), "x");
        assert_eq!(as_text(Some(&serde_json::json!(42))), "42");
        assert_eq!(as_text(Some(&serde_json::json!(true))), "true");
        assert_eq!(as_text(Some(&serde_json::json!({"a": 1}))), "");
        assert_eq!(as_text(None), "");
    }

    #[test]
    fn error_display_is_message_itself() {
        let e = ResearchError::Input("укажи query".into());
        assert_eq!(e.to_string(), "укажи query");
    }
}
