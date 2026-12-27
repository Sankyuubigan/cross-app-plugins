//! Негативные и позитивные тесты `audit gate` (ТЗ v2.1 этап 6):
//! без wipeout baseline, keep_count/tier1/tier2 → exit 1, Tier 3 advisory,
//! SKIP → unchecked[], детерминизм JSON, коды возврата 0/1/2.

use audit_tools::cli::AuditOptions;
use audit_tools::gate::{
    parse_gate_args, render_gate_json, run_gate_collect, GateOptions,
};
use serde_json::Value;
use std::path::{Path, PathBuf};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
}

fn policy_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/code-audit/policy.toml")
}

/// Изолированный временный каталог с гарантированной очисткой (Drop).
///
/// Имя уникально: pid + атомарный счётчик + наносы — параллельные прогоны
/// и повторные запуски не пересекаются; каталог удаляется даже при панике теста.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "audit_gate_test_{tag}_{}_{}_{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
            nanos
        ));
        std::fs::create_dir_all(&dir).expect("tmp dir");
        Self(dir)
    }
}

impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Ошибка очистки не должна глотаться молча — но и не должна
        // подменять результат теста.
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            eprintln!("audit_gate_test: не удалён {}: {e}", self.0.display());
        }
    }
}

fn tmp_dir(tag: &str) -> TempDir {
    TempDir::new(tag)
}

fn gate_opts(root: &Path, baseline: &Path) -> GateOptions {
    GateOptions {
        audit: AuditOptions {
            root: root.to_path_buf(),
            policy_path: Some(policy_path()),
            no_cache: true,
            ..AuditOptions::default()
        },
        baseline: Some(baseline.to_path_buf()),
        ..GateOptions::default()
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).expect("baseline read")).expect("json")
}

fn write_json(path: &Path, value: &Value) {
    std::fs::write(path, serde_json::to_string_pretty(value).unwrap() + "\n").unwrap();
}

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir(&from, &to);
        } else {
            std::fs::copy(&from, &to).unwrap();
        }
    }
}

fn status_of<'a>(
    report: &'a audit_tools::gate::GateReport,
    key: &str,
) -> &'a str {
    report
        .results
        .iter()
        .find(|r| r.key == key)
        .map(|r| r.status.as_str())
        .unwrap_or("<нет>")
}

#[test]
fn update_only_audit_preserves_other_checks_and_other_repos() {
    let dir = tmp_dir("update");
    let baseline = dir.join("baseline.json");
    write_json(
        &baseline,
        &serde_json::json!({
            "other_repo": { "deny.vulnerability": 41 },
            "mini": {
                "M1.файлы-сироты": 99,
                "M4.дубли-тел": 3,
                "deny.vulnerability": 7,
                "deny.предупр.всего": 2,
                "knip.Unused exports": 3,
                "jscpd.клоны": 5
            }
        }),
    );

    let mut opts = gate_opts(&fixture(), &baseline);
    opts.update = true;
    opts.only = vec!["audit".into()];
    let outcome = run_gate_collect(&opts).expect("gate update");
    assert_eq!(outcome.exit_code, 0);
    assert!(outcome.report.updated);

    let data = read_json(&baseline);
    // Фикс wipeout: чужие проверки и чужой репозиторий не тронуты.
    assert_eq!(data["other_repo"]["deny.vulnerability"], 41);
    let mini = &data["mini"];
    assert_eq!(mini["deny.vulnerability"], 7);
    assert_eq!(mini["deny.предупр.всего"], 2);
    assert_eq!(mini["knip.Unused exports"], 3);
    assert_eq!(mini["jscpd.клоны"], 5);
    // audit-владелец перезаписан текущими числами…
    assert_eq!(mini["M1.файлы-сироты"], 2);
    assert_eq!(mini["audit.keep_count"], 0);
    assert_eq!(mini["audit.M8.unused"], 1);
    assert!(mini["audit.tier1"].as_u64().unwrap() > 0);
    // …а явно пропущенный M4 сохранил старую норму (Python-совместимость).
    assert_eq!(mini["M4.дубли-тел"], 3);
}

