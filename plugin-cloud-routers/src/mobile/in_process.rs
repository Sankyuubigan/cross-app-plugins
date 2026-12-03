//! In-process шлюз на мобильных ОС (G2, PRP Android-gateway).
//!
//! ## Почему встроенный, а не отдельный процесс
//!
//! На desktop шлюз — самостоятельный `.exe`: он обязан переживать закрытие
//! хоста, потому что к нему подключаются внешние IDE. На Android такого
//! требования нет: хост — единственный клиент, IDE на телефоне не работают, а
//! отдельный бинарь неоткуда взять (его нет ни в APK, ни в репозитории под
//! arm64). Поэтому сервер живёт в процессе приложения.
//!
//! ## Что здесь, а чего здесь нет
//!
//! Здесь только **жизненный цикл**: реестр живых серверов, старт, остановка и
//! выдача адреса. Вся серверная логика — в `cloud_routers_gateway::runner`
//! (тот же код, что у desktop-бинаря), поэтому маршруты, ротация ключей и
//! прокси ведут себя одинаково на обеих платформах.
//!
//! ## Почему отдельный поток со своим рантаймом
//!
//! Вызывающие места (статус, комбо, чат) — синхронные и живут в
//! `spawn_blocking`/командах без гарантии tokio-контекста. Поднять сервер в
//! чужом рантайме нельзя (его может не быть), а `current_thread`-рантайм,
//! из которого вышли из `block_on`, задачи **не исполняет** — сервер бы
//! «поднялся» и молчал. Поэтому поток-владелец держит multi-thread рантайм и
//! весь цикл жизни сервера внутри одного `block_on`: старт → ожидание
//! сигнала остановки → graceful stop. Извне приходит только сигнал.
//!
//! ## Порт эферный
//!
//! Сервер биндится на `127.0.0.1:0`, фактический порт знает только реестр.
//! Порт из конфига (`cfg.port`) на мобильных **не используется**: он существует
//! ради внешних IDE, которых здесь нет, а фиксированный порт на телефоне — это
//! лишняя точка отказа («адрес занят» после перезапуска приложения).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Mutex;

use crate::spec::RouterId;

/// Живой встроенный сервер шлюза.
struct LiveGateway {
    base_url: String,
    port: u16,
    /// Каталог данных, с которым сервер поднят. Смена каталога (смена папки,
    /// переустановка) требует перезапуска: конфиг читается при старте.
    data_dir: PathBuf,
    /// Сигнал остановки: поток-владелец погасит сервер и выйдет.
    stop_tx: Sender<()>,
    /// Поток-владелец. `join` ждёт фактического завершения — после возврата
    /// порт обязан быть свободен.
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Реестр живых серверов. Ключ — идентификатор роутера (сейчас только Gateway).
static LIVE: Mutex<Option<BTreeMap<&'static str, LiveGateway>>> = Mutex::new(None);

fn with_registry<T>(f: impl FnOnce(&mut BTreeMap<&'static str, LiveGateway>) -> T) -> T {
    let mut guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(BTreeMap::new);
    f(map)
}

/// Поднять встроенный шлюз, если он ещё не поднят, и вернуть его адрес.
///
/// Возвращает `(base_url, port)`. Повторный вызов с тем же каталогом данных —
/// no-op: сервер уже слушает, и второй экземпляр на том же конфиге раздвоил бы
/// ротацию ключей.
pub fn ensure_started(data_dir: &Path) -> Result<(String, u16), String> {
    // Быстрый путь: уже поднят и каталог тот же.
    let existing = with_registry(|map| {
        map.get(RouterId::Gateway.as_str())
            .map(|live| (live.base_url.clone(), live.port, live.data_dir.clone()))
    });
    if let Some((base_url, port, live_dir)) = existing {
        if live_dir == data_dir {
            return Ok((base_url, port));
        }
        // Каталог сменился — старый сервер читает чужой конфиг и обязан уйти.
        stop();
    }

    let (base_url, port, stop_tx, thread) = start_thread(data_dir)?;
    with_registry(|map| {
        map.insert(
            RouterId::Gateway.as_str(),
            LiveGateway {
                base_url: base_url.clone(),
                port,
                data_dir: data_dir.to_path_buf(),
                stop_tx,
                thread: Some(thread),
            },
        );
    });
    log::info!(
        "🔌 gateway: встроенный шлюз слушает {} (data_dir={})",
        base_url,
        data_dir.display()
    );
    Ok((base_url, port))
}

/// Запустить поток-владельца сервера и дождаться фактического `bind`.
///
/// Возврат происходит только после того, как сервер занял порт: иначе первый
/// же запрос чата ушёл бы в закрытый порт.
fn start_thread(
    data_dir: &Path,
) -> Result<(String, u16, Sender<()>, std::thread::JoinHandle<()>), String> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(String, u16), String>>();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let dir = data_dir.to_path_buf();

    let thread = std::thread::Builder::new()
        .name("gateway-embedded".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("Не удалось создать рантайм шлюза: {}", e)));
                    return;
                }
            };
            rt.block_on(async move {
                let handle = match cloud_routers_gateway::runner::serve_embedded(&dir).await {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let addr = (handle.base_url().to_string(), handle.port());
                if ready_tx.send(Ok(addr)).is_err() {
                    // Приёмник умер, пока мы стартовали: сервер никому не нужен.
                    handle.stop().await;
                    return;
                }
                // Ожидание сигнала не должно занимать воркер рантайма.
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = stop_rx.recv();
                })
                .await;
                handle.stop().await;
            });
        })
        .map_err(|e| format!("Не удалось запустить поток шлюза: {}", e))?;

    match ready_rx.recv() {
        Ok(Ok((base_url, port))) => Ok((base_url, port, stop_tx, thread)),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err("Поток шлюза завершился до старта сервера".to_string())
        }
    }
}

