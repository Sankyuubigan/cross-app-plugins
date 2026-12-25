//! Хранение: путь данных `%LOCALAPPDATA%\proxy-channels`, одноразовая
//! миграция из `%LOCALAPPDATA%\DPI_GUI\proxy` с `.bak`, CSPRNG-токен.

use std::fs;
use std::path::{Path, PathBuf};

/// Имя папки данных демона/плагина (SSOT).
pub const DATA_DIR_NAME: &str = "proxy-channels";
/// Устаревшая папка ProxyHydra, откуда переносим данные.
pub const LEGACY_PROXY_SUBDIR: &str = "DPI_GUI/proxy";
/// Файлы, которые переносим (личные, не удаляем оригиналы).
pub const MIGRATED_FILES: [&str; 13] = [
    "channels.json",
    "paid_profiles.json",
    "paid_profiles.yaml",
    "paid_source.yaml",
    "proxy.yaml",
    "reserve_template.yaml",
    "wg_creds.json",
    "app_routes.json",
    "warp_profile.yaml",
    "awg_profile.yaml",
    "pawg_profile.yaml",
    "psiphon_profile.yaml",
    "reserve_profile.yaml",
];
/// Каталоги с личными конфигами (переносятся целиком, если есть).
pub const MIGRATED_DIRS: [&str; 5] = ["paid", "paid_profiles", "paid_channels", "warp", "wg"];
/// Версия схемы миграции в marker-файле. Старые marker'ы без неё дают
/// однократное дозаполнение недостающих файлов (существующие не трогаем).
const MIGRATION_SCHEMA: &str = "schema=2";

/// `%LOCALAPPDATA%\proxy-channels` (Windows) или аналог на других ОС.
pub fn default_data_dir() -> Result<PathBuf, String> {
    let base = dirs_local_app_data().ok_or_else(|| "не удалось определить LOCALAPPDATA".to_string())?;
    Ok(base.join(DATA_DIR_NAME))
}

pub fn legacy_proxy_dir() -> Option<PathBuf> {
    dirs_local_app_data().map(|b| b.join("DPI_GUI").join("proxy"))
}

fn dirs_local_app_data() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct MigrationReport {
    pub migrated: bool,
    pub copied_files: Vec<String>,
    pub copied_dirs: Vec<String>,
    pub backup_dir: Option<String>,
    pub skipped_reason: Option<String>,
}

impl MigrationReport {
    pub fn noop(reason: &str) -> Self {
        Self {
            migrated: false,
            skipped_reason: Some(reason.to_string()),
            ..Self::default()
        }
    }
}

