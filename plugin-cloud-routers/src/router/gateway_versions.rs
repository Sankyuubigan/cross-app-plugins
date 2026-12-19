//! Архив предыдущих бинарей шлюза — состояние, без которого откат невозможен.
//!
//! ## Зачем это отдельный модуль
//!
//! До 01.12.2026 установщик держал ровно один бинарь: `dest → .old` → новый →
//! `.old` удаляется. Предыдущая версия существовала секунды внутри одной
//! установки, поэтому «откатиться» было некуда — не из-за отсутствия кнопки, а
//! из-за отсутствия хранилища. Здесь появляется само состояние: каталог
//! известных версий, переживающий обновления хоста (живёт в data-dir плагина).
//!
//! ## Правила
//!
//! - ключ записи — [`content_id`](super::gateway_installer::content_id) версии
//!   (хэш исходников gateway+core): дата хоста слева от `+` может отличаться у
//!   двух сборок одного и того же кода, содержимое — нет;
//! - активный бинарь в архиве не дублируется (в store только то, что уже не
//!   активно);
//! - запись без `meta.json` или без файла бинаря кандидатом не считается —
//!   молча подсунуть полупустой каталог вместо версии хуже, чем не показать её;
//! - глубина хранения ограничена `KEEP_VERSIONS` (бинарь ~7.3 МБ).
//!
//! ## Переустановка стирает архив
//!
//! `reinstall` удаляет весь data-dir (`router_data_dir`), а архив живёт в
//! `<data-dir>/versions` — значит, после «снести и поставить» история отката
//! исчезает. Это задокументированное поведение, а не баг: для шлюза кнопка
//! «Переустановить» в панели скрыта (`web-components.ts`), и переносить три
//! записи миграцией не окупается.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::router::gateway_installer::content_id;

/// Сколько предыдущих версий держим. Бинарь ~7.3 МБ → максимум ~22 МБ.
pub const KEEP_VERSIONS: usize = 3;

const META_FILE: &str = "meta.json";

/// Описание архивной версии (`meta.json` рядом с бинарём).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionMeta {
    /// Полная версия, как её печатает сам бинарь: `<дата хоста>+<хэш>`.
    pub version: String,
    /// Идентификатор содержимого (хэш) — ключ каталога и запроса отката.
    pub content_id: String,
    /// Unix-время архивации: порядок prune и подпись «когда ушла версия».
    #[serde(default)]
    pub archived_at: u64,
    /// Откуда версия ушла: `install` (обновление) или `rollback` (возврат).
    #[serde(default)]
    pub source: String,
}

/// Запись архива, прошедшая проверку целостности.
#[derive(Debug, Clone)]
pub struct ArchivedVersion {
    pub meta: VersionMeta,
    pub binary: PathBuf,
}

/// Каталог архива внутри data-dir плагина (не внутри папки установки:
/// смена `dir` не должна уничтожать историю).
pub fn versions_root(data_dir: &Path) -> PathBuf {
    data_dir.join("versions")
}

/// Имя каталога версии: только безопасные символы версии, без разделителей
/// пути. `..` и пустая строка превращаются в `unknown` — иначе запись версии
/// с неожиданной строкой вышла бы за пределы архива.
fn safe_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '+') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Каталог записи версии по `content_id`.
fn dir_for(root: &Path, content: &str) -> PathBuf {
    root.join(safe_component(content))
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Положить бинарь в архив (копия; исходный файл не трогается).
///
/// `meta.json` пишется ПОСЛЕ бинаря: прерванная запись оставит каталог без
/// описания, и он не станет кандидатом (а не «версией с пустым файлом»).
pub fn archive(
    root: &Path,
    binary: &Path,
    file_name: &str,
    version: &str,
    source: &str,
) -> Result<PathBuf, String> {
    if !binary.is_file() {
        return Err(format!("Нет файла для архивации: {}", binary.display()));
    }
    let content = content_id(version).to_string();
    let dir = dir_for(root, &content);
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Не удалось создать архив {}: {}", dir.display(), e))?;

    let dest = dir.join(file_name);
    fs::copy(binary, &dest).map_err(|e| {
        format!(
            "Не удалось скопировать бинарь в архив ({} -> {}): {}",
            binary.display(),
            dest.display(),
            e
        )
    })?;

    let meta = VersionMeta {
        version: version.to_string(),
        content_id: content,
        archived_at: now_unix(),
        source: source.to_string(),
    };
    let text = serde_json::to_string_pretty(&meta)
        .map_err(|e| format!("Не удалось сериализовать meta.json: {}", e))?;
    let meta_path = dir.join(META_FILE);
    fs::write(&meta_path, text)
        .map_err(|e| format!("Не удалось записать {}: {}", meta_path.display(), e))?;
    Ok(dir)
}

/// Все целые записи архива, новые первыми.
///
/// Битые записи (нет `meta.json`, невалидный JSON, нет файла бинаря) молча
/// пропускаются с `log::warn!`: список кандидатов обязан содержать только то,
/// что реально можно поставить.
pub fn list(root: &Path, file_name: &str) -> Vec<ArchivedVersion> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let meta_path = dir.join(META_FILE);
        let text = match fs::read_to_string(&meta_path) {
            Ok(text) => text,
            Err(e) => {
                log::warn!(
                    "архив версий: пропуск {} (нет meta.json: {})",
                    dir.display(),
                    e
                );
                continue;
            }
        };
        let meta: VersionMeta = match serde_json::from_str(&text) {
            Ok(meta) => meta,
            Err(e) => {
                log::warn!(
                    "архив версий: пропуск {} (meta.json повреждён: {})",
                    dir.display(),
                    e
                );
                continue;
            }
        };
        let binary = dir.join(file_name);
        if !binary.is_file() {
            log::warn!(
                "архив версий: пропуск {} (нет файла {})",
                dir.display(),
                file_name
            );
            continue;
        }
        out.push(ArchivedVersion { meta, binary });
    }
    out.sort_by(|a, b| {
        b.meta
            .archived_at
            .cmp(&a.meta.archived_at)
            .then_with(|| a.meta.version.cmp(&b.meta.version))
    });
    out
}

