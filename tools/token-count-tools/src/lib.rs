//! `token-count-tools` — офлайн-подсчёт токенов контекста (SSOT счётчиков).
//!
//! Два счётчика, один API:
//! - [`Counter::Gemma`] — Gemma 4 (`google/gemma-4-E2B-it`, Apache 2.0, 262k BPE).
//!   Google указывает, что Gemma использует тот же токенизатор, что и Gemini;
//!   замер на коде проекта: +18.5% к `tiktoken o200k`, разброс Gemma 2/3/4 < 0.15%.
//!   **Дефолт** — это число ближе всего к сайту Gemini.
//! - [`Counter::O200k`] — `tiktoken o200k_base` (класс GPT-4o), прежний счётчик
//!   VibeBridge; доступен с фичей `o200k` (tiktoken-rs optional — +8.3 МБ таблиц).
//!
//! Токенизатор Gemma встроен в крейт сжатым (gzip, ~4.65 МБ; 13.6 МБ JSON в памяти)
//! и распаковывается в память при первом вызове. Сеть не нужна — ассет лежит в
//! репозитории осознанно (офлайн-требование владельца), это не «мусор»: данные
//! Apache 2.0, зафиксированы ревизией и sha256 в `assets/NOTICE.txt`.
//!
//! Инварианты:
//! - «как сайт»: переводы строк нормализуются (`\r\n`/`\r` → `\n`) — так текст
//!   приходит в браузер/чат и так его видит модель на сайте; для Windows-файлов
//!   с CRLF разница заметная (на целевом паке 312 935 «как есть» против 297 430);
//! - `count_text` считает ровно переданные байты (для API/отладки), `count_file`
//!   и `count_text_normalized` — «как сайт» и отдают `raw_tokens`, если CRLF были;
//! - `add_special_tokens = false` — служебные токены модели не добавляем;
//! - ошибка загрузки токенизатора/токенизации — `Err(String)`, не паника.

use std::borrow::Cow;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use tokenizers::Tokenizer;

/// Имя счётчика Gemma для отчётов/JSON.
pub const TOKENIZER_NAME: &str = "gemma-4-262k";

/// Имя счётчика o200k для отчётов/логов.
#[cfg(feature = "o200k")]
pub const O200K_NAME: &str = "o200k_base";

/// Сжатый `tokenizer.json` Gemma 4 (см. `assets/NOTICE.txt`).
const TOKENIZER_GZ: &[u8] = include_bytes!("../assets/gemma4-tokenizer.json.gz");

/// Счётчик токенов: каким словарём считать текст.
///
/// `Gemma` — дефолт («как сайт Gemini»); `O200k` — прежний счётчик VibeBridge
/// (GPT-4o), доступен только с фичей `o200k`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Counter {
    /// Gemma 4, 262k BPE — словарь семейства Gemini (дефолт).
    #[default]
    #[cfg_attr(feature = "serde", serde(rename = "gemma"))]
    Gemma,
    /// tiktoken o200k_base (класс GPT-4o) — прежний счётчик VibeBridge.
    #[cfg(feature = "o200k")]
    #[cfg_attr(feature = "serde", serde(rename = "o200k"))]
    O200k,
}

impl Counter {
    /// Все счётчики, доступные в этой сборке (для настроек/перебора).
    pub fn all() -> &'static [Counter] {
        #[cfg(feature = "o200k")]
        {
            &[Counter::Gemma, Counter::O200k]
        }
        #[cfg(not(feature = "o200k"))]
        {
            &[Counter::Gemma]
        }
    }

    /// Имя токенизатора для отчётов/логов.
    pub fn name(self) -> &'static str {
        match self {
            Counter::Gemma => TOKENIZER_NAME,
            #[cfg(feature = "o200k")]
            Counter::O200k => O200K_NAME,
        }
    }

    /// Человекочитаемая подпись для настроек.
    pub fn label(self) -> &'static str {
        match self {
            Counter::Gemma => "Gemma 4 — словарь Gemini (по умолчанию)",
            #[cfg(feature = "o200k")]
            Counter::O200k => "o200k — GPT-4o (прежний счётчик)",
        }
    }

    /// Посчитать токены ровно переданного текста (без нормализации).
    pub fn count_text(self, text: &str) -> Result<TokenCount, String> {
        match self {
            Counter::Gemma => count_gemma(text),
            #[cfg(feature = "o200k")]
            Counter::O200k => count_o200k(text),
        }
    }

    /// Посчитать токены текста «как сайт»: с нормализацией переводов строк.
    pub fn count_text_normalized(self, text: &str) -> Result<TokenCount, String> {
        let normalized = normalize_newlines(text);
        let mut count = self.count_text(&normalized)?;
        if matches!(normalized, Cow::Owned(_)) {
            count.raw_tokens = Some(self.count_text(text)?.tokens);
        }
        Ok(count)
    }

    /// Посчитать токены и символы файла UTF-8 (переводы строк — как на сайте).
    pub fn count_file(self, path: &Path) -> Result<TokenCount, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        self.count_text_normalized(&text)
    }
}