/// Идемпотентная миграция личных данных из старой папки ProxyHydra.
///
/// Контракт:
/// - оригиналы НЕ удаляются и НЕ изменяются;
/// - существующие файлы в dest не перезаписываются;
/// - перед копированием сохраняется `.bak`-снимок исходных файлов в
///   `<dest>/migration-backup-from-dpi-gui/` (только при реальном переносе);
/// - повторный вызов видит marker `.migrated-from-dpi-gui` и ничего не делает.
pub fn migrate_from_legacy(legacy: &Path, dest: &Path) -> Result<MigrationReport, String> {
    if !legacy.is_dir() {
        return Ok(MigrationReport::noop("legacy dir не найден"));
    }
    fs::create_dir_all(dest)
        .map_err(|e| format!("создание {}: {}", dest.display(), e))?;
    let marker = dest.join(".migrated-from-dpi-gui");
    if let Ok(m) = fs::read_to_string(&marker) {
        if m.lines().any(|l| l.trim() == MIGRATION_SCHEMA) {
            return Ok(MigrationReport::noop("миграция уже выполнена"));
        }
    }

    let mut to_copy_files: Vec<String> = Vec::new();
    for name in MIGRATED_FILES {
        let src = legacy.join(name);
        if src.is_file() && !dest.join(name).exists() {
            to_copy_files.push(name.to_string());
        }
    }
    let mut to_copy_dirs: Vec<String> = Vec::new();
    for name in MIGRATED_DIRS {
        let src = legacy.join(name);
        if src.is_dir() && !dest.join(name).exists() {
            to_copy_dirs.push(name.to_string());
        }
    }
    if to_copy_files.is_empty() && to_copy_dirs.is_empty() {
        let _ = fs::write(&marker, format!("{}\nnothing to migrate\n", MIGRATION_SCHEMA));
        return Ok(MigrationReport::noop("нечего переносить"));
    }

    let backup_root = dest.join("migration-backup-from-dpi-gui");
    let mut copied_files = Vec::new();
    let mut copied_dirs = Vec::new();

    for name in &to_copy_files {
        let src = legacy.join(name);
        copy_backup_and_place(&src, &dest.join(name), &backup_root.join(name))?;
        copied_files.push(name.clone());
    }
    for name in &to_copy_dirs {
        let src = legacy.join(name);
        let dst = dest.join(name);
        copy_tree_backup(&src, &dst, &backup_root.join(name))?;
        copied_dirs.push(name.clone());
    }

    // Marker пишем последним: обрыв миграции повторится с дозаполнением.
    let stamp = format!(
        "{}\ncopied_files={}\ncopied_dirs={}\n",
        MIGRATION_SCHEMA,
        copied_files.len(),
        copied_dirs.len()
    );
    fs::write(&marker, stamp).map_err(|e| format!("marker {}: {}", marker.display(), e))?;

    Ok(MigrationReport {
        migrated: true,
        copied_files,
        copied_dirs,
        backup_dir: Some(backup_root.to_string_lossy().to_string()),
        skipped_reason: None,
    })
}

fn copy_backup_and_place(src: &Path, dst: &Path, backup: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    if let Some(parent) = backup.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    fs::copy(src, backup).map_err(|e| format!("backup {}: {}", src.display(), e))?;
    fs::copy(src, dst).map_err(|e| format!("copy {} -> {}: {}", src.display(), dst.display(), e))?;
    Ok(())
}

fn copy_tree_backup(src: &Path, dst: &Path, backup: &Path) -> Result<(), String> {
    fs::create_dir_all(backup).map_err(|e| format!("mkdir {}: {}", backup.display(), e))?;
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {}", dst.display(), e))?;
    let entries = fs::read_dir(src).map_err(|e| format!("read_dir {}: {}", src.display(), e))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read_dir entry: {}", e))?;
        let from = entry.path();
        let name = entry.file_name();
        let to = dst.join(&name);
        let bak = backup.join(&name);
        if from.is_dir() {
            copy_tree_backup(&from, &to, &bak)?;
        } else if !to.exists() {
            copy_backup_and_place(&from, &to, &bak)?;
        }
    }
    Ok(())
}

/// 32 байта CSPRNG → 64 hex-символа (Bearer-токен демона/сессии).
pub fn generate_token() -> Result<String, String> {
    let mut buf = [0u8; 32];
    getrandom::getrandom(&mut buf).map_err(|e| format!("CSPRNG: {}", e))?;
    Ok(buf.iter().map(|b| format!("{:02x}", b)).collect())
}

