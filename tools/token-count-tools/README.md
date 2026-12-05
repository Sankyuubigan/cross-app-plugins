# token-count-tools — офлайн-подсчёт токенов контекста (L1)

> SSOT: два счётчика (Gemma и o200k) в одном месте — для хостов и CLI `agent-tools tokens`.
> Задача — отвечать на вопрос «сколько контекста уйдёт модели?» **без сети и ключей**.

## Назначение

Посчитать, сколько токенов в файле/паке (обычно — контекст-пак от `context-pack-tools`),
чтобы агент заранее видел, влезает ли контекст в окно модели, и не платил за сюрпризы.

Замер, из-за которого крейт появился: счётчик VibeBridge (`tiktoken o200k_base`,
OpenAI GPT-4o) занижает относительно Gemini на коде проекта — на целевом паке
(`05.12 Контекст-пак для Спеца.md`, 1 104 471 Б, 993 716 символов, CRLF) выходит
**248 749 против 297 430** у Gemma 4 в режиме «как сайт», то есть +19.6%.
Причина не в «кривом сайте»: у Gemini **свой** 262k-словарь (SentencePiece/BPE семейства
Gemma), и русско-кодовый текст на нём токенизируется мельче, чем на `o200k`.

Крейт содержит только подсчёт: чтение файла/строки → токенизатор → число токенов и
символов. Никаких сетевых вызовов, API-ключей и лимитов.

## Два счётчика

| `Counter` | Что это | Когда | Фича |
|---|---|---|---|
| `Gemma` (дефолт) | Gemma 4, 262k BPE — словарь семейства Gemini | ближе всего к числу сайта Gemini | всегда |
| `O200k` | `tiktoken o200k_base` (класс GPT-4o) | прежний счётчик VibeBridge; занижает относительно Gemini | `o200k` |

O200k за фичей сознательно: `tiktoken-rs` несёт +8.3 МБ встроенных таблиц, а CLI агенту
он не нужен. Хост VibeBridge включает `o200k` (у него в настройках есть выбор режима),
CLI `agent-tools tokens` — нет.

## Публичный API

```rust
/// Счётчик: Gemma (дефолт) или O200k (фича). serde: "gemma"/"o200k".
pub enum Counter { Gemma, O200k }         // O200k только с feature = "o200k"

impl Counter {
    pub fn all() -> &'static [Counter];              // доступные в сборке
    pub fn name(self) -> &'static str;               // "gemma-4-262k" / "o200k_base"
    pub fn label(self) -> &'static str;              // подпись для настроек
    pub fn count_text(self, text: &str) -> Result<TokenCount, String>;
    pub fn count_text_normalized(self, text: &str) -> Result<TokenCount, String>;
    pub fn count_file(self, path: &Path) -> Result<TokenCount, String>;
}

/// Имя счётчика Gemma для отчётов/JSON: "gemma-4-262k".
pub const TOKENIZER_NAME: &str;

pub struct TokenCount {
    pub tokens: usize,             // токены нормализованного текста
    pub chars: usize,              // Unicode-символы, не байты
    pub raw_tokens: Option<usize>, // токены исходных байтов, если CRLF/CR что-то меняли
}

/// Свободные функции — алиасы Counter::Gemma (контракт CLI не меняется).
pub fn count_text_normalized(text: &str) -> Result<TokenCount, String>;
pub fn count_file(path: &Path) -> Result<TokenCount, String>;
pub fn count_text(text: &str) -> Result<TokenCount, String>;
pub fn normalize_newlines(text: &str) -> Cow<'_, str>;
```

Токенизатор (13.6 МБ JSON после распаковки) инициализируется лениво, один раз на процесс
(`OnceLock`) — повторные вызовы не перечитывают ассет. O200k — так же (`OnceLock<CoreBPE>`).
Сеть не нужна.

## Кто использует

| Потребитель | Как |
|---|---|
| CLI `agent-tools tokens` (L0) | `counter = Gemma`: `agent-tools.exe tokens pack.md` |
| VibeBridge `agent-core` | Фичи `o200k,serde`: `tree/tokens.rs` — фасад + host-кэш `(path, counter)`; настройка «Подсчёт токенов» переключает словарь |
| Агенты (по правилам хозяина тулов) | «Сколько токенов в этом паке?» — одна команда вместо прикидок по символам |

## Модули

| Файл | Что внутри |
|---|---|
| `src/lib.rs` | `Counter`, `TokenCount`, `include_bytes!` Gemma-ассета, ленивые загрузчики Gemma/o200k, `count_*`, `normalize_newlines` |
| `src/tests.rs` | 18 тестов: golden-числа Gemma (Python HF) и o200k (Python tiktoken), нормализация CRLF/CR, `raw_tokens`, пустой текст, Unicode, файл/нет файла, `Counter::all`, serde, расхождение счётчиков |
| `assets/gemma4-tokenizer.json.gz` | `tokenizer.json` Gemma 4, компактный JSON + gzip (4.65 МБ) |
| `assets/NOTICE.txt` | Источник (HF-ревизия), лицензия Apache 2.0, sha256 |