/// Путь к архивному бинарю запрошенного содержимого.
///
/// Проверяется не только имя каталога, но и `meta.content_id`: каталог мог быть
/// скопирован/переименован руками, и установить «не ту» версию по ошибке нельзя.
pub fn resolve(root: &Path, content: &str, file_name: &str) -> Result<PathBuf, String> {
    let content = content.trim();
    if content.is_empty() {
        return Err("Не указан идентификатор версии для отката".to_string());
    }
    let dir = dir_for(root, content);
    let meta_path = dir.join(META_FILE);
    let text = fs::read_to_string(&meta_path).map_err(|e| {
        format!(
            "Версия {} не найдена в архиве ({}): {}",
            content,
            meta_path.display(),
            e
        )
    })?;
    let meta: VersionMeta = serde_json::from_str(&text)
        .map_err(|e| format!("Описание версии {} повреждено: {}", content, e))?;
    if meta.content_id != content {
        return Err(format!(
            "Запись архива {} описывает другое содержимое ({}), откат отменён",
            dir.display(),
            meta.content_id
        ));
    }
    let binary = dir.join(file_name);
    if !binary.is_file() {
        return Err(format!(
            "В записи версии {} нет файла {}",
            content,
            binary.display()
        ));
    }
    Ok(binary)
}

