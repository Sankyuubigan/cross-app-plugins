//! Рейтинг Top-N (ТЗ v2.1 §4.3.5): порядок — измеренный выигрыш, не «вау»-эвристики.
//!
//! Ключи: `exclusive_prod` desc → `exclusive_test` desc → `freed_deps.len()` desc
//! → тир уверенности (П>Р/С>Т>К) → `id` asc (стабильный детерминированный tie-break).
//! Порядок из ТЗ v2.1 §5: освобождённые deps важнее тира — измеримый выигрыш первичен.

use crate::model::Candidate;

/// Сортировать, проставить `pct_of_prod` и обрезать до `top` (None = все).
pub fn rank_candidates(
    candidates: &mut Vec<Candidate>,
    base_prod: u64,
    top: Option<usize>,
) -> Vec<Candidate> {
    for cand in candidates.iter_mut() {
        cand.pct_of_prod = if base_prod > 0 {
            (cand.lines.exclusive_prod as f64) * 100.0 / (base_prod as f64)
        } else {
            0.0
        };
    }
    candidates.sort_by(|a, b| {
        b.lines
            .exclusive_prod
            .cmp(&a.lines.exclusive_prod)
            .then_with(|| b.lines.exclusive_test.cmp(&a.lines.exclusive_test))
            .then_with(|| b.freed_deps.len().cmp(&a.freed_deps.len()))
            .then_with(|| a.confidence.tier().cmp(&b.confidence.tier()))
            .then_with(|| a.id.cmp(&b.id))
    });
    // Стабильные id: дубликаты (если один и тот же кандидат пришёл из двух правил) сливаются,
    // побеждает первая (более крупная/уверенная) запись.
    let mut seen = std::collections::BTreeSet::new();
    candidates.retain(|c| seen.insert(c.id.clone()));
    match top {
        Some(n) => candidates.iter().take(n).cloned().collect(),
        None => candidates.clone(),
    }
}