## CLI-контракт (`agent-tools tokens`)

```
agent-tools.exe tokens FILE.md [FILE2.md ...] [--json] [--raw]
agent-tools.exe tokens -                      # текст из stdin
```

- Считается **весь текст** источника — это и есть контекст пака; счётчик — Gemma.
- По умолчанию — «как сайт»: `\r\n`/`\r` → `\n`. Windows-файл с CRLF иначе завышает
  счёт на ~5%: на целевом паке 297 430 против 312 935 «как есть».
- `--raw` — счёт исходных байтов без нормализации; если были CRLF, human-вывод
  показывает оба числа, в JSON появляется `raw_tokens`.
- `--json` — машинный вывод: `tokenizer`, `files[{path,tokens,chars[,raw_tokens]}]`, `tokens`, `chars`.
- Exit: `0` успех · `2` ввод (нет аргументов/файла, не UTF-8) · `4` сбой токенизатора.

## Инварианты

- `add_special_tokens = false`; o200k — `encode_ordinary` (без спецтокенов).
- Токенизаторы — по одному глобальному экземпляру на процесс; результат детерминирован.
- Ошибки не глотаются: нет файла/не UTF-8 → `Err` чтения, поломка токенизатора → `Err` encode.
- Символы — Unicode (`chars().count()`), не байты.
- Точность Gemma: побайтово совпадает с HF-токенизатором Gemma 4; на целевом паке в режиме
  «как сайт» Rust 297 430 = Python 297 430.
- Сайт Gemini показал ≈294К — расхождение ~1.2%: закрытый токенизатор Gemini 3.x;
  гарантированно точное число — только `models.countTokens`.
- o200k-эталоны сняты Python `tiktoken 0.10.0` с `disallowed_special=()` (== `encode_ordinary`).

## Зависимости

- `tokenizers = "0.21.4"` (`default-features = false`, `features = ["fancy-regex"]`).
  Крейт требует один из движков регулярок (`compile_error!`); `fancy-regex` — чистый Rust.
- `flate2 = "1"` — распаковка встроенного gzip.
- `tiktoken-rs = "0.7"` — **опционально**, фича `o200k`.
- `serde` — **опционально**, фича `serde` (хранение выбора в конфиге хоста).
- dev: `tempfile`, `serde_json`.

## Почему ассет лежит в репозитории (а не качается по ссылке)

Требование — офлайн-работа: у агента может не быть сети, прокси или доступа к HF, а
подсчёт должен быть детерминированным и мгновенным. 4.65 МБ gzip лежат в git:
данные Apache 2.0 с фиксированной ревизией и sha256 (`assets/NOTICE.txt`).
Альтернатива (скачивание при первом запуске в кэш) добавляет сетевой отказ, версионный
дрейф и «первый запуск в интернете» как обязательное условие. Для o200k ассет встроен
в `tiktoken-rs` — тот же принцип офлайн.

## Тесты

```
cd D:/Projects/cross-app-plugins
cargo test -p token-count-tools                            # 11 (только Gemma)
cargo test -p token-count-tools --features o200k,serde     # 18 (оба счётчика)
cargo test -p agent-tools --lib tokens::                   # 15 (парсер и execute CLI)
```

## Границы

- Крейт **не** ходит в сеть и **не** знает про Gemini API: это локальная оценка, не биллинг.
- Крейт **не** режет и не упаковывает текст — только считает (упаковка — `context-pack-tools`).
- Крейт **не** проверяет, что текст — markdown/пак: считает любой UTF-8.
- Модель-специфика окна (сколько именно токенов доступно под контекст) — не здесь.

## Места для ревьюера

- `src/lib.rs` — `gemma()`/`o200k()`: `OnceLock<Result<…, String>>`, ошибка кэшируется
  (повторный вызов не пытается распаковать/инициализировать снова) и клонируется наружу.
- `src/lib.rs` — `normalize_newlines`: `Cow`, без `\r` не копирует строку; проверьте
  одиночный `\r` (старый Mac).
- `src/lib.rs` — `count_text_normalized`: `raw_tokens` заполняется **вторым** проходом
  только если нормализация реально что-то изменила (лишней токенизации нет).
- `src/lib.rs` — `TOKENIZER_GZ` через `include_bytes!`: +4.65 МБ к exe
  (`bin/agent-tools.exe`: 17.1 → 23.65 МБ). С o200k (хост) +8.3 МБ таблиц tiktoken.
- `src/tests.rs` — golden-числа: при расхождении сначала проверьте версию Python-эталона.
- `assets/NOTICE.txt` — при обновлении токенизатора обязательны ревизия HF и оба sha256.