/// Оставить `keep` самых новых записей, остальные удалить. Возвращает число
/// удалённых каталогов.
///
/// Ошибка удаления не роняет установку/откат: место на диске — не повод
/// оставить пользователя без рабочего шлюза (пишется `log::warn!`).
pub fn prune(root: &Path, file_name: &str, keep: usize) -> usize {
    let mut removed = 0;
    for entry in list(root, file_name).into_iter().skip(keep) {
        let Some(dir) = entry.binary.parent() else {
            continue;
        };
        match fs::remove_dir_all(dir) {
            Ok(()) => removed += 1,
            Err(e) => log::warn!(
                "архив версий: не удалось удалить старую запись {}: {}",
                dir.display(),
                e
            ),
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let p = crate::router::test_scratch::scratch_dir(&format!("cr_gwver_{}_{}", tag, seq));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("создать temp");
            TempDir(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const FILE: &str = "cloud-routers-gateway.exe";

    fn write_entry(root: &Path, content: &str, version: &str, archived_at: u64) -> PathBuf {
        let dir = dir_for(root, content);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(FILE), b"fake-pe-bytes").unwrap();
        let meta = VersionMeta {
            version: version.to_string(),
            content_id: content.to_string(),
            archived_at,
            source: "test".to_string(),
        };
        fs::write(dir.join(META_FILE), serde_json::to_string(&meta).unwrap()).unwrap();
        dir
    }

    #[test]
    fn archive_copies_binary_and_resolves_by_content() {
        let tmp = TempDir::new("archive");
        let source = tmp.path().join("source.bin");
        fs::write(&source, b"gateway-binary").unwrap();
        let root = versions_root(tmp.path());

        let dir = archive(&root, &source, FILE, "26.11.20+97555030", "install").expect("архив");
        let listed = list(&root, FILE);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].meta.version, "26.11.20+97555030");
        assert_eq!(listed[0].meta.content_id, "97555030");

        let resolved = resolve(&root, "97555030", FILE).expect("resolve по хэшу");
        assert_eq!(resolved, dir.join(FILE));
        assert_eq!(fs::read(&resolved).unwrap(), b"gateway-binary");
        // Исходный файл не тронут: архивация — копия, а не перенос.
        assert!(source.is_file());
    }

    #[test]
    fn archive_same_content_keeps_single_entry() {
        let tmp = TempDir::new("dedupe");
        let source = tmp.path().join("source.bin");
        fs::write(&source, b"same").unwrap();
        let root = versions_root(tmp.path());

        archive(&root, &source, FILE, "26.11.20+97555030", "install").expect("первый");
        archive(&root, &source, FILE, "26.11.21+97555030", "rollback").expect("второй");

        let listed = list(&root, FILE);
        assert_eq!(listed.len(), 1, "один хэш содержимого — одна запись");
        assert_eq!(
            listed[0].meta.version, "26.11.21+97555030",
            "meta обновляется последней архивацией (дата хоста может отличаться)"
        );
    }

    #[test]
    fn list_skips_broken_entries() {
        let tmp = TempDir::new("broken");
        let root = versions_root(tmp.path());
        write_entry(&root, "aaaa1111", "26.11.20+aaaa1111", 10);

        // Каталог без meta.json.
        fs::create_dir_all(root.join("bbbb2222")).unwrap();
        fs::write(root.join("bbbb2222").join(FILE), b"x").unwrap();
        // Повреждённый meta.json.
        fs::create_dir_all(root.join("cccc3333")).unwrap();
        fs::write(root.join("cccc3333").join(META_FILE), "{not json").unwrap();
        fs::write(root.join("cccc3333").join(FILE), b"x").unwrap();
        // meta есть, файла бинаря нет.
        fs::create_dir_all(root.join("dddd4444")).unwrap();
        let meta = VersionMeta {
            version: "26.11.20+dddd4444".into(),
            content_id: "dddd4444".into(),
            archived_at: 20,
            source: "test".into(),
        };
        fs::write(
            root.join("dddd4444").join(META_FILE),
            serde_json::to_string(&meta).unwrap(),
        )
        .unwrap();

        let listed = list(&root, FILE);
        assert_eq!(listed.len(), 1, "только целая запись попадает в кандидаты");
        assert_eq!(listed[0].meta.content_id, "aaaa1111");
        assert!(resolve(&root, "bbbb2222", FILE).is_err());
        assert!(resolve(&root, "cccc3333", FILE).is_err());
        assert!(resolve(&root, "dddd4444", FILE).is_err());
    }

    #[test]
    fn prune_keeps_newest_entries() {
        let tmp = TempDir::new("prune");
        let root = versions_root(tmp.path());
        for (i, content) in ["1111aaaa", "2222bbbb", "3333cccc", "4444dddd", "5555eeee"]
            .iter()
            .enumerate()
        {
            write_entry(
                &root,
                content,
                &format!("26.11.20+{}", content),
                (i as u64 + 1) * 10,
            );
        }

        let removed = prune(&root, FILE, 3);
        assert_eq!(removed, 2);
        let listed = list(&root, FILE);
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].meta.content_id, "5555eeee", "новые первыми");
        assert_eq!(listed[2].meta.content_id, "3333cccc");
        assert!(!root.join("1111aaaa").exists());
        assert!(!root.join("2222bbbb").exists());
    }

    #[test]
    fn resolve_rejects_mismatched_content() {
        let tmp = TempDir::new("mismatch");
        let root = versions_root(tmp.path());
        // Каталог называется одним хэшем, meta описывает другой.
        let dir = dir_for(&root, "aaaa1111");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(FILE), b"x").unwrap();
        let meta = VersionMeta {
            version: "26.11.20+bbbb2222".into(),
            content_id: "bbbb2222".into(),
            archived_at: 10,
            source: "test".into(),
        };
        fs::write(dir.join(META_FILE), serde_json::to_string(&meta).unwrap()).unwrap();

        let err = resolve(&root, "aaaa1111", FILE).expect_err("рассинхрон обязан отказать");
        assert!(err.contains("другое содержимое"), "{err}");
        assert!(
            resolve(&root, "", FILE).is_err(),
            "пустой content_id — отказ"
        );
    }

    #[test]
    fn safe_component_cannot_escape_root() {
        assert_eq!(safe_component("26.11.20+abcd"), "26.11.20+abcd");
        assert_eq!(
            safe_component("../evil"),
            "_evil",
            "ведущие точки срезаются: нет выхода из корня"
        );
        assert_eq!(safe_component("a/b\\c:d"), "a_b_c_d");
        assert_eq!(safe_component(".."), "unknown");
        assert_eq!(safe_component(""), "unknown");
    }
}
