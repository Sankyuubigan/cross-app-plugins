//! MemoryBudget (PRP §A1.2): замена `Accelerator::vram_mb()` — единый контракт
//! памяти для VRAM-логики хоста (vram_estimate.rs, engine_slot.rs).
//!
//! На Android память единая (LMK убивает за перерасход), на десктопе — VRAM
//! отдельная. Контракт описывает ФАКТ (total/available), читаемый измерителем
//! платформы (NVML / sysinfo / /proc/meminfo, Фаза A4), а не оценку.

use serde::{Deserialize, Serialize};

/// Род памяти. `Unified` = единая память CPU+GPU (Android, iGPU без выделенной VRAM).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// Выделенная VRAM дискретной GPU.
    Vram,
    /// Единая память CPU+GPU (Android; десктопные iGPU дают Vram через NVML).
    Unified,
}

/// Фактический бюджет памяти устройства на момент замера.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryBudget {
    /// Всего (МБ).
    pub total_mb: u64,
    /// Свободно сейчас (МБ).
    pub available_mb: u64,
    pub kind: MemoryKind,
}

impl MemoryBudget {
    /// Доля доступного (0.0–1.0); None при total=0 (замер не удался —
    /// вызывающий код обязан отработать это честно, не нулём).
    pub fn available_fraction(&self) -> Option<f64> {
        if self.total_mb == 0 {
            None
        } else {
            Some(self.available_mb as f64 / self.total_mb as f64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_budget_serialization_roundtrip() {
        let budget = MemoryBudget {
            total_mb: 8192,
            available_mb: 4096,
            kind: MemoryKind::Vram,
        };
        let json = serde_json::to_string(&budget).expect("serialize");
        assert_eq!(
            json,
            r#"{"total_mb":8192,"available_mb":4096,"kind":"vram"}"#,
            "MemoryBudget: {json}"
        );
        let back: MemoryBudget = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, budget);
    }

    #[test]
    fn unified_kind_serializes_snake_case() {
        let budget = MemoryBudget {
            total_mb: 12288,
            available_mb: 3000,
            kind: MemoryKind::Unified,
        };
        let json = serde_json::to_string(&budget).expect("serialize");
        assert!(json.contains(r#""kind":"unified""#), "MemoryBudget: {json}");
    }

    #[test]
    fn available_fraction_math() {
        let ok = MemoryBudget { total_mb: 1000, available_mb: 450, kind: MemoryKind::Unified };
        assert!((ok.available_fraction().expect("fraction") - 0.45).abs() < 1e-9);
        let zero = MemoryBudget { total_mb: 0, available_mb: 0, kind: MemoryKind::Unified };
        assert_eq!(zero.available_fraction(), None, "total=0 → None, не ноль");
    }
}
