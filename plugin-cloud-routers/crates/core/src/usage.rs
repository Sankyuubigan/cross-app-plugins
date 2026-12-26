//! Бухгалтерия токенов по ключам провайдеров (`token_usage.json`).
//!
//! ## Зачем отдельный файл, а не `Metrics`
//!
//! [`crate::config`] описывает, **кого** можно звать; [`crate::keys`] помнит,
//! **насколько** ключ устал; а здесь — **сколько токенов уже израсходовано**.
//! Это единственная из трёх величин, которая обязана переживать рестарт:
//! кольцо скорости в памяти (`gateway::metrics`) сбрасывается при каждом
//! обновлении гатевея, и по нему нельзя ответить «сколько этот ключ съел за
//! сутки» или «где кончилась дневная квота провайдера».
//!
//! ## Что храним и что считаем на чтении
//!
//! Хранятся **сырые нормализованные** слагаемые ответа провайдера:
//! `prompt_tokens` (весь вход), `completion_tokens` (весь выход), из них
//! подмножества `cached_tokens` и `reasoning_tokens`. «Некэшированные» —
//! производное ([`TokenTotals::uncached_tokens`] = total − cached), его нельзя
//! хранить вместо полей: у OpenAI кэш — подмножество `prompt_tokens`, у
//! Anthropic — отдельное слагаемое, и сведение к одному числу потеряло бы
//! возможность сверить цифры с ответом апстрима.
//!
//! «Нет usage в ответе» — это **не ноль**, а [`TokenTotals::unknown_usage_requests`]:
//! провайдер не сказал, сколько списал, и записывать туда 0 значило бы врать
//! (тот же принцип, что у `metrics::SeriesSnapshot::is_usage_unknown`).
//!
//! ## Раскладка файла
//!
//! День (UTC `ГГГГ-ММ-ДД`) → провайдер → uid ключа → счётчики. День — ключ
//! верхнего уровня, поэтому «сброс в полночь» не требует отдельного поля:
//! новый день — новая ветка. Ключ учёта — [`crate::config::AccountKey::uid`],
//! а не `id`: `id` — человекочитаемая метка, её можно переименовать, и история
//! не должна при этом начинаться заново.
//!
//! Записи атомарные (`json-store::write_atomic`), как у остальных файлов
//! состояния: читатель никогда не увидит обрезанный JSON.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Имя файла в каталоге данных.
pub const USAGE_FILE: &str = "token_usage.json";
/// Сколько последних календарных дней держим (остальное вычищается при флаше).
pub const KEEP_DAYS: usize = 31;
/// Версия формата: при несовместимой правке старые файлы можно распознать.
pub const USAGE_VERSION: u32 = 1;

/// Путь к файлу учёта токенов.
pub fn usage_path(data_dir: &Path) -> PathBuf {
    data_dir.join(USAGE_FILE)
}

/// Одна наблюдаемая попытка в терминах бухгалтерии.
///
/// `Option` — потому что провайдер вправе не прислать `usage`; `None` не
/// превращается в ноль. `failed` — попытка закончилась отказом (токены при
/// этом могут быть: ошибка в потоке после начала генерации).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageSample {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub failed: bool,
    /// Unix-время первого в этом дне отказа «лимит/квота» (402/429).
    pub limit_hit_unix: Option<u64>,
}

/// Счётчики одного ключа за один день.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenTotals {
    /// Все попытки, дошедшие до стадии учёта (успех + отказ).
    pub requests: u64,
    /// Весь вход, **включая** кэшированную часть.
    pub prompt_tokens: u64,
    /// Весь выход, включая reasoning (так присылает OpenAI/DeepSeek).
    pub completion_tokens: u64,
    /// Кэшированная часть входа (подмножество `prompt_tokens`).
    pub cached_tokens: u64,
    /// Reasoning-токены (подмножество `completion_tokens`).
    pub reasoning_tokens: u64,
    /// Ответы без `usage`: цифры неизвестны, а не нулевые.
    pub unknown_usage_requests: u64,
    /// Отказы (в т.ч. 402/429).
    pub failed_requests: u64,
    /// Первый в дне отказ «квота/лимит»: по нему видно, на каком объёме
    /// провайдер сказал «хватит» (потолок Zro и подобных не опубликован).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_limit_hit_unix: Option<u64>,
}

