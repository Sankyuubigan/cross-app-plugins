//! Хранилище учёта токенов: [`UsageLedger`] в памяти + редкий атомарный флаш.
//!
//! ## Почему не пишем файл на каждый запрос
//!
//! Запросы идут пачками (агент делает десятки вызовов подряд), а файл —
//! несколько килобайт с `fsync`. Писать его на каждый ответ значило бы
//! превратить учёт в узкое место. Поэтому счётчики живут в памяти, а на диск
//! уезжают не чаще раза в [`FLUSH_EVERY`] и при штатном завершении процесса.
//! Компромисс честный: при аварийном убийстве процесса теряются счётчики
//! последних секунд — для дневной квоты это шум.
//!
//! ## День — UTC
//!
//! Квоты провайдеров сбрасываются по UTC; локальное время дало бы «два дня»
//! в одном календарном дне при смене часового пояса. Ключ дня — `ГГГГ-ММ-ДД`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cloud_routers_core::usage::{self, UsageLedger, UsageSample};

/// Как часто максимум сбрасывать счётчики на диск.
pub const FLUSH_EVERY: Duration = Duration::from_secs(10);

/// Потокобезопасное хранилище учёта.
pub struct UsageStore {
    data_dir: PathBuf,
    ledger: Mutex<UsageLedger>,
    /// Момент последнего флаша (throttle). Отдельный mutex, чтобы не держать
    /// книгу учёта во время записи файла.
    last_flush: Mutex<Instant>,
}

impl UsageStore {
    /// Загрузить книгу из каталога данных (битый/отсутствующий файл — пустая).
    pub fn load(data_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            data_dir: data_dir.to_path_buf(),
            ledger: Mutex::new(usage::load(data_dir)),
            last_flush: Mutex::new(Instant::now()),
        })
    }

    /// Учесть попытку за текущие UTC-сутки.
    pub fn record(&self, provider: &str, key_uid: &str, sample: &UsageSample) {
        self.record_at(&today_utc(), provider, key_uid, sample);
    }

    /// Учесть попытку за явный день (`ГГГГ-ММ-ДД`) — вход для тестов и
    /// инструментов, которым нужна детерминированная дата.
    pub fn record_at(&self, day: &str, provider: &str, key_uid: &str, sample: &UsageSample) {
        {
            let mut ledger = self.ledger.lock().unwrap_or_else(|p| p.into_inner());
            ledger.record(day, provider, key_uid, sample);
        }
        self.maybe_flush();
    }

    /// Учесть входящий запрос источника за текущие UTC-сутки (тот же RAM +
    /// throttle-flush + Drop, что и у [`record`](Self::record)).
    pub fn record_client(&self, client_uid: &str, ok: bool) {
        self.record_client_at(&today_utc(), client_uid, ok);
    }

    /// То же за явный день — вход для тестов.
    pub fn record_client_at(&self, day: &str, client_uid: &str, ok: bool) {
        {
            let mut ledger = self.ledger.lock().unwrap_or_else(|p| p.into_inner());
            ledger.record_client(day, client_uid, ok);
        }
        self.maybe_flush();
    }

    /// Снимок книги (для admin API); клонирование под коротким lock.
    pub fn snapshot(&self) -> UsageLedger {
        self.ledger
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Принудительный флаш (игнорирует throttle). Ошибка не роняет процесс.
    pub fn flush(&self) -> Result<(), String> {
        self.flush_inner()
    }

    fn maybe_flush(&self) {
        let due = {
            let mut last = self.last_flush.lock().unwrap_or_else(|p| p.into_inner());
            if last.elapsed() < FLUSH_EVERY {
                false
            } else {
                *last = Instant::now();
                true
            }
        };
        if due {
            if let Err(e) = self.flush_inner() {
                log::warn!("cloud-routers: учёт токенов не сохранён: {e}");
            }
        }
    }

    fn flush_inner(&self) -> Result<(), String> {
        let snapshot = {
            let mut ledger = self.ledger.lock().unwrap_or_else(|p| p.into_inner());
            ledger.prune();
            ledger.clone()
        };
        usage::save(&self.data_dir, &snapshot)
    }
}

impl Drop for UsageStore {
    fn drop(&mut self) {
        // Штатное завершение (в т.ч. выключение через API): терять последние
        // секунды счёта незачем.
        if let Err(e) = self.flush_inner() {
            log::warn!("cloud-routers: финальный флаш учёта токенов не удался: {e}");
        }
    }
}

/// Текущие UTC-сутки в формате `ГГГГ-ММ-ДД` (ключ дня в книге учёта).
pub fn today_utc() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cr-usage-store-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("tmp");
        dir
    }

    fn sample(prompt: u64, completion: u64, cached: u64) -> UsageSample {
        UsageSample {
            prompt_tokens: Some(prompt),
            completion_tokens: Some(completion),
            cached_tokens: Some(cached),
            ..Default::default()
        }
    }

    #[test]
    fn records_and_snapshots_per_key() {
        let dir = tmp_dir("snap");
        let store = UsageStore::load(&dir);
        store.record_at("2026-12-07", "zro", "uid1", &sample(100, 10, 80));
        store.record_at("2026-12-07", "zro", "uid2", &sample(7, 3, 0));
        let snap = store.snapshot();
        assert_eq!(
            snap.days["2026-12-07"].providers["zro"].keys["uid1"].total_tokens(),
            110
        );
        assert_eq!(
            snap.days["2026-12-07"].providers["zro"].keys["uid2"].requests,
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_persists_and_reloads() {
        let dir = tmp_dir("flush");
        let store = UsageStore::load(&dir);
        store.record_at("2026-12-07", "zro", "uid1", &sample(100, 10, 80));
        store.flush().expect("flush");
        let back = usage::load(&dir);
        let totals = &back.days["2026-12-07"].providers["zro"].keys["uid1"];
        assert_eq!(totals.total_tokens(), 110);
        assert_eq!(totals.uncached_tokens(), 30);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_flushes_pending_counts() {
        let dir = tmp_dir("drop");
        {
            let store = UsageStore::load(&dir);
            store.record_at("2026-12-07", "p", "k", &sample(5, 5, 0));
            // Без явного flush: Drop обязан сохранить.
        }
        let back = usage::load(&dir);
        assert_eq!(back.days["2026-12-07"].providers["p"].keys["k"].requests, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn today_is_utc_date_shape() {
        let day = today_utc();
        assert_eq!(day.len(), 10, "ГГГГ-ММ-ДД");
        assert_eq!(&day[4..5], "-");
        assert_eq!(&day[7..8], "-");
    }
}