#[test]
fn keep_count_growth_exits_1() {
    let dir = tmp_dir("keep");
    let baseline = dir.join("baseline.json");
    let mut opts = gate_opts(&fixture(), &baseline);
    opts.update = true;
    assert_eq!(run_gate_collect(&opts).unwrap().exit_code, 0);

    // Добавили keep-якорь → keep_count 0→1 → exit 1.
    let scope = dir.join("scope.toml");
    std::fs::write(
        &scope,
        "schema = 1\nproject = \"mini\"\n\n[[keep]]\npath = \"web/src/dead.ts\"\ncontains = \"dead\"\nreason = \"тест\"\nsince = \"21.12.26\"\n",
    )
    .unwrap();
    let mut opts = gate_opts(&fixture(), &baseline);
    opts.audit.scope_path = Some(scope);
    let outcome = run_gate_collect(&opts).unwrap();
    assert_eq!(outcome.exit_code, 1, "рост keep_count — регрессия");
    assert!(outcome.report.regressions >= 1);
    assert_eq!(status_of(&outcome.report, "audit.keep_count"), "worse");
    assert_eq!(outcome.report.current["audit.keep_count"], 1);
}

#[test]
fn tier1_tier2_growth_exits_1_and_tier3_is_advisory_by_default() {
    let dir = tmp_dir("tiers");
    let baseline = dir.join("baseline.json");
    let mut opts = gate_opts(&fixture(), &baseline);
    opts.update = true;
    assert_eq!(run_gate_collect(&opts).unwrap().exit_code, 0);

    // Снижаем норму tier1/tier2/tier3 → текущие числа выше нормы.
    let mut data = read_json(&baseline);
    let t1 = data["mini"]["audit.tier1"].as_u64().unwrap();
    let t2 = data["mini"]["audit.tier2"].as_u64().unwrap();
    let t3 = data["mini"]["audit.tier3"].as_u64().unwrap();
    assert!(t1 > 0 && t2 > 0 && t3 > 0, "фикстура должна иметь кандидатов всех тиров");
    data["mini"]["audit.tier1"] = Value::from(0);
    data["mini"]["audit.tier2"] = Value::from(0);
    data["mini"]["audit.tier3"] = Value::from(0);
    write_json(&baseline, &data);

    // Дефолт --gate-tiers 1,2: tier1/tier2 → exit 1, tier3 — advisory.
    let outcome = run_gate_collect(&gate_opts(&fixture(), &baseline)).unwrap();
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(status_of(&outcome.report, "audit.tier1"), "worse");
    assert_eq!(status_of(&outcome.report, "audit.tier2"), "worse");
    assert_eq!(status_of(&outcome.report, "audit.tier3"), "advisory");
    assert!(
        outcome.report.warnings.iter().any(|w| w.contains("Tier 3")),
        "Tier 3 advisory должен предупреждать: {:?}",
        outcome.report.warnings
    );

    // Возвращаем норму tier1/tier2, оставляя tier3 ниже → с 1,2 exit 0 (warn).
    let mut data = read_json(&baseline);
    data["mini"]["audit.tier1"] = Value::from(t1);
    data["mini"]["audit.tier2"] = Value::from(t2);
    write_json(&baseline, &data);
    let default_tiers = run_gate_collect(&gate_opts(&fixture(), &baseline)).unwrap();
    assert_eq!(default_tiers.exit_code, 0, "tier3 по умолчанию не гейтится");
    assert_eq!(status_of(&default_tiers.report, "audit.tier3"), "advisory");

    // С --gate-tiers 1,2,3 tier3 становится жёстким → exit 1.
    let mut opts = gate_opts(&fixture(), &baseline);
    opts.gate_tiers = vec![1, 2, 3];
    let strict = run_gate_collect(&opts).unwrap();
    assert_eq!(strict.exit_code, 1);
    assert_eq!(status_of(&strict.report, "audit.tier3"), "worse");
}

