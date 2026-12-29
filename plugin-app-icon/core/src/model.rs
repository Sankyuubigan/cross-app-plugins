//! Нейтральная модель пресетов иконок и честных статусов поверхностей.
//!
//! Никаких продуктовых имён/путей: хост передаёт свой каталог, ядро лишь
//! валидирует и сериализует. `IconReasonCode` — локальный enum (не
//! `platform-contract`: L1-контракт King Orch сюда не тянем).

use serde::{Deserialize, Serialize};

/// Имя поверхности окна (иконка окна/кнопки панели задач).
pub const SURFACE_WINDOW: &str = "window";
/// Имя поверхности ярлыков (.lnk в Пуске/Рабочем столе/Startup).
pub const SURFACE_SHORTCUTS: &str = "shortcuts";
/// Закреплённая панель задач: плагин сознательно не трогает pinned-каталоги.
pub const SURFACE_PINNED_TASKBAR: &str = "pinned_taskbar";
/// Иконка лаунчера Android (activity-alias).
pub const SURFACE_LAUNCHER: &str = "launcher";

/// Валидация id пресета: стабильный ASCII slug `^[a-z][a-z0-9_]{0,31}$`.
/// Id попадает в имена файлов (`<id>.ico`, `ic_launcher_<id>`), в
/// `activity-alias` (`AppIcon<Id>`) — поэтому строго и fail-closed.
pub fn validate_preset_id(id: &str) -> Result<(), String> {
    let mut chars = id.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase());
    let rest_ok = id.len() <= 32
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if first_ok && rest_ok {
        Ok(())
    } else {
        Err(format!(
            "app-icon-core: id пресета «{id}» нарушает формат ^[a-z][a-z0-9_]{{0,31}}$"
        ))
    }
}

/// Проверка заголовка `.ico` (ICONDIR) и каталога записей (ICONDIRENTRY).
/// Возвращает число кадров иконки. Полную пригодность DIB/PNG-кадра знает
/// только Win32 (`CreateIconFromResourceEx`), здесь — структурный минимум,
/// чтобы не отдавать мусор в API.
pub fn validate_ico_header(bytes: &[u8]) -> Result<u16, String> {
    if bytes.len() < 6 {
        return Err(format!(
            "app-icon-core: .ico короче заголовка ICONDIR ({} байт < 6)",
            bytes.len()
        ));
    }
    let reserved = u16::from_le_bytes([bytes[0], bytes[1]]);
    if reserved != 0 {
        return Err(format!("app-icon-core: .ico: idReserved={reserved} (ожидался 0)"));
    }
    let kind = u16::from_le_bytes([bytes[2], bytes[3]]);
    if kind != 1 {
        return Err(format!(
            "app-icon-core: .ico: idType={kind} (ожидался 1 — иконка; 2 — курсор)"
        ));
    }
    let count = u16::from_le_bytes([bytes[4], bytes[5]]);
    if count == 0 {
        return Err("app-icon-core: .ico: idCount=0 (пустой каталог иконок)".into());
    }
    let dir_end = 6usize + count as usize * 16;
    if bytes.len() < dir_end {
        return Err(format!(
            "app-icon-core: .ico: каталог из {count} записей обрезан ({} байт < {dir_end})",
            bytes.len()
        ));
    }
    // Проверяем, что каждая запись ссылается внутрь буфера.
    for i in 0..count as usize {
        let base = 6 + i * 16;
        let size = u32::from_le_bytes([
            bytes[base + 8],
            bytes[base + 9],
            bytes[base + 10],
            bytes[base + 11],
        ]) as usize;
        let offset = u32::from_le_bytes([
            bytes[base + 12],
            bytes[base + 13],
            bytes[base + 14],
            bytes[base + 15],
        ]) as usize;
        if size == 0 || offset < dir_end || offset.saturating_add(size) > bytes.len() {
            return Err(format!(
                "app-icon-core: .ico: запись {i} вне буфера (offset={offset}, size={size}, len={})",
                bytes.len()
            ));
        }
    }
    Ok(count)
}