impl std::fmt::Display for Counter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Результат подсчёта.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenCount {
    /// Токены текста в нормализованном виде (как на сайте); для `count_text` — как передано.
    pub tokens: usize,
    /// Символы Unicode (не байты) того же текста, что считался.
    pub chars: usize,
    /// Токены исходных байтов, если нормализация переводов строк что-то изменила.
    ///
    /// `None` — нормализация не потребовалась (или счёт был «как есть»).
    pub raw_tokens: Option<usize>,
}

/// Нормализовать переводы строк как браузер/сайт: `\r\n` и одиночный `\r` → `\n`.
///
/// Именно в таком виде текст попадает в поле ввода чата и в модель на сайте;
/// файлы, сохранённые на Windows с CRLF, иначе завышают счёт на ~5%.
pub fn normalize_newlines(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

fn load_gemma() -> Result<Tokenizer, String> {
    let mut decoder = flate2::read::GzDecoder::new(TOKENIZER_GZ);
    let mut json = Vec::with_capacity(32 * 1024 * 1024);
    decoder
        .read_to_end(&mut json)
        .map_err(|e| format!("распаковка токенизатора Gemma 4: {e}"))?;
    Tokenizer::from_bytes(&json).map_err(|e| format!("парсинг токенизатора Gemma 4: {e}"))
}

/// Глобальный токенизатор Gemma (инициализация один раз за процесс).
fn gemma() -> Result<&'static Tokenizer, String> {
    static CELL: OnceLock<Result<Tokenizer, String>> = OnceLock::new();
    CELL.get_or_init(load_gemma).as_ref().map_err(|e| e.clone())
}

fn count_gemma(text: &str) -> Result<TokenCount, String> {
    let encoding = gemma()?
        .encode(text, false)
        .map_err(|e| format!("токенизация Gemma 4: {e}"))?;
    Ok(TokenCount {
        tokens: encoding.get_ids().len(),
        chars: text.chars().count(),
        raw_tokens: None,
    })
}

#[cfg(feature = "o200k")]
fn o200k() -> Result<&'static tiktoken_rs::CoreBPE, String> {
    static CELL: OnceLock<Result<tiktoken_rs::CoreBPE, String>> = OnceLock::new();
    CELL.get_or_init(|| {
        tiktoken_rs::o200k_base().map_err(|e| format!("инициализация tiktoken o200k: {e}"))
    })
    .as_ref()
    .map_err(|e| e.clone())
}

#[cfg(feature = "o200k")]
fn count_o200k(text: &str) -> Result<TokenCount, String> {
    let bpe = o200k()?;
    // disallowed_special нужно «выключить»: encode_ordinary — это и есть
    // обычный BPE без обработки спецтокенов (`<|endoftext|>` в тексте
    // не должен неожиданно резаться как служебный).
    Ok(TokenCount {
        tokens: bpe.encode_ordinary(text).len(),
        chars: text.chars().count(),
        raw_tokens: None,
    })
}

/// Посчитать токены и символы ровно переданного текста (без нормализации).
///
/// Алиас [`Counter::Gemma`]: для совпадения с сайтом/чатом используйте
/// [`count_text_normalized`] или [`count_file`].
pub fn count_text(text: &str) -> Result<TokenCount, String> {
    Counter::Gemma.count_text(text)
}

/// Посчитать токены и символы текста «как сайт»: с нормализацией переводов строк.
///
/// Если в тексте были `\r\n`/`\r`, в `raw_tokens` кладётся счёт исходных байтов —
/// чтобы было видно, сколько добавила бы Windows-разметка строк.
pub fn count_text_normalized(text: &str) -> Result<TokenCount, String> {
    Counter::Gemma.count_text_normalized(text)
}

/// Посчитать токены и символы файла UTF-8 (переводы строк нормализуются, как на сайте).
pub fn count_file(path: &Path) -> Result<TokenCount, String> {
    Counter::Gemma.count_file(path)
}

#[cfg(test)]
mod tests;
