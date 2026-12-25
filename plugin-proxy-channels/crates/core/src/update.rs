//! Безопасная подмена файла с `.bak` и откат (обновление/состояние демона).
//!
//! Инварианты:
//! - новый контент сначала пишется в `.part` и `sync_all` — обрыв не оставляет
//!   полуфайл;
//! - прежний рабочий файл сохраняется в `<файл>.bak` ДО подмены (атомарно);
//! - подмена идёт через `.old` с восстановлением при ошибке;
//! - если валидация нового контента не прошла, старый файл возвращается из
//!   `.bak`, а ошибка честная; при отсутствии прежнего файла новый удаляется.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const BUSY_WAIT: Duration = Duration::from_secs(2);
const BUSY_STEP: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOutcome {
    /// Был ли прежний файл (и создан ли `.bak`).
    pub had_target: bool,
    pub backup: Option<PathBuf>,
}

pub fn bak_path(target: &Path) -> PathBuf {
    let mut s = target.as_os_str().to_os_string();
    s.push(".bak");
    PathBuf::from(s)
}

fn sibling(target: &Path, suffix: &str) -> PathBuf {
    let mut s = target.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn busy(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(5) | Some(32))
}

fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let started = Instant::now();
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if busy(&e) && started.elapsed() < BUSY_WAIT => {
                std::thread::sleep(BUSY_STEP);
            }
            Err(e) => return Err(e),
        }
    }
}

fn write_staged(target: &Path, bytes: &[u8], tag: &str) -> Result<PathBuf, String> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("не создать {}: {}", parent.display(), e))?;
        }
    }
    let staged = sibling(target, tag);
    let mut f = File::create(&staged)
        .map_err(|e| format!("не создать {}: {}", staged.display(), e))?;
    f.write_all(bytes)
        .map_err(|e| format!("не записать {}: {}", staged.display(), e))?;
    f.sync_all()
        .map_err(|e| format!("sync {}: {}", staged.display(), e))?;
    Ok(staged)
}

fn write_bak(target: &Path) -> Result<PathBuf, String> {
    let bytes = fs::read(target).map_err(|e| format!("чтение {}: {}", target.display(), e))?;
    let staged = write_staged(target, &bytes, ".bak.part")?;
    let bak = bak_path(target);
    if let Err(e) = rename_retry(&staged, &bak) {
        let _ = fs::remove_file(&staged);
        return Err(format!("не записать {}: {}", bak.display(), e));
    }
    Ok(bak)
}

/// Установить новый контент файла с `.bak`-резервной копией прежнего.
/// `validate` вызывается на уже подменённом файле; при ошибке откатываем.
pub fn install_with_bak(
    target: &Path,
    new_bytes: &[u8],
    validate: Option<&dyn Fn(&Path) -> Result<(), String>>,
) -> Result<UpdateOutcome, String> {
    let staged = write_staged(target, new_bytes, ".part")?;
    let had_target = target.is_file();
    let old = sibling(target, ".old");

    let backup = if had_target {
        match write_bak(target) {
            Ok(b) => Some(b),
            Err(e) => {
                let _ = fs::remove_file(&staged);
                return Err(format!(
                    "не удалось сохранить .bak ({}), файл не тронут: {}",
                    target.display(),
                    e
                ));
            }
        }
    } else {
        None
    };

    if had_target {
        let _ = fs::remove_file(&old);
        if let Err(e) = rename_retry(target, &old) {
            let _ = fs::remove_file(&staged);
            return Err(format!(
                "не удалось освободить {} ({}); прежний файл не тронут",
                target.display(),
                e
            ));
        }
    }
    if let Err(e) = rename_retry(&staged, target) {
        let _ = fs::remove_file(&staged);
        if had_target && old.exists() {
            let _ = rename_retry(&old, target);
        }
        return Err(format!("не удалось подставить {}: {}", target.display(), e));
    }

    if let Some(check) = validate {
        if let Err(err) = check(target) {
            let restored = if had_target {
                restore_from_backup(target, &old)
            } else {
                let _ = fs::remove_file(target);
                Ok(())
            };
            return Err(match restored {
                Ok(()) => format!("{}; прежний файл восстановлен", err),
                Err(re) => format!("{}; откат не удался: {}", err, re),
            });
        }
    }
    if had_target {
        let _ = fs::remove_file(&old);
    }
    Ok(UpdateOutcome {
        had_target,
        backup,
    })
}