/// Метаданные пресета для UI (без байтов иконок).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IconPresetMeta {
    pub id: String,
    pub label: String,
    pub is_default: bool,
    pub preview_src: String,
}

/// Честный статус одной поверхности иконки.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceStatusKind {
    /// Применено.
    Applied,
    /// Уже стояло нужное значение / на платформе делать нечего (не ошибка).
    Skipped,
    /// Платформа/условие не позволяют (например, pinned taskbar).
    Unavailable,
    /// Ошибка применения (подробности в `detail`).
    Failed,
}

/// Локальная причина отказа/ограничения (машиночитаемо для UI).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IconReasonCode {
    NotSupportedOnPlatform,
    PinnedTaskbarManual,
    ShortcutIcoMissing,
    AccessDenied,
    NoMatchingShortcuts,
    AliasNotConfigured,
    LauncherRefreshDelayed,
    WindowUnavailable,
}

/// Статус одной поверхности после применения пресета.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SurfaceStatus {
    pub surface: String,
    pub status: SurfaceStatusKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<IconReasonCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl SurfaceStatus {
    pub fn new(surface: &str, status: SurfaceStatusKind) -> Self {
        Self {
            surface: surface.to_string(),
            status,
            reason: None,
            detail: None,
        }
    }

    pub fn with_reason(mut self, reason: IconReasonCode) -> Self {
        self.reason = Some(reason);
        self
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// Отчёт применения пресета (`app_icon_set` / `app_icon_get` / событие).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApplyReport {
    pub active_id: String,
    pub changed: bool,
    pub surfaces: Vec<SurfaceStatus>,
}

/// Итог патча ярлыков `.lnk` (Windows; на прочих платформах — нули).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShortcutPatchReport {
    pub scanned: usize,
    pub matched: usize,
    pub updated: usize,
    pub skipped: usize,
    pub access_denied: usize,
    pub failed: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_id_accepts_slug() {
        assert!(validate_preset_id("default").is_ok());
        assert!(validate_preset_id("neon_2").is_ok());
        assert!(validate_preset_id("a").is_ok());
    }

    #[test]
    fn preset_id_rejects_bad() {
        for bad in ["", "Default", "2fast", "a-b", "a b", "a/b", "../x", "очень_длинный_id_свыше_тридцати_двух"] {
            assert!(validate_preset_id(bad).is_err(), "должен отвергаться: {bad:?}");
        }
    }

    fn ico_with_one_frame(payload_len: usize) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&[0, 0, 1, 0, 1, 0]); // reserved, type=1, count=1
        v.extend_from_slice(&[32, 32, 0, 0, 1, 0, 32, 0]); // w,h,colors,res,planes,bpp
        let offset = 6 + 16;
        v.extend_from_slice(&(payload_len as u32).to_le_bytes());
        v.extend_from_slice(&(offset as u32).to_le_bytes());
        v.extend(std::iter::repeat(0xABu8).take(payload_len));
        v
    }

    #[test]
    fn ico_header_ok() {
        assert_eq!(validate_ico_header(&ico_with_one_frame(8)).unwrap(), 1);
    }

    #[test]
    fn ico_header_rejects_garbage() {
        assert!(validate_ico_header(&[]).is_err());
        assert!(validate_ico_header(b"not an ico file").is_err());
        // type=2 (курсор)
        let mut cur = ico_with_one_frame(8);
        cur[2] = 2;
        assert!(validate_ico_header(&cur).is_err());
        // обрезанный буфер кадра
        let full = ico_with_one_frame(8);
        assert!(validate_ico_header(&full[..full.len() - 4]).is_err());
    }

    #[test]
    fn surface_status_serializes_snake_case() {
        let s = SurfaceStatus::new(SURFACE_PINNED_TASKBAR, SurfaceStatusKind::Unavailable)
            .with_reason(IconReasonCode::PinnedTaskbarManual);
        let j = serde_json::to_value(&s).unwrap();
        assert_eq!(j["status"], "unavailable");
        assert_eq!(j["reason"], "pinned_taskbar_manual");
        assert!(j.get("detail").is_none());
    }
}
