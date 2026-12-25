//! Drain-гейт демона (обновление/остановка без обрыва начатых запросов):
//! атомарный флаг «идёт drain» + счётчик запросов в полёте. Новые запросы во
//! время drain получают 503, а не начинают работу поверх подменяемого бинаря.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Атомарное состояние drain + счётчик in-flight запросов.
///
/// Флаг и счётчик живут под одним `Mutex` для операций изменения: проверка
/// «не draining» и инкремент счётчика происходят одной критической секцией,
/// поэтому запрос не проскочит в окно между start_drain и инкрементом.
#[derive(Debug, Default)]
pub struct DrainState {
    draining: AtomicBool,
    inflight: AtomicU64,
    gate: Mutex<()>,
}

/// Держит +1 к in-flight, декрементирует при Drop (в том числе при ошибке/панике).
pub struct InflightGuard<'a> {
    state: &'a DrainState,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.state.inflight.fetch_sub(1, Ordering::AcqRel);
    }
}

impl DrainState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Начать drain: новые запросы будут получать 503.
    pub fn start_drain(&self) {
        let _g = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        self.draining.store(true, Ordering::SeqCst);
    }

    /// Отменить drain (новые запросы снова принимаются).
    pub fn cancel_drain(&self) {
        let _g = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        self.draining.store(false, Ordering::SeqCst);
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub fn inflight(&self) -> u64 {
        self.inflight.load(Ordering::Acquire)
    }

    /// Пропустить запрос: `None`, если идёт drain; иначе guard счётчика.
    pub fn try_begin(&self) -> Option<InflightGuard<'_>> {
        let _g = self.gate.lock().unwrap_or_else(|p| p.into_inner());
        if self.draining.load(Ordering::SeqCst) {
            return None;
        }
        self.inflight.fetch_add(1, Ordering::AcqRel);
        Some(InflightGuard { state: self })
    }

    /// Дождаться, пока in-flight станет 0 (или истечёт дедлайн).
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let started = Instant::now();
        while self.inflight() > 0 {
            if started.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_blocks_new_requests_and_cancel_reenables() {
        let d = DrainState::new();
        assert!(d.try_begin().is_some());
        d.start_drain();
        assert!(d.is_draining());
        assert!(d.try_begin().is_none(), "во время drain новых запросов быть не должно");
        d.cancel_drain();
        assert!(!d.is_draining());
        assert!(d.try_begin().is_some());
    }

    #[test]
    fn inflight_guard_counts_and_releases() {
        let d = DrainState::new();
        {
            let _g1 = d.try_begin().unwrap();
            assert_eq!(d.inflight(), 1);
            {
                let _g2 = d.try_begin().unwrap();
                assert_eq!(d.inflight(), 2);
            }
            assert_eq!(d.inflight(), 1);
        }
        assert_eq!(d.inflight(), 0);
    }

    #[test]
    fn wait_idle_waits_for_inflight_and_times_out_honestly() {
        let d = DrainState::new();
        let g = d.try_begin().unwrap();
        assert!(!d.wait_idle(Duration::from_millis(20)), "занятый счётчик не должен врать idle");
        drop(g);
        assert!(d.wait_idle(Duration::from_millis(50)));
    }
}
