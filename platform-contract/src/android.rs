//! AndroidPathLayout (PRP §C5): раскладка путей в песочнице приложения Android.
//!
//! Каталоги приходят из Tauri API хоста (`app.path().app_data_dir()` — filesDir,
//! `app_cache_dir()` — cacheDir; tauri 2.10 на Android других app-каталогов не
//! exposes, внешний `getExternalFilesDir` без JNI недоступен — при появлении
//! потребности (C6 GGUF) конструктор расширяется). Движки/артефакты живут
//! внутри data_dir; bundled-ресурсов APK на файловой системе нет —
//! `bundled_resource` честно возвращает None (вызывающий обязан отработать
//! отказ, не тишиной).

use crate::path::{ArtifactKind, LayoutMode, PathLayout};
use std::path::PathBuf;

/// Раскладка Android-песочницы: всё под app_data_dir/app_cache_dir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AndroidPathLayout {
    data_dir: PathBuf,
    cache_dir: PathBuf,
}

impl AndroidPathLayout {
    /// Каталоги — факты из Tauri API (filesDir/cacheDir), не вычисления.
    /// Каталоги создаются хостом до конструирования.
    pub fn new(data_dir: PathBuf, cache_dir: PathBuf) -> Self {
        Self {
            data_dir,
            cache_dir,
        }
    }
}

impl PathLayout for AndroidPathLayout {
    /// Каталог «установки»: nativeLibraryDir через tauri не exposes, а детектор
    /// DevRepo/Installed на Android не имеет смысла — data_dir честная заглушка.
    fn exe_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }

    fn data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }

    fn cache_dir(&self) -> PathBuf {
        self.cache_dir.clone()
    }

    /// Движки (`llamacpp/`, `trellis/`) — крупные файлы внутри песочницы
    /// (внутренняя память современного Android — общий раздел /data).
    fn engines_dir(&self) -> PathBuf {
        self.data_dir.join("engines")
    }

    fn bundled_resource(&self, _rel: &str) -> Option<PathBuf> {
        // Ресурсы APK живут внутри архива, на файловой системе их нет.
        None
    }

    /// Каталог материализованных из APK bundled-ресурсов (M2). При первом
    /// запуске хост распаковывает `assets/agents/**` и `sampling_presets.json`
    /// сюда; версия в имени гарантирует, что разные версии не смешиваются.
    fn bundled_data_dir(&self) -> Option<PathBuf> {
        Some(
            self.data_dir
                .join("bundled")
                .join(env!("CARGO_PKG_VERSION")),
        )
    }

    fn mode(&self) -> LayoutMode {
        LayoutMode::Standard
    }

    fn artifacts_root(&self, kind: ArtifactKind) -> PathBuf {
        self.data_dir.join(kind.as_dir_name())
    }

    fn mode_label(&self) -> String {
        "android-sandbox".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn layout_maps_into_sandbox() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("files");
        let cache = tmp.path().join("cache");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&cache).unwrap();
        let l = AndroidPathLayout::new(data.clone(), cache.clone());
        assert_eq!(l.data_dir(), data);
        assert_eq!(l.cache_dir(), cache);
        assert_eq!(l.exe_dir(), data);
        assert_eq!(l.engines_dir(), data.join("engines"));
        assert_eq!(l.mode(), LayoutMode::Standard);
        assert_eq!(l.mode_label(), "android-sandbox");
    }

    #[test]
    fn artifacts_root_uses_kind_dir_name() {
        let tmp = tempfile::tempdir().unwrap();
        let l = AndroidPathLayout::new(tmp.path().to_path_buf(), tmp.path().to_path_buf());
        assert_eq!(
            l.artifacts_root(ArtifactKind::Image),
            tmp.path().join("image_outputs")
        );
        assert_eq!(
            l.artifacts_dir(ArtifactKind::Diag, "sess1"),
            tmp.path().join("diag_outputs").join("sess1")
        );
    }

    #[test]
    fn bundled_resources_are_honestly_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let l = AndroidPathLayout::new(tmp.path().to_path_buf(), tmp.path().to_path_buf());
        assert!(l.bundled_resource("resources/agents/main.md").is_none());
    }

    #[test]
    fn bundled_data_dir_is_versioned_sandbox_path() {
        let tmp = tempfile::tempdir().unwrap();
        let l = AndroidPathLayout::new(tmp.path().to_path_buf(), tmp.path().to_path_buf());
        assert_eq!(
            l.bundled_data_dir(),
            Some(tmp.path().join("bundled").join(env!("CARGO_PKG_VERSION")))
        );
    }
}
