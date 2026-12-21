//! `policy.toml` + `scopes/<repo>.toml` — SSOT-конфиги аудита (ТЗ спеца v2.1 §4.2).
//!
//! Оба конфига — `#[serde(deny_unknown_fields)]`: любое неизвестное поле, неверная схема
//! или нарушение правил `keep` — это `PolicyError` (L0-обёртка отображает её в exit 2).
//! Молчаливое игнорирование опечатки в конфиге запрещено: иначе гейт «зелёный» по пустым
//! правилам (это и был класс P0-4 в Python-версии).

use crate::model::SCHEMA_VERSION;
use globset::Glob;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("не читается {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("не парсится TOML {path}: {source}")]
    Parse {
        path: String,
        #[source]
        source: toml::de::Error,
    },
    #[error("невалидный {context}: {detail}")]
    Invalid { context: String, detail: String },
}

fn invalid(context: impl Into<String>, detail: impl Into<String>) -> PolicyError {
    PolicyError::Invalid {
        context: context.into(),
        detail: detail.into(),
    }
}

/// Общие правила аудита (`scripts/code-audit/policy.toml`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub schema: u32,
    /// Имена каталогов-мусора (НЕ глобы, без `/` и `*`). ВАЖНО: без `bin`/`gen`/`tasks`/
    /// `archive`/`temp` — `src/bin/*.rs` легитимные Cargo-таргеты, `gen` = generated.
    #[serde(default)]
    pub skip_dirs: Vec<String>,
    /// Глобы сгенерированного: индексируются только для `generated_lines`,
    /// НИКОГДА не доказывают живость (M3/M10/M11/M13).
    #[serde(default)]
    pub generated_globs: Vec<String>,
    /// Узкие глобы тестов (inline `#[cfg(test)]` — отдельно, на уровне AST).
    #[serde(default)]
    pub test_globs: Vec<String>,
    /// Имена реестров/флагов, отключённых политикой хоста (Tier 2 «С»).
    #[serde(default)]
    pub policy_disable_name_patterns: Vec<String>,
    /// Advisory-паттерны имён (Tier 4 «К», никогда не роняет гейт).
    #[serde(default)]
    pub advisory_name_patterns: Vec<String>,
    /// Детекторы заглушек (error-only / empty no-op / shadowed const param).
    #[serde(default = "default_true")]
    pub stub_checks: bool,
    /// Файлы больше лимита не читаются, но и НЕ пропускаются молча — пишутся в `unchecked[]`.
    #[serde(default = "default_max_file_bytes")]
    pub max_file_bytes: u64,
}

fn default_true() -> bool {
    true
}

fn default_max_file_bytes() -> u64 {
    4 * 1024 * 1024
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            schema: SCHEMA_VERSION,
            skip_dirs: Vec::new(),
            generated_globs: Vec::new(),
            test_globs: Vec::new(),
            policy_disable_name_patterns: Vec::new(),
            advisory_name_patterns: Vec::new(),
            stub_checks: true,
            max_file_bytes: default_max_file_bytes(),
        }
    }
}

impl Policy {
    /// Полная валидация: схема, глобы, имена skip-каталогов.
    pub fn validate(&self, context: &str) -> Result<(), PolicyError> {
        if self.schema != SCHEMA_VERSION {
            return Err(invalid(
                context,
                format!("schema должен быть {SCHEMA_VERSION}, получен {}", self.schema),
            ));
        }
        for dir in &self.skip_dirs {
            if dir.is_empty() || dir.contains('/') || dir.contains('\\') || dir.contains('*') {
                return Err(invalid(
                    context,
                    format!(
                        "skip_dirs: {dir:?} должен быть простым именем каталога (без /, \\, *)"
                    ),
                ));
            }
        }
        check_globs(context, "generated_globs", &self.generated_globs)?;
        check_globs(context, "test_globs", &self.test_globs)?;
        if self.max_file_bytes == 0 {
            return Err(invalid(context, "max_file_bytes должен быть > 0"));
        }
        Ok(())
    }
}

fn check_globs(context: &str, field: &str, globs: &[String]) -> Result<(), PolicyError> {
    for glob in globs {
        Glob::new(glob).map_err(|e| {
            invalid(
                context,
                format!("{field}: невалидный glob {glob:?}: {e}"),
            )
        })?;
    }
    Ok(())
}

