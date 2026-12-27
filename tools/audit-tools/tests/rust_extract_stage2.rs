//! Гейт этапа 2 (Rust): fixture 100% + реальные ловушки plugin-cloud-routers.
//!
//! Ключевые проверки спеца: `set_api_key` — error-only stub (НЕ install_or_update),
//! `set_app_data_dir_name` — empty no-op, M7 handler 16 без токена `commands`,
//! build.rs 14 → ровно 2 расхождения, inline-тесты отделены от боевого кода.

use audit_tools::config_parse::parse_build_commands;
use audit_tools::ir::{Behavior, FnDef, StubKind};
use audit_tools::rust_extract::extract_rust;
use std::path::PathBuf;

fn fixture(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mini")
        .join(rel);
    std::fs::read_to_string(path).expect("fixture")
}

fn plugin(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugin-cloud-routers")
        .join(rel);
    std::fs::read_to_string(path).expect("plugin file")
}

fn find<'a>(fns: &'a [FnDef], name: &str) -> &'a FnDef {
    fns.iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("fn {name} не найдена: {:?}", fns.iter().map(|f| &f.name).collect::<Vec<_>>()))
}

#[test]
fn fixture_stubs_and_spans() {
    let facts = extract_rust("src/lib.rs", &fixture("src/lib.rs"));
    assert!(facts.parse_error.is_none(), "{:?}", facts.parse_error);

    let key = find(&facts.fns, "set_api_key");
    assert_eq!(key.behavior, Behavior::ErrorOnly);
    assert_eq!(key.stub, Some(StubKind::ErrorOnly));
    assert!(key.attrs.iter().any(|a| a == "command"), "attrs: {:?}", key.attrs);
    // doc (52) → #[tauri::command] (53) → fn (54): span обязан начинаться с doc-атрибута.
    assert_eq!(key.span.start_line, 52, "span: {:?}", key.span);

    let noop = find(&facts.fns, "set_app_data_dir_name");
    assert_eq!(noop.behavior, Behavior::Empty);
    assert_eq!(noop.stub, Some(StubKind::EmptyNoop));

    // install_or_update: две cfg-ветки, desktop реально работает — НЕ заглушка.
    let install: Vec<&FnDef> = facts
        .fns
        .iter()
        .filter(|f| f.name == "install_or_update")
        .collect();
    assert_eq!(install.len(), 2);
    assert!(install.iter().any(|f| f.cfg == vec!["mobile".to_string()]));
    assert!(install.iter().any(|f| f.cfg == vec!["not(mobile)".to_string()]));
    assert!(install.iter().all(|f| f.stub.is_none()));

    // shadowed const param: параметр перекрыт `let kv_quant_keys = false`.
    assert_eq!(
        find(&facts.fns, "render_chat").shadowed_params,
        vec!["kv_quant_keys".to_string()]
    );

    // generate_handler! разобран из токенов, без токена-модуля.
    assert_eq!(
        facts.handler_commands,
        vec!["install_or_update".to_string(), "set_api_key".to_string()]
    );
}

#[test]
fn fixture_enums_matches_uses_mods() {
    let facts = extract_rust("src/lib.rs", &fixture("src/lib.rs"));

    let router = facts
        .enums
        .iter()
        .find(|e| e.name == "RouterKind")
        .expect("RouterKind");
    assert_eq!(router.variants, vec!["Desktop", "NineRouter", "NodeBundle"]);

    let route = find(&facts.fns, "route");
    assert_eq!(route.behavior, Behavior::Real);
    let arms: Vec<_> = facts
        .match_arms
        .iter()
        .filter(|a| a.fn_name.as_deref() == Some("route"))
        .collect();
    assert_eq!(arms.len(), 3, "arms: {arms:?}");
    let paths: Vec<String> = arms
        .iter()
        .flat_map(|a| a.alternatives.iter().filter_map(|alt| alt.path.clone()))
        .collect();
    assert!(paths.contains(&"RouterKind::NineRouter".to_string()), "{paths:?}");
    assert!(paths.contains(&"RouterKind::NodeBundle".to_string()));
    assert!(paths.contains(&"RouterKind::Desktop".to_string()));
    assert!(
        arms.iter()
            .any(|a| a.alternatives.iter().any(|alt| alt.wildcard)),
        "wildcard `_` обязан быть помечен"
    );

    assert!(
        facts.uses.iter().any(|u| u.paths.contains(&"log::info".to_string())),
        "{:?}",
        facts.uses
    );

    let test_mod = facts
        .mods
        .iter()
        .find(|m| m.name == "test_scratch")
        .expect("test_scratch");
    assert_eq!(test_mod.cfg, vec!["test".to_string()]);
    assert_eq!(test_mod.path_attr.as_deref(), Some("test_scratch.rs"));

    let hidden = facts
        .consts
        .iter()
        .find(|c| c.name == "HIDDEN_ROUTERS")
        .expect("HIDDEN_ROUTERS");
    assert_eq!(hidden.strings, vec!["9router".to_string()]);
    assert!(hidden.is_pub);
}

