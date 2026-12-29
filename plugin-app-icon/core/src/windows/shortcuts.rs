//! Патч ярлыков `.lnk` (Пуск / Рабочий стол / Startup — пользовательские и
//! общие perMachine-каталоги): у ярлыков, указывающих на наш exe,
//! выставляется `SetIconLocation(<ico пресета>, 0)`.
//!
//! Правила (решение спеца 28.12.26):
//! - закреплённую панель задач (`User Pinned\TaskBar` / `ImplicitAppShortcuts`)
//!   НЕ трогаем: ломает кэш Explorer и не обновляется без рестарта оболочки;
//!   фасад честно отдаёт `PinnedTaskbarManual`;
//! - запись идемпотентна: если ярлык уже указывает на этот `.ico` — `Skipped`;
//! - `E_ACCESSDENIED` на одном ярлыке не прерывает остальные;
//! - после записи — `SHChangeNotify(SHCNE_UPDATEITEM)` чтобы Проводник
//!   перечитал иконку без перезагрузки.
//!
//! COM: вызывать с потока, где можно `CoInitializeEx(APARTMENTTHREADED)`;
//! `RPC_E_CHANGED_MODE` (поток уже в MTA) не ошибка — работаем в чужом
//! апартаменте, `CoUninitialize` не зовём.

use std::path::{Path, PathBuf};

use crate::model::ShortcutPatchReport;
use crate::to_wide;

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{E_ACCESSDENIED, RPC_E_CHANGED_MODE};
use windows::Win32::Storage::FileSystem::WIN32_FIND_DATAW;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED, STGM,
};
use windows::Win32::UI::Shell::{
    IShellLinkW, SHChangeNotify, SHCNE_UPDATEITEM, SHCNF_FLUSH, SHCNF_PATHW, ShellLink,
};

struct ComGuard {
    uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            return Ok(Self { uninit: true });
        }
        if hr == RPC_E_CHANGED_MODE {
            return Ok(Self { uninit: false });
        }
        Err(format!("CoInitializeEx: {hr:?}"))
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Рекурсивный сбор `.lnk` до глубины `depth`; symlink/junction не обходим
/// (защита от циклов и выхода за пределы каталога).
fn collect_lnks(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            if depth > 0 {
                collect_lnks(&path, depth - 1, out);
            }
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            out.push(path);
        }
    }
}

/// Нормализация пути для сравнения: снимаем кавычки, `\\?\`-префикс,
/// canonicalize (снимает `..`/регистр диска), прямые слеши → обратные, lower.
fn normalize_path(p: &str) -> String {
    let trimmed = p.trim().trim_matches('"');
    if trimmed.is_empty() {
        return String::new();
    }
    let raw = Path::new(trimmed);
    let resolved = std::fs::canonicalize(raw).unwrap_or_else(|_| PathBuf::from(trimmed));
    let mut s = resolved.to_string_lossy().replace('/', "\\");
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        s = rest.to_string();
    }
    s.to_lowercase()
}

/// Сравнение путей без учёта регистра (Windows-семантика).
pub fn paths_match_ci(a: &str, b: &str) -> bool {
    let na = normalize_path(a);
    !na.is_empty() && na == normalize_path(b)
}

enum PatchOutcome {
    Updated,
    Skipped,
    NoMatch,
    AccessDenied,
    Failed,
}

fn patch_one(lnk: &Path, exe: &str, ico: &str) -> PatchOutcome {
    unsafe {
        let Ok(link) = CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER)
        else {
            return PatchOutcome::Failed;
        };
        // У IShellLinkW нет Save — сохраняем через IPersistFile.
        let Ok(file) = link.cast::<IPersistFile>() else {
            return PatchOutcome::Failed;
        };
        let lnk_w = to_wide(&lnk.to_string_lossy());
        if file.Load(PCWSTR(lnk_w.as_ptr()), STGM(0)).is_err() {
            return PatchOutcome::Failed;
        }

        let mut target = [0u16; 1024];
        let mut fd = WIN32_FIND_DATAW::default();
        if link.GetPath(&mut target, &mut fd, 0).is_err() {
            return PatchOutcome::Failed;
        }
        let target_len = target.iter().position(|&c| c == 0).unwrap_or(target.len());
        let target_str = String::from_utf16_lossy(&target[..target_len]);
        if !paths_match_ci(&target_str, exe) {
            return PatchOutcome::NoMatch;
        }

        let mut icon_buf = [0u16; 1024];
        let mut icon_index: i32 = 0;
        let _ = link.GetIconLocation(&mut icon_buf, &mut icon_index);
        let icon_len = icon_buf.iter().position(|&c| c == 0).unwrap_or(icon_buf.len());
        let current_icon = String::from_utf16_lossy(&icon_buf[..icon_len]);
        if icon_index == 0 && paths_match_ci(&current_icon, ico) {
            return PatchOutcome::Skipped;
        }

        let ico_w = to_wide(ico);
        if link.SetIconLocation(PCWSTR(ico_w.as_ptr()), 0).is_err() {
            return PatchOutcome::Failed;
        }
        match file.Save(PCWSTR(lnk_w.as_ptr()), true) {
            Ok(()) => {}
            Err(e) if e.code() == E_ACCESSDENIED => return PatchOutcome::AccessDenied,
            Err(_) => return PatchOutcome::Failed,
        }
        SHChangeNotify(
            SHCNE_UPDATEITEM,
            SHCNF_PATHW | SHCNF_FLUSH,
            Some(lnk_w.as_ptr() as *const core::ffi::c_void),
            None,
        );
        PatchOutcome::Updated
    }
}

