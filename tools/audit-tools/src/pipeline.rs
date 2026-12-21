//! Сквозной пайплайн L1: Index → факты экстракторов → граф (ТЗ v2.1 §4.3).
//! Один вход для CLI (этап 6), example-диагностики и тестов.

use crate::graph::{build_graph, Graph, GraphInput};
use crate::index::{FileKind, Index};
use crate::ir::{FileFacts, FileLang};
use crate::rust_extract::extract_rust;
use crate::ts_extract::extract_ts;
use crate::ts_resolve::ResolveCtx;
use std::collections::BTreeMap;

/// Извлечь факты по всем исходникам индекса (Rust + TS/TSX).
pub fn load_facts(index: &Index) -> BTreeMap<String, FileFacts> {
    let mut facts = BTreeMap::new();
    for (rel, summary) in &index.files {
        let is_target = matches!(
            summary.kind,
            FileKind::Rust | FileKind::TypeScript | FileKind::Tsx
        );
        if !is_target {
            continue;
        }
        let source = match std::fs::read_to_string(index.root.join(rel)) {
            Ok(src) => src,
            Err(_) => continue,
        };
        let file_facts = match summary.kind {
            FileKind::Rust => FileFacts {
                rel: rel.clone(),
                lang: FileLang::Rust,
                rust: Some(extract_rust(rel, &source)),
                ts: None,
            },
            _ => FileFacts {
                rel: rel.clone(),
                lang: FileLang::TypeScript,
                rust: None,
                ts: Some(extract_ts(rel, &source)),
            },
        };
        facts.insert(rel.clone(), file_facts);
    }
    facts
}

/// Построить граф по индексу и фактам.
pub fn analyze(index: &Index, facts: &BTreeMap<String, FileFacts>) -> Graph {
    let ctx = ResolveCtx::new(
        index.files.keys().cloned().collect(),
        index.tsconfigs.clone(),
        &index.npm,
    );
    build_graph(&GraphInput {
        facts,
        ctx: &ctx,
        manifests: &index.manifests,
        npm: &index.npm,
        index_files: &index.files,
        build_commands: &index.build_commands,
    })
}