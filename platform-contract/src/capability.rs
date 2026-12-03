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
use std::collections::BTreeMap;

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
    /// Портативный Node.js (9Router; на Android роутера нет).
    NodeRuntime,
    /// Наш Gateway: на desktop отдельный бинарь, на Android in-process
    /// (G2 PRP Android-gateway). Доступен на обеих платформах — в отличие от
    /// `NodeRuntime`, с которым его нельзя гейтить одним флагом.
    CloudGateway,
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

impl CapabilityId {
    /// Полный список идентификаторов. Реестр B1 строится ОБЯЗАТЕЛЬНО по всем
    /// вариантам (каждый id получает явный вердикт — пропустить нельзя).
    /// Полнота охраняется тестом `all_is_exhaustive` (без wildcard-arms).
    pub const ALL: [CapabilityId; 15] = [
        CapabilityId::LocalInference,
        CapabilityId::NvmlGpu,
        CapabilityId::Vulkan,
        CapabilityId::Ffmpeg,
        CapabilityId::Ytdlp,
        CapabilityId::LibreOffice,
        CapabilityId::NodeRuntime,
        CapabilityId::CloudGateway,
        CapabilityId::DenoRuntime,
        CapabilityId::MeshGen,
        CapabilityId::MediaGen,
        CapabilityId::Rigging,
        CapabilityId::Diag,
        CapabilityId::Updater,
        CapabilityId::ShellExec,
    ];
}

/// Реестр возможностей (PRP §B1): снимок при старте приложения.
///
/// Инвариант по построению: карта содержит РОВНО все [`CapabilityId::ALL`]
/// — [`get`] не может вернуть «нет записи», поэтому у потребителя (B2/B3/B4)
/// нет ветки «возможность не проверялась».
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityRegistry {
    caps: BTreeMap<CapabilityId, Capability>,
}

impl CapabilityRegistry {
    /// Строит снимок: `probe` вызывается для КАЖДОГО id из [`CapabilityId::ALL`].
    pub fn build(mut probe: impl FnMut(CapabilityId) -> Capability) -> Self {
        let caps = CapabilityId::ALL
            .iter()
            .copied()
            .map(|id| (id, probe(id)))
            .collect();
        Self { caps }
    }

    /// Вердикт по id. Паники нет и не нужна: запись существует по построению.
    pub fn get(&self, id: CapabilityId) -> &Capability {
        self.caps
            .get(&id)
            .expect("реестр построен по CapabilityId::ALL — запись есть")
    }

    /// Модульный статус по набору id (агрегат атомарных — [`FeatureStatus::derive`]).
    pub fn status_of(&self, ids: impl IntoIterator<Item = CapabilityId>) -> FeatureStatus {
        FeatureStatus::derive(ids.into_iter().map(|id| (id, self.get(id).clone())))
    }

    /// Недоступные id в детерминированном порядке (для лога старта и UI).
    pub fn unavailable_ids(&self) -> Vec<CapabilityId> {
        self.caps
            .iter()
            .filter(|(_, cap)| !cap.is_available())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Парные обход (id, вердикт) в порядке id — сериализация снимка.
    pub fn iter(&self) -> impl Iterator<Item = (CapabilityId, &Capability)> {
        self.caps.iter().map(|(id, cap)| (*id, cap))
    }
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
    /// Реестр (B1) не проверяет эту возможность при старте — дёшевого
    /// честного пробника нет; факт выяснится при запуске движка.
    NotProbed,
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
            ReasonCode::NotProbed => "not_probed",
        }
    }
}

