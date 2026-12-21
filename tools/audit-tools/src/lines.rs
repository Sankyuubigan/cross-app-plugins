//! Sweep-line учёт строк по спанам (ТЗ v2.1 §4.3.3): объединение непересекающихся
//! интервалов ОТДЕЛЬНО для prod/test, вычитание живых спанов, пересечения (shared_edits —
//! риск, не рейтинг). Все интервалы — 1-based, включительные.

/// Слить пересекающиеся/смежные интервалы.
pub fn merge(spans: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut sorted: Vec<(u32, u32)> = spans
        .iter()
        .copied()
        .filter(|(s, e)| e >= s)
        .collect();
    sorted.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for (start, end) in sorted {
        match out.last_mut() {
            Some(last) if start <= last.1.saturating_add(1) => {
                if end > last.1 {
                    last.1 = end;
                }
            }
            _ => out.push((start, end)),
        }
    }
    out
}

/// Число уникальных строк в объединении.
pub fn union_len(spans: &[(u32, u32)]) -> u64 {
    merge(spans)
        .iter()
        .map(|(start, end)| (end - start + 1) as u64)
        .sum()
}

/// `spans \ cut` — куски, не покрытые `cut`.
pub fn subtract(spans: &[(u32, u32)], cut: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let merged = merge(spans);
    let cuts = merge(cut);
    let mut out = Vec::new();
    for (start, end) in merged {
        let mut cursor = start;
        for &(cut_start, cut_end) in &cuts {
            if cut_end < cursor {
                continue;
            }
            if cut_start > end {
                break;
            }
            if cut_start > cursor {
                out.push((cursor, (cut_start - 1).min(end)));
            }
            cursor = cursor.max(cut_end.saturating_add(1));
            if cursor > end {
                break;
            }
        }
        if cursor <= end {
            out.push((cursor, end));
        }
    }
    out
}

/// Строки, покрытые и `spans`, и `other` (риск совместного редактирования).
pub fn intersection(spans: &[(u32, u32)], other: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let merged = merge(spans);
    let others = merge(other);
    let mut out = Vec::new();
    for (a_start, a_end) in merged {
        for &(b_start, b_end) in &others {
            let start = a_start.max(b_start);
            let end = a_end.min(b_end);
            if start <= end {
                out.push((start, end));
            }
        }
    }
    merge(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_merges_overlaps_and_adjacent() {
        assert_eq!(union_len(&[(1, 5), (4, 8)]), 8);
        assert_eq!(union_len(&[(1, 3), (4, 6)]), 6);
        assert_eq!(union_len(&[(10, 12), (1, 2)]), 5);
        assert_eq!(union_len(&[]), 0);
    }

    #[test]
    fn subtract_cuts_intervals() {
        assert_eq!(subtract(&[(1, 10)], &[(3, 5)]), vec![(1, 2), (6, 10)]);
        assert_eq!(subtract(&[(1, 10)], &[(1, 10)]), vec![]);
        assert_eq!(subtract(&[(1, 10)], &[(0, 20)]), vec![]);
        assert_eq!(subtract(&[(5, 5)], &[(1, 4)]), vec![(5, 5)]);
    }

    #[test]
    fn intersection_is_shared_lines() {
        assert_eq!(intersection(&[(1, 10)], &[(5, 15)]), vec![(5, 10)]);
        assert_eq!(union_len(&intersection(&[(1, 3), (8, 10)], &[(2, 9)])), 4);
    }
}