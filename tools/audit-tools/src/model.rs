//! SSOT-схема отчёта аудита: `schema = 1` (ТЗ спеца v2.1 §4.3.6).
//!
//! JSON — единственный машинный контракт: text-отчёт, SARIF и `audit gate` — только
//! рендеры/потребители этой структуры. В рамках `schema = 1` поля аддитивны
//! (`serde(default)` у новых полей); удаление/переименование — запрещены (новая схема).
//! Ключи сортировок — `BTreeMap`, чтобы сериализация была детерминированной.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Версия JSON-схемы. Несовместимое изменение = новый номер + миграция baseline.
pub const SCHEMA_VERSION: u32 = 1;

/// Имя+версия тула для `tool_version` (константа в рамках сборки — детерминизм JSON).
pub fn tool_version() -> String {
    format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
}

/// Уверенность находки. Сериализуется кириллицей — как в ТЗ спеца (`confidence == "П"`):
/// гейт пускает в жёсткий режим `П`, `Р`/`С` — политика/retired, остальное — advisory-потолок.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Confidence {
    /// П — доказано мёртвое: нет weak-рёбер, нет dynamic_hazard, нет макро-неоднозначности,
    /// нет ошибок парсера, внешние потребители проверены (related_roots).
    #[serde(rename = "П")]
    Proven,
    /// Р — владелец пометил retired в `scopes/<repo>.toml`.
    #[serde(rename = "Р")]
    OwnerRetired,
    /// С — отключено политикой хоста (`HIDDEN_*`/`DISABLED_*`/`RETIRED_*` и т.п.).
    #[serde(rename = "С")]
    PolicyDisabled,
    /// Т — достижимо только из тестового кода (inline `#[cfg(test)]` включительно).
    #[serde(rename = "Т")]
    TestOnly,
    /// К — advisory: слабые доказательства, dynamic hazard, `public_api`, макро-риск.
    #[default]
    #[serde(rename = "К")]
    Advisory,
}

impl Confidence {
    /// Номер тира гейта (ТЗ §3.2-8): П=1, Р/С=2, Т=3, К=4.
    pub fn tier(self) -> u8 {
        match self {
            Confidence::Proven => 1,
            Confidence::OwnerRetired | Confidence::PolicyDisabled => 2,
            Confidence::TestOnly => 3,
            Confidence::Advisory => 4,
        }
    }
}

/// Класс находки автопоиска M13 (Tier 1–4) + исправленных M1–M12 (ТЗ §4.3.5).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    /// M1: файл без живых mod/import (Cargo-таргеты `[[bin]]`/`[[test]]` учтены).
    OrphanFile,
    /// SCC: мёртвый цикл-остров (A↔B), недостижимый от roots — счётчик ссылок слеп.
    DeadIsland,
    /// M7: `#[tauri::command]` без имени в `generate_handler!` (хвост `::` учтён).
    UnregisteredTauriCmd,
    /// M7: зарегистрированная команда без `invoke()` на фронте (cross-repo).
    UninvokedTauriCmd,
    /// Все cfg-ветки тела безусловно Err/todo!/panic! (`set_api_key`; НЕ install_or_update).
    ErrorOnlyStub,
    /// `pub fn` с пустым телом (`set_app_data_dir_name`).
    EmptyNoopPub,
    /// Параметр тут же затеняется константой (`kv_quant_*` в api/chat.rs).
    ShadowedConstParam,
    /// M3: pub-кластер без живых внешних потребителей (cross-repo проверен).
    DeadPubCluster,
    /// M2: `#[allow(dead_code)]`-кластер с размером в строках.
    AllowDeadCodeCluster,
    /// M8: dep не используется в своём крейте/пакете (per-crate/per-package).
    UnusedDep,
    /// Элемент реестра/enum скрыт политикой хоста (`"9router:"` → `9router`).
    RegistryLiveness,
    /// `const bool = false` / `if false` / feature без объявления в Cargo.toml.
    DeadFlag,
    /// `#[serde(default)]`-поле, которое только сбрасывается (retired config field).
    RetiredConfigField,
    /// Р: владелец пометил retired в scope.
    OwnerRetired,
    /// Т: кластер, достижимый только из тестов.
    TestOnlyCluster,
    /// К: имя подпало под advisory-паттерн (experiment/probe/scratch/legacy/...).
    #[default]
    AdvisoryName,
}

/// Тип доказательства в `evidence[]` — агенту видно, чем именно измерено.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Definition,
    Reference,
    TestReference,
    HostReference,
    RegistryEntry,
    Config,
    BuildScript,
    KeepHit,
    GeneratedReference,
    ParseError,
    DynamicHazard,
}

/// Диапазон строк в файле (1-based, включительно; `end_line >= start_line`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Span {
    pub file: String,
    pub start_line: u32,
    pub end_line: u32,
}

impl Span {
    pub fn new(file: impl Into<String>, start_line: u32, end_line: u32) -> Self {
        Self { file: file.into(), start_line, end_line }
    }
}

