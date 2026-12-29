//! Каталоги, где Windows-установщики (в т.ч. NSIS perMachine) раскладывают
//! ярлыки `.lnk`. Чистая функция от env-доступа — тестируется на любой ОС.

use std::path::PathBuf;

/// Каталоги ярлыков из переменных окружения:
/// - пользовательские: `%APPDATA%\Microsoft\Windows\Start Menu\Programs`,
///   `%USERPROFILE%\Desktop`, `%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup`;
/// - общие (perMachine): `%ProgramData%\Microsoft\Windows\Start Menu\Programs`,
///   `%PUBLIC%\Desktop`, `%ProgramData%\Microsoft\Windows\Start Menu\Programs\Startup`.
///
/// Отсутствующие переменные пропускаются; дубли убираются (Startup вложен в
/// Programs — рекурсивный обход Programs и так его найдёт, но отдельная запись
/// не мешает: путь дедуплицируется).
pub fn shortcut_dirs_from_env<F>(getenv: F) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let mut dirs: Vec<PathBuf> = Vec::new();
    let appdata = getenv("APPDATA");
    let programdata = getenv("ProgramData");
    let userprofile = getenv("USERPROFILE");
    let public = getenv("PUBLIC");

    let mut push = |p: Option<PathBuf>| {
        if let Some(p) = p {
            if !p.as_os_str().is_empty() && !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    };

    if let Some(a) = &appdata {
        push(Some(PathBuf::from(a).join(r"Microsoft\Windows\Start Menu\Programs")));
        push(Some(PathBuf::from(a).join(r"Microsoft\Windows\Start Menu\Programs\Startup")));
    }
    if let Some(pd) = &programdata {
        push(Some(PathBuf::from(pd).join(r"Microsoft\Windows\Start Menu\Programs")));
        push(Some(PathBuf::from(pd).join(r"Microsoft\Windows\Start Menu\Programs\Startup")));
    }
    if let Some(up) = &userprofile {
        push(Some(PathBuf::from(up).join("Desktop")));
    }
    if let Some(pubdir) = &public {
        push(Some(PathBuf::from(pubdir).join("Desktop")));
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_all_six_from_env() {
        let dirs = shortcut_dirs_from_env(|k| match k {
            "APPDATA" => Some(r"C:\Users\u\AppData\Roaming".into()),
            "ProgramData" => Some(r"C:\ProgramData".into()),
            "USERPROFILE" => Some(r"C:\Users\u".into()),
            "PUBLIC" => Some(r"C:\Users\Public".into()),
            _ => None,
        });
        assert!(dirs.contains(&PathBuf::from(r"C:\Users\u\AppData\Roaming\Microsoft\Windows\Start Menu\Programs")));
        assert!(dirs.contains(&PathBuf::from(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs")));
        assert!(dirs.contains(&PathBuf::from(r"C:\Users\u\Desktop")));
        assert!(dirs.contains(&PathBuf::from(r"C:\Users\Public\Desktop")));
        assert!(dirs.contains(&PathBuf::from(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Startup")));
    }

    #[test]
    fn missing_env_skipped() {
        let dirs = shortcut_dirs_from_env(|_| None);
        assert!(dirs.is_empty());
    }
}
