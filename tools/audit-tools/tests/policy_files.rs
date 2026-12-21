//! Гейт этапа 0: реальные SSOT-конфиги валидны, а ignore-паттерны `jscpd.json`/`knip.json`
//! согласованы с `policy.toml` (ТЗ спеца: «две копии правды» запрещены).

use audit_tools::policy::{load_policy, load_scope, Policy};
use std::path::PathBuf;

fn scripts_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/code-audit")
}

/// `**/dist/**` -> `dist`, `**/*.d.ts` -> `*.d.ts`.
fn normalize(pattern: &str) -> String {
    pattern
        .trim_start_matches("**/")
        .trim_end_matches("/**")
        .to_string()
}

/// Файловый шаблон (есть расширение) или имя каталога (нет точки, кроме ведущей).
fn is_file_pattern(core: &str) -> bool {
    core.trim_start_matches('.').contains('.')
}

fn covered(policy: &Policy, pattern: &str) -> bool {
    let core = normalize(pattern);
    if is_file_pattern(&core) {
        return policy
            .generated_globs
            .iter()
            .any(|g| normalize(g) == core);
    }
    policy.skip_dirs.iter().any(|d| d == &core)
        || policy
            .generated_globs
            .iter()
            .any(|g| normalize(g).split('/').any(|seg| seg == core))
}

#[test]
fn real_policy_is_valid() {
    let policy = load_policy(&scripts_dir().join("policy.toml")).expect("policy.toml валиден");
    assert_eq!(policy.schema, 1);
    assert!(policy.stub_checks);
    assert!(policy.max_file_bytes > 0);

    // Регрессия P2-1: эти каталоги НЕЛЬЗЯ прятать в skip_dirs.
    for bad in ["bin", "gen", "tasks", "archive", "temp"] {
        assert!(
            !policy.skip_dirs.iter().any(|d| d == bad),
            "{bad:?} не должен быть в skip_dirs (ТЗ v2.1 §4.2)"
        );
    }
    // Обязательный минимум для generated/test.
    for glob in ["**/dist-js/**", "**/api-iife.js", "**/*.d.ts"] {
        assert!(
            policy.generated_globs.iter().any(|g| g == glob),
            "generated_globs должен содержать {glob}"
        );
    }
    for glob in ["**/tests/**", "**/*tests.rs", "**/*.test.ts", "**/*.spec.*"] {
        assert!(
            policy.test_globs.iter().any(|g| g == glob),
            "test_globs должен содержать {glob}"
        );
    }
}

#[test]
fn jscpd_ignore_is_covered_by_policy() {
    let policy = load_policy(&scripts_dir().join("policy.toml")).unwrap();
    let raw = std::fs::read_to_string(scripts_dir().join("jscpd.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let ignore = json["ignore"].as_array().expect("jscpd.ignore — массив");
    assert!(!ignore.is_empty());
    for pat in ignore {
        let pat = pat.as_str().unwrap();
        assert!(covered(&policy, pat), "jscpd ignore {pat:?} не покрыт policy.toml");
    }
}

#[test]
fn knip_ignore_is_covered_by_policy() {
    let policy = load_policy(&scripts_dir().join("policy.toml")).unwrap();
    let raw = std::fs::read_to_string(scripts_dir().join("knip.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let ignore = json["ignore"].as_array().expect("knip.ignore — массив");
    assert!(!ignore.is_empty());

    // JS-тулы законно не смотрят в Rust/Tauri-каталоги и служебные папки агента:
    // их покрывает сам audit (Rust-парсеры), а не policy «generated/skip».
    const TOOL_SCOPE_EXEMPT: &[&str] = &["src-tauri", ".opencode"];
    for pat in ignore {
        let pat = pat.as_str().unwrap();
        let core = normalize(pat);
        assert!(
            covered(&policy, pat) || TOOL_SCOPE_EXEMPT.contains(&core.as_str()),
            "knip ignore {pat:?} не покрыт policy.toml и не в списке tool-scope исключений"
        );
    }
}

#[test]
fn king_orch_scope_is_valid() {
    let scope = load_scope(&scripts_dir().join("scopes/king_orch_3.toml")).expect("scope валиден");
    assert_eq!(scope.schema, 1);
    assert_eq!(scope.project, "king_orch_3");
    assert!(!scope.public_api);
    assert!(scope.keep.is_empty(), "keep начинается пустым — долг не прячем заранее");
}