#[test]
fn skip_goes_to_unchecked_and_unknown_missing_is_regression() {
    let dir = tmp_dir("skip");
    let repo = dir.join("mini_nolock");
    copy_dir(&fixture(), &repo);
    std::fs::remove_file(repo.join("Cargo.lock")).expect("удалить Cargo.lock");
    // Регрессия изоляции: в родительском каталоге (как в %TEMP%) лежит ЧУЖОЙ
    // Cargo.lock — и даже Cargo.toml с [workspace], НЕ включающим mini_nolock.
    // Раньше find_up цеплял его, и M9 считал версии постороннего проекта.
    std::fs::write(dir.join("Cargo.lock"), "# чужой lock\n").expect("decoy lock");
    std::fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"other\"]\n",
    )
    .expect("decoy manifest");
    let baseline = dir.join("baseline.json");

    // Норма для репо без Cargo.lock (M9 и M4 не измеряются).
    let mut opts = gate_opts(&repo, &baseline);
    opts.name = Some("mini_nolock".into());
    opts.update = true;
    assert_eq!(run_gate_collect(&opts).unwrap().exit_code, 0);
    let mut data = read_json(&baseline);
    assert!(data["mini_nolock"].get("M9.версий-пакета-дубли").is_none());
    // Добавляем старые нормы для SKIP-показателей.
    data["mini_nolock"]["M9.версий-пакета-дубли"] = Value::from(0);
    data["mini_nolock"]["M4.дубли-тел"] = Value::from(3);
    write_json(&baseline, &data);

    let mut opts = gate_opts(&repo, &baseline);
    opts.name = Some("mini_nolock".into());
    let outcome = run_gate_collect(&opts).unwrap();
    assert_eq!(outcome.exit_code, 0, "явный SKIP — не регрессия");
    assert_eq!(status_of(&outcome.report, "M9.версий-пакета-дубли"), "skip");
    assert_eq!(status_of(&outcome.report, "M4.дубли-тел"), "skip");
    assert!(
        outcome
            .report
            .unchecked
            .iter()
            .any(|u| u.check == "M9.версий-пакета-дубли"),
        "SKIP обязан быть в unchecked[]: {:?}",
        outcome.report.unchecked
    );
    assert!(
        outcome
            .report
            .unchecked
            .iter()
            .any(|u| u.check == "M4.дубли-тел"),
        "M4 в unchecked[]"
    );

    // Необъяснимо пропавший показатель (в baseline есть, сейчас нет) → МОЛЧИТ → exit 1.
    let mut data = read_json(&baseline);
    data["mini_nolock"]["M77.нет-такой-метрики"] = Value::from(1);
    write_json(&baseline, &data);
    let mut opts = gate_opts(&repo, &baseline);
    opts.name = Some("mini_nolock".into());
    let outcome = run_gate_collect(&opts).unwrap();
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(status_of(&outcome.report, "M77.нет-такой-метрики"), "missing");
}

#[test]
fn gate_json_is_byte_identical_without_timing() {
    let dir = tmp_dir("det");
    let baseline = dir.join("baseline.json");
    let mut opts = gate_opts(&fixture(), &baseline);
    opts.update = true;
    assert_eq!(run_gate_collect(&opts).unwrap().exit_code, 0);

    let first = run_gate_collect(&gate_opts(&fixture(), &baseline)).unwrap();
    let second = run_gate_collect(&gate_opts(&fixture(), &baseline)).unwrap();
    assert_eq!(first.exit_code, 0);
    assert_eq!(second.exit_code, 0);
    let json1 = render_gate_json(&first.report).unwrap();
    let json2 = render_gate_json(&second.report).unwrap();
    assert_eq!(json1, json2, "два прогона gate → побайтово одинаковый JSON");
    assert!(!json1.contains("timing_ms"), "timing в гейт-JSON не пишется");
    assert!(json1.contains("\"schema\": 1"));
}

#[test]
fn first_run_without_norm_and_broken_baseline_codes() {
    let dir = tmp_dir("codes");
    let baseline = dir.join("baseline.json");
    // Нормы нет → exit 1 с подсказкой --update.
    let outcome = run_gate_collect(&gate_opts(&fixture(), &baseline)).unwrap();
    assert_eq!(outcome.exit_code, 1);
    assert!(outcome.report.notes.iter().any(|n| n.contains("--update")));

    // Битый JSON → ошибка (CLI вернёт 2).
    std::fs::write(&baseline, "{не json").unwrap();
    let err = run_gate_collect(&gate_opts(&fixture(), &baseline))
        .err()
        .expect("битый baseline");
    assert!(err.contains("повреждён"), "{err}");

    // Нечисловое значение → ошибка.
    std::fs::write(&baseline, r#"{"mini":{"M1.файлы-сироты":"abc"}}"#).unwrap();
    let err = run_gate_collect(&gate_opts(&fixture(), &baseline))
        .err()
        .expect("не число");
    assert!(err.contains("не целое число"), "{err}");

    // Кривые аргументы → ошибка парсера (CLI вернёт 2).
    assert!(parse_gate_args(&["--gate-tiers".into(), "9".into()]).is_err());
    assert!(parse_gate_args(&["--gate-tiers".into(), "abc".into()]).is_err());
    assert!(parse_gate_args(&["--baseline".into()]).is_err());
}
