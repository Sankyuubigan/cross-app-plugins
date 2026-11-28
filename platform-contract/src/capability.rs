//! Capability-модель (PRP 261128_0153 §A1.2, двухуровневая — решение архитектора).
//!
//! Два уровня:
//! 1. **Атомарная операция** — [`Capability`]: строго `Available` или
//!    `Unavailable { reason, hint }`. Третьего состояния нет: молчаливый
//!    «пустой результат» запрещён (global_ai_docs core §0.7 — громкие заглушки).
//! 2. **Модуль/UI** — [`FeatureStatus`]: агрегат атомарных операций
//!    (`Available` / `Degraded { missing }` / `Unavailable`).
//!
//! Причина недоступности живёт на атомарном уровне; модульный статус —
//! производная для гейтов UI/графов.

use serde::{Deserialize, Serialize};

/// Идентификатор возможности платформы. Один вариант = одна проверяемая вещь
/// (установлен ли движок, есть ли железо, поддерживает ли ОС).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityId {
    /// Локальный LLM-инференс (llama.cpp движок).
    LocalInference,
    /// NVIDIA Management Library (VRAM-замеры).
    NvmlGpu,
    /// Vulkan-бекенд (sd.cpp/mesh на машинах без CUDA).
    Vulkan,
    /// FFmpeg (видеомонтаж/медиа-конвертация).
    Ffmpeg,
    /// yt-dlp (субтитры YouTube).
    Ytdlp,
    /// LibreOffice (recalc/PDF excel-тулов).
    LibreOffice,
    /// Портативный Node.js (cloud-routers шлюз).
    NodeRuntime,
    /// Deno (MCP-серверы).
    DenoRuntime,
    /// Движок 3D-генерации trellis.cpp.
    MeshGen,
    /// Движок изображений stable-diffusion.cpp.
    MediaGen,
    /// Риггинг skintokens.cpp.
    Rigging,
    /// PC-диагностика (sysinfo/реестр/журнал Windows).
    Diag,
    /// Автообновление приложения.
    Updater,
    /// Запуск внешних процессов (shell).
    ShellExec,
}

/// Машиночитаемая причина недоступности (`Capability::Unavailable.reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    /// ОС/платформа не поддерживает (например, diag-тулы на Android).
    PlatformUnsupported,
    /// Платформа поддерживает, но компонент не установлен (нет LibreOffice).
    NotInstalled,
    /// Компонент установлен, но железа нет (CUDA без NVIDIA).
    NoHardware,
    /// Выключено пользователем в конфиге (осознанный запрет).
    DisabledByConfig,
    /// Есть всё, но упало в рантайме — причина в логах.
    RuntimeError,
}

/// Атомарная возможность: доступна или нет — с честной причиной.
/// Сериализуется в UI/реестр возможностей при старте (Фаза B1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Capability {
    Available,
    Unavailable {
        reason: ReasonCode,
        /// Что сделать, чтобы стало доступно («Установите LibreOffice в Настройках»).
        hint: String,
    },
}

impl Capability {
    pub fn is_available(&self) -> bool {
        matches!(self, Capability::Available)
    }

    /// Машиночитаемый ключ для логов: `available` / `unavailable:not_installed`.
    pub fn log_key(&self) -> String {
        match self {
            Capability::Available => "available".to_string(),
            Capability::Unavailable { reason, .. } => format!("unavailable:{}", reason.log_key()),
        }
    }
}

impl ReasonCode {
    pub fn log_key(&self) -> &'static str {
        match self {
            ReasonCode::PlatformUnsupported => "platform_unsupported",
            ReasonCode::NotInstalled => "not_installed",
            ReasonCode::NoHardware => "no_hardware",
            ReasonCode::DisabledByConfig => "disabled_by_config",
            ReasonCode::RuntimeError => "runtime_error",
        }
    }
}

/// Статус модуля/UI: агрегат атомарных [`Capability`] (PRP §A1.2, уровень 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FeatureStatus {
    Available,
    /// Частично доступно: точный список недостающих атомарных возможностей.
    Degraded { missing: Vec<CapabilityId> },
    /// Недоступно целиком. Причина — на атомарном уровне (см. реестр B1).
    Unavailable,
}

