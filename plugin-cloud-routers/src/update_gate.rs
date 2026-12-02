//! Гейт обновления шлюза для ХОСТА.
//!
//! ## Зачем
//!
//! Обновление бинаря шлюза требует остановки процесса. Живые ответы обновление
//! не обрывает: шлюз закрывает приём (`503 gateway_updating` + `Retry-After`) и
//! дорабатывает начатые (см. `gateway_process::drain_gateway`). Но у хоста есть
//! собственный клиент шлюза: если он пошлёт запрос EXACTLY в окно между drain и
//! стартом новой версии, то получит `503` и уронит турн. Внешние IDE переживут
//! отказ повтором по `Retry-After`, а турн пользователя — нет: его запрос
//! придётся собирать заново.
//!
//! Гейт держит облачные вызовы хоста до конца обновления: перед drain
//! [`set_updating(true)`], после успешного старта новой версии — `false`.
//! Тогда хост не видит окна недоступности вообще, а не «видит, но редко».
//!
//! ## Чего гейт НЕ делает
//!
//! Он не ставит в очередь уже отправленные запросы (их дорабатывает drain) и
//! не защищает от гонки «запрос прошёл проверку за наносекунды до `true`».
//! Это окно структурно мало и покрыто контрактом шлюза: такой запрос получит
//! `503` с `Retry-After`, а не обрыв соединения.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Признак «шлюз обновляется». `Mutex` + `Condvar` — чтобы ждущие потоки
/// просыпались сразу после старта новой версии, а не опросом.
static UPDATING: Mutex<bool> = Mutex::new(false);
static READY: Condvar = Condvar::new();

/// Шаг опроса `cancel` внутри ожидания.
///
/// Condvar сам по себе не умеет реагировать на внешний флаг отмены: поток
/// проспал бы до `notify_all` или до потолка. Поэтому ждём не «до конца», а
/// срезами по 250 мс и между ними проверяем `cancel` — кнопка «Стоп» в чате
/// обязана работать и во время обновления шлюза.
const CANCEL_POLL: Duration = Duration::from_millis(250);

/// Сколько хост максимум ждёт окончания обновления.
///
/// Потолок нужен, чтобы зависшее обновление не превратило облачные запросы в
/// вечное ожидание: по истечении хост идёт в шлюз как есть (получит `503`,
/// если обновление всё ещё идёт). 12 минут = потолок drain (10 мин) + подмена
/// бинаря и старт с запасом.
pub const MAX_WAIT: Duration = Duration::from_secs(720);

/// Включить/выключить гейт. Выключение будит всех ждущих.
pub fn set_updating(value: bool) {
    let mut guard = UPDATING.lock().unwrap_or_else(|p| p.into_inner());
    if *guard == value {
        return;
    }
    *guard = value;
    if value {
        log::info!("🔄 шлюз: обновление начато — облачные запросы хоста ждут");
    } else {
        log::info!("🔄 шлюз: обновление завершено — облачные запросы хоста продолжаются");
        READY.notify_all();
    }
}

/// Идёт ли обновление прямо сейчас.
pub fn is_updating() -> bool {
    *UPDATING.lock().unwrap_or_else(|p| p.into_inner())
}

/// Чем закончилось ожидание обновления.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitOutcome {
    /// Обновление завершилось — можно идти в шлюз.
    Ready,
    /// Истёк потолок ожидания: обновление не завершилось, шлюз может ответить 503.
    TimedOut,
    /// Пользователь нажал «Стоп» — ожидание прервано, запрос отправлять не нужно.
    Cancelled,
}

/// Дождаться окончания обновления (или потолка [`MAX_WAIT`]).
///
/// Возвращает `true`, если обновление завершилось, `false` — если истёк потолок
/// (тогда вызывающий идёт в шлюз как есть). Блокирующая: из async-кода звать
/// через `spawn_blocking`, иначе занятый поток воркера ждёт впустую.
pub fn wait_until_ready() -> bool {
    matches!(
        wait_until_ready_cancellable(MAX_WAIT, None),
        WaitOutcome::Ready
    )
}

/// То же с явным потолком — для тестов (не спать 12 минут).
pub fn wait_until_ready_timeout(timeout: Duration) -> bool {
    matches!(
        wait_until_ready_cancellable(timeout, None),
        WaitOutcome::Ready
    )
}