/// Стабильный якорь `keep`/`retired`: `path` + ровно один из `symbol | contains`.
/// `file:line` запрещён — строка сдвинется при первой правке и якорь протухнет молча.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    /// Путь относительно корня репозитория.
    pub path: String,
    /// Точное имя символа (квалифицированное — `RouterId::NineRouter`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Подстрока в файле (когда символа нет: конфиг, реестр, строковый ключ).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,
    /// Почему оставляем — обязательно (нельзя прятать долг без объяснения).
    pub reason: String,
    /// Когда/каким коммитом якорь появился — обязательно (для ревизии долга).
    pub since: String,
}

impl Anchor {
    pub fn validate(&self, context: &str) -> Result<(), PolicyError> {
        match (&self.symbol, &self.contains) {
            (Some(_), None) | (None, Some(_)) => {}
            (Some(_), Some(_)) => {
                return Err(invalid(
                    context,
                    "заданы и symbol, и contains — нужен ровно один",
                ))
            }
            (None, None) => return Err(invalid(context, "нужен symbol или contains")),
        }
        if self.path.trim().is_empty() {
            return Err(invalid(context, "path обязателен"));
        }
        if path_has_line_suffix(&self.path) {
            return Err(invalid(
                context,
                format!(
                    "путь {:?} содержит file:line — запрещено, якорь должен быть стабильным",
                    self.path
                ),
            ));
        }
        if self.reason.trim().is_empty() {
            return Err(invalid(context, "reason обязателен"));
        }
        if self.since.trim().is_empty() {
            return Err(invalid(context, "since обязателен (дата/commit появления якоря)"));
        }
        if let Some(sym) = &self.symbol {
            if sym.trim().is_empty() {
                return Err(invalid(context, "symbol не может быть пустым"));
            }
        }
        if let Some(needle) = &self.contains {
            if needle.trim().is_empty() {
                return Err(invalid(context, "contains не может быть пустым"));
            }
        }
        Ok(())
    }
}

/// `:` + цифра где угодно в пути — попытка записать `file:line`.
fn path_has_line_suffix(path: &str) -> bool {
    path.match_indices(':')
        .any(|(i, _)| path[i + 1..].chars().next().is_some_and(|c| c.is_ascii_digit()))
}

/// Решения по конкретному репозиторию (`scripts/code-audit/scopes/<repo>.toml`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub schema: u32,
    pub project: String,
    /// Другие репозитории для cross-repo: защита pub API, HIDDEN/DISABLED, host_touch_files.
    #[serde(default)]
    pub related_roots: Vec<String>,
    /// Библиотека с неизвестными внешними потребителями: потолок уверенности `К`
    /// для dead_pub_cluster (нельзя доказать мёртвость чужого API).
    #[serde(default)]
    pub public_api: bool,
    /// Deps, «используемые» неявно (build.rs, proc-macro, feature-unification) —
    /// аналог `ignored` в cargo-machete; НЕ считаются мусором.
    #[serde(default)]
    pub dep_ignored: Vec<String>,
    #[serde(default)]
    pub keep: Vec<Anchor>,
    /// Только для ручного `--what-if`/трекинга долга, НЕ для слепого backtest.
    #[serde(default)]
    pub retired: Vec<Anchor>,
}

impl Scope {
    pub fn validate(&self, context: &str) -> Result<(), PolicyError> {
        if self.schema != SCHEMA_VERSION {
            return Err(invalid(
                context,
                format!("schema должен быть {SCHEMA_VERSION}, получен {}", self.schema),
            ));
        }
        if self.project.trim().is_empty() {
            return Err(invalid(context, "project обязателен"));
        }
        for (i, anchor) in self.keep.iter().enumerate() {
            anchor.validate(&format!("{context}: keep[{i}]"))?;
        }
        for (i, anchor) in self.retired.iter().enumerate() {
            anchor.validate(&format!("{context}: retired[{i}]"))?;
        }
        Ok(())
    }
}