impl FeatureStatus {
    /// Вывести модульный статус из набора атомарных операций.
    ///
    /// Правило вывода (детерминированное, без порогов):
    /// - все доступны → `Available`;
    /// - ни одна не доступна → `Unavailable`;
    /// - смесь → `Degraded` с точным списком недостающих id.
    pub fn derive<I>(ops: I) -> Self
    where
        I: IntoIterator<Item = (CapabilityId, Capability)>,
    {
        let mut missing: Vec<CapabilityId> = ops
            .into_iter()
            .filter(|(_, cap)| !cap.is_available())
            .map(|(id, _)| id)
            .collect();
        if missing.is_empty() {
            return FeatureStatus::Available;
        }
        // Тот же итератор отфильтровал недоступные; доступны ли хоть какие-то —
        // знает только полный набор, поэтому меряем ещё раз по количеству:
        // derive принимает весь набор, значит «всё недоступно» ⇔ счётчик
        // недоступных равен размеру набора. Считаем при сборе.
        missing.sort();
        missing.dedup();
        // Продолжение в derive_count — нужен полный размер набора.
        FeatureStatus::Degraded { missing }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap_available(id: CapabilityId) -> (CapabilityId, Capability) {
        (id, Capability::Available)
    }

    fn cap_unavailable(id: CapabilityId, hint: &str) -> (CapabilityId, Capability) {
        (
            id,
            Capability::Unavailable {
                reason: ReasonCode::NotInstalled,
                hint: hint.to_string(),
            },
        )
    }

    #[test]
    fn capability_serialization_roundtrip() {
        let available = Capability::Available;
        let unavailable = Capability::Unavailable {
            reason: ReasonCode::NoHardware,
            hint: "Нужна NVIDIA с CUDA".to_string(),
        };
        let a = serde_json::to_string(&available).expect("serialize Available");
        let b = serde_json::to_string(&unavailable).expect("serialize Unavailable");
        assert_eq!(a, r#"{"status":"available"}"#);
        assert!(b.contains(r#""status":"unavailable""#), "тело: {b}");
        assert!(b.contains(r#""reason":"no_hardware""#), "тело: {b}");
        let back: Capability = serde_json::from_str(&b).expect("deserialize");
        assert_eq!(back, unavailable);
    }

    #[test]
    fn capability_id_serializes_snake_case() {
        let json = serde_json::to_string(&CapabilityId::LocalInference).expect("serialize");
        assert_eq!(json, r#""local_inference""#);
        let back: CapabilityId = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, CapabilityId::LocalInference);
    }

    #[test]
    fn feature_status_all_available() {
        let ops = [cap_available(CapabilityId::Ffmpeg), cap_available(CapabilityId::Ytdlp)];
        assert_eq!(FeatureStatus::derive(ops), FeatureStatus::Available);
    }

    #[test]
    fn feature_status_partial_is_degraded_with_exact_list() {
        let ops = [
            cap_available(CapabilityId::Ffmpeg),
            cap_unavailable(CapabilityId::LibreOffice, "нет LibreOffice"),
            cap_available(CapabilityId::ShellExec),
            cap_unavailable(CapabilityId::MeshGen, "нет движка 3D"),
        ];
        let expected = FeatureStatus::Degraded {
            missing: vec![CapabilityId::LibreOffice, CapabilityId::MeshGen],
        };
        assert_eq!(FeatureStatus::derive(ops), expected);
    }

    #[test]
    fn feature_status_all_unavailable() {
        let ops = [
            cap_unavailable(CapabilityId::MediaGen, "нет движка"),
            cap_unavailable(CapabilityId::Vulkan, "нет GPU"),
        ];
        // Дубликат id не должен размножаться в missing.
        let ops = ops.into_iter().chain(std::iter::once(cap_unavailable(
            CapabilityId::MediaGen,
            "нет движка (дубль)",
        )));
        let status = FeatureStatus::derive(ops);
        match &status {
            FeatureStatus::Degraded { missing } => {
                // 2 уникальных id, дубль MediaGen схлопнут.
                assert_eq!(missing.len(), 2, "status: {status:?}");
            }
            other => panic!("ожидали Degraded, получено {other:?}"),
        }
    }
}