#[test]
fn plugin_real_traps() {
    let commands = extract_rust("src/commands.rs", &plugin("src/commands.rs"));
    assert!(commands.parse_error.is_none());

    let install = find(&commands.fns, "install_or_update");
    assert_eq!(install.behavior, Behavior::Real, "cfg-ветка not(mobile) реальна");
    assert_eq!(install.stub, None);

    let key = find(&commands.fns, "set_api_key");
    assert_eq!(key.behavior, Behavior::ErrorOnly);
    assert_eq!(key.stub, Some(StubKind::ErrorOnly));
    assert!(key.span.start_line <= 1072 && key.span.start_line >= 1065, "{:?}", key.span);

    let config = extract_rust("src/router/config.rs", &plugin("src/router/config.rs"));
    let noop = find(&config.fns, "set_app_data_dir_name");
    assert_eq!(noop.stub, Some(StubKind::EmptyNoop));
}

#[test]
fn plugin_handler_16_vs_build_14_and_inline_tests() {
    let lib = extract_rust("src/lib.rs", &plugin("src/lib.rs"));
    assert_eq!(lib.handler_commands.len(), 16, "{:?}", lib.handler_commands);
    assert!(lib.handler_commands.iter().any(|c| c == "get_status"));
    assert!(
        lib.handler_commands.iter().all(|c| !c.contains("commands")),
        "M7: токен-модуль `commands` не должен попадать в команды: {:?}",
        lib.handler_commands
    );

    let build = parse_build_commands(&plugin("build.rs"));
    assert_eq!(build.len(), 14, "{build:?}");
    let handler: std::collections::BTreeSet<_> = lib.handler_commands.iter().cloned().collect();
    let build_set: std::collections::BTreeSet<_> = build.iter().cloned().collect();
    let missing: Vec<_> = handler.difference(&build_set).cloned().collect();
    assert_eq!(missing.len(), 2, "ровно 2 расхождения build.rs: {missing:?}");

    let inline_tests = lib.fns.iter().filter(|f| f.is_test).count();
    assert!(inline_tests > 0, "inline-тесты обязаны быть отделены (is_test)");
}

fn walk_rs(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk_rs(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn plugin_inline_tests_counted_as_test_only() {
    let src_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugin-cloud-routers/src");
    let mut files = Vec::new();
    walk_rs(&src_dir, &mut files);

    let mut test_only = 0usize;
    let mut marked_tests = 0usize;
    let mut prod_in_test_module = 0usize;
    for path in &files {
        let source = std::fs::read_to_string(path).unwrap();
        let rel = path
            .strip_prefix(&src_dir)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let facts = extract_rust(&rel, &source);
        for f in &facts.fns {
            if f.is_test {
                test_only += 1;
                if f.attrs.iter().any(|a| a == "test") {
                    marked_tests += 1;
                }
            }
        }
        // Функции `#[cfg(test)] mod tests { ... }` не должны попасть в боевой граф.
        for m in &facts.mods {
            if m.inline && m.cfg.iter().any(|c| c == "test") {
                prod_in_test_module += facts
                    .fns
                    .iter()
                    .filter(|f| !f.is_test && f.span.start_line > m.span.start_line)
                    .count();
            }
        }
    }
    assert_eq!(prod_in_test_module, 0, "fn внутри #[cfg(test)] mod обязана быть is_test");
    // «128» из старого Python-отчёта устарело: фактически 134 #[test]-функции
    // (включая 2 в src/router/host_client.rs), а test-only всего 156 (134 + 22 хелпера
    // в тестовых модулях). 22-й хелпер — write_failing_gateway в
    // plugin-cloud-routers/src/router/gateway_installer.rs (фикс флака t_0199:
    // .cmd вместо невалидного PE).
    assert_eq!(marked_tests, 134, "ожидались 134 #[test]-функции, получено {marked_tests}");
    assert_eq!(test_only, 156, "ожидались 156 test-only функций, получено {test_only}");
}