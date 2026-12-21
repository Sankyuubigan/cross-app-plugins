//! Внутренний IR извлечения фактов (НЕ часть отчётной схемы).
//!
//! Модель намеренно «плоская»: экстракторы складывают сюда всё, что увидели,
//! а этап 3 (граф) и этап 4 (discovery) решают, что из этого — кандидат.
//! Все коллекции отсортированы по позиции в файле — детерминизм JSON/текста.

use crate::model::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileLang {
    Rust,
    TypeScript,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Behavior {
    /// Есть хоть один реальный эффект (вызовы, присваивания, Ok(()) и т.п.).
    Real,
    /// Все ветки безусловно `Err(..)`.
    ErrorOnly,
    /// Тело пустое / только `()`.
    Empty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StubKind {
    ErrorOnly,
    EmptyNoop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    Path,
    Call,
    Method,
    Type,
    Macro,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameRef {
    /// Полный путь как в исходнике (`crate::x::y`), для отчёта.
    pub path: String,
    /// Последний сегмент — по нему этап 3 связывает символы.
    pub name: String,
    pub span: Span,
    pub kind: RefKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModDecl {
    pub name: String,
    pub span: Span,
    pub is_pub: bool,
    pub cfg: Vec<String>,
    /// `#[path = "..."]` (в т.ч. inline `mod x { ... }` — None).
    pub path_attr: Option<String>,
    pub inline: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseDecl {
    /// Развёрнутые пути: `use a::{b, c}` → ["a::b", "a::c"].
    pub paths: Vec<String>,
    pub span: Span,
    pub is_pub: bool,
    pub cfg: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FnDef {
    pub name: String,
    pub span: Span,
    pub cfg: Vec<String>,
    pub is_pub: bool,
    /// Последние сегменты путей атрибутов: `tauri::command` → "command".
    pub attrs: Vec<String>,
    pub behavior: Behavior,
    /// Заполняется `finalize_stubs` после группировки cfg-вариантов.
    pub stub: Option<StubKind>,
    /// Параметры, перекрытые `let <param> = ...` в теле (M10 shadowed const param).
    pub shadowed_params: Vec<String>,
    pub in_impl: Option<String>,
    pub is_test: bool,
    /// `#[allow(dead_code)]` на самой fn/методе (M2: сайт глушителя + размер).
    pub allow_dead_code: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstDef {
    pub name: String,
    pub span: Span,
    pub cfg: Vec<String>,
    pub is_pub: bool,
    /// Строковые литералы внутри значения (для реестров HIDDEN_*).
    pub strings: Vec<String>,
    /// `const X: bool = false` — `dead_flag` (Tier 2 «С»).
    pub bool_value: Option<bool>,
    /// Элементы array-литерала (`ROUTERS: &[RouterSpec]`): свои строки и пути,
    /// чтобы связать ключ реестра (`"9router"`) с вариантом (`RouterKind::NodeBundle`).
    pub items: Vec<ConstItem>,
    pub allow_dead_code: bool,
}

/// Элемент array-константы: строки + имена путей, встреченные внутри.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstItem {
    pub span: Span,
    pub strings: Vec<String>,
    pub paths: Vec<String>,
}

/// `if`-ветка, привязанная к варианту enum (`if !id.is_native_gateway() { node-код }`).
/// Нужна M13: кластер «9router-only» считается по рёбрам из variant-веток.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CondSpan {
    /// Текст условия (пути и имена методов) — сопоставляется с именем варианта.
    pub cond: String,
    pub then_span: Span,
    pub else_span: Option<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumDef {
    pub name: String,
    pub span: Span,
    pub cfg: Vec<String>,
    pub is_pub: bool,
    pub non_exhaustive: bool,
    pub variants: Vec<String>,
    pub allow_dead_code: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemDef {
    pub name: String,
    pub span: Span,
    pub cfg: Vec<String>,
    pub is_pub: bool,
    pub allow_dead_code: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImplDef {
    pub self_ty: String,
    pub trait_: Option<String>,
    pub span: Span,
    pub cfg: Vec<String>,
    pub allow_dead_code: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatAlt {
    /// Полный путь варианта (`RouterKind::NineRouter`), если это путь.
    pub path: Option<String>,
    /// Связывание (`v`, `Foo { field }` → field).
    pub bindings: Vec<String>,
    pub wildcard: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchArm {
    /// OR-паттерн развёрнут в альтернативы (удалять можно только все сразу).
    pub alternatives: Vec<PatAlt>,
    pub span: Span,
    pub fn_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HazardKind {
    /// `include!`/`include_str!`/`include_bytes!` — границы файла прозрачны.
    Include,
    /// `macro_rules!` — раскрытие может ссылаться на что угодно.
    MacroRules,
    /// Не-литеральный `import()`/`require()`.
    DynamicImport,
    /// Не удалось разобрать/резолвить конструкцию.
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hazard {
    pub kind: HazardKind,
    pub detail: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RustFacts {
    pub fns: Vec<FnDef>,
    pub mods: Vec<ModDecl>,
    pub uses: Vec<UseDecl>,
    pub consts: Vec<ConstDef>,
    pub enums: Vec<EnumDef>,
    pub structs: Vec<ItemDef>,
    pub traits: Vec<ItemDef>,
    pub impls: Vec<ImplDef>,
    pub match_arms: Vec<MatchArm>,
    /// `if`-ветки с условием на вариант enum (для M13 registry liveness).
    pub conds: Vec<CondSpan>,
    /// Команды из `tauri::generate_handler![...]`.
    pub handler_commands: Vec<String>,
    pub hazards: Vec<Hazard>,
    pub refs: Vec<NameRef>,
    pub parse_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TsImported {
    Named(String),
    Default,
    Namespace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsImport {
    pub module: String,
    pub imported: TsImported,
    pub local: String,
    pub span: Span,
    pub is_type: bool,
    /// Есть ли resolved-ссылка на локальное имя (неиспользуемый импорт не спасает).
    pub used: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TsDefKind {
    Function,
    Class,
    Variable,
    Interface,
    TypeAlias,
    Enum,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsDef {
    pub name: String,
    pub span: Span,
    pub kind: TsDefKind,
    pub exported: bool,
    /// Строковые литералы инициализатора (для реестров `HIDDEN_*`).
    pub strings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvokeCall {
    /// `plugin:mini|set_api_key` → plugin=Some("mini"), command="set_api_key".
    pub plugin: Option<String>,
    pub command: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TsFacts {
    /// Все экспортируемые имена (`export const/function/...`, `export { a, b }`,
    /// `export { x } from ...`) из oxc ModuleRecord — для M11.
    pub exports: Vec<String>,
    pub imports: Vec<TsImport>,
    pub defs: Vec<TsDef>,
    pub invokes: Vec<InvokeCall>,
    pub hazards: Vec<Hazard>,
    pub parse_error: Option<String>,
}

/// Факты одного файла; заполнен ровно один из `rust`/`ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFacts {
    pub rel: String,
    pub lang: FileLang,
    pub rust: Option<RustFacts>,
    pub ts: Option<TsFacts>,
}

impl FileFacts {
    pub fn is_rust(&self) -> bool {
        self.lang == FileLang::Rust
    }

    pub fn is_ts(&self) -> bool {
        self.lang == FileLang::TypeScript
    }
}

/// Мультимножество ссылок: BTreeMap для детерминированного обхода.
pub type RefIndex = std::collections::BTreeMap<String, Vec<NameRef>>;