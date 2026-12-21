//! Рендеры отчёта: `--json` (SSOT, schema = 1) и компактный text под бюджет агента.
//! Text НИЧЕГО не добавляет к фактам JSON — только читает `AuditReport`.

use crate::model::{AuditReport, Candidate};

const TEXT_TOP_LIMIT: usize = 25;
const TEXT_LIST_LIMIT: usize = 20;

pub fn render_json(report: &AuditReport) -> Result<String, serde_json::Error> {
    let mut out = serde_json::to_string_pretty(report)?;
    out.push('\n');
    Ok(out)
}

pub fn render_text(report: &AuditReport) -> String {
    let mut out = String::new();
    let mut line = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };

    line("=== code_audit (audit-tools) ===".into());
    line(format!(
        "schema={} tool={}",
        report.schema, report.tool_version
    ));
    line(format!("root: {}", report.root));
    line(format!(
        "src: {} | related: {}",
        report.src,
        if report.related_roots.is_empty() {
            "—".to_string()
        } else {
            report.related_roots.join(", ")
        }
    ));
    if let Some(lock) = &report.cargo_lock {
        line(format!("cargo_lock: {lock}"));
    }
    let b = report.base_lines;
    line(format!(
        "base_lines: prod={} ({:.1}%) tests={} docs={} generated={} config={} total={}",
        b.prod,
        if b.total > 0 { b.prod as f64 * 100.0 / b.total as f64 } else { 0.0 },
        b.tests,
        b.docs,
        b.generated,
        b.config,
        b.total
    ));

    // Метрики: группируем по префиксу до точки (`m1`, `m2`, ...).
    line(String::new());
    line("--- метрики M1–M13 ---".into());
    let mut groups: std::collections::BTreeMap<String, Vec<(&String, u64)>> =
        std::collections::BTreeMap::new();
    for (key, value) in &report.metrics {
        let prefix = key.split('.').next().unwrap_or(key).to_string();
        groups.entry(prefix).or_default().push((key, *value));
    }
    for (prefix, items) in &groups {
        let body: Vec<String> = items
            .iter()
            .map(|(k, v)| {
                let short = k.strip_prefix(&format!("{prefix}.")).unwrap_or(k);
                format!("{short}={v}")
            })
            .collect();
        line(format!("{prefix}: {}", body.join("  ")));
    }

    // Детали секций (только счётчики + ограниченные списки).
    if let Some(m3) = report.details.get("m3") {
        line(String::new());
        line("--- M3: pub-контракт ---".into());
        if let Some(dead) = m3.get("dead_pub").and_then(|v| v.as_array()) {
            line(format!("D1 dead_pub: {}", dead.len()));
            for item in dead.iter().take(TEXT_LIST_LIMIT) {
                line(format!("    П  {}", fmt_decl(item)));
            }
            if dead.len() > TEXT_LIST_LIMIT {
                line(format!("    … ещё {}", dead.len() - TEXT_LIST_LIMIT));
            }
        }
        if let Some(docs) = m3.get("docs_only").and_then(|v| v.as_array()) {
            line(format!("docs_only: {}", docs.len()));
            for item in docs.iter().take(8) {
                line(format!("    К  {}", fmt_decl(item)));
            }
        }
        if let Some(tests) = m3.get("tests_only").and_then(|v| v.as_array()) {
            line(format!("tests_only: {}", tests.len()));
            for item in tests.iter().take(8) {
                line(format!("    К  {}", fmt_decl(item)));
            }
        }
    }
    if let Some(m2) = report.details.get("m2") {
        if let Some(sites) = m2.get("sites").and_then(|v| v.as_array()) {
            if !sites.is_empty() {
                line(String::new());
                line(format!("--- M2: #[allow(dead_code)] ({} сайтов) ---", sites.len()));
                for item in sites.iter().take(TEXT_LIST_LIMIT) {
                    line(format!(
                        "    К  {}:{}  {} {} ({} стр.)",
                        item["file"].as_str().unwrap_or(""),
                        item["line"].as_u64().unwrap_or(0),
                        item["kind"].as_str().unwrap_or(""),
                        item["symbol"].as_str().unwrap_or(""),
                        item["lines"].as_u64().unwrap_or(0),
                    ));
                }
            }
        }
    }
    if let Some(m8) = report.details.get("m8") {
        if let Some(unused) = m8.get("unused").and_then(|v| v.as_array()) {
            if !unused.is_empty() {
                line(String::new());
                line(format!("--- M8: Cargo-deps без использования ({} ) ---", unused.len()));
                for item in unused.iter().take(TEXT_LIST_LIMIT) {
                    line(format!(
                        "    К  {}  {}  {}",
                        item["dep"].as_str().unwrap_or(""),
                        item["section"].as_str().unwrap_or(""),
                        item["manifest"].as_str().unwrap_or(""),
                    ));
                }
            }
        }
    }
    if let Some(m10) = report.details.get("m10") {
        if let Some(unused) = m10.get("unused").and_then(|v| v.as_array()) {
            if !unused.is_empty() {
                line(String::new());
                line(format!("--- M10: npm-deps без упоминаний ({}) ---", unused.len()));
                for item in unused.iter().take(TEXT_LIST_LIMIT) {
                    line(format!(
                        "    К  {}  {}  {}",
                        item["dep"].as_str().unwrap_or(""),
                        item["kind"].as_str().unwrap_or(""),
                        item["package_json"].as_str().unwrap_or(""),
                    ));
                }
            }
        }
    }
    if let Some(m12) = report.details.get("m12") {
        if let Some(checks) = m12.get("checks").and_then(|v| v.as_array()) {
            line(String::new());
            line("--- M12: гигиена репозитория (advisory) ---".into());
            for item in checks {
                line(format!(
                    "    {}  {}",
                    if item["present"].as_bool().unwrap_or(false) { "ЕСТЬ" } else { "НЕТ " },
                    item["check"].as_str().unwrap_or(""),
                ));
            }
        }
    }

    // Кандидаты.
    line(String::new());
    line(format!(
        "--- Top-{} (кандидатов в отчёте: {}) ---",
        report.candidates.len(),
        report.candidates.len()
    ));
    for (i, c) in report.candidates.iter().take(TEXT_TOP_LIMIT).enumerate() {
        line(format_candidate(i + 1, c));
    }

    if !report.unchecked.is_empty() {
        line(String::new());
        line(format!("--- unchecked ({}) ---", report.unchecked.len()));
        for u in report.unchecked.iter().take(TEXT_LIST_LIMIT) {
            line(format!("    - {}: {}", u.check, u.reason));
        }
        if report.unchecked.len() > TEXT_LIST_LIMIT {
            line(format!("    … ещё {}", report.unchecked.len() - TEXT_LIST_LIMIT));
        }
    }
    if !report.unresolved_targets.is_empty() {
        line(format!(
            "unresolved_targets: {} (первые 5: {})",
            report.unresolved_targets.len(),
            report
                .unresolved_targets
                .iter()
                .take(5)
                .map(|u| format!("{} ({})", u.anchor, u.reason))
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    if !report.warnings.is_empty() {
        line(format!("warnings: {}", report.warnings.len()));
        for w in report.warnings.iter().take(10) {
            line(format!("    ! {w}"));
        }
    }
    out
}

fn fmt_decl(item: &serde_json::Value) -> String {
    format!(
        "{}  {}:{}  {}",
        item["name"].as_str().unwrap_or(""),
        item["file"].as_str().unwrap_or(""),
        item["line"].as_u64().unwrap_or(0),
        item["kind"].as_str().unwrap_or(""),
    )
}

fn format_candidate(index: usize, c: &Candidate) -> String {
    let conf = serde_json::to_string(&c.confidence).unwrap_or_default();
    let conf = conf.trim_matches('"');
    let mut s = format!(
        "{:>3}. [{}] {:?} prod={} ({:.2}%) test={} deps={} :: {}",
        index,
        conf,
        c.kind,
        c.lines.exclusive_prod,
        c.pct_of_prod,
        c.lines.exclusive_test,
        c.freed_deps.len(),
        c.label
    );
    s.push_str(&format!("\n     id: {}", c.id));
    if !c.reason.is_empty() {
        s.push_str(&format!("\n     why: {}", c.reason));
    }
    if !c.freed_deps.is_empty() {
        s.push_str(&format!("\n     freed_deps: {}", c.freed_deps.join(", ")));
    }
    if !c.exclusive_files.is_empty() {
        let files: Vec<String> = c.exclusive_files.iter().take(3).cloned().collect();
        s.push_str(&format!(
            "\n     files: {}{}",
            files.join(", "),
            if c.exclusive_files.len() > 3 {
                format!(" … (+{})", c.exclusive_files.len() - 3)
            } else {
                String::new()
            }
        ));
    }
    if !c.keep_hits.is_empty() {
        s.push_str(&format!("\n     keep_hits: {}", c.keep_hits.join(", ")));
    }
    if !c.host_touch_files.is_empty() {
        let files: Vec<String> = c.host_touch_files.iter().take(3).cloned().collect();
        s.push_str(&format!("\n     host_touch: {}", files.join(", ")));
    }
    s
}
