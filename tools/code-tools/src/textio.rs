//! Текстовые операции, общие для `read_file` / `write_file` / `edit_file`:
//! EOL-политика (CRLF/LF/mixed), EOL-независимый exact-match и атомарная
//! запись. Вынесено отдельно, чтобы фикс не расползался по трём тулам.

use std::fs;
use std::io;
use std::path::Path;

/// Доминирующий перевод строки файла.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eol {
    Lf,
    Crlf,
    Mixed,
}

impl Eol {
    /// Определить EOL по содержимому: считаем CRLF и одиночные LF.
    pub fn detect(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut crlf = 0usize;
        let mut lf = 0usize;
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                crlf += 1;
                i += 2;
            } else if bytes[i] == b'\n' {
                lf += 1;
                i += 1;
            } else {
                i += 1;
            }
        }
        if crlf == 0 && lf == 0 {
            Self::Lf
        } else if crlf > 0 && lf > 0 {
            Self::Mixed
        } else if crlf > 0 {
            Self::Crlf
        } else {
            Self::Lf
        }
    }

    /// Метка для заголовка `read_file` (только если файл не чистый LF).
    pub fn label(self) -> &'static str {
        match self {
            Self::Lf => "lf",
            Self::Crlf => "crlf",
            Self::Mixed => "mixed",
        }
    }

    /// EOL, в который нормализуем заменяемый участок.
    pub fn dominant(self) -> &'static str {
        match self {
            Self::Crlf => "\r\n",
            // mixed: CRLF — более явный признак Windows-файла; если его нет,
            // detect вернул бы Lf. Для mixed предпочитаем большинство.
            Self::Lf | Self::Mixed => "\n",
        }
    }

    /// Доминирующий EOL для mixed: считаем, чего больше.
    pub fn preferred(self, text: &str) -> &'static str {
        if self != Self::Mixed {
            return self.dominant();
        }
        let crlf = text.matches("\r\n").count();
        let lf = text.matches('\n').count().saturating_sub(crlf);
        if crlf > lf {
            "\r\n"
        } else {
            "\n"
        }
    }
}

/// Привести все переводы строк к `\n` (для сравнения/поиска).
pub fn to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Привести все переводы строк к заданному EOL.
pub fn to_eol(text: &str, eol: &str) -> String {
    let lf = to_lf(text);
    if eol == "\n" {
        lf
    } else {
        lf.replace('\n', eol)
    }
}

/// Найти точный фрагмент с EOL-независимостью.
///
/// 1. Прямое вхождение (быстрый путь, байты не меняются).
/// 2. Оба текста приводятся к LF; для файла строится карта «нормализованный
///    байт → исходный байт», поэтому возвращаемый диапазон пригоден для
///    замены в исходнике (CRLF не разъезжается).
pub fn find_exact(content: &str, old: &str) -> Option<(usize, usize)> {
    if let Some(start) = content.find(old) {
        return Some((start, start + old.len()));
    }
    if !old.contains('\n') && !old.contains('\r') {
        return None;
    }
    let wanted = to_lf(old);
    if wanted.is_empty() {
        return None;
    }
    let (normalized, starts, ends) = normalize_with_map(content);
    let start = normalized.find(&wanted)?;
    let end = start + wanted.len();
    let orig_start = *starts.get(start)?;
    let orig_end = *ends.get(end.checked_sub(1)?)?;
    if orig_start < orig_end && orig_end <= content.len() {
        Some((orig_start, orig_end))
    } else {
        None
    }
}

/// Нормализация к LF с картами начала и конца каждого нормализованного байта.
fn normalize_with_map(content: &str) -> (String, Vec<usize>, Vec<usize>) {
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let mut starts = Vec::with_capacity(content.len());
    let mut ends = Vec::with_capacity(content.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            out.push('\n');
            starts.push(i);
            ends.push(i + 2);
            i += 2;
        } else {
            let ch = content[i..].chars().next().expect("граница UTF-8");
            out.push(ch);
            for k in 0..ch.len_utf8() {
                starts.push(i + k);
                ends.push(i + ch.len_utf8());
            }
            i += ch.len_utf8();
        }
    }
    (out, starts, ends)
}

/// Заменить все вхождения с EOL-независимостью (legacy `replace_all`).
pub fn replace_all_eol(content: &str, old: &str, new: &str) -> Option<String> {
    let eol = Eol::detect(content).preferred(content);
    let norm_content = to_lf(content);
    let norm_old = to_lf(old);
    if norm_old.is_empty() || !norm_content.contains(&norm_old) {
        return None;
    }
    let replaced = norm_content.replace(&norm_old, &to_lf(new));
    Some(to_eol(&replaced, eol))
}

/// Атомарная запись: временный файл в том же каталоге + rename.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "у пути нет родительского каталога",
        )
    })?;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let unique = format!(
        ".{}.tmp-{}-{}",
        file_name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let tmp = parent.join(unique);
    fs::write(&tmp, bytes)?;
    // Windows MoveFileEx (через std::fs::rename) заменяет существующий файл.
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Мини-diff для ответа `edit_file` после fuzzy-правки: номера строк,
/// 2 строки контекста, `-` старые и `+` новые строки.
pub fn mini_diff(old: &str, new: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let first =
        (0..old_lines.len().max(new_lines.len())).find(|&i| old_lines.get(i) != new_lines.get(i));
    let Some(first) = first else {
        return String::new();
    };
    let last = (0..old_lines.len().max(new_lines.len()))
        .rev()
        .find(|&i| old_lines.get(i) != new_lines.get(i))
        .unwrap_or(first);
    let ctx_start = first.saturating_sub(2);
    let ctx_end = (last + 3).min(old_lines.len().max(new_lines.len()));
    let mut out = String::from("[mini-diff]\n");
    for i in ctx_start..ctx_end {
        let old_line = old_lines.get(i);
        let new_line = new_lines.get(i);
        match (old_line, new_line) {
            (Some(a), Some(b)) if a == b => {
                out.push_str(&format!(" {:>4} | {}\n", i + 1, a));
            }
            (a, b) => {
                if let Some(a) = a {
                    out.push_str(&format!("-{:>4} | {}\n", i + 1, a));
                }
                if let Some(b) = b {
                    out.push_str(&format!("+{:>4} | {}\n", i + 1, b));
                }
            }
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_dominant_and_mixed_eol() {
        assert_eq!(Eol::detect("a\nb\n"), Eol::Lf);
        assert_eq!(Eol::detect("a\r\nb\r\n"), Eol::Crlf);
        assert_eq!(Eol::detect("a\r\nb\n"), Eol::Mixed);
    }

    #[test]
    fn exact_finds_lf_old_in_crlf_file_and_maps_bytes() {
        let content = "one\r\ntwo\r\nthree\r\n";
        let (start, end) = find_exact(content, "two\nthree").expect("EOL-независимый exact");
        assert_eq!(&content[start..end], "two\r\nthree");
    }

    #[test]
    fn atomic_write_replaces_existing_file() {
        let dir = std::env::temp_dir().join(format!(
            "code_tools_atomic_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.txt");
        fs::write(&path, "old").unwrap();
        atomic_write(&path, b"new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mini_diff_has_line_numbers_and_context() {
        let diff = mini_diff("a\nb\nc\nd\ne\n", "a\nb\nX\nd\ne\n");
        assert!(diff.contains("[mini-diff]"));
        assert!(diff.contains("-   3 | c"));
        assert!(diff.contains("+   3 | X"));
        assert!(diff.contains("    2 | b"));
        assert!(diff.contains("    4 | d"));
    }
}