/// Просканировать `dirs` (глубина `max_depth`) и обновить иконку всех ярлыков
/// `.lnk`, чей target совпадает с `exe`. Если `ico_path` не существует —
/// ничего не делаем (пустой отчёт; вызывающий сам решает, какой статус отдать).
pub fn patch_shortcuts(
    exe: &Path,
    ico_path: &Path,
    dirs: &[PathBuf],
    max_depth: usize,
) -> ShortcutPatchReport {
    let mut rep = ShortcutPatchReport::default();
    if !ico_path.is_file() {
        log::warn!(
            "[APP_ICON] ярлыки: .ico не найден ({}), патч пропущен",
            ico_path.display()
        );
        return rep;
    }
    let _com = match ComGuard::init() {
        Ok(guard) => guard,
        Err(e) => {
            log::error!("[APP_ICON] ярлыки: COM не инициализирован: {e}");
            rep.failed += 1;
            return rep;
        }
    };
    let exe_str = exe.to_string_lossy().to_string();
    let ico_str = ico_path.to_string_lossy().to_string();
    let mut lnks = Vec::new();
    for dir in dirs {
        collect_lnks(dir, max_depth, &mut lnks);
    }
    for lnk in lnks {
        rep.scanned += 1;
        match patch_one(&lnk, &exe_str, &ico_str) {
            PatchOutcome::Updated => {
                rep.matched += 1;
                rep.updated += 1;
            }
            PatchOutcome::Skipped => {
                rep.matched += 1;
                rep.skipped += 1;
            }
            PatchOutcome::AccessDenied => {
                rep.matched += 1;
                rep.access_denied += 1;
            }
            PatchOutcome::NoMatch => {}
            PatchOutcome::Failed => rep.failed += 1,
        }
    }
    log::info!(
        "[APP_ICON] ярлыки: просканировано {}, наших {}, обновлено {}, уже стояло {}, отказ доступа {}, ошибок {}",
        rep.scanned,
        rep.matched,
        rep.updated,
        rep.skipped,
        rep.access_denied,
        rep.failed
    );
    rep
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_match_ci_ignores_case_and_quotes() {
        assert!(paths_match_ci(r"C:\Program Files\DPI_GUI\dpi_gui.exe", r"c:\program files\dpi_gui\dpi_gui.exe"));
        assert!(paths_match_ci(r#""C:\Program Files\DPI_GUI\dpi_gui.exe""#, r"C:\Program Files\DPI_GUI\dpi_gui.exe"));
        assert!(!paths_match_ci(r"C:\a\app.exe", r"C:\a\other.exe"));
        assert!(!paths_match_ci("", ""));
    }

    #[test]
    fn collect_lnks_respects_depth_and_extension() {
        let dir = std::env::temp_dir().join(format!("app-icon-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub/nested")).unwrap();
        std::fs::write(dir.join("a.lnk"), b"x").unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        std::fs::write(dir.join("sub/b.LNK"), b"x").unwrap();
        std::fs::write(dir.join("sub/nested/c.lnk"), b"x").unwrap();

        let mut out = Vec::new();
        collect_lnks(&dir, 0, &mut out);
        assert_eq!(out.len(), 1, "глубина 0 — только корень: {out:?}");

        let mut out = Vec::new();
        collect_lnks(&dir, 1, &mut out);
        assert_eq!(out.len(), 2, "глубина 1 — корень + sub: {out:?}");

        let mut out = Vec::new();
        collect_lnks(&dir, 3, &mut out);
        assert_eq!(out.len(), 3, "глубина 3 — всё: {out:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
