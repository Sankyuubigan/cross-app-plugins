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

/// Коэффициент безопасности Android-бюджета (PRP A4.2: «коэффициент
/// безопасности ≤ 40–50 % от MemAvailable»): движок не должен выгрызать весь
/// MemAvailable — в фоне живут система и другие приложения, перерасход = LMK-убийство.
pub const ANDROID_SAFETY_FRACTION: f64 = 0.45;

/// Первое число в значении /proc/meminfo (kB) — до единицы измерения.
fn meminfo_first_number(rest: &str) -> Option<u64> {
    rest.split_whitespace().next()?.parse().ok()
}

/// Разбор текста /proc/meminfo (Linux/Android): MemTotal/MemAvailable в МБ.
/// Вынесен для детерминированных тестов; реальный файл читает [`proc_meminfo_budget`].
fn parse_meminfo(text: &str) -> Option<MemoryBudget> {
    let mut total_kb: Option<u64> = None;
    let mut available_kb: Option<u64> = None;
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "MemTotal" => total_kb = meminfo_first_number(rest),
            "MemAvailable" => available_kb = meminfo_first_number(rest),
            _ => {}
        }
        if total_kb.is_some() && available_kb.is_some() {
            break;
        }
    }
    let (total_kb, available_kb) = total_kb.zip(available_kb)?;
    if total_kb == 0 {
        return None; // фейковый бюджет из нулевого замера не выдаём
    }
    Some(MemoryBudget {
        total_mb: total_kb / 1024,
        available_mb: available_kb / 1024,
        kind: MemoryKind::Unified,
    })
}

/// Замер по /proc/meminfo (Linux/Android). Там, где procfs нет (Windows/macOS),
/// — честный None: «замер недоступен», не ноль.
pub fn proc_meminfo_budget() -> Option<MemoryBudget> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_meminfo(&text)
}

/// Android-бюджет (PRP A4.2): /proc/meminfo × [`ANDROID_SAFETY_FRACTION`].
pub fn android_memory_budget() -> Option<MemoryBudget> {
    let raw = proc_meminfo_budget()?;
    Some(android_budget_from_raw(raw))
}

fn android_budget_from_raw(raw: MemoryBudget) -> MemoryBudget {
    MemoryBudget {
        total_mb: raw.total_mb,
        available_mb: (raw.available_mb as f64 * ANDROID_SAFETY_FRACTION) as u64,
        kind: MemoryKind::Unified,
    }
}

#[cfg(test)]
mod budget_reader_tests {
    use super::*;

    #[test]
    fn parse_meminfo_standard_format() {
        let text = "MemTotal:       16384256 kB\nMemFree:         1234567 kB\n\
                    MemAvailable:    8123456 kB\nBuffers:          123456 kB\n";
        let b = parse_meminfo(text).expect("budget");
        assert_eq!(b.total_mb, 16384256 / 1024, "MemTotal → МБ");
        assert_eq!(b.available_mb, 8123456 / 1024, "MemAvailable → МБ");
        assert_eq!(b.kind, MemoryKind::Unified);
    }

    #[test]
    fn parse_meminfo_missing_available_is_none() {
        // Нет MemAvailable (старые ядра) → честный None, не ноль.
        let text = "MemTotal:       16384256 kB\nMemFree:         1234567 kB\n";
        assert!(parse_meminfo(text).is_none(), "без MemAvailable → None");
    }

    #[test]
    fn parse_meminfo_zero_total_is_none() {
        let text = "MemTotal: 0 kB\nMemAvailable: 100 kB\n";
        assert!(parse_meminfo(text).is_none(), "total=0 → фейк не выдаём");
    }

    #[test]
    fn android_budget_applies_safety_fraction() {
        let raw = parse_meminfo("MemTotal: 16384256 kB\nMemAvailable: 8000 kB\n").expect("budget");
        let scaled = android_budget_from_raw(raw);
        assert_eq!(scaled.total_mb, raw.total_mb, "total не ужимается");
        let expected = (8000f64 / 1024.0 * ANDROID_SAFETY_FRACTION) as u64;
        assert_eq!(scaled.available_mb, expected, "доля 0.45 от MemAvailable");
        assert!(
            scaled.available_mb < raw.available_mb,
            "доля обязана резать"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn proc_meminfo_none_on_windows() {
        assert!(proc_meminfo_budget().is_none(), "нет procfs → None");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_meminfo_reads_real_procfs() {
        let b = proc_meminfo_budget().expect("linux обязан иметь /proc/meminfo");
        assert!(b.total_mb > 0);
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
            json, r#"{"total_mb":8192,"available_mb":4096,"kind":"vram"}"#,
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
        let ok = MemoryBudget {
            total_mb: 1000,
            available_mb: 450,
            kind: MemoryKind::Unified,
        };
        assert!((ok.available_fraction().expect("fraction") - 0.45).abs() < 1e-9);
        let zero = MemoryBudget {
            total_mb: 0,
            available_mb: 0,
            kind: MemoryKind::Unified,
        };
        assert_eq!(zero.available_fraction(), None, "total=0 → None, не ноль");
    }
}
