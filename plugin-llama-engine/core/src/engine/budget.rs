//! MemoryBudget-провайдеры (PRP 261128_0153 A4.2): измерители платформы →
//! единый контракт [`platform_contract::budget::MemoryBudget`] (факт total/
//! available, не оценка).
//!
//! - VRAM: NVML device-level (десктоп с NVIDIA); отсутствие NVML → None —
//!   «замер недоступен», не ноль.
//! - Системная ОЗУ: sysinfo (десктоп). Android-вариант (единая память,
//!   /proc/meminfo × safety-fraction) живёт в контракте:
//!   `platform_contract::budget::android_memory_budget`.
//!
//! A4.3: существующая VRAM-логика (vram_estimate.rs, engine_slot хоста)
//! продолжает работать на десктопе без изменений поведения; перевод её чтения
//! на MemoryBudget — Фаза B1 (когда появляются потребители реестра
//! возможностей).

use platform_contract::budget::{MemoryBudget, MemoryKind};

/// VRAM-бюджет через NVML (device 0, device-level — под WDDM per-process VRAM
/// недоступна, см. mem_profiler). None — NVML недоступен (нет драйвера/
/// NVIDIA): честный None, потребители обязаны отработать его, не ноль.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn vram_budget_nvml() -> Option<MemoryBudget> {
    let nvml = nvml_wrapper::Nvml::init().ok()?;
    let device = nvml.device_by_index(0).ok()?;
    let mem = device.memory_info().ok()?;
    Some(MemoryBudget {
        total_mb: mem.total / (1024 * 1024),
        available_mb: mem.total.saturating_sub(mem.used) / (1024 * 1024),
        kind: MemoryKind::Vram,
    })
}

/// Android/iOS: NVML на платформе не существует (PRP 261128_0153 C3) —
/// честный None («замер недоступен»), как десктоп без NVIDIA.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn vram_budget_nvml() -> Option<MemoryBudget> {
    None
}

/// Системная ОЗУ через sysinfo (десктоп, байты → МБ). None при total=0
/// (замер не удался — не фейковый ноль).
pub fn ram_budget_sysinfo() -> Option<MemoryBudget> {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let total = sys.total_memory();
    if total == 0 {
        return None;
    }
    Some(MemoryBudget {
        total_mb: total / (1024 * 1024),
        available_mb: sys.available_memory().min(total) / (1024 * 1024),
        kind: MemoryKind::Unified,
    })
}

#[cfg(test)]
mod budget_provider_tests {
    use super::*;

    #[test]
    fn nvml_budget_is_honest_fact_or_none() {
        // На машине без NVIDIA/driver-библиотек — None; на машине с NVIDIA —
        // согласованный факт. Жёсткий Some не требуем (зависит от железа).
        match vram_budget_nvml() {
            Some(b) => {
                assert!(b.total_mb > 0, "total VRAM обязана быть > 0");
                assert!(b.available_mb <= b.total_mb, "available ≤ total");
                assert_eq!(b.kind, MemoryKind::Vram);
            }
            None => {} // честная недоступность
        }
    }

    #[test]
    fn ram_budget_is_sane() {
        let b = ram_budget_sysinfo().expect("ОЗУ есть на любой десктоп-машине");
        assert!(b.total_mb > 0, "total RAM > 0");
        assert!(b.available_mb <= b.total_mb, "available ≤ total");
        assert_eq!(b.kind, MemoryKind::Unified);
    }
}
