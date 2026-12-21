//! Общая обвязка установки шлюза: блокировка, прогресс, результат.
//!
//! Node-путь (portable node.exe + npm tgz + staging) выпилен вместе с 9Router
//! 21.12.2026. Сама установка нативного шлюза живёт в
//! [`crate::router::gateway_installer`]; здесь осталось то, что нужно и ей, и
//! командам плагина: мьютекс установки, тип прогресс-колбэка, папка сбора и
//! [`InstalledInfo`].

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use tauri::AppHandle;

use crate::commands::RouterId;

/// Прогресс-колбэк: (stage, скачано_байт, всего_байт, текст).
pub type ProgressFn = Box<dyn Fn(&str, u64, u64, &str) + Send>;

// ─────────────────────────── Блокировка установки ───────────────────────────
//
// Установка шлюза занимает секунды-минуты (скачивание бинаря). В это время хост
// может вызвать `ensure_started` / `get_combos`, которые поднимают сервер на
// полураспакованном бинаре. Решение: один мьютекс на роутер. `install_or_update`
// держит его весь свой прогон, а любой запуск сервера сначала берёт тот же
// мьютекс → сервер НЕ может стартовать поверх незавершённой установки.

static INSTALL_LOCKS: OnceLock<Vec<Mutex<()>>> = OnceLock::new();

fn install_locks() -> &'static Vec<Mutex<()>> {
    // Размер берётся из таблицы роутеров, а не из литерала: добавление второго
    // роутера не должно давать «index out of bounds» в рантайме.
    INSTALL_LOCKS.get_or_init(|| {
        (0..crate::spec::RouterId::ALL.len())
            .map(|_| Mutex::new(()))
            .collect()
    })
}

/// Мьютекс установки роутера. Держать на всё время установки и на всё время
/// запуска сервера (обе операции — внутри `spawn_blocking`, без `.await`).
pub fn install_guard(router_id: RouterId) -> MutexGuard<'static, ()> {
    let lock = &install_locks()[router_id.index()];
    match lock.lock() {
        Ok(g) => g,
        // Отравленный мьютекс = паника в другом потоке; восстановление
        // безопасно: внутри критической секции нет инвариантов, только «жди».
        Err(poisoned) => poisoned.into_inner(),
    }
}

// ───────────────────────── Папка сбора дочерних процессов ─────────────────────
//
// Своя папка вместо разделяемой системной %TEMP%: там уже воспроизводился
// отказ удаления у чужого инструмента на этой же связке
// (esbuild.exe: `remove ...\esbuild-<hash>: Access is denied`).
//
// Папка НЕ лежит внутри `dist`: при обновлении `dist` подменяется целиком, и
// временные файлы не должны ни переезжать вместе с ним, ни выглядеть как
// часть установленного пакета.
pub fn scratch_dir(router_dir: &Path) -> PathBuf {
    router_dir.join(".scratch")
}

/// Итог установки/обновления.
#[derive(Debug, Clone)]
pub struct InstalledInfo {
    pub version: String,
    pub path: String,
}

impl InstalledInfo {
    /// Папка роутера указывается явно, а не вычисляется внутри.
    ///
    /// Раньше здесь стоял литерал `RouterId::NineRouter`, и `path` для ЛЮБОГО
    /// роутера, включая шлюз, отдавал папку 9router. Это ложь в UI (core rules
    /// §2.2): пользователь нажимал «Изменить путь» и получал чужую папку.
    pub fn of(version: String, dir: &std::path::Path) -> Self {
        Self {
            version,
            path: dir.to_string_lossy().to_string(),
        }
    }
}

/// Вся установка/обновление роутера (блокирующая; вызывать из spawn_blocking).
///
/// Единственный роутер — нативный шлюз, поэтому общая точка входа сразу уходит
/// в [`crate::router::gateway_installer`].
pub fn install_or_update(
    app: &AppHandle,
    router_id: RouterId,
    force: bool,
    progress: ProgressFn,
) -> Result<InstalledInfo, String> {
    crate::router::gateway_installer::install(app, router_id, force, progress)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_locks_count_matches_router_table() {
        assert_eq!(install_locks().len(), crate::spec::RouterId::ALL.len());
    }

    #[test]
    fn install_guard_blocks_start_until_install_finished() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (tx, rx) = mpsc::channel();
        let guard = install_guard(RouterId::Gateway);
        let handle = std::thread::spawn(move || {
            let _g = install_guard(RouterId::Gateway);
            tx.send(()).expect("send");
        });
        // Пока мьютекс держим — второй поток обязан ждать.
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
        drop(guard);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("второй поток получил мьютекс после освобождения");
        handle.join().expect("join");
    }

    #[test]
    fn scratch_dir_is_created_and_usable() {
        let root = crate::router::test_scratch::scratch_dir("cr_inst_scratch");
        let dir = scratch_dir(&root);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let probe = dir.join("probe.tmp");
        std::fs::write(&probe, b"probe").expect("write");
        std::fs::remove_file(&probe).expect("remove");
    }
}
