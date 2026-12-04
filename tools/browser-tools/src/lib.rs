//! SSOT-ядро браузерных тулов: нативный порт Deno MCP-сервера
//! `src-tauri/mcp_servers/browser.ts`.
//!
//! Контракт модели (имена тулов, описания, inputSchema, формат вывода) —
//! дословно прежний. Меняется исполнение: вместо Deno + puppeteer-core/jsdom
//! (npm-пакеты в рантайме) — Chrome, запущенный как процесс, и CDP по
//! WebSocket из Rust.
//!
//! Объявленные отличия от TS (названы честно, результат тот же):
//! 1. **Контент-экстракция.** TS: jsdom + `@mozilla/readability`. Здесь:
//!    контейнер (`article` → `main` → `[role=main]` → `body`) + порт блочного
//!    конвертера `elementToText` (ссылки/картинки/заголовки/pre сохраняются).
//!    Readability умнее на «грязных» страницах; на статьях результат совпадает.
//! 2. **Жизненный цикл Chrome.** TS держал браузер в памяти по имени сессии.
//!    Здесь Chrome запускается на вызов и гасится в `Drop` — куки всё равно
//!    персистентны на диске (`user_data_dir`), теряется только скорость
//!    (~1–2 с на старт), а зависших процессов не остаётся.
//! 3. **SSRF-гард строже.** TS проверял только литерал хоста; здесь —
//!    `fetch_tools::ssrf` (DNS-резолв + приватные диапазоны IPv4/IPv6).
//!    `allowPrivate=true` снимает проверку, как и раньше.
//! 4. **Навигация.** TS ждал `networkidle2` с фолбэком на `domcontentloaded`.
//!    Здесь — `Page.navigate` + опрос `document.readyState === "complete"`
//!    с тем же таймаутом и паузой 800 мс.

pub mod cdp;
pub mod markdown;
pub mod tools;

/// Куда класть профили/PDF и какой Chrome запускать — задаёт потребитель
/// (хост передаёт `bins_dir` и путь из своего загрузчика движка).
#[derive(Debug, Clone)]
pub struct BrowserConfig {
    pub chrome_exe: std::path::PathBuf,
    /// `<bins>/browser_profiles` — по подкаталогу на сессию.
    pub profiles_dir: std::path::PathBuf,
    /// `<bins>/browser_pdf` — сохранённые PDF.
    pub pdf_dir: std::path::PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BrowserError {
    /// Ошибка ввода: нет url, неверный режим, приватный адрес.
    Input(String),
    /// Браузер/страница: Chrome не найден, таймаут, защитная страница.
    Runtime(String),
}

impl BrowserError {
    pub fn message(&self) -> &str {
        match self {
            BrowserError::Input(m) | BrowserError::Runtime(m) => m,
        }
    }
}

impl std::fmt::Display for BrowserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for BrowserError {}

/// Обрезка по СИМВОЛАМ с подсказкой — порт `truncate` из TS.
pub fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let cut: String = text.chars().take(max_chars).collect();
    match cut.rfind(' ') {
        Some(idx) if idx > max_chars / 2 * 7 / 10 => format!(
            "{}\n… (обрезано, увеличьте maxLength)",
            &cut[..idx]
        ),
        _ => format!("{cut}\n… (обрезано, увеличьте maxLength)"),
    }
}

/// Порт `isChallengePage`: детект защитных страниц Cloudflare/Anubis/капчи.
pub fn is_challenge_page(html: &str) -> bool {
    let probe: String = html.chars().take(200_000).collect::<String>().to_lowercase();
    probe.contains("cf-challenge")
        || probe.contains("just a moment")
        || probe.contains("attention required")
        || probe.contains("enable javascript and cookies")
        || (probe.contains("anubis") && probe.contains("proof of work"))
        || probe.contains("verify you are human")
        || probe.contains("captcha")
}

/// Порт `assertPublicUrl`. `allow_private=true` снимает проверку.
pub fn assert_public_url(raw_url: &str, allow_private: bool) -> Result<String, BrowserError> {
    let parsed = url::Url::parse(raw_url)
        .map_err(|_| BrowserError::Input(format!("Некорректный URL: {raw_url}")))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(BrowserError::Input(format!(
            "Допускаются только http/https, получено: {}",
            parsed.scheme()
        )));
    }
    if !allow_private {
        // Строже TS: резолвим DNS и отсекаем приватные диапазоны.
        fetch_tools::ssrf::assert_public_url(raw_url, "URL").map_err(|e| {
            BrowserError::Input(format!(
                "{e} (allowPrivate=true для обхода)"
            ))
        })?;
    }
    Ok(parsed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_page_detection() {
        assert!(is_challenge_page("<html>Just a moment...</html>"));
        assert!(is_challenge_page("<div>cf-challenge</div>"));
        assert!(is_challenge_page("Anubis proof of work"));
        assert!(!is_challenge_page("<html>обычная статья</html>"));
    }

    #[test]
    fn truncate_marks_cut_and_is_char_safe() {
        let long = "слово ".repeat(100);
        let out = truncate(&long, 20);
        assert!(out.contains("обрезано"));
        assert!(out.chars().count() < long.chars().count());
        assert_eq!(truncate("коротко", 100), "коротко");
    }

    #[test]
    fn assert_public_url_rejects_bad_scheme() {
        let err = assert_public_url("ftp://example.com", false).unwrap_err();
        assert!(err.to_string().contains("только http/https"));
    }

    #[test]
    fn assert_public_url_blocks_private_unless_allowed() {
        assert!(assert_public_url("http://127.0.0.1/", false).is_err());
        assert!(assert_public_url("http://127.0.0.1/", true).is_ok());
    }
}