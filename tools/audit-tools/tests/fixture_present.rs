//! Гейт этапа 0: фикстура содержит ВСЕ ловушки ТЗ v2.1; случайное удаление файла ломает тест.

use std::path::PathBuf;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
}

#[test]
fn fixture_has_all_traps() {
    let expected = [
        // Rust: targets, M1/M2/M7, enum/match/OR/wildcard, cfg-ветки, stubs, dead island.
        "Cargo.toml",
        "Cargo.lock",
        "build.rs",
        "tauri.conf.json",
        "src/lib.rs",
        "src/router.rs",
        "src/orphan.rs",
        "src/island_a.rs",
        "src/island_b.rs",
        "src/bin/cli.rs",
        "src/test_scratch.rs",
        "src/scratch_tests.rs",
        // TS: package/tsconfig/exports/imports/invoke/template literal/regex/generated.
        "web/package.json",
        "web/tsconfig.json",
        "web/src/main.ts",
        "web/src/util.ts",
        "web/src/dead.ts",
        "web/src/registry.ts",
        "dist-js/index.js",
        // Cross-repo сигнал HIDDEN_*.
        "host/src/utils/model-options.ts",
        // docs_only: не должен спасать символы.
        "README.md",
    ];
    for rel in expected {
        let path = fixture().join(rel);
        assert!(path.is_file(), "в фикстуре нет {rel} ({})", path.display());
    }
}