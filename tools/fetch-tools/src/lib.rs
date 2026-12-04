//! SSOT-ядро тулов чтения веб-страниц.
//!
//! Порт Deno MCP-сервера `src-tauri/mcp_servers/docs_fetcher.ts` 1-в-1:
//! `WebFetch` / `WebFetchBatch` / `FetchArticle` (CSDN, Juejin, linux.do) /
//! `FetchGithubReadme`. Контракт модели (имя, описание, inputSchema, формат
//! вывода) НЕ меняется — меняется только исполнение: из процесса потребителя,
//! без Deno-рантайма и дочерних процессов (работает и на Android).
//!
//! HTTP-слой не дублируется: берём [`web_tools::http`] — тот же порт
//! `web_http.ts`, что используют движки поиска, вместе с хуком `check_url`
//! (SSRF-проверка на каждом хопе — порт `checkUrl`).

pub mod docs;
pub mod html;
pub mod ssrf;

/// Ошибка тулов чтения. Класс различает потребитель
/// (`Input` → Usage, `Network` → Io), текст несёт конкретную причину.
#[derive(Debug, Clone, PartialEq)]
pub enum FetchError {
    /// Ошибка ввода: нет url, неверный тип сайта, неприемлемый URL (SSRF).
    Input(String),
    /// Сеть/страница: антибот, не найдено, не удалось извлечь текст.
    Network(String),
}

impl FetchError {
    pub fn message(&self) -> &str {
        match self {
            FetchError::Input(m) | FetchError::Network(m) => m,
        }
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for FetchError {}

/// Обрезка по СИМВОЛАМ (порт `String.slice(0, n)`): байтовый срез на
/// многобайтовой строке паниковал бы.
pub(crate) fn clip_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

pub(crate) const UA_DESKTOP: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
pub(crate) const UA_MOBILE: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 16_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/16.0 Mobile/15E148 Safari/604.1";

pub(crate) const TIMEOUT_MS: u64 = 20_000;
pub(crate) const MAX_REDIRECTS: usize = 5;
pub(crate) const MAX_BYTES: usize = 2 * 1024 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_chars_is_multibyte_safe() {
        assert_eq!(clip_chars("привет", 3), "при");
        assert_eq!(clip_chars("🚀🚀", 1), "🚀");
    }

    #[test]
    fn error_display_is_message() {
        assert_eq!(FetchError::Input("нет url".into()).to_string(), "нет url");
    }
}