impl TokenTotals {
    /// Вход + выход. Кэш сюда входит (он часть входа).
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }

    /// Всё, что не из кэша: некэшированный вход + весь выход.
    ///
    /// `saturating_sub` — защита от кривого ответа, где `cached > prompt`:
    /// отрицательных токенов не бывает, и паниковать из-за апстрима нельзя.
    pub fn uncached_tokens(&self) -> u64 {
        self.total_tokens().saturating_sub(self.cached_tokens)
    }

    /// Свернуть одну попытку.
    pub fn add(&mut self, sample: &UsageSample) {
        self.requests = self.requests.saturating_add(1);

        let has_any_usage = sample.prompt_tokens.is_some() || sample.completion_tokens.is_some();
        if has_any_usage {
            self.prompt_tokens = self
                .prompt_tokens
                .saturating_add(sample.prompt_tokens.unwrap_or(0));
            self.completion_tokens = self
                .completion_tokens
                .saturating_add(sample.completion_tokens.unwrap_or(0));
        } else if !sample.failed {
            // Успех без usage — «неизвестно», а не «ноль».
            self.unknown_usage_requests = self.unknown_usage_requests.saturating_add(1);
        }

        if let Some(cached) = sample.cached_tokens {
            self.cached_tokens = self.cached_tokens.saturating_add(cached);
        }
        if let Some(reasoning) = sample.reasoning_tokens {
            self.reasoning_tokens = self.reasoning_tokens.saturating_add(reasoning);
        }
        if sample.failed {
            self.failed_requests = self.failed_requests.saturating_add(1);
        }
        if let (Some(ts), None) = (sample.limit_hit_unix, self.first_limit_hit_unix) {
            self.first_limit_hit_unix = Some(ts);
        }
    }
}

/// Счётчики провайдера за день.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageProvider {
    /// `uid` ключа → счётчики.
    #[serde(default)]
    pub keys: BTreeMap<String, TokenTotals>,
}

/// Псевдо-uid для входящих запросов без опознанного клиентского ключа (нет
/// заголовка или ключ не совпал ни с одним `GatewayConfig.clients`). В
/// дашборде показывается как «Без подписи».
pub const UNKNOWN_CLIENT_UID: &str = "__unknown__";

/// Входящие запросы одного источника за день.
///
/// Считается **входящий** запрос (один на вызов `/v1/chat/completions`), а не
/// попытки апстримов: ретраи и перебор участников комбо сюда не попадают.
/// `ok` — запрос доставлен клиенту целиком успешно; `failed` — всё остальное
/// (ошибка до ответа, не-2xx, обрыв/ошибка потока, отмена).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientTotals {
    #[serde(default)]
    pub ok: u64,
    #[serde(default)]
    pub failed: u64,
}

impl ClientTotals {
    pub fn total(&self) -> u64 {
        self.ok.saturating_add(self.failed)
    }

    pub fn add(&mut self, ok: bool) {
        if ok {
            self.ok = self.ok.saturating_add(1);
        } else {
            self.failed = self.failed.saturating_add(1);
        }
    }
}

/// Один день учёта.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageDay {
    #[serde(default)]
    pub providers: BTreeMap<String, UsageProvider>,
    /// `uid` клиента ([`crate::config::ClientConfig::uid`] или
    /// [`UNKNOWN_CLIENT_UID`]) → входящие запросы за день.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub clients: BTreeMap<String, ClientTotals>,
}

/// Весь файл: дни с ключом `ГГГГ-ММ-ДД` (UTC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageLedger {
    #[serde(default = "usage_version")]
    pub version: u32,
    #[serde(default)]
    pub days: BTreeMap<String, UsageDay>,
}

fn usage_version() -> u32 {
    USAGE_VERSION
}

impl Default for UsageLedger {
    fn default() -> Self {
        Self {
            version: USAGE_VERSION,
            days: BTreeMap::new(),
        }
    }
}

impl UsageLedger {
    /// Учесть попытку: `day` — UTC-ключ `ГГГГ-ММ-ДД`, `key_uid` —
    /// [`crate::config::AccountKey::uid`] (`keyless`/`oauth` — псевдоключи).
    pub fn record(&mut self, day: &str, provider: &str, key_uid: &str, sample: &UsageSample) {
        self.days
            .entry(day.to_string())
            .or_default()
            .providers
            .entry(provider.to_string())
            .or_default()
            .keys
            .entry(key_uid.to_string())
            .or_default()
            .add(sample);
    }

    /// Учесть входящий запрос от источника: `ok` — доставлен успешно,
    /// `false` — всё остальное (ошибка/обрыв/отмена).
    pub fn record_client(&mut self, day: &str, client_uid: &str, ok: bool) {
        self.days
            .entry(day.to_string())
            .or_default()
            .clients
            .entry(client_uid.to_string())
            .or_default()
            .add(ok);
    }

