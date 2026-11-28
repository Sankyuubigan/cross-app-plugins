//! DesktopPathLayout (PRP §A2.1): десктопный адаптер PathLayout.
//! Win Portable = всё рядом с exe (текущее поведение хоста — не ломать);
//! Win Standard = %APPDATA%; Linux = XDG. Правило PRP 3: cfg живёт в адаптере.

use crate::path::{ArtifactKind, LayoutMode, PathLayout};
use log::info;
use std::io;
use std::path::PathBuf;

/// Десктопная раскладка. Конструкторы не читают env (тестируемость):
/// env-чтение — в тонких хелперах `portable_from_current_exe()` /
/// `standard_from_env()`, вызываемых хостом один раз при старте.
#[derive(Debug, Clone)]
pub struct DesktopPathLayout {
    exe_dir: PathBuf,
    data_root: PathBuf,
    cache_root: PathBuf,
    mode: LayoutMode,
}

impl DesktopPathLayout {
    /// Портативная: корни = каталог exe (текущее поведение, AGENTS.md cwd-правило).
    pub fn portable(exe_dir: PathBuf) -> Self {
        let layout = Self {
            mode: LayoutMode::Portable,
            data_root: exe_dir.clone(),
            cache_root: exe_dir.clone(),
            exe_dir,
        };
        layout.log_startup();
        layout
    }

    /// Стандартная: корни заданы хостом (%APPDATA% / XDG).
    pub fn standard(exe_dir: PathBuf, data_root: PathBuf, cache_root: PathBuf) -> Self {
        let layout = Self {
            mode: LayoutMode::Standard,
            exe_dir,
            data_root,
            cache_root,
        };
        layout.log_startup();
        layout
    }

    fn log_startup(&self) {
        info!(
            "[path-layout] {} exe_dir={} data_dir={} cache_dir={}",
            self.mode_label(),
            self.exe_dir.display(),
            self.data_dir().display(),
            self.cache_dir().display()
        );
    }
}

/// Хелпер хоста: портативная раскладка от фактического exe.
pub fn portable_from_current_exe() -> io::Result<DesktopPathLayout> {
    let exe = std::env::current_exe()?;
    let exe_dir = exe
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "exe без родительского каталога"))?;
    Ok(DesktopPathLayout::portable(exe_dir))
}

impl PathLayout for DesktopPathLayout {
    fn exe_dir(&self) -> PathBuf {
        self.exe_dir.clone()
    }

    fn data_dir(&self) -> PathBuf {
        self.data_root.clone()
    }

    fn cache_dir(&self) -> PathBuf {
        self.cache_root.clone()
    }

    fn engines_dir(&self) -> PathBuf {
        match self.mode {
            LayoutMode::Portable => self.exe_dir.clone(),
            LayoutMode::Standard => self.data_root.join("engines"),
        }
    }

    fn artifacts_root(&self, kind: ArtifactKind) -> PathBuf {
        match self.mode {
            LayoutMode::Portable => self.exe_dir.join(kind.as_dir_name()),
            LayoutMode::Standard => self.data_root.join(kind.as_dir_name()),
        }
    }

    fn bundled_resource(&self, rel: &str) -> Option<PathBuf> {
        let path = self.exe_dir.join(rel);
        if path.is_file() {
            Some(path)
        } else {
            None
        }
    }

    fn mode(&self) -> LayoutMode {
        self.mode
    }

    fn mode_label(&self) -> String {
        match self.mode {
            LayoutMode::Portable => "portable-desktop".to_string(),
            LayoutMode::Standard => "standard-desktop".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn portable_layout_keeps_everything_next_to_exe() {
        let dir = TempDir::new().expect("tempdir");
        let layout = DesktopPathLayout::portable(dir.path().to_path_buf());
        assert_eq!(layout.mode(), LayoutMode::Portable);
        assert_eq!(layout.data_dir(), dir.path());
        assert_eq!(layout.cache_dir(), dir.path());
        assert_eq!(layout.engines_dir(), dir.path());
        let artifacts = layout.artifacts_dir(ArtifactKind::Excel, "sess_1");
        assert_eq!(artifacts, dir.path().join("excel_outputs").join("sess_1"));
    }

    #[test]
    fn standard_layout_separates_engines_under_data() {
        let exe_dir = TempDir::new().expect("exe tempdir");
        let data_dir = TempDir::new().expect("data tempdir");
        let cache_dir = TempDir::new().expect("cache tempdir");
        let layout = DesktopPathLayout::standard(
            exe_dir.path().to_path_buf(),
            data_dir.path().to_path_buf(),
            cache_dir.path().to_path_buf(),
        );
        assert_eq!(layout.mode(), LayoutMode::Standard);
        assert_eq!(layout.engines_dir(), data_dir.path().join("engines"));
        let artifacts = layout.artifacts_dir(ArtifactKind::Image, "sess_2");
        assert_eq!(artifacts, data_dir.path().join("image_outputs").join("sess_2"));
    }

    #[test]
    fn bundled_resource_is_some_only_for_existing_file() {
        let dir = TempDir::new().expect("tempdir");
        let layout = DesktopPathLayout::portable(dir.path().to_path_buf());
        assert!(
            layout.bundled_resource("missing.bin").is_none(),
            "несуществующий ресурс — None, не путь-фантом"
        );
        let file = dir.path().join("agent.md");
        std::fs::write(&file, "test").expect("write");
        assert_eq!(
            layout.bundled_resource("agent.md"),
            Some(dir.path().join("agent.md"))
        );
    }

    #[test]
    fn other_artifact_kind_uses_given_name() {
        let dir = TempDir::new().expect("tempdir");
        let layout = DesktopPathLayout::portable(dir.path().to_path_buf());
        let kind = ArtifactKind::Other("rig_outputs".to_string());
        assert_eq!(
            layout.artifacts_root(kind),
            dir.path().join("rig_outputs")
        );
    }
}
