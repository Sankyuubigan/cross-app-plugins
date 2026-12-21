//! Гейт этапа 2 (TS): oxc-факты фикстуры + резолв relative/tsconfig/external.

use audit_tools::config_parse::{parse_package_json, parse_tsconfig};
use audit_tools::ir::{TsDefKind, TsImported};
use audit_tools::ts_extract::extract_ts;
use audit_tools::ts_resolve::{resolve, Resolution, ResolveCtx};
use std::collections::BTreeSet;
use std::path::PathBuf;

fn fixture(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mini")
        .join(rel);
    std::fs::read_to_string(path).expect("fixture")
}

#[test]
fn main_ts_imports_defs_invoke() {
    let facts = extract_ts("web/src/main.ts", &fixture("web/src/main.ts"));
    assert!(facts.parse_error.is_none(), "{:?}", facts.parse_error);

    assert_eq!(facts.imports.len(), 4, "{:?}", facts.imports);
    let react = facts.imports.iter().find(|i| i.module == "react").unwrap();
    assert_eq!(react.imported, TsImported::Default);
    assert!(react.used);
    let util = facts
        .imports
        .iter()
        .find(|i| i.module == "./util")
        .expect("./util");
    assert_eq!(util.imported, TsImported::Named("usedFn".to_string()));
    assert!(util.used);
    let core = facts
        .imports
        .iter()
        .find(|i| i.module == "@core/registry")
        .expect("@core/registry");
    assert_eq!(core.imported, TsImported::Named("HIDDEN_MINI".to_string()));
    assert!(core.used);

    // template literal `http://...` и regex `//` не должны ломать импорт-скан.
    assert!(facts.defs.iter().any(|d| {
        d.name == "boot" && d.kind == TsDefKind::Function && d.exported
    }), "{:?}", facts.defs);
    assert!(facts.defs.iter().any(|d| d.name == "port" && !d.exported));

    assert_eq!(facts.invokes.len(), 1, "{:?}", facts.invokes);
    let invoke = &facts.invokes[0];
    assert_eq!(invoke.plugin.as_deref(), Some("mini"));
    assert_eq!(invoke.command, "set_api_key");
    assert_eq!(invoke.span.start_line, 15, "{:?}", invoke.span);
    assert!(facts.hazards.is_empty(), "ложные hazard: {:?}", facts.hazards);
}

#[test]
fn exports_and_unused_imports() {
    let util = extract_ts("web/src/util.ts", &fixture("web/src/util.ts"));
    let used = util.defs.iter().find(|d| d.name == "usedFn").unwrap();
    assert!(used.exported);
    assert!(util.defs.iter().any(|d| d.name == "unusedExport" && d.exported));

    let dead = extract_ts("web/src/dead.ts", &fixture("web/src/dead.ts"));
    assert!(dead.defs.iter().any(|d| d.name == "DEAD_ID" && d.exported));

    let host = extract_ts(
        "host/src/utils/model-options.ts",
        &fixture("host/src/utils/model-options.ts"),
    );
    assert!(
        host.defs.iter().any(|d| d.name == "HIDDEN_ROUTERS" && d.exported),
        "{:?}",
        host.defs
    );

    // Импорт, который нигде не используется, не должен считаться живым.
    let unused = extract_ts(
        "web/src/probe.ts",
        "import { unusedExport } from \"./util\";\nexport const x = 1;\n",
    );
    let import = unused
        .imports
        .iter()
        .find(|i| i.local == "unusedExport")
        .expect("import");
    assert!(!import.used, "неиспользуемый импорт не спасает util");
}

#[test]
fn dynamic_invoke_and_parse_error_are_honest() {
    let facts = extract_ts(
        "web/src/bad.ts",
        "export async function f(cmd: string) {\n  await invoke(cmd);\n  await invoke(`plugin:x|${cmd}`);\n}\n",
    );
    assert_eq!(facts.hazards.len(), 2, "{:?}", facts.hazards);
    assert!(facts.invokes.is_empty());

    let broken = extract_ts("web/src/broken.ts", "export function {");
    assert!(broken.parse_error.is_some());
}

#[test]
fn resolves_fixture_imports() {
    let files: BTreeSet<String> = [
        "web/src/main.ts",
        "web/src/util.ts",
        "web/src/registry.ts",
        "web/src/dead.ts",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let tsconfig = parse_tsconfig("web/tsconfig.json", &fixture("web/tsconfig.json")).unwrap();
    let npm = parse_package_json("web/package.json", &fixture("web/package.json")).unwrap();
    let ctx = ResolveCtx::new(files, vec![tsconfig], &[npm]);

    assert_eq!(
        resolve(&ctx, "web/src/main.ts", "./util"),
        Resolution::File("web/src/util.ts".to_string())
    );
    assert_eq!(
        resolve(&ctx, "web/src/main.ts", "@core/registry"),
        Resolution::File("web/src/registry.ts".to_string())
    );
    assert_eq!(
        resolve(&ctx, "web/src/main.ts", "react"),
        Resolution::External("react".to_string())
    );
    assert_eq!(
        resolve(&ctx, "web/src/main.ts", "@tauri-apps/api/core"),
        Resolution::External("@tauri-apps/api".to_string())
    );
    assert_eq!(
        resolve(&ctx, "web/src/main.ts", "./missing"),
        Resolution::Unresolved("./missing".to_string())
    );
}