/// Ожидание с отменой: каждые [`CANCEL_POLL`] проверяется `cancel`.
///
/// Вызывающий (хост) передаёт `cancel_flag` облачного запроса, чтобы кнопка
/// «Стоп» работала, даже если обновление шлюза зависло: без этого поток спал
/// бы на `Condvar` до 720 с и чат «не отменялся».
pub fn wait_until_ready_cancellable(
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> WaitOutcome {
    let started = Instant::now();
    let mut guard = UPDATING.lock().unwrap_or_else(|p| p.into_inner());
    loop {
        if !*guard {
            return WaitOutcome::Ready;
        }
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            log::info!("🔄 шлюз: ожидание обновления прервано пользователем");
            return WaitOutcome::Cancelled;
        }
        let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
            log::warn!(
                "⚠️ шлюз: обновление не завершилось за {} сек — запросы продолжаются без ожидания",
                timeout.as_secs()
            );
            return WaitOutcome::TimedOut;
        };
        let slice = remaining.min(CANCEL_POLL);
        let (next, _) = READY
            .wait_timeout(guard, slice)
            .unwrap_or_else(|p| p.into_inner());
        guard = next;
    }
}

/// RAII-гейт: включает ожидание на создании и снимает на `Drop`.
///
/// Гарантия снятия важнее удобства: если установка паникует или возвращает
/// ошибку на ЛЮБОМ шаге (`?`), гейт всё равно снимется — иначе хост навсегда
/// перестал бы отправлять облачные запросы.
pub struct UpdatingGuard(());

impl UpdatingGuard {
    pub fn new() -> Self {
        set_updating(true);
        UpdatingGuard(())
    }
}

impl Drop for UpdatingGuard {
    fn drop(&mut self) {
        set_updating(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Тесты делят глобальный гейт: параллельный прогон одной тесты снимал бы
    /// `UPDATING` посреди ожидания другой. Сериализуем их явно.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Гейт будит ждущего сразу после снятия, а не по таймауту.
    #[test]
    fn wait_returns_as_soon_as_update_finishes() {
        let _serial = lock_tests();
        let guard = UpdatingGuard::new();
        assert!(is_updating());
        let started = Instant::now();
        let waiter = std::thread::spawn(|| wait_until_ready_timeout(Duration::from_secs(10)));
        // Дать ждущему встать в condvar.
        std::thread::sleep(Duration::from_millis(50));
        drop(guard);
        assert!(waiter.join().expect("waiter"));
        assert!(!is_updating());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "пробуждение обязано быть по notify, а не по таймауту: {:?}",
            started.elapsed()
        );
    }

    /// Потолок ожидания — реальный: зависшее обновление не блокирует навсегда.
    #[test]
    fn wait_gives_up_at_timeout_when_update_hangs() {
        let _serial = lock_tests();
        let _guard = UpdatingGuard::new();
        let started = Instant::now();
        assert!(!wait_until_ready_timeout(Duration::from_millis(100)));
        assert!(started.elapsed() >= Duration::from_millis(100));
    }

    /// Выключение идемпотентно: повторный `false` не ошибка и не будит зря.
    #[test]
    fn set_updating_is_idempotent() {
        let _serial = lock_tests();
        set_updating(true);
        set_updating(true);
        assert!(is_updating());
        set_updating(false);
        set_updating(false);
        assert!(!is_updating());
        assert!(wait_until_ready_timeout(Duration::from_millis(50)));
    }

    /// «Стоп» в чате работает и во время зависшего обновления: ожидание
    /// замечает флаг за ≤250 мс, а не висит до 720 с.
    #[test]
    fn wait_is_cancelled_by_user_flag_within_poll_interval() {
        let _serial = lock_tests();
        let _guard = UpdatingGuard::new();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let for_waiter = cancel.clone();
        let started = Instant::now();
        let waiter = std::thread::spawn(move || {
            wait_until_ready_cancellable(Duration::from_secs(60), Some(&for_waiter))
        });
        std::thread::sleep(Duration::from_millis(50));
        // Флаг взводится ПОСЛЕ того, как ждущий встал в ожидание.
        cancel.store(true, Ordering::SeqCst);
        assert_eq!(
            waiter.join().expect("waiter"),
            WaitOutcome::Cancelled,
            "флаг отмены обязан прервать ожидание"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "отмена обязана сработать за шаг опроса, а не по потолку: {:?}",
            started.elapsed()
        );
    }
}