/// Одно доказательство находки (`file:line` + чем измерено).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    pub kind: EvidenceKind,
    pub file: String,
    /// 0 = доказательство уровня файла (не привязано к строке).
    pub line: u32,
    pub detail: String,
}

/// Уровень риска правки (ТЗ §3.2-2: живые упоминания — риск, не строка рейтинга).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    #[default]
    High,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Risk {
    pub level: RiskLevel,
    pub shared_count: u64,
    pub has_pub_api: bool,
    pub has_host_refs: bool,
}

/// Строки кандидата (ТЗ §3.2-2 / codelore #338): все — по sweep-line UNION
/// непересекающихся интервалов, никакого суммирования перекрывающихся span.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LineStats {
    /// Физические боевые строки, уникальные для файла (под `git diff`).
    pub exclusive_prod: u64,
    /// Те же span'ы без пустых/комментариев (SLOC).
    pub exclusive_prod_sloc: u64,
    /// Строки только тестового кода (в рейтинге — тай-брейк).
    pub exclusive_test: u64,
    /// Живые функции с остаточными упоминаниями pruned-узлов (риск, НЕ рейтинг).
    pub shared_edits: u64,
    pub docs: u64,
    pub generated: u64,
    /// Строки, чья классификация неоднозначна (weak/ambiguous).
    pub ambiguous: u64,
}

/// Кандидат на выпил — единица рейтинга Top-N.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct Candidate {
    /// Стабильный id (`kind:символ@путь`) — для keep/baseline/diff между прогонами.
    pub id: String,
    pub confidence: Confidence,
    pub kind: CandidateKind,
    pub label: String,
    /// Человекочитаемое «почему» — правило владельца: находка обязана объясняться.
    pub reason: String,
    pub lines: LineStats,
    /// % от `base_lines.prod` (измеренная база, не догадка).
    pub pct_of_prod: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclusive_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclusive_spans: Vec<Span>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_sites: Vec<Span>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub freed_deps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_touch_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep_hits: Vec<String>,
    #[serde(default)]
    pub risk: Risk,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<Evidence>,
}

/// Измеренная база строк — обязательна в отчёте и text-рендере (правило «% от базы»).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BaseLines {
    pub prod: u64,
    pub tests: u64,
    pub docs: u64,
    pub generated: u64,
    pub config: u64,
    pub total: u64,
}

/// Нетривиальная SCC (цикл) в prod-коде, найденная Tarjan'ом (petgraph).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Cycle {
    /// Отсортированные id узлов компоненты.
    pub nodes: Vec<String>,
}

/// Stale `keep`: якорь больше ничего не матчит (ТЗ §3.2-3) — долг спрятать нельзя.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct UnresolvedTarget {
    pub anchor: String,
    pub reason: String,
}

/// «Проверка не состоялась» — честный класс, отдельный от успеха (фикс P0-4):
/// нет бинаря external-тула, файл > cap, ошибка парсера, нет related_roots и т.п.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Unchecked {
    pub check: String,
    pub reason: String,
}

/// Контекст режима `--what-if` (полный разрез уходит в `candidates[]`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct WhatIf {
    pub target: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep_hits: Vec<String>,
}

/// Корневой JSON-отчёт `agent-tools audit --json` (SSOT, schema = 1).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AuditReport {
    pub schema: u32,
    pub root: String,
    pub src: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_roots: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_file: Option<String>,
    /// Путь до найденного Cargo.lock (в т.ч. вверх по workspace) или null с unchecked-записью.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_lock: Option<String>,
    pub tool_version: String,
    pub base_lines: BaseLines,
    /// Плоские счётчики M1–M13 (ключи вида `m7.unregistered`), сортированы BTreeMap'ой.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metrics: BTreeMap<String, u64>,
    /// Детали секций M1–M12 (произвольные JSON-тела, отсортированы по ключу).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<Candidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub what_if: Option<WhatIf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cycles: Vec<Cycle>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_targets: Vec<UnresolvedTarget>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unchecked: Vec<Unchecked>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Опционален: для побайтовой детерминизации два прогона сравниваются БЕЗ него.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_ms: Option<u64>,
}

impl Default for AuditReport {
    /// Пустой отчёт с АКТУАЛЬНЫМИ schema/tool_version (derive(Default) дал бы schema=0).
    fn default() -> Self {
        Self {
            schema: SCHEMA_VERSION,
            root: String::new(),
            src: String::new(),
            related_roots: Vec::new(),
            policy_file: None,
            scope_file: None,
            cargo_lock: None,
            tool_version: tool_version(),
            base_lines: BaseLines::default(),
            metrics: BTreeMap::new(),
            details: BTreeMap::new(),
            candidates: Vec::new(),
            what_if: None,
            cycles: Vec::new(),
            unresolved_targets: Vec::new(),
            unchecked: Vec::new(),
            warnings: Vec::new(),
            timing_ms: None,
        }
    }
}

impl AuditReport {
    /// Отчёт с актуальными schema/tool_version.
    pub fn new(root: impl Into<String>, src: impl Into<String>) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            root: root.into(),
            src: src.into(),
            tool_version: tool_version(),
            ..Self::default()
        }
    }
}
