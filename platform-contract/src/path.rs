//! PathLayout (PRP §A1.2): трейт раскладки путей. Единственное место, где
//! хост/плагины спрашивают «куда класть и откуда брать» — вместо 28 сайтов
//! `current_exe()` (PRP §5.1). Выбор раскладки логируется фактическим значением
//! (правило 4 PRP: лог до/после трансформации пути).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Вид артефактов сессии (соответствует папкам хоста `<base>/<name>/<session>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Image,
    Video,
    Excel,
    Mesh,
    Diag,
    /// Будущие виды без правки enum у потребителя (имя папки задаёт вызывающий).
    Other(String),
}

impl ArtifactKind {
    /// Имя папки вида артефактов (конвенция хоста: `<kind>_outputs`,
    /// диаг-тулы — `diag_outputs`, риггинг кладётся в `mesh_outputs`).
    pub fn as_dir_name(&self) -> String {
        match self {
            ArtifactKind::Image => "image_outputs".to_string(),
            ArtifactKind::Video => "video_outputs".to_string(),
            ArtifactKind::Excel => "excel_outputs".to_string(),
            ArtifactKind::Mesh => "mesh_outputs".to_string(),
            ArtifactKind::Diag => "diag_outputs".to_string(),
            ArtifactKind::Other(name) => name.clone(),
        }
    }
}

/// Режим раскладки десктопа (PRP §A2.1): рядом с exe или системные папки.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    /// Всё рядом с exe (текущее поведение Windows-хоста — не ломать).
    #[default]
    Portable,
    /// Системные папки: %APPDATA% (Win) / XDG (Linux).
    Standard,
}

/// Трейт раскладки путей (PRP §A1.2). Object-safe: хост/плагины держат
/// `Arc<dyn PathLayout>` или дженерик.
pub trait PathLayout: Send + Sync {
    /// Каталог установки (десктоп: рядом с exe; Android: nativeLibraryDir).
    /// Нужен детектору раскладки хоста (DevRepo/Installed), не для данных.
    fn exe_dir(&self) -> PathBuf;
    /// Данные приложения (sessions/, app_data).
    fn data_dir(&self) -> PathBuf;
    /// Кэш/временные (imports/, временные распаковки).
    fn cache_dir(&self) -> PathBuf;
    /// Корень движков (`llamacpp/`, `trellis/`, `skintokens/` — подпапки).
    fn engines_dir(&self) -> PathBuf;
    /// Артефакты сессии: `<артефакт-база>/<kind_dir>/<session>`.
    fn artifacts_dir(&self, kind: ArtifactKind, session: &str) -> PathBuf {
        self.artifacts_root(kind).join(session)
    }
    /// Ресурс из бандла. Some = файл жив на диске; None = нет (вызывающий
    /// обязан честно отработать отказ, не тишиной).
    fn bundled_resource(&self, rel: &str) -> Option<PathBuf>;
    /// Каталог очищенных (материализованных) бандл-ресурсов. Desktop-реализации
    /// возвращают `None`: у них ресурсы уже на диске и резолвятся напрямую через
    /// `bundled_resource`. Android возвращает `<data_dir>/bundled/<version>` —
    /// туда при первом запуске распаковываются `assets/` из APK. Слот в контракте
    /// убирает второй резолвер в хосте (Desktop-раскладку на мобильной ОС).
    fn bundled_data_dir(&self) -> Option<PathBuf> {
        None
    }
    /// Режим раскладки (для логов/UI).
    fn mode(&self) -> LayoutMode;
    /// База артефактов вида kind: `<база>/<kind_dir>` (для гейта источников
    /// excel-тулов: `<exe>/excel_outputs` и т.п.).
    fn artifacts_root(&self, kind: ArtifactKind) -> PathBuf;
    /// Метка раскладки для логов («portable-win», «xdg-linux», «android-sandbox»).
    fn mode_label(&self) -> String;
}
