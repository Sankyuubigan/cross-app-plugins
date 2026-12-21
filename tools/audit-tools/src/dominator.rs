//! Dominator-правила для enum/match (ТЗ v2.1 §4.3.3): вариант enum доказуемо pruned
//! только если enum НЕ `pub`, НЕ `non_exhaustive`, в крейте нет macro_rules!/include!
//! hazard'ов и ни один живой символ не упоминает вариант. Match-arm удаляется, только
//! если ВСЕ его не-wildcard альтернативы pruned; `_` не удаляется НИКОГДА.
//!
//! Это слой поверх графа (graph.rs): fixed-point каскад «потерял все живые входящие»
//! делает BFS/what-if, а здесь решается судьба вариантов и веток match.

use crate::graph::{Graph, NodeKind};
use crate::ir::*;
use crate::model::Span;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArmVerdict {
    /// Все альтернативы — pruned-варианты одного enum; ветку можно удалять.
    Removable,
    /// Есть `_`/wildcard — не удаляется никогда.
    KeptWildcard,
    /// Связывающий паттерн без пути (не можем доказать вариант).
    KeptBinding,
    /// Хотя бы одна альтернатива указывает на живой/непруненный вариант.
    KeptAlternativeAlive,
    /// Enum `non_exhaustive` — будущие варианты снаружи.
    KeptNonExhaustive,
    /// Enum `pub`, неизвестен или в крейте макро-hazard — доказательства нет.
    KeptEnumPublicOrUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArmCheck {
    pub span: Span,
    pub verdict: ArmVerdict,
}

#[derive(Debug, Default)]
pub struct EnumDominance {
    /// enum id → варианты, доказуемо без живых конструктов.
    pub pruned_variants: BTreeMap<String, BTreeSet<String>>,
    /// enum id → причина, почему варианты не доказуемы (`public_api`/`non_exhaustive`/`macro_hazard`).
    pub blocked: BTreeMap<String, String>,
    pub arms: Vec<ArmCheck>,
}

impl EnumDominance {
    pub fn removable_arm_spans(&self) -> Vec<&Span> {
        self.arms
            .iter()
            .filter(|a| a.verdict == ArmVerdict::Removable)
            .map(|a| &a.span)
            .collect()
    }

    pub fn verdict_of(&self, file: &str, start_line: u32) -> Option<ArmVerdict> {
        self.arms
            .iter()
            .find(|a| a.span.file == file && a.span.start_line == start_line)
            .map(|a| a.verdict)
    }
}

struct EnumInfo {
    blocked: Option<String>,
    pruned: BTreeSet<String>,
}

/// Посчитать dominator-состояние enum'ов и match-веток для множества живых узлов `alive`.
pub fn compute_enum_dominance(
    facts: &BTreeMap<String, FileFacts>,
    graph: &Graph,
    alive: &BTreeSet<String>,
) -> EnumDominance {
    // 1. Имена вариантов, реально упомянутые в живом коде (конструкторы/пути).
    //    match-паттерны сюда НЕ попадают: rust_extract хранит их отдельно (MatchArm).
    let mut used_names: BTreeSet<String> = BTreeSet::new();
    for (rel, file_facts) in facts {
        let Some(rust) = &file_facts.rust else { continue };
        for f in rust.fns.iter().filter(|f| !f.is_test) {
            let id = match &f.in_impl {
                Some(ty) => format!("{rel}::{ty}::{}", f.name),
                None => format!("{rel}::{}", f.name),
            };
            if !alive.contains(&id) {
                continue;
            }
            for r in &rust.refs {
                if f.span.start_line <= r.span.start_line && r.span.end_line <= f.span.end_line {
                    used_names.insert(r.name.clone());
                }
            }
        }
    }

    // Макросы могут конструировать варианты скрыто — доказательства нет.
    let macro_hazard = facts.values().any(|f| {
        f.rust.as_ref().is_some_and(|r| {
            r.hazards
                .iter()
                .any(|h| matches!(h.kind, HazardKind::MacroRules | HazardKind::Include))
        })
    });

    // 2. Решение по каждому живому enum.
    let mut dominance = EnumDominance::default();
    let mut enum_by_name: BTreeMap<String, EnumInfo> = BTreeMap::new();
    for node in graph.nodes.values() {
        if node.kind != NodeKind::Enum || !alive.contains(&node.id) {
            continue;
        }
        let blocked = if macro_hazard {
            Some("macro_hazard".to_string())
        } else if node.non_exhaustive {
            Some("non_exhaustive".to_string())
        } else if node.exported {
            Some("public_api".to_string())
        } else {
            None
        };
        match &blocked {
            Some(reason) => {
                dominance.blocked.insert(node.id.clone(), reason.clone());
            }
            None => {
                let pruned: BTreeSet<String> = node
                    .variants
                    .iter()
                    .filter(|v| !used_names.contains(*v))
                    .cloned()
                    .collect();
                dominance.pruned_variants.insert(node.id.clone(), pruned.clone());
                enum_by_name.insert(
                    node.name.clone(),
                    EnumInfo {
                        blocked: None,
                        pruned,
                    },
                );
            }
        }
        if blocked.is_some() {
            enum_by_name.insert(
                node.name.clone(),
                EnumInfo {
                    blocked,
                    pruned: BTreeSet::new(),
                },
            );
        }
    }

    // 3. Вердикты match-веток живых функций.
    for (rel, file_facts) in facts {
        let Some(rust) = &file_facts.rust else { continue };
        for arm in &rust.match_arms {
            let Some(fn_name) = &arm.fn_name else { continue };
            let fn_alive = graph.nodes.values().any(|n| {
                n.rel == *rel
                    && n.name == *fn_name
                    && n.kind != NodeKind::TsFile
                    && alive.contains(&n.id)
            });
            if !fn_alive {
                continue;
            }
            let verdict = classify_arm(arm, &enum_by_name);
            dominance.arms.push(ArmCheck {
                span: arm.span.clone(),
                verdict,
            });
        }
    }
    dominance
}

fn classify_arm(arm: &MatchArm, enums: &BTreeMap<String, EnumInfo>) -> ArmVerdict {
    if arm.alternatives.is_empty() {
        return ArmVerdict::KeptBinding;
    }
    if arm.alternatives.iter().any(|a| a.wildcard) {
        return ArmVerdict::KeptWildcard;
    }
    // Все альтернативы обязаны иметь путь вида `Enum::Variant`.
    let mut paths: Vec<Vec<&str>> = Vec::new();
    for alt in &arm.alternatives {
        match &alt.path {
            Some(path) => paths.push(path.split("::").filter(|s| !s.is_empty()).collect()),
            None => return ArmVerdict::KeptBinding,
        }
    }
    let Some(first) = paths.first() else {
        return ArmVerdict::KeptBinding;
    };
    if first.len() < 2 {
        // Голое имя варианта: ищем enum, где оно есть, и требуем однозначности.
        let variant = *first.last().unwrap();
        let matching: Vec<&EnumInfo> = enums
            .values()
            .filter(|e| e.blocked.is_none() && e.pruned.contains(variant))
            .collect();
        let _ = matching;
        return ArmVerdict::KeptEnumPublicOrUnknown;
    }
    let enum_name = first[first.len() - 2];
    let Some(info) = enums.get(enum_name) else {
        return ArmVerdict::KeptEnumPublicOrUnknown;
    };
    if let Some(reason) = &info.blocked {
        return if reason == "non_exhaustive" {
            ArmVerdict::KeptNonExhaustive
        } else {
            ArmVerdict::KeptEnumPublicOrUnknown
        };
    }
    // Все альтернативы должны принадлежать одному enum и быть pruned.
    for path in &paths {
        if path.len() < 2 || path[path.len() - 2] != enum_name {
            return ArmVerdict::KeptAlternativeAlive;
        }
        let variant = path[path.len() - 1];
        if !info.pruned.contains(variant) {
            return ArmVerdict::KeptAlternativeAlive;
        }
    }
    ArmVerdict::Removable
}