    /// Оставить только последние [`KEEP_DAYS`] дней (ключи отсортированы).
    pub fn prune(&mut self) {
        while self.days.len() > KEEP_DAYS {
            let Some(oldest) = self.days.keys().next().cloned() else {
                break;
            };
            self.days.remove(&oldest);
        }
    }

    /// Последние `days` дней (свежие в конце, как в `BTreeMap`).
    pub fn recent(&self, days: usize) -> impl Iterator<Item = (&String, &UsageDay)> {
        let skip = self.days.len().saturating_sub(days.max(1));
        self.days.iter().skip(skip)
    }
}

/// Прочитать учёт. Отсутствие файла — пустая книга, битый файл — пустая книга
/// с `warn!` (тот же договор, что у конфига: учёт не должен ронять шлюз).
pub fn load(data_dir: &Path) -> UsageLedger {
    let path = usage_path(data_dir);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return UsageLedger::default();
    };
    match serde_json::from_str::<UsageLedger>(&raw) {
        Ok(mut ledger) => {
            ledger.version = USAGE_VERSION;
            ledger
        }
        Err(e) => {
            log::warn!(
                "cloud-routers: {} не разобран ({}), учёт токенов начинается с нуля",
                path.display(),
                e
            );
            UsageLedger::default()
        }
    }
}

