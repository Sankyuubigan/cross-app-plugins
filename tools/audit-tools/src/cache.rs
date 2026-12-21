//! Кэш сводок файлов (ТЗ v2.1 §4.3.1): ключ `(len, mtime_nanos, FORMAT_VERSION)` +
//! хеш policy (иначе смена конфига молча оставила бы старую классификацию).
//!
//! Запись — атомарная через `json-store::write_atomic`. `--no-cache` не создаёт
//! каталог и не пишет НИ ОДНОГО байта на диск (gate этапа 1).

use crate::index::{FileClass, FileKind, LineCounts};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const FORMAT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CachedFile {
    pub len: u64,
    pub mtime_nanos: u128,
    pub class: FileClass,
    pub kind: FileKind,
    pub lines: LineCounts,
    /// Хеш содержимого: guard от правки в ту же наносекунду (и база для diff).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct CacheFile {
    pub format_version: u32,
    /// sha256 сериализованной policy: конфиг изменился — кэш недействителен.
    pub policy_sha256: String,
    /// rel_path -> сводка; BTreeMap для детерминированной записи.
    pub files: BTreeMap<String, CachedFile>,
}

pub struct Cache {
    path: PathBuf,
    data: CacheFile,
    enabled: bool,
    pub hits: u64,
    pub misses: u64,
}

impl Cache {
    /// Загрузка: отсутствующий/битый/устаревший кэш — пустой (не ошибка прогона).
    pub fn load(cache_dir: &Path, policy_sha256: &str, enabled: bool) -> Self {
        let path = cache_dir.join("index.json");
        let data = if enabled {
            json_store::read_json::<CacheFile>(&path)
                .ok()
                .filter(|c| c.format_version == FORMAT_VERSION && c.policy_sha256 == policy_sha256)
        } else {
            None
        }
        .unwrap_or_else(|| CacheFile {
            format_version: FORMAT_VERSION,
            policy_sha256: policy_sha256.to_string(),
            files: BTreeMap::new(),
        });
        Self {
            path,
            data,
            enabled,
            hits: 0,
            misses: 0,
        }
    }

    /// Попадание только при точном совпадении len и mtime_nanos.
    pub fn get(&mut self, rel_path: &str, len: u64, mtime_nanos: u128) -> Option<&CachedFile> {
        if !self.enabled {
            return None;
        }
        let hit = self
            .data
            .files
            .get(rel_path)
            .filter(|c| c.len == len && c.mtime_nanos == mtime_nanos);
        if hit.is_some() {
            self.hits += 1;
        } else {
            self.misses += 1;
        }
        hit
    }

    pub fn insert(&mut self, rel_path: String, file: CachedFile) {
        if self.enabled {
            self.data.files.insert(rel_path, file);
        }
    }

    /// Убрать записи исчезнувших файлов (кэш не растёт бесконечно).
    pub fn prune(&mut self, keep: impl Fn(&str) -> bool) {
        if self.enabled {
            self.data.files.retain(|rel, _| keep(rel));
        }
    }

    /// Атомарная запись; при `--no-cache` — no-op (диск не трогаем).
    pub fn save(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("cache dir {}: {e}", dir.display()))?;
        }
        let json = serde_json::to_string(&self.data).map_err(|e| e.to_string())?;
        json_store::write_atomic(&self.path, &json)
            .map_err(|e| format!("cache {}: {e}", self.path.display()))
    }
}