/// Статус модуля/UI: агрегат атомарных [`Capability`] (PRP §A1.2, уровень 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FeatureStatus {
    Available,
    /// Частично доступно: точный список недостающих атомарных возможностей.
    Degraded {
        missing: Vec<CapabilityId>,
    },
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
        let mut missing: Vec<CapabilityId> = Vec::new();
        let mut any_available = false;
        for (id, cap) in ops {
            if cap.is_available() {
                any_available = true;
            } else if !missing.contains(&id) {
                missing.push(id);
            }
        }
        missing.sort();
        if missing.is_empty() {
            return FeatureStatus::Available;
        }
        if !any_available {
            // Ни одна атомарная операция не доступна — модуль недоступен целиком.
            return FeatureStatus::Unavailable;
        }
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
        let ops = [
            cap_available(CapabilityId::Ffmpeg),
            cap_available(CapabilityId::Ytdlp),
        ];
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
        // Дубль id не размножается, но на вердикт не влияет: доступных ноль.
        let ops = ops.into_iter().chain(std::iter::once(cap_unavailable(
            CapabilityId::MediaGen,
            "нет движка (дубль)",
        )));
        assert_eq!(FeatureStatus::derive(ops), FeatureStatus::Unavailable);
    }

    #[test]
    fn mixed_same_id_available_and_unavailable_is_degraded() {
        // Один id и доступен, и нет в разных записях: есть хотя бы одна
        // доступная → Degraded, а не Unavailable.
        let ops = [
            cap_available(CapabilityId::MediaGen),
            cap_unavailable(CapabilityId::MediaGen, "дубль"),
        ];
        assert_eq!(
            FeatureStatus::derive(ops),
            FeatureStatus::Degraded {
                missing: vec![CapabilityId::MediaGen]
            }
        );
    }

    /// Полнота ALL: новые варианты enum обязаны попасть в список —
    /// wildcard-arms нет, добавленный вариант сломает компиляцию теста.
    #[test]
    fn all_is_exhaustive() {
        assert_eq!(CapabilityId::ALL.len(), 15);
        for id in CapabilityId::ALL {
            match id {
                CapabilityId::LocalInference => {}
                CapabilityId::NvmlGpu => {}
                CapabilityId::Vulkan => {}
                CapabilityId::Ffmpeg => {}
                CapabilityId::Ytdlp => {}
                CapabilityId::LibreOffice => {}
                CapabilityId::NodeRuntime => {}
                CapabilityId::CloudGateway => {}
                CapabilityId::DenoRuntime => {}
                CapabilityId::MeshGen => {}
                CapabilityId::MediaGen => {}
                CapabilityId::Rigging => {}
                CapabilityId::Diag => {}
                CapabilityId::Updater => {}
                CapabilityId::ShellExec => {}
            }
        }
    }

    #[test]
    fn registry_builds_all_ids_and_get_never_misses() {
        let reg = CapabilityRegistry::build(|id| match id {
            CapabilityId::LibreOffice => cap_unavailable(CapabilityId::LibreOffice, "нет").1,
            _ => Capability::Available,
        });
        assert_eq!(reg.iter().count(), CapabilityId::ALL.len());
        assert_eq!(
            reg.get(CapabilityId::LibreOffice),
            &Capability::Unavailable {
                reason: ReasonCode::NotInstalled,
                hint: "нет".to_string()
            }
        );
        assert_eq!(reg.get(CapabilityId::Ffmpeg), &Capability::Available);
    }

    #[test]
    fn registry_status_of_derives_module_status() {
        let reg = CapabilityRegistry::build(|id| match id {
            CapabilityId::LibreOffice | CapabilityId::Ffmpeg => cap_unavailable(id, "нет").1,
            _ => Capability::Available,
        });
        // Обе недоступны → Unavailable целиком.
        assert_eq!(
            reg.status_of([CapabilityId::Ffmpeg, CapabilityId::LibreOffice]),
            FeatureStatus::Unavailable
        );
        // Только одна → Degraded с точным списком.
        assert_eq!(
            reg.status_of([CapabilityId::Ffmpeg, CapabilityId::ShellExec]),
            FeatureStatus::Degraded {
                missing: vec![CapabilityId::Ffmpeg]
            }
        );
        assert_eq!(reg.unavailable_ids().len(), 2);
    }
}