/// Сохранить учёт атомарно.
pub fn save(data_dir: &Path, ledger: &UsageLedger) -> Result<(), String> {
    let json = serde_json::to_string_pretty(ledger).map_err(|e| e.to_string())?;
    json_store::write_atomic(&usage_path(data_dir), &json).map_err(|e| {
        format!(
            "Не удалось записать {}: {}",
            usage_path(data_dir).display(),
            e
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(prompt: u64, completion: u64, cached: u64) -> UsageSample {
        UsageSample {
            prompt_tokens: Some(prompt),
            completion_tokens: Some(completion),
            cached_tokens: Some(cached),
            ..Default::default()
        }
    }

    #[test]
    fn cache_is_a_subset_and_is_not_added_to_total_twice() {
        let mut t = TokenTotals::default();
        t.add(&sample(21_800, 330, 20_096));
        assert_eq!(t.total_tokens(), 22_130, "total = prompt + completion");
        assert_eq!(t.uncached_tokens(), 2_034, "total − cached");
        // Кэш учтён ровно один раз — внутри prompt_tokens.
        assert_eq!(t.cached_tokens, 20_096);
    }

    #[test]
    fn unknown_usage_is_not_zero() {
        let mut t = TokenTotals::default();
        t.add(&UsageSample::default());
        assert_eq!(t.requests, 1);
        assert_eq!(
            t.unknown_usage_requests, 1,
            "успех без usage — 'неизвестно'"
        );
        assert_eq!(t.total_tokens(), 0);
        // Отказ без usage не считается «успехом без данных».
        t.add(&UsageSample {
            failed: true,
            ..Default::default()
        });
        assert_eq!(t.unknown_usage_requests, 1);
        assert_eq!(t.failed_requests, 1);
    }

    #[test]
    fn failed_attempt_with_usage_keeps_tokens() {
        // Ошибка в потоке после генерации: провайдер мог списать токены.
        let mut t = TokenTotals::default();
        t.add(&UsageSample {
            failed: true,
            ..sample(100, 20, 0)
        });
        assert_eq!(t.total_tokens(), 120);
        assert_eq!(t.failed_requests, 1);
    }

    #[test]
    fn first_limit_hit_is_kept_once() {
        let mut t = TokenTotals::default();
        t.add(&UsageSample {
            limit_hit_unix: Some(1_000),
            ..sample(10, 1, 0)
        });
        t.add(&UsageSample {
            limit_hit_unix: Some(2_000),
            ..sample(10, 1, 0)
        });
        assert_eq!(
            t.first_limit_hit_unix,
            Some(1_000),
            "нужен первый, не последний"
        );
    }

    #[test]
    fn cached_greater_than_prompt_does_not_underflow() {
        let mut t = TokenTotals::default();
        t.add(&UsageSample {
            prompt_tokens: Some(10),
            completion_tokens: Some(5),
            cached_tokens: Some(50),
            ..Default::default()
        });
        assert_eq!(t.uncached_tokens(), 0, "saturating, без паники");
    }

    #[test]
    fn ledger_splits_by_day_provider_and_key() {
        let mut l = UsageLedger::default();
        l.record("2026-12-07", "zro", "uid1", &sample(100, 10, 80));
        l.record("2026-12-07", "zro", "uid1", &sample(50, 5, 0));
        l.record("2026-12-07", "zro", "uid2", &sample(7, 3, 0));
        l.record("2026-12-08", "zro", "uid1", &sample(1, 1, 0));

        let day = &l.days["2026-12-07"].providers["zro"].keys["uid1"];
        assert_eq!(day.requests, 2);
        assert_eq!(day.total_tokens(), 165);
        assert_eq!(day.cached_tokens, 80);
        assert_eq!(
            l.days["2026-12-07"].providers["zro"].keys["uid2"].total_tokens(),
            10
        );
        assert_eq!(
            l.days["2026-12-08"].providers["zro"].keys["uid1"].requests,
            1
        );
    }

    #[test]
    fn prune_keeps_last_days_only() {
        let mut l = UsageLedger::default();
        for d in 1..=(KEEP_DAYS as u32 + 5) {
            l.record(&format!("2026-01-{d:02}"), "p", "k", &sample(1, 1, 0));
        }
        l.prune();
        assert_eq!(l.days.len(), KEEP_DAYS);
        assert!(!l.days.contains_key("2026-01-01"), "самый старый вычищен");
        assert!(l
            .days
            .contains_key(&format!("2026-01-{:02}", KEEP_DAYS + 5)));
    }

    #[test]
    fn save_then_load_roundtrips() {
        let dir = std::env::temp_dir().join(format!(
            "cr-usage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("tmp");
        let mut l = UsageLedger::default();
        l.record("2026-12-07", "zro", "uid1", &sample(100, 10, 80));
        save(&dir, &l).expect("save");
        let back = load(&dir);
        assert_eq!(back, l);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_counts_split_ok_and_failed_per_day() {
        let mut l = UsageLedger::default();
        l.record_client("2026-12-07", "cli_a", true);
        l.record_client("2026-12-07", "cli_a", true);
        l.record_client("2026-12-07", "cli_a", false);
        l.record_client("2026-12-07", UNKNOWN_CLIENT_UID, false);
        l.record_client("2026-12-08", "cli_a", true);

        let day = &l.days["2026-12-07"].clients["cli_a"];
        assert_eq!(day.total(), 3);
        assert_eq!(day.ok, 2);
        assert_eq!(day.failed, 1);
        assert_eq!(l.days["2026-12-07"].clients[UNKNOWN_CLIENT_UID].failed, 1);
        assert_eq!(l.days["2026-12-08"].clients["cli_a"].ok, 1, "дни раздельны");
    }

    #[test]
    fn old_usage_json_without_clients_still_loads() {
        // Файл, записанный до появления поля `clients`: десериализация не
        // должна терять историю провайдеров.
        let raw = r#"{
            "version": 1,
            "days": {
                "2026-12-07": {
                    "providers": {
                        "zro": { "keys": { "uid1": {
                            "requests": 2, "prompt_tokens": 100, "completion_tokens": 10,
                            "cached_tokens": 0, "reasoning_tokens": 0,
                            "unknown_usage_requests": 0, "failed_requests": 1
                        } } }
                    }
                }
            }
        }"#;
        let l: UsageLedger = serde_json::from_str(raw).expect("десер старого файла");
        let totals = &l.days["2026-12-07"].providers["zro"].keys["uid1"];
        assert_eq!(totals.requests, 2);
        assert!(l.days["2026-12-07"].clients.is_empty(), "клиентов не было");
    }

    #[test]
    fn prune_drops_client_history_with_the_day() {
        let mut l = UsageLedger::default();
        for d in 1..=(KEEP_DAYS as u32 + 5) {
            l.record_client(&format!("2026-01-{d:02}"), "cli_a", true);
        }
        l.prune();
        assert_eq!(l.days.len(), KEEP_DAYS);
        assert!(
            !l.days.contains_key("2026-01-01"),
            "клиентская статистика уходит вместе с днём"
        );
    }

    #[test]
    fn missing_and_corrupt_files_do_not_panic() {
        let dir = std::env::temp_dir().join(format!(
            "cr-usage-bad-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("tmp");
        assert_eq!(
            load(&dir),
            UsageLedger::default(),
            "нет файла — пустая книга"
        );
        std::fs::write(usage_path(&dir), "{not json").expect("write");
        assert_eq!(load(&dir), UsageLedger::default(), "битый — пустая книга");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