/// Прочитать и провалидировать `policy.toml`.
pub fn load_policy(path: &Path) -> Result<Policy, PolicyError> {
    let context = path.display().to_string();
    let text = std::fs::read_to_string(path).map_err(|source| PolicyError::Io {
        path: context.clone(),
        source,
    })?;
    let policy: Policy = toml::from_str(&text).map_err(|source| PolicyError::Parse {
        path: context.clone(),
        source,
    })?;
    policy.validate(&context)?;
    Ok(policy)
}

/// Прочитать и провалидировать `scopes/<repo>.toml`.
pub fn load_scope(path: &Path) -> Result<Scope, PolicyError> {
    let context = path.display().to_string();
    let text = std::fs::read_to_string(path).map_err(|source| PolicyError::Io {
        path: context.clone(),
        source,
    })?;
    let scope: Scope = toml::from_str(&text).map_err(|source| PolicyError::Parse {
        path: context.clone(),
        source,
    })?;
    scope.validate(&context)?;
    Ok(scope)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy_toml(extra: &str) -> String {
        format!(
            "schema = 1\nskip_dirs = [\"target\"]\ngenerated_globs = [\"**/dist/**\"]\n\
             test_globs = [\"**/*.test.ts\"]\n{extra}"
        )
    }

    #[test]
    fn policy_valid_parses() {
        let p: Policy = toml::from_str(&policy_toml("stub_checks = false\n")).unwrap();
        p.validate("test").unwrap();
        assert!(!p.stub_checks);
        assert_eq!(p.max_file_bytes, 4 * 1024 * 1024);
    }

    #[test]
    fn policy_unknown_field_rejected() {
        let err = toml::from_str::<Policy>(&policy_toml("unknown_key = 1\n")).unwrap_err();
        assert!(err.to_string().contains("unknown"), "got: {err}");
    }

    #[test]
    fn policy_bad_glob_rejected() {
        let mut p = Policy::default();
        p.generated_globs.push("**/[".into());
        let err = p.validate("test").unwrap_err();
        assert!(err.to_string().contains("glob"), "got: {err}");
    }

    #[test]
    fn policy_skip_dir_must_be_plain_name() {
        let mut p = Policy::default();
        p.skip_dirs.push("src/bin".into());
        assert!(p.validate("test").is_err());
    }

    #[test]
    fn policy_wrong_schema_rejected() {
        let mut p = Policy::default();
        p.schema = 2;
        assert!(p.validate("test").is_err());
    }

    #[test]
    fn anchor_requires_exactly_one_selector() {
        let base = Anchor {
            path: "src/lib.rs".into(),
            symbol: None,
            contains: None,
            reason: "нужен".into(),
            since: "21.12.26".into(),
        };
        assert!(base.validate("keep[0]").is_err());

        let both = Anchor { symbol: Some("foo".into()), contains: Some("foo".into()), ..base.clone() };
        assert!(both.validate("keep[0]").is_err());

        let ok = Anchor { symbol: Some("foo".into()), ..base };
        ok.validate("keep[0]").unwrap();
    }

    #[test]
    fn anchor_rejects_file_line_and_missing_reason() {
        let file_line = Anchor {
            path: "src/lib.rs:42".into(),
            symbol: Some("foo".into()),
            contains: None,
            reason: "r".into(),
            since: "s".into(),
        };
        let err = file_line.validate("keep[0]").unwrap_err();
        assert!(err.to_string().contains("file:line"), "got: {err}");

        let no_reason = Anchor { path: "src/lib.rs".into(), reason: "  ".into(), ..file_line };
        assert!(no_reason.validate("keep[0]").is_err());
    }

    #[test]
    fn scope_parses_with_keep_and_deny_unknown() {
        let text = r#"
schema = 1
project = "demo"
related_roots = ["../host"]
public_api = false
dep_ignored = ["build-helper"]

[[keep]]
path = "src/lib.rs"
symbol = "public_api_used_by_host"
reason = "вызывается из host"
since = "21.12.26"
"#;
        let scope: Scope = toml::from_str(text).unwrap();
        scope.validate("scope").unwrap();
        assert_eq!(scope.keep.len(), 1);

        let bad = format!("{text}\nextra = true\n");
        assert!(toml::from_str::<Scope>(&bad).is_err());
    }
}