/// Погасить встроенный шлюз, если он поднят.
///
/// Идемпотентно: остановка не поднятого сервера — не ошибка (кнопка
/// «Остановить» обязана работать всегда).
pub fn stop() {
    let live = with_registry(|map| map.remove(RouterId::Gateway.as_str()));
    let Some(mut live) = live else { return };
    let _ = live.stop_tx.send(());
    if let Some(thread) = live.thread.take() {
        // Ждём фактического завершения: после возврата порт свободен.
        // Ограничение по времени — страховка от зависшего graceful shutdown,
        // а не рабочий путь: локальный сервер гасится мгновенно.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let _ = thread.join();
            let _ = done_tx.send(());
        });
        if done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_err()
        {
            log::warn!(
                "gateway: поток встроенного шлюза не завершился за 5 с (порт {})",
                live.port
            );
        }
    }
    log::info!(
        "🔌 gateway: встроенный шлюз остановлен (порт {})",
        live.port
    );
}

/// Адрес живого встроенного шлюза, если он поднят.
pub fn endpoint() -> Option<(String, u16)> {
    with_registry(|map| {
        map.get(RouterId::Gateway.as_str())
            .map(|live| (live.base_url.clone(), live.port))
    })
}

/// Поднят ли встроенный шлюз.
pub fn is_running() -> bool {
    endpoint().is_some()
}

/// Каталог данных поднятого сервера (для сверки при повторном старте).
pub fn current_data_dir() -> Option<PathBuf> {
    with_registry(|map| {
        map.get(RouterId::Gateway.as_str())
            .map(|live| live.data_dir.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cr_plugin_inproc_{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn start_stop_cycle_is_idempotent() {
        let dir = tmp("cycle");
        let (base_url, port) = ensure_started(&dir).expect("старт");
        assert!(base_url.starts_with("http://127.0.0.1:"), "{base_url}");
        assert!(port > 0);
        assert!(is_running());
        assert_eq!(endpoint().map(|(_, p)| p), Some(port));

        // Повторный старт — тот же сервер, а не второй экземпляр.
        let (again_url, again_port) = ensure_started(&dir).expect("повторный старт");
        assert_eq!(
            again_port, port,
            "повторный старт обязан переиспользовать сервер"
        );
        assert_eq!(again_url, base_url);

        stop();
        assert!(!is_running());
        // Остановка не поднятого — не ошибка.
        stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_dir_change_restarts_the_server() {
        let dir_a = tmp("dir_a");
        let dir_b = tmp("dir_b");
        ensure_started(&dir_a).expect("старт A");
        assert_eq!(current_data_dir().as_deref(), Some(dir_a.as_path()));
        ensure_started(&dir_b).expect("старт B");
        // Другой каталог данных = другой конфиг: сервер обязан быть пересоздан,
        // иначе он читал бы настройки прошлой папки.
        assert_eq!(
            current_data_dir().as_deref(),
            Some(dir_b.as_path()),
            "смена каталога данных обязана перезапустить шлюз"
        );
        assert!(is_running());
        stop();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }
}