fn restore_from_backup(target: &Path, old: &Path) -> Result<(), String> {
    let bak = bak_path(target);
    let source = if bak.is_file() {
        bak
    } else if old.is_file() {
        old.to_path_buf()
    } else {
        return Err("нет .bak/.old для отката".into());
    };
    let bytes = fs::read(&source).map_err(|e| format!("чтение {}: {}", source.display(), e))?;
    let staged = write_staged(target, &bytes, ".rollback.part")?;
    if target.exists() {
        let _ = fs::remove_file(target);
    }
    rename_retry(&staged, target).map_err(|e| format!("откат {}: {}", target.display(), e))
}

/// Откатить файл из `<файл>.bak` (последняя рабочая копия). `.bak` остаётся.
pub fn rollback_from_bak(target: &Path) -> Result<(), String> {
    let bak = bak_path(target);
    if !bak.is_file() {
        return Err(format!("нет резервной копии {} — откатывать нечего", bak.display()));
    }
    let bytes = fs::read(&bak).map_err(|e| format!("чтение {}: {}", bak.display(), e))?;
    let staged = write_staged(target, &bytes, ".rollback.part")?;
    let old = sibling(target, ".old");
    let had_target = target.is_file();
    if had_target {
        let _ = fs::remove_file(&old);
        if let Err(e) = rename_retry(target, &old) {
            let _ = fs::remove_file(&staged);
            return Err(format!("не удалось освободить {}: {}", target.display(), e));
        }
    }
    if let Err(e) = rename_retry(&staged, target) {
        let _ = fs::remove_file(&staged);
        if had_target && old.exists() {
            let _ = rename_retry(&old, target);
        }
        return Err(format!("откат {} не удался: {}", target.display(), e));
    }
    if had_target {
        let _ = fs::remove_file(&old);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "proxy-channels-update-{}-{}-{}",
            tag,
            std::process::id(),
            crate::state::generate_token().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn install_keeps_previous_as_bak_and_replaces_atomically() {
        let dir = temp_dir("install");
        let target = dir.join("state.json");
        fs::write(&target, b"old").unwrap();
        let out = install_with_bak(&target, b"new", None).unwrap();
        assert!(out.had_target);
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read(bak_path(&target)).unwrap(), b"old");
        assert!(!dir.join("state.json.part").exists());
        assert!(!dir.join("state.json.old").exists());

        let out2 = install_with_bak(&target, b"newer", None).unwrap();
        assert!(out2.had_target);
        assert_eq!(fs::read(&target).unwrap(), b"newer");
        assert_eq!(fs::read(bak_path(&target)).unwrap(), b"new");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validation_failure_restores_previous_file() {
        let dir = temp_dir("validate");
        let target = dir.join("state.json");
        fs::write(&target, b"good").unwrap();
        let err = install_with_bak(&target, b"bad", Some(&|p| {
            let s = fs::read_to_string(p).map_err(|e| e.to_string())?;
            if s == "bad" {
                Err("контент отклонён".into())
            } else {
                Ok(())
            }
        }))
        .unwrap_err();
        assert!(err.contains("контент отклонён"), "{}", err);
        assert_eq!(fs::read(&target).unwrap(), b"good", "прежний файл обязан вернуться");
        assert_eq!(fs::read(bak_path(&target)).unwrap(), b"good");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_without_target_has_no_backup() {
        let dir = temp_dir("fresh");
        let target = dir.join("state.json");
        let out = install_with_bak(&target, b"first", None).unwrap();
        assert!(!out.had_target);
        assert!(out.backup.is_none());
        assert_eq!(fs::read(&target).unwrap(), b"first");
        assert!(!bak_path(&target).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_restores_bak_and_errors_honestly_when_missing() {
        let dir = temp_dir("rollback");
        let target = dir.join("state.json");
        fs::write(&target, b"v1").unwrap();
        install_with_bak(&target, b"v2", None).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v2");
        rollback_from_bak(&target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v1");
        assert!(bak_path(&target).is_file(), ".bak не удаляется при откате");
        // Повторный откат из того же .bak безопасен.
        rollback_from_bak(&target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v1");

        let missing = dir.join("missing.json");
        let err = rollback_from_bak(&missing).unwrap_err();
        assert!(err.contains("нет резервной копии"), "{}", err);
        let _ = fs::remove_dir_all(&dir);
    }
}