/// Bearer-токен из файла `control.token`; создаёт новый при отсутствии
/// (права 0600 на Unix, скрытый файл на Windows не обязателен).
pub fn load_or_create_token(dest: &Path) -> Result<String, String> {
    fs::create_dir_all(dest).map_err(|e| format!("создание {}: {}", dest.display(), e))?;
    let path = dest.join("control.token");
    if let Ok(text) = fs::read_to_string(&path) {
        let t = text.trim();
        if t.len() >= 32 && t.chars().all(|c| c.is_ascii_hexdigit()) {
            #[cfg(windows)]
            enforce_token_acl(&path)?;
            return Ok(t.to_string());
        }
    }
    let token = generate_token()?;
    fs::write(&path, &token).map_err(|e| format!("запись {}: {}", path.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    enforce_token_acl(&path)?;
    Ok(token)
}

/// Ограничивает ACL `control.token` только текущим пользователем (Windows:
/// наследование снимается, остаётся один явный ACE). Ошибка честная.
#[cfg(windows)]
pub fn enforce_token_acl(path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let owner = current_user_sid().unwrap_or_else(|_| {
        std::env::var("USERNAME").unwrap_or_default()
    });
    if owner.trim().is_empty() {
        return Err("ACL control.token: не удалось определить пользователя".into());
    }
    let grant = if owner.starts_with("S-1-") {
        format!("*{}:F", owner)
    } else {
        format!("{}:F", owner)
    };
    let out = Command::new("icacls")
        .arg(path)
        .args(["/inheritance:r", "/grant:r", &grant])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("icacls не запущен: {}", e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("icacls control.token: {}", stderr.trim()));
    }
    Ok(())
}

#[cfg(windows)]
fn current_user_sid() -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let out = Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("whoami: {}", e))?;
    if !out.status.success() {
        return Err("whoami /user failed".into());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let sid = text
        .split(',')
        .nth(1)
        .map(|s| s.trim().trim_matches('"'))
        .filter(|s| s.starts_with("S-1-"))
        .ok_or_else(|| "whoami /user: SID не найден".to_string())?;
    Ok(sid.to_string())
}

/// Постоянное сравнение токенов без раннего выхода.
pub fn tokens_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_tmp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "hydra-core-test-{}-{}-{}",
            tag,
            std::process::id(),
            generate_token().unwrap()
        ))
    }

    #[test]
    fn migration_copies_keeps_originals_and_is_idempotent() {
        let root = unique_tmp("mig");
        let legacy = root.join("DPI_GUI/proxy");
        let dest = root.join("proxy-channels");
        fs::create_dir_all(legacy.join("paid")).unwrap();
        fs::write(legacy.join("channels.json"), "{\"version\":2}").unwrap();
        fs::write(legacy.join("paid/profile.yaml"), "secret").unwrap();

        let r1 = migrate_from_legacy(&legacy, &dest).unwrap();
        assert!(r1.migrated);
        assert_eq!(r1.copied_files, vec!["channels.json"]);
        assert_eq!(r1.copied_dirs, vec!["paid"]);
        assert!(legacy.join("channels.json").exists(), "оригинал не удаляется");
        assert_eq!(fs::read_to_string(dest.join("channels.json")).unwrap(), "{\"version\":2}");
        assert!(dest.join("paid/profile.yaml").exists());
        assert!(dest.join("migration-backup-from-dpi-gui/channels.json").exists());

        let r2 = migrate_from_legacy(&legacy, &dest).unwrap();
        assert!(!r2.migrated);
        assert_eq!(r2.skipped_reason.as_deref(), Some("миграция уже выполнена"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn migration_does_not_overwrite_existing_dest() {
        let root = unique_tmp("mig2");
        let legacy = root.join("legacy");
        let dest = root.join("dest");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(legacy.join("channels.json"), "old").unwrap();
        fs::write(dest.join("channels.json"), "new").unwrap();
        let r = migrate_from_legacy(&legacy, &dest).unwrap();
        assert!(!r.migrated);
        assert_eq!(fs::read_to_string(dest.join("channels.json")).unwrap(), "new");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn token_is_persistent_and_hex() {
        let root = unique_tmp("tok");
        let t1 = load_or_create_token(&root).unwrap();
        let t2 = load_or_create_token(&root).unwrap();
        assert_eq!(t1, t2);
        assert_eq!(t1.len(), 64);
        assert!(t1.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(tokens_equal(&t1, &t2));
        assert!(!tokens_equal(&t1, "x"));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn token_acl_removes_broad_inherited_access() {
        let root = unique_tmp("acl");
        let token = load_or_create_token(&root).unwrap();
        let path = root.join("control.token");
        let out = std::process::Command::new("icacls")
            .arg(&path)
            .output()
            .expect("icacls");
        assert!(out.status.success());
        let acl = String::from_utf8_lossy(&out.stdout);
        assert!(!acl.contains("Everyone"), "Everyone остался в ACL: {}", acl);
        assert!(!acl.contains("Все"), "Все остались в ACL: {}", acl);
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), token);
        let _ = fs::remove_dir_all(&root);
    }
}
