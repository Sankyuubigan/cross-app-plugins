//! Сквозные тесты L0-обёртки `agent-tools audit` (ТЗ v2.1 этап 6):
//! проброс в L1 `audit-tools`, справка, коды возврата 0/1/2.

use std::path::PathBuf;
use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_agent-tools"))
}

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../audit-tools/tests/fixtures/mini")
}

fn policy() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/code-audit/policy.toml")
}

fn tmp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "agent_tools_audit_e2e_{tag}_{}_{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("tmp dir");
    dir
}

fn run(args: &[&str]) -> (i32, String, String) {
    let out = bin().args(args).output().expect("spawn agent-tools");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn audit_help_and_gate_help() {
    let (code, stdout, _) = run(&["audit", "--help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("audit-tools"), "{stdout}");

    let (code, stdout, _) = run(&["audit", "gate", "--help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("baseline.json"), "{stdout}");
}

#[test]
fn audit_report_json_from_wrapper() {
    let fx = fixture();
    let pol = policy();
    let (code, stdout, stderr) = run(&[
        "audit",
        "--root",
        fx.to_str().unwrap(),
        "--policy",
        pol.to_str().unwrap(),
        "--no-cache",
        "--top",
        "3",
        "--json",
    ]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("JSON отчёта");
    assert_eq!(v["schema"], 1);
    assert!(v.get("timing_ms").is_none());
}

#[test]
fn audit_gate_exit_codes_0_1_2() {
    let dir = tmp_dir("gate");
    let baseline = dir.join("baseline.json");
    let fx = fixture();
    let pol = policy();
    let base = [
        "audit",
        "gate",
        "--root",
        fx.to_str().unwrap(),
        "--policy",
        pol.to_str().unwrap(),
        "--baseline",
        baseline.to_str().unwrap(),
        "--no-cache",
    ];

    // Нормы нет → exit 1 (регрессия/первый прогон).
    let out = bin().args(base).output().unwrap();
    assert_eq!(out.status.code(), Some(1));

    // --update → exit 0, норма записана.
    let out = bin().args(base).arg("--update").output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));

    // Сверка с нормой → exit 0.
    let out = bin().args(base).arg("--json").output().unwrap();
    assert_eq!(out.status.code(), Some(0));

    // Битый baseline → exit 2.
    std::fs::write(&baseline, "{битый").unwrap();
    let out = bin().args(base).output().unwrap();
    assert_eq!(out.status.code(), Some(2));

    // Неизвестный флаг → exit 2 (ошибка ввода).
    let out = bin().args(["audit", "--нет-такого-флага"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}
