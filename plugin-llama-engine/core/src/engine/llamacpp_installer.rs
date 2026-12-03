//! Установка движка llamacpp: скачивание полного релиза из GitHub-источника
//! (multi-repo: ggml-org/llama.cpp или форк BeeLlama).
//!
//! ВАЖНО (новая архитектура): движок — это ОТДЕЛЬНЫЙ ПРОЦЕСС `llama-server.exe`,
//! который приложение запускает по HTTP (см. engine::llm). Приложение больше
//! НЕ линкует llama.cpp (нет PE-импортов, нет DLL рядом с exe) — поэтому нужен
//! полный архив движка, а не только CUDA runtime.
//!
//! Несколько источников и бекендов могут быть установлены ОДНОВРЕМЕННО:
//! `backends/<source>/<variant>/` — side-by-side без перекачивания. Выбор
//! источника в app_config.json (`engine_source`), вариант — `engine_variant`
//! ("auto" = подбор по GPU). Реестр источников: `engine_sources.json` (SSOT).
//!
//! Миграции (плавные, no-op после первого прогона):
//! 1) корень `<llamacpp_dir>/llama-server.exe` → `backends/ggml-org/<variant>/`;
//! 2) старый плоский формат `backends/<variant>/` → `backends/ggml-org/<variant>/`.

use crate::engine::gpu_detector::GpuInfo;
use crate::engine::sources::{self, SourceSpec};
use downloader_core::DownloadOptions;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

/// Варианты движка llama.cpp в ассетах релизов ggml-org/llama.cpp.
pub const VARIANT_CUDA: &str = "cuda-12.4";
/// Актуальная сборка CUDA 13.x (мажорная версия может отличаться в новых релизах —
/// реальное имя записывается в engine_meta.json по имени скачанного ассета).
pub const VARIANT_CUDA13: &str = "cuda-13.3";
pub const VARIANT_CPU: &str = "cpu";
pub const VARIANT_VULKAN: &str = "vulkan";
/// ROCm для Windows — только современные AMD (RX 6000/7000+). На старых AMD
/// (RX 5xx/Vega/RDNA1) не работает — им нужен Vulkan.
pub const VARIANT_HIP: &str = "hip-radeon";
/// Значение конфига «подобрать автоматически по видеокарте».
pub const VARIANT_AUTO: &str = "auto";

const METADATA_FILE: &str = "engine_meta.json";

/// Семейство варианта движка — по нему проверяется совместимость с GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineFamily {
    Cpu,
    Cuda12,
    Cuda13,
    Vulkan,
    Hip,
}

impl EngineFamily {
    pub fn from_variant(variant: &str) -> EngineFamily {
        let v = variant.to_lowercase();
        if v.starts_with("cuda-13") {
            EngineFamily::Cuda13
        } else if v.starts_with("cuda-12") || v.contains("cuda") {
            EngineFamily::Cuda12
        } else if v.starts_with("vulkan") {
            EngineFamily::Vulkan
        } else if v.starts_with("hip") {
            EngineFamily::Hip
        } else {
            EngineFamily::Cpu
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            EngineFamily::Cpu => "CPU",
            EngineFamily::Cuda12 => "CUDA 12.x",
            EngineFamily::Cuda13 => "CUDA 13.x",
            EngineFamily::Vulkan => "Vulkan",
            EngineFamily::Hip => "HIP/ROCm",
        }
    }

    /// GPU-семейство (модель оффлоудится в VRAM при запуске)
    pub fn is_gpu(self) -> bool {
        !matches!(self, EngineFamily::Cpu)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct EngineMeta {
    pub tag: String,
    /// Вариант движка: "cpu", "cuda-12.4" или "cuda-13.x" (фактический, из имени ассета)
    #[serde(default)]
    pub variant: String,
    /// Источник бинарей ("ggml-org" / "beellama"); пусто/None у старых meta → ggml-org.
    #[serde(default)]
    pub source: String,
    pub installed_at: String,
}

#[derive(Deserialize, Clone)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize, Clone)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
}

/// Папка движка по умолчанию — рядом с exe (в папке установки программы)
pub fn default_dir(exe_dir: &Path) -> PathBuf {
    exe_dir.join("llamacpp")
}

/// Папка со всеми установленными бекендами: `<llamacpp_dir>/backends`
pub fn backends_dir(dir: &Path) -> PathBuf {
    dir.join("backends")
}

/// Папка источника: `<llamacpp_dir>/backends/<source>`
pub fn source_dir(dir: &Path, source: &str) -> PathBuf {
    backends_dir(dir).join(source)
}

/// Папка конкретного варианта бекенда: `<llamacpp_dir>/backends/<source>/<variant>`
pub fn variant_dir(dir: &Path, source: &str, variant: &str) -> PathBuf {
    source_dir(dir, source).join(variant)
}

/// Старый плоский путь (до multi-source): `<llamacpp_dir>/backends/<variant>` —
/// только для миграции, в рантайме не использовать.
#[allow(dead_code)]
fn flat_variant_dir(dir: &Path, variant: &str) -> PathBuf {
    backends_dir(dir).join(variant)
}

/// Все известные варианты бекенда (для дропдауна в настройках)
pub fn all_variants() -> Vec<String> {
    vec![
        VARIANT_CPU.to_string(),
        VARIANT_CUDA.to_string(),
        VARIANT_CUDA13.to_string(),
        VARIANT_VULKAN.to_string(),
        VARIANT_HIP.to_string(),
    ]
}

/// Известен ли вариант (не "auto" и есть в списке)
pub fn is_known_variant(variant: &str) -> bool {
    all_variants().iter().any(|v| v == variant)
}

/// Единственный маппинг «поколение CUDA → id варианта движка».
/// Единственное место, где `CudaGen` превращается в то, что лежит в папке
/// `backends/<source>/<variant>/` — чтобы авто-подбор, подпись в UI и тексты
/// диагностики не разъезжались по разным формулировкам.
pub fn cuda_gen_variant(gen: crate::engine::gpu_detector::CudaGen) -> &'static str {
    use crate::engine::gpu_detector::CudaGen;
    match gen {
        CudaGen::Cuda13 => VARIANT_CUDA13,
        CudaGen::Cuda12 => VARIANT_CUDA,
    }
}

/// Автоопределение варианта по GPU. Решение принимает `required_cuda_gen`
/// (единая точка правды об архитектуре и драйвере), здесь только маппинг:
/// Blackwell → cuda-13.x; Turing+ на свежем драйвере → cuda-13.x;
/// Maxwell/Pascal/Volta и неизвестная архитектура → cuda-12.4; иначе CPU.
pub fn select_variant() -> String {
    use crate::engine::gpu_detector::{detect_gpu, required_cuda_gen};
    let gpu = detect_gpu();
    match required_cuda_gen(&gpu) {
        Some(gen) => cuda_gen_variant(gen).to_string(),
        None => VARIANT_CPU.to_string(),
    }
}

/// Итоговый вариант по предпочтению юзера: "auto"/None → подбор по GPU,
/// явный известный вариант → как есть, неизвестный → авто.
pub fn resolve_variant(pref: Option<&str>) -> String {
    match pref {
        Some(p) if !p.is_empty() && p != VARIANT_AUTO && is_known_variant(p) => p.to_string(),
        _ => select_variant(),
    }
}

/// Совместим ли установленный бекенд с архитектурой видеокарты «в принципе».
/// Возвращает `None`, если несовместимости по составу сборки нет (в том числе
/// когда судить нельзя: архитектура неизвестна, вариант не CUDA).
///
/// Здесь живёт единственный ответ на вопрос «упал ли движок из-за того, что в
/// сборке нет ядер», потому что он зависит от двух фактов сразу: архитектуры
/// карты (`gpu_detector`) и состава сборки (`MIN_COMPUTE_MAJOR_CUDA13`).
/// Возвращает пару `(нужный вариант, установленный вариант)`.
pub fn arch_incompatibility(
    gpu: &GpuInfo,
    installed_variant: &str,
) -> Option<(&'static str, &'static str)> {
    match EngineFamily::from_variant(installed_variant) {
        // В сборке cuda-13.x ядра только от sm_75: Maxwell/Pascal/Volta не входят.
        EngineFamily::Cuda13 if !crate::engine::gpu_detector::cuda13_arch_supported(gpu) => {
            Some((VARIANT_CUDA, VARIANT_CUDA13))
        }
        // В сборке cuda-12.x нет ядер Blackwell (sm_120).
        EngineFamily::Cuda12 if gpu.compute_major >= 12 => Some((VARIANT_CUDA13, VARIANT_CUDA)),
        _ => None,
    }
}

/// Человекочитаемое описание варианта для UI (подсказка в дропдауне).
/// Границы архитектур — не украшение: сборка `cuda-13.x` физически не
/// содержит ядер младше sm_75 (см. `MIN_COMPUTE_MAJOR_CUDA13`), поэтому
/// подпись обязана называть нижнюю границу, иначе юзер выберет вариант,
/// который гарантированно упадёт с `CUDA_ERROR_NO_KERNEL_IMAGE`.
pub fn variant_note(variant: &str) -> &'static str {
    match variant {
        VARIANT_CPU => "Работает на любом компьютере, без видеокарты",
        VARIANT_CUDA => "NVIDIA от Maxwell (GTX 9xx) до RTX 40xx. Самый совместимый вариант — выбирайте его, если сомневаетесь в видеокарте",
        VARIANT_CUDA13 => "NVIDIA Turing и новее (GTX 16xx, RTX 20xx–50xx) с драйвером CUDA 13+ (580+). На GTX 10xx и старше НЕ работает: в сборке нет ядер старше sm_75",
        VARIANT_VULKAN => "Любые видеокарты: AMD, Intel, NVIDIA (через Vulkan)",
        VARIANT_HIP => "Только современные AMD: RX 6000/7000 (ROCm). На старых AMD (RX 5xx, Vega, RX 5700) не работает — выберите Vulkan",
        _ => "",
    }
}

/// Описание варианта для дропдауна в настройках
#[derive(Serialize, Clone)]
pub struct VariantInfo {
    pub id: String,
    pub label: String,
    pub note: String,
    /// Этот вариант подобрал бы авто-режим на текущей машине
    pub recommended: bool,
    pub installed: bool,
}

/// Список вариантов для дропдауна + установлен ли каждый на диске (для источника).
pub fn available_variants(dir: &Path, source: &str) -> Vec<VariantInfo> {
    let auto = select_variant();
    let installed = list_installed_variants(dir, source);
    all_variants()
        .into_iter()
        .map(|id| VariantInfo {
            label: variant_label(&id).to_string(),
            note: variant_note(&id).to_string(),
            recommended: id == auto,
            installed: installed.iter().any(|v| v == &id),
            id,
        })
        .collect()
}

pub fn variant_label(variant: &str) -> &'static str {
    match variant {
        VARIANT_CPU => "CPU (процессор)",
        VARIANT_CUDA => "CUDA 12.x (NVIDIA)",
        VARIANT_CUDA13 => "CUDA 13.x (NVIDIA, драйвер 580+)",
        VARIANT_VULKAN => "Vulkan (любая видеокарта)",
        VARIANT_HIP => "HIP / ROCm (AMD RX 6000/7000+)",
        VARIANT_AUTO => "Авто (рекомендуется)",
        _ => "Вариант (неизвестный)",
    }
}

/// Имена ассетов движка в релизах зависят от источника (asset_prefix):
/// - `{prefix}{tag}-bin-win-{variant}-x64.zip` — движок (llama-server.exe + ggml-бэкенды).
///   В релизах b10275+ НЕ содержит CUDA-рантайм (cublas64_*.dll): его нужно
///   докачать отдельным архивом (см. find_cudart_asset).
/// - cudart-архив (cudart_pattern) — CUDA-рантайм (cublas64_*.dll и др.).
/// ВАЖНО: cudart-архив НЕ кандидат в движок — поиск движка исключает всё,
/// содержащее "cudart".
fn asset_name_candidates(spec: &SourceSpec, tag: &str, variant: &str) -> Vec<String> {
    vec![format!(
        "{}{}-bin-win-{}-x64.zip",
        spec.asset_prefix, tag, variant
    )]
}

/// Фактический вариант из имени ассета:
/// "llama-b10278-bin-win-cuda-13.3-x64.zip" → "cuda-13.3",
/// "beellama-v0.4.6-bin-win-cuda-12.4-x64.zip" → "cuda-12.4",
/// "cudart-llama-bin-win-cuda-12.4-x64.zip" → "cuda-12.4"
fn variant_from_asset_name(name: &str) -> Option<String> {
    let stem = name.strip_suffix("-x64.zip")?;
    let idx = stem.rfind("-win-")?;
    let v = &stem[idx + 5..];
    if v.is_empty() {
        return None;
    }
    Some(v.to_string())
}

/// Поиск ассета по семейству (cuda-12 / cuda-13 / vulkan / hip): мажорная версия
/// CUDA в имени может отличаться от ожидаемой (например cuda-13.4 вместо cuda-13.3).
fn find_asset_by_family<'a>(
    release: &'a GitHubRelease,
    family: EngineFamily,
) -> Option<(&'a GitHubAsset, String)> {
    // needle-ы семейства. Для HIP поддерживаем оба имени: старое -win-hip и новое
    // -win-rocm (реальный ассет теперь llama-<tag>-bin-win-rocm-*.zip).
    let (needles, fallback): (&[&str], &str) = match family {
        EngineFamily::Cuda13 => (&["-win-cuda-13"], "cuda-13"),
        EngineFamily::Cuda12 => (&["-win-cuda-12"], "cuda-12"),
        EngineFamily::Vulkan => (&["-win-vulkan"], "vulkan"),
        EngineFamily::Hip => (&["-win-rocm", "-win-hip"], "hip-radeon"),
        EngineFamily::Cpu => (&["-win-cpu"], "cpu"),
    };
    for asset in &release.assets {
        // cudart-архив — только CUDA DLL, это не движок (общий фильтр для всех источников)
        if asset.name.contains("cudart") {
            continue;
        }
        // Хост собирается только под x64: часть источников (PrismML) публикует
        // arm64-ассеты с той же подстрокой семейства (-win-cpu-arm64,
        // -win-cuda-13.4-arm64), причём в списке ассетов они идут РАНЬШЕ x64.
        if asset.name.contains("arm64") {
            continue;
        }
        if !asset.name.ends_with("-x64.zip") {
            continue;
        }
        if needles.iter().any(|n| asset.name.contains(n)) {
            // HIP нормализуем всегда в "hip-radeon" (папка/метаданные зависят от выбора
            // юзера, а не от конкретной версии ROCm). Остальные — берём фактическую
            // версию из имени (важно для cudart и метаданных), иначе fallback по семейству.
            let actual = if family == EngineFamily::Hip {
                "hip-radeon".to_string()
            } else {
                variant_from_asset_name(&asset.name).unwrap_or_else(|| fallback.to_string())
            };
            return Some((asset, actual));
        }
    }
    None
}

fn find_engine_asset<'a>(
    release: &'a GitHubRelease,
    spec: &SourceSpec,
    variant: &str,
) -> Option<(&'a GitHubAsset, String)> {
    let tag = &release.tag_name;
    let candidates = asset_name_candidates(spec, tag, variant);
    for name in &candidates {
        if let Some(asset) = release.assets.iter().find(|a| a.name == *name) {
            return Some((asset, variant.to_string()));
        }
    }
    // Фолбэк по маске: могло измениться форматирование имени
    let prefix = &spec.asset_prefix;
    if let Some(asset) = release.assets.iter().find(|a| {
        a.name
            .starts_with(&format!("{}{}-bin-win-{}", prefix, tag, variant))
            && a.name.ends_with("-x64.zip")
            && !a.name.contains("cudart")
    }) {
        return Some((asset, variant.to_string()));
    }
    // Фолбэк по семейству: сменилась минорная версия CUDA (cuda-13.3 → cuda-13.4)
    if let Some(hit) = find_asset_by_family(release, EngineFamily::from_variant(variant)) {
        return Some(hit);
    }
    None
}

/// Ищет отдельный архив CUDA-рантайма (паттерн из SourceSpec.cudart_pattern).
/// В новых релизах ggml-org (b10275+) CUDA-библиотеки вынесены из основного
/// архива в cudart-llama-bin; у BeeLlama паттерн просто "cudart"
/// (`beellama-{tag}-cudart-win-{variant}-x64.zip`).
/// Без них ggml-cuda.dll не грузится и llama-server тихо работает на CPU.
/// ВАЖНО: НИКОГДА не возвращать main-bin ассет (`-bin-`) — это движок, не cudart.
fn find_cudart_asset<'a>(
    release: &'a GitHubRelease,
    spec: &SourceSpec,
    variant: &str,
) -> Option<(&'a GitHubAsset, String)> {
    let family = EngineFamily::from_variant(variant);
    let needle = match family {
        EngineFamily::Cuda13 => "-win-cuda-13",
        EngineFamily::Cuda12 => "-win-cuda-12",
        _ => return None,
    };
    // cudart-архив обязан содержать cudart_pattern и НЕ быть main-bin движком
    for asset in &release.assets {
        if !asset.name.contains(&spec.cudart_pattern) {
            continue;
        }
        // PrismML публикует и arm64-рантаймы (cudart-llama-bin-win-cuda-13.4-arm64.zip):
        // на x64-хосте они не нужны, а в списке ассетов идут раньше x64.
        if asset.name.contains("arm64") {
            continue;
        }
        if !asset.name.ends_with("-x64.zip") || !asset.name.contains(needle) {
            continue;
        }
        // Guard: main движок — "{prefix}{tag}-bin-win-…" и cudart_pattern в нём
        // не должен совпадать по определению; доп. исключение на всякий случай.
        if asset.name.contains("-bin-win-") && !asset.name.contains("cudart-") {
            continue;
        }
        let actual = variant_from_asset_name(&asset.name).unwrap_or_else(|| variant.to_string());
        return Some((asset, actual));
    }
    None
}

pub fn meta_path(dir: &Path, source: &str, variant: &str) -> PathBuf {
    variant_dir(dir, source, variant).join(METADATA_FILE)
}

/// Установлен ли конкретный вариант бекенда: главный бинарь на месте
pub fn is_installed(dir: &Path, source: &str, variant: &str) -> bool {
    variant_dir(dir, source, variant)
        .join("llama-server.exe")
        .exists()
}

/// Метаданные установленного варианта (None если не установлен)
pub fn installed_meta(dir: &Path, source: &str, variant: &str) -> Option<EngineMeta> {
    if !is_installed(dir, source, variant) {
        return None;
    }
    let data = fs::read_to_string(meta_path(dir, source, variant)).ok()?;
    serde_json::from_str(&data).ok()
}

/// Какие варианты бекенда реально установлены для источника
pub fn list_installed_variants(dir: &Path, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(source_dir(dir, source)) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        // Только папки с engine_meta.json (внутренние папки чужих архивов игнорируем)
        if path.join(METADATA_FILE).exists() {
            out.push(name);
        }
    }
    out.sort();
    out
}

/// Какие источники имеют хотя бы один установленный вариант.
pub fn list_installed_sources(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for spec in sources::all_sources() {
        if !list_installed_variants(dir, &spec.id).is_empty() {
            out.push(spec.id);
        }
    }
    out
}

/// Установлен ли ХОТЯ БЫ один вариант бекенда (любой источник)
pub fn has_any_installed(dir: &Path) -> bool {
    !list_installed_sources(dir).is_empty()
}

/// Миграция старого формата (бинарь лежал в корне <llamacpp_dir>, meta в корне)
/// → новый: backends/ggml-org/<variant>/. Возвращает вариант, в который
/// перенесён движок.
pub fn migrate_legacy_layout(dir: &Path) -> Result<Option<String>, String> {
    let root_exe = dir.join("llama-server.exe");
    if !root_exe.exists() {
        return Ok(None);
    }
    let root_meta_path = dir.join(METADATA_FILE);
    let variant = fs::read_to_string(&root_meta_path)
        .ok()
        .and_then(|data| serde_json::from_str::<EngineMeta>(&data).ok())
        .map(|m| m.variant)
        .filter(|v| is_known_variant(v))
        .unwrap_or_else(|| VARIANT_CPU.to_string());

    // Уже перенесено ранее — просто убираем дубль из корня
    let target = variant_dir(dir, sources::default_source_id().as_str(), &variant);
    if is_installed(dir, sources::default_source_id().as_str(), &variant) {
        let _ = fs::remove_file(&root_exe);
        let _ = fs::remove_file(&root_meta_path);
        return Ok(Some(variant));
    }

    fs::create_dir_all(&target)
        .map_err(|e| format!("Не удалось создать {}: {}", target.display(), e))?;
    let entries =
        fs::read_dir(dir).map_err(|e| format!("Ошибка чтения {}: {}", dir.display(), e))?;
    let mut moved = 0u32;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        // Не трогаем папку backends и файл скачивания
        if name == "backends" || name == "engine.zip" {
            continue;
        }
        let dest = target.join(name);
        if dest.exists() {
            continue;
        }
        if fs::rename(&path, &dest).is_ok() {
            moved += 1;
        }
    }
    if moved == 0 {
        return Err("Не удалось перенести файлы движка в новый формат.".to_string());
    }
    Ok(Some(variant))
}

/// Миграция плоского multi-source-формата: `backends/<variant>/` →
/// `backends/ggml-org/<variant>/` (старые установки без уровня source).
/// No-op, если level source уже есть или variant не установлен плоско.
/// Возвращает количество перенесённых вариантов.
pub fn migrate_sources_layout(dir: &Path) -> u32 {
    let default_src = sources::default_source_id();
    let mut moved = 0u32;
    let Ok(entries) = fs::read_dir(backends_dir(dir)) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        // Уже на уровне source — пропускаем
        if sources::is_known_source(&name) {
            continue;
        }
        // Плоский вариант (cpu / cuda-12.4 / …) — переносим в default source
        if !is_known_variant(&name) {
            continue;
        }
        let target = variant_dir(dir, &default_src, &name);
        if target.join(METADATA_FILE).exists() {
            continue; // уже есть в новом месте — не трогаем старую копию
        }
        if fs::create_dir_all(&target).is_err() {
            continue;
        }
        // path уже = flat_variant_dir(dir, name) — переносим whole dir
        if fs::rename(&path, &target).is_ok() {
            moved += 1;
        }
    }
    moved
}

/// VC++ 2015-2022 x64 runtime DLL, которые требуются MSVC-сборке llama-server.exe.
/// Без них процесс падает с 0xC0000135 (STATUS_DLL_NOT_FOUND) — «система не
/// обнаружила VCRUNTIME140.dll». Чтобы движок работал «из коробки» без ручной
/// установки Visual C++ Redistributable, эти DLL копируются рядом с llama-server.exe
/// (берутся из бандла приложения: папка `redist/` рядом с exe приложения).
const VC_REDIST_DLLS: &[&str] = &[
    "vcruntime140.dll",
    "vcruntime140_1.dll",
    "msvcp140.dll",
    "msvcp140_1.dll",
    "concrt140.dll",
];

/// Гарантирует наличие DLL рантайма VC++ в `engine_exe_dir` (рядом с llama-server.exe).
/// Источник (по приоритету): папка `redist/` рядом с exe приложения (бандлится в
/// установщик), затем сама папка exe приложения, затем System32 (если рантайм уже в системе).
pub fn ensure_vc_redist(engine_exe_dir: &Path, on_log: &dyn Fn(String)) {
    let app_exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_default();

    let mut sources: Vec<PathBuf> = vec![app_exe_dir.join("redist"), app_exe_dir];
    if let Some(sysroot) = std::env::var_os("SystemRoot") {
        sources.push(PathBuf::from(sysroot).join("System32"));
    }

    for dll in VC_REDIST_DLLS {
        let dst = engine_exe_dir.join(dll);
        if dst.exists() {
            continue;
        }
        let mut copied = false;
        for src_dir in &sources {
            let src = src_dir.join(dll);
            if src.exists() {
                if fs::copy(&src, &dst).is_ok() {
                    copied = true;
                    break;
                }
            }
        }
        if copied {
            on_log(format!(
                "  ✓ Рантайм VC++ добавлен рядом с движком: {}",
                dll
            ));
        } else {
            on_log(format!(
                "  ⚠️ Рантайм VC++ {} не найден рядом с приложением — если его нет в System32, движок не запустится.",
                dll
            ));
        }
    }
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent("king-orch-app/1.0")
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .map_err(|e| format!("Ошибка создания HTTP-клиента: {}", e))
}

/// Чистая (без сети) логика выбора релиза: из списка релизов (от новых к старым)
/// возвращает первый, в котором есть готовый бинарник движка для данного варианта.
/// Так мы не зависим от того, является ли "последний" релиз source-only (v0.3.0) или
/// содержит бинарники, и не привязаны к конкретному формату тега/имени файла.
/// Если source.prefer_stable — сначала ищем среди stable (не prerelease, тег без
/// "preview"), затем fallback на любой с бинарником.
fn first_release_with_engine(
    releases: &[GitHubRelease],
    spec: &SourceSpec,
    variant: &str,
) -> Option<GitHubRelease> {
    if spec.prefer_stable {
        if let Some(rel) = releases.iter().find(|r| {
            !r.prerelease
                && !r.tag_name.to_lowercase().contains("preview")
                && find_engine_asset(r, spec, variant).is_some()
        }) {
            return Some(rel.clone());
        }
    }
    releases
        .iter()
        .find(|r| find_engine_asset(r, spec, variant).is_some())
        .cloned()
}

/// Получить с GitHub самый свежий релиз источника, содержащий готовый бинарник
/// движка для запрошенного варианта (платформа Windows x64).
async fn fetch_release_with_engine(
    client: &reqwest::Client,
    spec: &SourceSpec,
    variant: &str,
) -> Result<GitHubRelease, String> {
    // 1) Основной путь: сканируем список релизов (новые сначала).
    let releases_url = sources::releases_url(spec);
    let resp = client.get(&releases_url).send().await.map_err(|e| {
        format!(
            "Ошибка запроса GitHub API: {}",
            crate::engine::llm::chain_err(&e, 3)
        )
    })?;
    let status = resp.status();
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        return Err(
            "Превышен лимит запросов к GitHub API. Подождите несколько минут и повторите установку."
                .to_string(),
        );
    }
    if !status.is_success() {
        return Err(format!("GitHub API вернул HTTP {}", status));
    }
    let releases: Vec<GitHubRelease> = resp
        .json()
        .await
        .map_err(|e| format!("Ошибка парсинга ответа GitHub: {}", e))?;

    if let Some(rel) = first_release_with_engine(&releases, spec, variant) {
        return Ok(rel);
    }

    // 2) Запасной путь: в стабильном source-only релизе есть файл nightly-tag.txt с тегом
    //    ночной сборки (напр. b10621). Читаем его и запрашиваем релиз по этому тегу —
    //    это устойчиво на случай, если формат списка релизов когда-либо изменится.
    for rel in &releases {
        for asset in &rel.assets {
            if asset.name != "nightly-tag.txt" {
                continue;
            }
            if let Ok(nightly_resp) = client.get(&asset.browser_download_url).send().await {
                if let Ok(tag) = nightly_resp.text().await {
                    let tag = tag.trim();
                    if tag.is_empty() {
                        continue;
                    }
                    let url = sources::release_by_tag_url(spec, tag);
                    if let Ok(resp2) = client.get(&url).send().await {
                        if resp2.status().is_success() {
                            if let Ok(rel2) = resp2.json::<GitHubRelease>().await {
                                if find_engine_asset(&rel2, spec, variant).is_some() {
                                    return Ok(rel2);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Err(format!(
        "Не найден релиз «{}» с готовым движком для варианта «{}». Проверьте доступ к GitHub (api.github.com) и повторите позже.",
        spec.id, variant
    ))
}

fn sha256_file(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut file = fs::File::open(path).map_err(|e| format!("Ошибка чтения файла: {}", e))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Ошибка чтения: {}", e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let hex: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect();
    Ok(hex)
}

/// Сверка скачанного файла с digest из GitHub API (`"sha256:<hex>"`).
/// Битый файл удаляется — мусор на диске пользователя не оставляем.
fn verify_sha256(path: &Path, digest: Option<&str>, what: &str) -> Result<(), String> {
    let Some(raw) = digest else {
        return Ok(()); // ассет не помечен контрольной суммой — сверять не с чем
    };
    let expected = raw.strip_prefix("sha256:").unwrap_or(raw);
    let actual = sha256_file(path)?;
    if actual.eq_ignore_ascii_case(expected) {
        return Ok(());
    }
    let _ = fs::remove_file(path);
    Err(format!(
        "Контрольная сумма {} не совпала! Ожидалось {}, получено {}. Загрузка повреждена.",
        what, expected, actual
    ))
}

/// Ключ семейства для имени папки общего CUDA-рантайма.
/// Внутри одной мажорной версии набор DLL одинаков (все CUDA 12.x грузят
/// `cudart64_12.dll`, `nvrtc64_120_*`), поэтому granularity по мажору и есть
/// правильная: меняется набор — меняется папка.
impl EngineFamily {
    pub fn cudart_key(self) -> Option<&'static str> {
        match self {
            EngineFamily::Cuda12 => Some("cuda-12"),
            EngineFamily::Cuda13 => Some("cuda-13"),
            _ => None,
        }
    }
}

/// Главная DLL, без которой CUDA-режим не работает (ggml-cuda.dll не загрузится).
pub fn required_cudart_dll(family: EngineFamily) -> Option<&'static str> {
    match family {
        EngineFamily::Cuda13 => Some("cublas64_13.dll"),
        EngineFamily::Cuda12 => Some("cublas64_12.dll"),
        _ => None,
    }
}

/// Общая папка CUDA-рантайма: `backends/_cudart/<семейство>/`.
///
/// ЕДИНСТВЕННОЕ место, где лежат CUDA-DLL — их НЕ копируют в папку каждого
/// варианта. Причина: BeeLlama — форк llama.cpp и перевыкладывает ТОТ ЖЕ
/// апстримный redistributable NVIDIA, что и ggml-org (для cuda-12.4 sha256
/// архивов `cudart-llama-bin-win-cuda-12.4-x64.zip` и
/// `beellama-v0.4.7-cudart-win-cuda-12.4-x64.zip` совпадают байт-в-байт).
/// Копии в `backends/<source>/<variant>/` означали бы ×N дублей по ~370 МБ.
///
/// Доступ к DLL — через PATH дочернего процесса (см. `child_path_with_cudart`):
/// Windows ищет библиотеки рядом с exe, затем в System32, затем по PATH.
pub fn cudart_dir(dir: &Path, family: EngineFamily) -> Option<PathBuf> {
    Some(backends_dir(dir).join("_cudart").join(family.cudart_key()?))
}

/// Готова ли пара «движок + CUDA-рантайм» к запуску.
///
/// Общая папка — основной вариант. Рядом с exe и в System32 проверяются ради
/// обратной совместимости: установки, сделанные до появления `_cudart/`, держат
/// DLL в папке варианта и продолжают работать как раньше.
pub fn cudart_ready(dir: &Path, family: EngineFamily, variant_dir: &Path) -> Result<(), String> {
    let Some(dll) = required_cudart_dll(family) else {
        return Ok(()); // не CUDA-вариант — CUDA-рантайм не нужен
    };
    let in_shared = cudart_dir(dir, family).is_some_and(|p| p.join(dll).exists());
    let in_variant = variant_dir.join(dll).exists();
    let in_system = Path::new(r"C:\Windows\System32").join(dll).exists();
    if in_shared || in_variant || in_system {
        return Ok(());
    }
    Err(format!(
        "Не найден CUDA-рантайм ({dll}).\n\
         Без него ggml-cuda.dll не загрузится и движок ТИХО уйдёт в CPU.\n\
         Решение: Настройки → «Движок запуска нейромоделей» → переустановите движок \
         (установщик докачает рантайм автоматически)."
    ))
}

/// PATH для дочернего процесса движка: папка общего CUDA-рантайма впереди
/// системного PATH. Нужна, потому что DLL лежат в `_cudart/`, а не рядом с exe.
///
/// `None`, если общей папки нет (не-CUDA вариант, CPU, старые установки) —
/// тогда PATH процесса не трогаем.
pub fn child_path_with_cudart(dir: &Path, family: EngineFamily) -> Option<String> {
    let shared = cudart_dir(dir, family)?;
    if !shared.is_dir() {
        return None;
    }
    let existing = std::env::var("PATH").unwrap_or_default();
    Some(format!("{};{}", shared.display(), existing))
}

/// Извлечение ВСЕГО содержимого архива в dest_dir (с подпапками, например backends/)
fn extract_all<L: Fn(String)>(zip_path: &Path, dest_dir: &Path, on_log: &L) -> Result<u32, String> {
    on_log("📦 Распаковка движка llama.cpp...".to_string());
    let data = fs::read(zip_path).map_err(|e| format!("Ошибка чтения zip: {}", e))?;
    let mut archive =
        zip::ZipArchive::new(Cursor::new(data)).map_err(|e| format!("Ошибка чтения zip: {}", e))?;

    let mut count = 0u32;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Ошибка чтения zip-записи: {}", e))?;
        let name = entry.name().replace('\\', "/");
        let clean = name.trim_start_matches('/');
        if clean.is_empty() || clean.ends_with('/') {
            continue;
        }
        let out_path = dest_dir.join(clean);
        // Защита от path traversal: файл обязан остаться внутри dest_dir
        if !out_path.starts_with(dest_dir) {
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Ошибка создания папки {}: {}", parent.display(), e))?;
        }
        let mut out_file = fs::File::create(&out_path)
            .map_err(|e| format!("Ошибка создания {}: {}", out_path.display(), e))?;
        std::io::copy(&mut entry, &mut out_file)
            .map_err(|e| format!("Ошибка распаковки {}: {}", clean, e))?;
        count += 1;
    }
    Ok(count)
}

/// Удаление содержимого папки движка (перед распаковкой новой версии)
fn clear_dir(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

/// Поиск `llama-server.exe` под папкой движка. Часть архивов (Jan-формат,
/// cudart-архивы b10275+) кладёт бинарь в подпапку `backends/<tag>/<variant>/build/bin/`,
/// а наш движок ожидает его в корне папки варианта. Возвращает папку с бинарём.
fn find_server_dir(root: &Path) -> Option<PathBuf> {
    let mut queue: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(cur) = queue.pop() {
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                queue.push(path);
            } else if path
                .file_name()
                .map(|n| n == "llama-server.exe")
                .unwrap_or(false)
            {
                return Some(cur);
            }
        }
    }
    None
}

/// Подъём содержимого вложенной папки с llama-server.exe в корень папки варианта
/// (если архив имел структуру backends/<tag>/<variant>/build/bin/...).
fn lift_server_files(variant_root: &Path, on_log: &dyn Fn(String)) -> Result<(), String> {
    if variant_root.join("llama-server.exe").exists() {
        return Ok(());
    }
    let Some(src) = find_server_dir(variant_root) else {
        return Err(
            "После распаковки llama-server.exe не найден — архив повреждён или изменил структуру."
                .to_string(),
        );
    };
    if src == variant_root {
        return Ok(());
    }
    on_log(format!(
        "📁 Архив имел вложенную структуру — поднимаю файлы из {}",
        src.display()
    ));
    let entries =
        fs::read_dir(&src).map_err(|e| format!("Ошибка чтения {}: {}", src.display(), e))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let dest = variant_root.join(&name);
        if dest.exists() {
            continue;
        }
        fs::rename(&path, &dest).map_err(|e| format!("Ошибка переноса {}: {}", name, e))?;
    }
    // Чистим опустевшие подпапки старой структуры (backends/<tag>/<variant>/build)
    let mut cur = src.clone();
    while cur != *variant_root {
        let _ = fs::remove_dir(&cur);
        cur = match cur.parent() {
            Some(p) => p.to_path_buf(),
            None => break,
        };
    }
    Ok(())
}

/// Установка (или обновление) варианта бекенда из указанного источника.
/// Ставится в `backends/<source>/<variant>/`, остальные установленные варианты/источники
/// не трогаются (side-by-side).
/// Прогресс скачивания идёт через единый plugin-downloader (`downloader:progress`),
/// поэтому отдельный `on_progress` не нужен.
pub async fn install<L: Fn(String) + Send + Sync>(
    dir: &Path,
    source: &str,
    variant: &str,
    on_log: L,
) -> Result<EngineMeta, String> {
    let staging = staging_dir(dir, source, variant);
    let result = install_inner(dir, source, variant, &staging, &on_log).await;
    if result.is_err() {
        // Мусор неудавшейся установки не копим — старая версия остаётся рабочей.
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

async fn install_inner<L: Fn(String) + Send + Sync>(
    dir: &Path,
    source: &str,
    variant: &str,
    staging: &Path,
    on_log: &L,
) -> Result<EngineMeta, String> {
    let spec = sources::source_spec(source)
        .ok_or_else(|| format!("Неизвестный источник движка: {}", source))?;
    let target = variant_dir(dir, source, variant);

    // Staging-папка РЯДОМ с целевой (внутри backends/<source>/): без meta-файла,
    // поэтому перечисление установленных вариантов её не видит. Установленная
    // версия НЕ удаляется до полного успеха (инцидент 08.11.26: клиринг до
    // скачивания при сетевой ошибке оставлял пользователя без движка).
    let _ = fs::remove_dir_all(staging);
    fs::create_dir_all(staging)
        .map_err(|e| format!("Не удалось создать папку {}: {}", staging.display(), e))?;

    on_log(format!(
        "🔄 Источник «{}», вариант «{}»: поиск актуального релиза с готовым движком…",
        spec.label, variant
    ));
    let client = http_client()?;
    let release = fetch_release_with_engine(&client, &spec, variant).await?;

    let asset = find_engine_asset(&release, &spec, variant).ok_or_else(|| {
        format!(
            "В релизе {} не найден ассет движка для варианта «{}». Возможно, формат релизов изменился — сообщите разработчику.",
            release.tag_name, variant
        )
    })?;
    let actual_variant = asset.1.clone();
    if actual_variant != variant {
        on_log(format!(
            "ℹ️ Точный вариант {} в релизе не найден — используется {} (совместим).",
            variant, actual_variant
        ));
    }

    let zip_path = staging.join("engine.zip");
    downloader_core::download(
        &asset.0.browser_download_url,
        &zip_path,
        DownloadOptions {
            label: format!("Движок {}", actual_variant),
            kind: "engine".into(),
            expected_size: Some(asset.0.size),
            ..Default::default()
        },
        Some(&on_log),
    )
    .await?;

    if let Some(digest) = &asset.0.digest {
        verify_sha256(&zip_path, Some(digest), "движка")?;
        on_log("✅ Контрольная сумма SHA-256 подтверждена".to_string());
    }

    // Всё собирается в staging: целевая папка не трогается до полного успеха.
    let file_count = extract_all(&zip_path, &staging, &on_log)?;
    let _ = fs::remove_file(&zip_path);

    // Архивы с вложенной структурой (Jan-формат, cudart и др.) — поднимаем бинарь наверх
    lift_server_files(&staging, &on_log)?;

    // Рантайм VC++ рядом с движком (чтобы работало без ручной установки
    // Visual C++ Redistributable — иначе llama-server падает с 0xC0000135).
    ensure_vc_redist(&staging, &on_log);

    // ── CUDA-рантайм (дополнение) ──
    // В релизах ggml-org b10275+ CUDA-библиотеки вынесены в отдельный архив
    // (cudart-llama-bin). У BeeLlama — свой cudart-архив (паттерн "cudart").
    // Без cublas64_*.dll рядом ggml-cuda.dll не грузится и движок тихо уходит в CPU.
    let main_asset_is_cudart = asset.0.name.contains("cudart");
    let family = EngineFamily::from_variant(&actual_variant);
    if !main_asset_is_cudart && matches!(family, EngineFamily::Cuda12 | EngineFamily::Cuda13) {
        // CUDA-рантайм — ОБЩИЙ на семейство, лежит в `backends/_cudart/<key>/`
        // и не копируется в папку варианта. Поэтому второй источник того же
        // семейства (BeeLlama поверх ggml-org) его не перекачивает и не дублирует.
        let shared = cudart_dir(&dir, family).ok_or_else(|| {
            format!(
                "Неизвестное семейство движка для CUDA-рантайма: {}",
                actual_variant
            )
        })?;
        let dll = required_cudart_dll(family).unwrap_or_default();

        if shared.join(dll).exists() {
            on_log(format!(
                "♻️ CUDA-рантайм уже установлен ({}): повторно не скачиваем.",
                shared.display()
            ));
        } else {
            let cudart = find_cudart_asset(&release, &spec, &actual_variant).ok_or_else(|| {
                format!(
                    "В релизе {} не найден архив CUDA-рантайма для «{}» — GPU-режим работать не будет.",
                    release.tag_name, actual_variant
                )
            })?;
            on_log(format!("⬇️ Дополнение CUDA-рантайма: {}", cudart.0.name));
            let cudart_zip = shared.join("cudart.zip");
            fs::create_dir_all(&shared)
                .map_err(|e| format!("Не удалось создать {}: {}", shared.display(), e))?;
            downloader_core::download(
                &cudart.0.browser_download_url,
                &cudart_zip,
                DownloadOptions {
                    label: format!("CUDA runtime {}", actual_variant),
                    kind: "engine".into(),
                    expected_size: Some(cudart.0.size),
                    ..Default::default()
                },
                Some(&on_log),
            )
            .await?;
            verify_sha256(&cudart_zip, cudart.0.digest.as_deref(), "CUDA-рантайма")?;
            let cudart_count = extract_all(&cudart_zip, &shared, &on_log)?;
            let _ = fs::remove_file(&cudart_zip);
            on_log(format!(
                "✅ CUDA-рантайм распакован в общую папку ({}): {} файлов",
                shared.display(),
                cudart_count
            ));
        }

        // ── Guard: cublas*_*.dll ОБЯЗАН быть после установки CUDA-варианта ──
        // Проверяется на staging ДО подмены: отказ не трогает старую версию
        // (staging подчистит wrapper install), юзер не получает «неготовый» бекенд.
        if let Err(msg) = cudart_ready(&dir, family, staging) {
            return Err(format!("{}\nИсточник: «{}».", msg, source));
        }
    }

    // Метаданные пишутся в staging ДО подмены: подменяется вся папка целиком,
    // после свопа новая версия сразу считается «установленной».
    let meta = EngineMeta {
        tag: release.tag_name.clone(),
        variant: actual_variant.clone(),
        source: source.to_string(),
        installed_at: chrono_now(),
    };
    let data = serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?;
    fs::write(staging.join(METADATA_FILE), data)
        .map_err(|e| format!("Ошибка записи метаданных: {}", e))?;

    // Подмена целевой папки — только после полного успеха новой версии.
    swap_staging_into_target(staging, &target, on_log)?;

    on_log(format!(
        "✅ Бекенд установлен: {} (источник {}, вариант {}). Распаковано файлов: {}.",
        release.tag_name, source, actual_variant, file_count
    ));
    Ok(meta)
}

/// Путь staging-папки установки: `<llama_dir>/backends/<source>/<variant>.staging`.
/// Сосед целевой папки; без meta-файла не видна `list_installed_variants`
/// (тот фильтрует по METADATA_FILE), поэтому сборка новой версии в ней
/// не выглядит «установленной».
pub fn staging_dir(dir: &Path, source: &str, variant: &str) -> PathBuf {
    source_dir(dir, source).join(format!("{}.staging", variant))
}

/// Подмена целевой папки содержимым staging — ТОЛЬКО когда новая версия
/// полностью готова (архив распакован, VC++ рантайм, guard, meta).
///
/// Порядок защищает старую версию: сначала старая → `<variant>.staging_old`
/// (rename падает, если движок запущен — файлы заняты, но старая версия ещё
/// цела), затем staging → target; при падении второго — откат старой на место.
/// Успех: backup удаляется. Первая установка (target нет) — просто rename.
fn swap_staging_into_target(
    staging: &Path,
    target: &Path,
    on_log: &dyn Fn(String),
) -> Result<(), String> {
    let backup = match target.file_name() {
        Some(name) => target.with_file_name(format!("{}.staging_old", name.to_string_lossy())),
        None => {
            return Err(format!(
                "Не удалось определить имя папки движка: {}",
                target.display()
            ))
        }
    };

    // Хвост прошлой неудачной установки не должен блокировать rename.
    let _ = fs::remove_dir_all(&backup);

    let had_old = target.exists();
    if had_old {
        fs::rename(target, &backup).map_err(|e| {
            format!(
                "Файлы движка заняты (движок запущен?) — обновление не выполнено, старая версия осталась рабочей. {}: {}",
                target.display(),
                e
            )
        })?;
    }

    if let Err(e) = fs::rename(staging, target) {
        // Откат: старая версия возвращается на место, staging подчистит wrapper.
        let _ = fs::rename(&backup, target);
        return Err(format!(
            "Не удалось подставить новую версию движка ({} → {}): {}",
            staging.display(),
            target.display(),
            e
        ));
    }

    let _ = fs::remove_dir_all(&backup);
    if had_old {
        on_log(
            "🔁 Старая версия заменена новой без удаления заранее (обновление атомарно)"
                .to_string(),
        );
    }
    Ok(())
}

/// Проверка наличия обновления конкретного варианта (только проверка, не установка)
pub async fn check_update<L: Fn(String)>(
    dir: &Path,
    source: &str,
    variant: &str,
    on_log: L,
) -> Result<Option<String>, String> {
    let meta = match installed_meta(dir, source, variant) {
        Some(m) => m,
        None => return Ok(None),
    };
    let spec = sources::source_spec(source)
        .ok_or_else(|| format!("Неизвестный источник движка: {}", source))?;
    let client = http_client()?;
    let release = fetch_release_with_engine(&client, &spec, variant).await?;
    if release.tag_name != meta.tag {
        on_log(format!(
            "🔄 Доступно обновление бекенда ({}): {} → {}",
            variant, meta.tag, release.tag_name
        ));
        Ok(Some(release.tag_name))
    } else {
        on_log(format!(
            "Бекенд llama.cpp актуален ({}): {}",
            variant, meta.tag
        ));
        Ok(None)
    }
}

/// Удаление конкретного варианта бекенда (освобождает ~300-500 МБ)
pub fn remove<L: Fn(String)>(
    dir: &Path,
    source: &str,
    variant: &str,
    on_log: &L,
) -> Result<(), String> {
    let target = variant_dir(dir, source, variant);
    if !target.exists() {
        return Ok(());
    }
    clear_dir(&target);
    let _ = fs::remove_dir(&target);
    on_log(format!(
        "🗑️ Бекенд «{}» удалён. Установите его заново, чтобы пользоваться этим режимом.",
        variant_label(variant)
    ));
    Ok(())
}

fn chrono_now() -> String {
    let now = std::time::SystemTime::now();
    let secs = now
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{}", secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::sources::source_spec;

    fn ggml() -> SourceSpec {
        source_spec("ggml-org").expect("ggml-org")
    }

    #[test]
    fn swap_replaces_target_and_cleans_backup() {
        let tmp = std::env::temp_dir().join(format!("llama_swap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let target = tmp.join("backends/ggml-org/b5857");
        let staging = tmp.join("backends/ggml-org/b5857.staging");

        // Первая установка: target нет → staging становится target
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("llama-server.exe"), "new").unwrap();
        swap_staging_into_target(&staging, &target, &|_| {}).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("llama-server.exe")).unwrap(),
            "new"
        );
        assert!(!staging.exists(), "staging переименован в target");
        assert!(!target.with_file_name("b5857.staging_old").exists());

        // Обновление: старая версия подменяется, backup чистится
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("llama-server.exe"), "newer").unwrap();
        swap_staging_into_target(&staging, &target, &|_| {}).unwrap();
        assert_eq!(
            fs::read_to_string(target.join("llama-server.exe")).unwrap(),
            "newer"
        );
        assert!(!staging.exists());
        assert!(!target.with_file_name("b5857.staging_old").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn failed_second_rename_rolls_back_old_version() {
        let tmp = std::env::temp_dir().join(format!("llama_swap_rollback_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let target = tmp.join("backends/ggml-org/b5857");
        let staging = tmp.join("backends/ggml-org/b5857.staging");

        // Старая версия установлена; staging не существует → второй rename падает,
        // rollback обязан вернуть старую версию на место.
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("llama-server.exe"), "old").unwrap();
        swap_staging_into_target(&staging, &target, &|_| {}).unwrap_err();
        assert_eq!(
            fs::read_to_string(target.join("llama-server.exe")).unwrap(),
            "old",
            "старая версия не тронута"
        );
        assert!(!target.with_file_name("b5857.staging_old").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn staging_dir_is_invisible_for_installed_listing() {
        let tmp = std::env::temp_dir().join(format!("llama_staging_vis_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let target = tmp.join("backends/ggml-org/b5857");
        let staging = staging_dir(&tmp, "ggml-org", "b5857");

        // Установленная версия: бинарь + meta
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("llama-server.exe"), "exe").unwrap();
        fs::write(
            meta_path(&tmp, "ggml-org", "b5857"),
            r#"{"tag":"b5857","variant":"b5857","source":"ggml-org","installed_at":"0"}"#,
        )
        .unwrap();

        // В staging сборка с бинарём, но БЕЗ meta → перечисление её не видит
        // (фильтр list_installed_variants — по METADATA_FILE)
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("llama-server.exe"), "exe").unwrap();

        assert_eq!(
            list_installed_variants(&tmp, "ggml-org"),
            vec!["b5857".to_string()]
        );
        // installed_meta без meta → None даже при живом бинаре
        assert!(installed_meta(&tmp, "ggml-org", "b5857.staging").is_none());

        let _ = fs::remove_dir_all(&tmp);
    }

    fn beellama() -> SourceSpec {
        source_spec("beellama").expect("beellama")
    }

    fn prismml() -> SourceSpec {
        source_spec("prismml").expect("prismml")
    }

    #[test]
    fn finds_prismml_asset_by_prefix_and_tag() {
        // Схема имён PrismML: «llama-prism-<bNNNNN>-<hash>-bin-win-<variant>-x64.zip».
        // Префикс «llama-» + фактический тег релиза = точное имя ассета.
        let release = release_with_tag(
            "prism-b10826-c9c34bc",
            &[
                "cudart-llama-bin-win-cuda-13.3-x64.zip",
                "llama-prism-b10826-c9c34bc-bin-win-cpu-arm64.zip",
                "llama-prism-b10826-c9c34bc-bin-win-cpu-x64.zip",
                "llama-prism-b10826-c9c34bc-bin-win-cuda-13.3-x64.zip",
                "llama-prism-b10826-c9c34bc-bin-win-cuda-13.4-arm64.zip",
                "llama-prism-b10826-c9c34bc-bin-win-vulkan-x64.zip",
            ],
        );
        let (asset, actual) = find_engine_asset(&release, &prismml(), VARIANT_CUDA13).unwrap();
        assert_eq!(
            asset.name,
            "llama-prism-b10826-c9c34bc-bin-win-cuda-13.3-x64.zip"
        );
        assert_eq!(actual, "cuda-13.3");

        let (asset, actual) = find_engine_asset(&release, &prismml(), VARIANT_CPU).unwrap();
        assert_eq!(asset.name, "llama-prism-b10826-c9c34bc-bin-win-cpu-x64.zip");
        assert_eq!(actual, "cpu");

        let (asset, actual) = find_engine_asset(&release, &prismml(), VARIANT_VULKAN).unwrap();
        assert_eq!(
            asset.name,
            "llama-prism-b10826-c9c34bc-bin-win-vulkan-x64.zip"
        );
        assert_eq!(actual, "vulkan");

        // cudart PrismML — та же схема, что у ggml-org (cudart-llama-bin-win-…)
        let (cudart, _) = find_cudart_asset(&release, &prismml(), "cuda-13.3").unwrap();
        assert_eq!(cudart.name, "cudart-llama-bin-win-cuda-13.3-x64.zip");
    }

    #[test]
    fn family_fallback_never_picks_arm64_assets() {
        // Регрессия: в релизах PrismML arm64-ассеты идут в списке РАНЬШЕ x64 и
        // содержат ту же подстроку семейства (-win-cpu, -win-cuda-13). Если
        // точного имени нет, фолбэк по семейству обязан пропустить arm64, а не
        // отдать сборку не под ту архитектуру.
        let release = release_with_tag(
            "prism-b10826-c9c34bc",
            &[
                "llama-prism-b10826-c9c34bc-bin-win-cpu-arm64.zip",
                "llama-prism-b10826-c9c34bc-bin-win-cuda-13.4-arm64.zip",
                "llama-prism-b10826-c9c34bc-bin-win-cuda-13.4-x64.zip",
            ],
        );
        // CPU: x64-сборки нет вовсе (только arm64) — движок НЕ выбирается,
        // вместо этого не должен вернуться arm64-ассет.
        assert!(find_asset_by_family(&release, EngineFamily::Cpu).is_none());
        assert!(find_engine_asset(&release, &prismml(), VARIANT_CPU).is_none());
        // CUDA 13: arm64 пропускается, x64-сборка находится по семейству
        let (asset, actual) = find_engine_asset(&release, &prismml(), VARIANT_CUDA13).unwrap();
        assert_eq!(
            asset.name,
            "llama-prism-b10826-c9c34bc-bin-win-cuda-13.4-x64.zip"
        );
        assert_eq!(actual, "cuda-13.4");
    }

    #[test]
    fn prismml_cudart_family_fallback_skips_arm64() {
        // cudart-13.4-arm64 идёт раньше x64-варианта — по семейству обязан
        // найтись именно x64-рантайм.
        let release = release_with_tag(
            "prism-b10826-c9c34bc",
            &[
                "cudart-llama-bin-win-cuda-13.4-arm64.zip",
                "cudart-llama-bin-win-cuda-13.4-x64.zip",
            ],
        );
        let (asset, actual) = find_cudart_asset(&release, &prismml(), "cuda-13.3").unwrap();
        assert_eq!(asset.name, "cudart-llama-bin-win-cuda-13.4-x64.zip");
        assert_eq!(actual, "cuda-13.4");
    }

    #[test]
    fn variant_from_asset_name_parses_old_and_new_formats() {
        assert_eq!(
            variant_from_asset_name("llama-b10278-bin-win-cuda-13.3-x64.zip").unwrap(),
            "cuda-13.3"
        );
        assert_eq!(
            variant_from_asset_name("cudart-llama-bin-win-cuda-12.4-x64.zip").unwrap(),
            "cuda-12.4"
        );
        assert_eq!(
            variant_from_asset_name("llama-b10278-bin-win-cpu-x64.zip").unwrap(),
            "cpu"
        );
        assert_eq!(
            variant_from_asset_name("beellama-v0.4.6-bin-win-cuda-12.4-x64.zip").unwrap(),
            "cuda-12.4"
        );
        assert_eq!(
            variant_from_asset_name("llama-b10278-bin-win-cuda-13.3-x64.zip.asc"),
            None
        );
    }

    #[test]
    fn family_from_variant() {
        assert_eq!(EngineFamily::from_variant("cpu"), EngineFamily::Cpu);
        assert_eq!(
            EngineFamily::from_variant("cuda-12.4"),
            EngineFamily::Cuda12
        );
        assert_eq!(
            EngineFamily::from_variant("cuda-13.3"),
            EngineFamily::Cuda13
        );
        assert_eq!(
            EngineFamily::from_variant("cuda-13.7"),
            EngineFamily::Cuda13
        );
        assert_eq!(EngineFamily::from_variant("vulkan"), EngineFamily::Vulkan);
        assert_eq!(EngineFamily::from_variant("hip-radeon"), EngineFamily::Hip);
        assert_eq!(EngineFamily::from_variant(""), EngineFamily::Cpu);
        assert!(EngineFamily::Vulkan.is_gpu());
        assert!(EngineFamily::Hip.is_gpu());
        assert!(!EngineFamily::Cpu.is_gpu());
    }

    #[test]
    fn resolve_variant_respects_user_preference() {
        // Явный известный вариант — возвращается как есть
        assert_eq!(resolve_variant(Some("vulkan")), "vulkan");
        assert_eq!(resolve_variant(Some("hip-radeon")), "hip-radeon");
        assert_eq!(resolve_variant(Some("cpu")), "cpu");
        // auto / None / неизвестный — автоопределение по GPU
        assert_eq!(resolve_variant(Some("auto")), select_variant());
        assert_eq!(resolve_variant(None), select_variant());
        assert_eq!(resolve_variant(Some("")), select_variant());
        assert_eq!(resolve_variant(Some("opencl")), select_variant());
        assert!(is_known_variant("vulkan"));
        assert!(is_known_variant("hip-radeon"));
        assert!(!is_known_variant("opencl"));
        assert!(!is_known_variant("auto"));
    }

    #[test]
    fn variant_labels_and_notes_are_user_friendly() {
        assert_eq!(variant_label("auto"), "Авто (рекомендуется)");
        assert_eq!(
            variant_label("hip-radeon"),
            "HIP / ROCm (AMD RX 6000/7000+)"
        );
        // Подсказка для HIP предупреждает про старые AMD
        assert!(variant_note("hip-radeon").contains("старых AMD"));
        assert!(variant_note("vulkan").contains("Любые видеокарты"));
        // CUDA 13.x — не «только RTX 50xx»: подходит для Turing+ (GTX 16xx, RTX 20xx–50xx)
        // с драйвером 580+. Подпись обязана называть нижнюю границу архитектуры,
        // иначе юзер выберет вариант, который гарантированно упадёт.
        assert_eq!(
            variant_label("cuda-13.3"),
            "CUDA 13.x (NVIDIA, драйвер 580+)"
        );
        assert!(variant_note("cuda-13.3").contains("GTX 16xx"));
        assert!(variant_note("cuda-13.3").contains("RTX 20xx"));
        assert!(variant_note("cuda-13.3").contains("580"));
        assert!(
            variant_note("cuda-13.3").contains("GTX 10xx"),
            "подпись cuda-13.x обязана предупреждать про GTX 10xx: {}",
            variant_note("cuda-13.3")
        );
        // cuda-12.x — самый совместимый вариант, и подпись должна предлагать
        // его тем, кто не уверен в своей видеокарте.
        assert!(variant_note("cuda-12.4").contains("GTX 9xx"));
        assert!(variant_note("cuda-12.4").contains("сомневаетесь"));
    }

    /// Регрессия: инцидент с 4 ГБ GPU. Свежий драйвер (CUDA 13) на карте
    /// младше Turing больше не приводит к выбору cuda-13.x, а ручной выбор
    /// cuda-13.x на такой карте распознаётся как несовместимость состава сборки.
    #[test]
    fn old_arch_pascal_and_volta_are_excluded_from_cuda13() {
        // Pascal sm_61, Maxwell sm_52, Volta sm_70 — ядер в cuda-13.x нет.
        for (major, minor) in [(5u32, 0u32), (5, 2), (6, 0), (6, 1), (7, 0)] {
            let gpu = gpu_with_arch(major, minor);
            assert!(
                arch_incompatibility(&gpu, VARIANT_CUDA13).is_some(),
                "sm_{}.{} не поддержан cuda-13.x — несовместимость обязана определяться",
                major,
                minor
            );
        }
        // Turing sm_75 и новее — совместимы с обеими ветками CUDA.
        for (major, minor) in [(7u32, 5u32), (8, 6), (8, 9), (9, 0), (12, 0)] {
            let gpu = gpu_with_arch(major, minor);
            assert!(
                arch_incompatibility(&gpu, VARIANT_CUDA13).is_none(),
                "sm_{}.{} поддержан cuda-13.x",
                major,
                minor
            );
        }
        // Blackwell на cuda-12.x — тоже несовместимость (обратная сторона).
        let blackwell = gpu_with_arch(12, 0);
        assert!(arch_incompatibility(&blackwell, VARIANT_CUDA).is_some());
        assert!(arch_incompatibility(&blackwell, VARIANT_CUDA13).is_none());
        // Неизвестная архитектура — не блокируем юзера.
        let unknown = gpu_with_arch(0, 0);
        assert!(arch_incompatibility(&unknown, VARIANT_CUDA13).is_none());
        // Не-CUDA варианты всегда совместимы по этому критерию.
        let pascal = gpu_with_arch(6, 1);
        for v in [VARIANT_CPU, VARIANT_VULKAN, VARIANT_HIP] {
            assert!(arch_incompatibility(&pascal, v).is_none());
        }
    }

    /// `select_variant` обязан отдавать cuda-12.x на карте младше Turing с
    /// драйвером CUDA 13: это был исходный баг (авто-подбор уводил юзера в
    /// сборку без нужных ядер).
    #[test]
    fn cuda_gen_variant_is_the_single_mapping_point() {
        use crate::engine::gpu_detector::CudaGen;
        assert_eq!(cuda_gen_variant(CudaGen::Cuda13), VARIANT_CUDA13);
        assert_eq!(cuda_gen_variant(CudaGen::Cuda12), VARIANT_CUDA);
        // Обе CUDA-ветки отличаются от CPU — иначе сработает не та ветка.
        assert_ne!(cuda_gen_variant(CudaGen::Cuda12), VARIANT_CPU);
        assert_ne!(cuda_gen_variant(CudaGen::Cuda13), VARIANT_CPU);
    }

    fn gpu_with_arch(compute_major: u32, compute_minor: u32) -> GpuInfo {
        GpuInfo {
            has_nvidia: true,
            gpu_name: "Test GPU".to_string(),
            cuda_major: 13,
            cuda_minor: 0,
            driver_version: "580.00".to_string(),
            compute_major,
            compute_minor,
        }
    }

    fn release_with(names: &[&str]) -> GitHubRelease {
        GitHubRelease {
            tag_name: "b10278".to_string(),
            prerelease: false,
            assets: names
                .iter()
                .map(|n| GitHubAsset {
                    name: n.to_string(),
                    browser_download_url: format!("https://example.com/{}", n),
                    size: 1000,
                    digest: None,
                })
                .collect(),
        }
    }

    #[test]
    fn finds_asset_by_cuda13_family_when_minor_differs() {
        // Релиз содержит cuda-13.7, а мы запросили cuda-13.3 — должен найтись
        let release = release_with(&[
            "llama-b10278-bin-win-cuda-13.7-x64.zip",
            "llama-b10278-bin-win-cpu-x64.zip",
        ]);
        let (asset, actual) = find_engine_asset(&release, &ggml(), VARIANT_CUDA13).unwrap();
        assert_eq!(asset.name, "llama-b10278-bin-win-cuda-13.7-x64.zip");
        assert_eq!(actual, "cuda-13.7");
    }

    #[test]
    fn exact_match_keeps_requested_variant() {
        let release = release_with(&["llama-b10278-bin-win-cuda-13.3-x64.zip"]);
        let (_asset, actual) = find_engine_asset(&release, &ggml(), VARIANT_CUDA13).unwrap();
        assert_eq!(actual, "cuda-13.3");
    }

    #[test]
    fn cpu_does_not_fall_back_to_cudart_archive() {
        // cudart-архив содержит только CUDA DLL (без llama-server.exe) и
        // не может быть движком — CPU-фолбэк на него запрещён
        let release = release_with(&["cudart-llama-bin-win-cuda-12.4-x64.zip"]);
        assert!(find_engine_asset(&release, &ggml(), VARIANT_CPU).is_none());
    }

    #[test]
    fn cpu_finds_exact_cpu_asset() {
        // CPU-вариант публикуется в каждом релизе (в т.ч. b10331)
        let release = release_with(&["llama-b10278-bin-win-cpu-x64.zip"]);
        let (asset, actual) = find_engine_asset(&release, &ggml(), VARIANT_CPU).unwrap();
        assert_eq!(asset.name, "llama-b10278-bin-win-cpu-x64.zip");
        assert_eq!(actual, "cpu");
    }

    #[test]
    fn family_lookup_skips_cudart_archive() {
        // В релизе только cudart-дополнение, но не движок cuda-13 — движок не найден
        let release = release_with(&["cudart-llama-bin-win-cuda-13.3-x64.zip"]);
        assert!(find_engine_asset(&release, &ggml(), VARIANT_CUDA13).is_none());
    }

    #[test]
    fn no_asset_returns_none() {
        let release = release_with(&["llama-b10278-bin-win-vulkan-x64.zip"]);
        assert!(find_engine_asset(&release, &ggml(), VARIANT_CUDA13).is_none());
    }

    #[test]
    fn finds_cudart_supplement_exact_match() {
        let release = release_with(&["cudart-llama-bin-win-cuda-13.3-x64.zip"]);
        let (asset, actual) = find_cudart_asset(&release, &ggml(), "cuda-13.3").unwrap();
        assert_eq!(asset.name, "cudart-llama-bin-win-cuda-13.3-x64.zip");
        assert_eq!(actual, "cuda-13.3");
    }

    #[test]
    fn finds_cudart_supplement_by_family_when_minor_differs() {
        let release = release_with(&["cudart-llama-bin-win-cuda-13.7-x64.zip"]);
        let (asset, actual) = find_cudart_asset(&release, &ggml(), "cuda-13.3").unwrap();
        assert_eq!(asset.name, "cudart-llama-bin-win-cuda-13.7-x64.zip");
        assert_eq!(actual, "cuda-13.7");
    }

    #[test]
    fn cudart_supplement_ignores_non_cuda_variants() {
        let release = release_with(&["cudart-llama-bin-win-cuda-13.3-x64.zip"]);
        assert!(find_cudart_asset(&release, &ggml(), "vulkan").is_none());
        assert!(find_cudart_asset(&release, &ggml(), "cpu").is_none());
    }

    #[test]
    fn cudart_supplement_none_when_release_lacks_it() {
        let release = release_with(&["llama-b10331-bin-win-cuda-13.3-x64.zip"]);
        assert!(find_cudart_asset(&release, &ggml(), "cuda-13.3").is_none());
    }

    #[test]
    fn beellama_cudart_never_returns_main_bin() {
        // Регрессия: старый exact-match "{prefix}{tag}-bin-win-…" матчил
        // MAIN движок как cudart → до-скачивал главный zip → cublas64_*.dll
        // отсутствовал → LlamaEngine::new падал («CUDA-библиотека не найдена»).
        let release = release_with(&[
            "beellama-v0.4.6-bin-win-cuda-13.3-x64.zip",
            "beellama-v0.4.6-cudart-win-cuda-13.3-x64.zip",
        ]);
        let (asset, actual) = find_cudart_asset(&release, &beellama(), "cuda-13.3")
            .expect("cudart BeeLlama должен найтись");
        assert_eq!(asset.name, "beellama-v0.4.6-cudart-win-cuda-13.3-x64.zip");
        assert_eq!(actual, "cuda-13.3");
        assert_ne!(
            asset.name, "beellama-v0.4.6-bin-win-cuda-13.3-x64.zip",
            "cudart НИКОГДА не должен быть main-bin ассетом"
        );
    }

    #[test]
    fn beellama_cudart_none_when_only_main_bin() {
        // Только main-движок, cudart-архива нет → None (не ловить main как cudart)
        let release = release_with(&["beellama-v0.4.6-bin-win-cuda-13.3-x64.zip"]);
        assert!(find_cudart_asset(&release, &beellama(), "cuda-13.3").is_none());
    }

    #[test]
    fn ggml_cudart_never_returns_main_bin() {
        let release = release_with(&[
            "llama-b10331-bin-win-cuda-13.3-x64.zip",
            "cudart-llama-bin-win-cuda-13.3-x64.zip",
        ]);
        let (asset, _) = find_cudart_asset(&release, &ggml(), "cuda-13.3")
            .expect("cudart ggml-org должен найтись");
        assert_eq!(asset.name, "cudart-llama-bin-win-cuda-13.3-x64.zip");
        assert_ne!(asset.name, "llama-b10331-bin-win-cuda-13.3-x64.zip");
    }

    #[test]
    fn finds_vulkan_asset_by_family() {
        let release = release_with(&["llama-b10331-bin-win-vulkan-x64.zip"]);
        let (asset, actual) = find_engine_asset(&release, &ggml(), VARIANT_VULKAN).unwrap();
        assert_eq!(asset.name, "llama-b10331-bin-win-vulkan-x64.zip");
        assert_eq!(actual, "vulkan");
    }

    #[test]
    fn finds_hip_asset_by_family() {
        let release = release_with(&["llama-b10331-bin-win-hip-radeon-x64.zip"]);
        let (asset, actual) = find_engine_asset(&release, &ggml(), VARIANT_HIP).unwrap();
        assert_eq!(asset.name, "llama-b10331-bin-win-hip-radeon-x64.zip");
        assert_eq!(actual, "hip-radeon");
    }

    #[test]
    fn finds_beellama_asset_by_prefix() {
        let release = release_with(&[
            "beellama-v0.4.6-bin-win-cuda-12.4-x64.zip",
            "beellama-v0.4.6-cudart-win-cuda-12.4-x64.zip",
        ]);
        let (asset, actual) = find_engine_asset(&release, &beellama(), VARIANT_CUDA).unwrap();
        assert_eq!(asset.name, "beellama-v0.4.6-bin-win-cuda-12.4-x64.zip");
        assert_eq!(actual, "cuda-12.4");
        // cudart BeeLlama находится по cudart_pattern "cudart"
        let (cudart, _) = find_cudart_asset(&release, &beellama(), "cuda-12.4").unwrap();
        assert_eq!(cudart.name, "beellama-v0.4.6-cudart-win-cuda-12.4-x64.zip");
    }

    #[test]
    fn prefer_stable_skips_preview_releases() {
        let releases = vec![
            GitHubRelease {
                tag_name: "preview-abc".to_string(),
                prerelease: true,
                assets: vec![GitHubAsset {
                    name: "beellama-preview-abc-bin-win-cuda-12.4-x64.zip".into(),
                    browser_download_url: "https://example.com/p".into(),
                    size: 1,
                    digest: None,
                }],
            },
            GitHubRelease {
                tag_name: "v0.4.6".to_string(),
                prerelease: false,
                assets: vec![GitHubAsset {
                    name: "beellama-v0.4.6-bin-win-cuda-12.4-x64.zip".into(),
                    browser_download_url: "https://example.com/s".into(),
                    size: 1,
                    digest: None,
                }],
            },
        ];
        let rel = first_release_with_engine(&releases, &beellama(), VARIANT_CUDA).unwrap();
        assert_eq!(rel.tag_name, "v0.4.6");
        // ggml-org без prefer_stable берёт первый: "llama-" — substring "beellama-…",
        // оба ассета совпали → preview, если он первее в списке.
        let rel2 = first_release_with_engine(&releases, &ggml(), VARIANT_CUDA).unwrap();
        assert_eq!(rel2.tag_name, "preview-abc");
    }

    #[test]
    fn per_variant_layout_and_migration() {
        let tmp = std::env::temp_dir().join(format!("kingorch_inst_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // Старый формат: бинарь и meta в корне
        fs::write(tmp.join("llama-server.exe"), "bin").unwrap();
        fs::write(
            tmp.join("engine_meta.json"),
            r#"{"tag":"b10275","variant":"cuda-12.4","installed_at":"0"}"#,
        )
        .unwrap();

        // Миграция → backends/ggml-org/cuda-12.4/
        let default_src = sources::default_source_id();
        assert_eq!(
            migrate_legacy_layout(&tmp).unwrap().as_deref(),
            Some("cuda-12.4")
        );
        assert!(is_installed(&tmp, &default_src, "cuda-12.4"));
        assert!(!tmp.join("llama-server.exe").exists());
        assert_eq!(
            installed_meta(&tmp, &default_src, "cuda-12.4")
                .unwrap()
                .variant,
            "cuda-12.4"
        );
        assert_eq!(
            list_installed_variants(&tmp, &default_src),
            vec!["cuda-12.4".to_string()]
        );
        assert!(has_any_installed(&tmp));
        // Повторная миграция — no-op
        assert_eq!(migrate_legacy_layout(&tmp).unwrap(), None);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn migrate_flat_backends_to_source_level() {
        let tmp = std::env::temp_dir().join(format!("kingorch_ms_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        // Плоский формат: backends/cuda-12.4/ (без уровня source)
        let flat = tmp.join("backends/cuda-12.4");
        fs::create_dir_all(&flat).unwrap();
        fs::write(flat.join("llama-server.exe"), "bin").unwrap();
        fs::write(
            flat.join("engine_meta.json"),
            r#"{"tag":"b10331","variant":"cuda-12.4","installed_at":"0"}"#,
        )
        .unwrap();

        let moved = migrate_sources_layout(&tmp);
        assert_eq!(moved, 1);
        let default_src = sources::default_source_id();
        assert!(is_installed(&tmp, &default_src, "cuda-12.4"));
        assert!(!flat.exists());
        // Повторный вызов — no-op
        assert_eq!(migrate_sources_layout(&tmp), 0);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn side_by_side_sources_do_not_collide() {
        let tmp = std::env::temp_dir().join(format!("kingorch_sbs_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        for src in ["ggml-org", "beellama"] {
            let d = tmp.join("backends").join(src).join("cuda-12.4");
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("llama-server.exe"), "bin").unwrap();
            fs::write(
                d.join("engine_meta.json"),
                format!(
                    r#"{{"tag":"t","variant":"cuda-12.4","source":"{}","installed_at":"0"}}"#,
                    src
                ),
            )
            .unwrap();
        }
        assert!(is_installed(&tmp, "ggml-org", "cuda-12.4"));
        assert!(is_installed(&tmp, "beellama", "cuda-12.4"));
        assert_eq!(list_installed_sources(&tmp).len(), 2);
        // Удаление одного источника не трогает другой
        let log = |_: String| {};
        remove(&tmp, "ggml-org", "cuda-12.4", &log).unwrap();
        assert!(!is_installed(&tmp, "ggml-org", "cuda-12.4"));
        assert!(is_installed(&tmp, "beellama", "cuda-12.4"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cudart_shared_dir_is_per_family_and_outside_sources() {
        let dir = Path::new("D:/llamacpp");
        let cuda12 = cudart_dir(dir, EngineFamily::Cuda12).unwrap();
        let cuda13 = cudart_dir(dir, EngineFamily::Cuda13).unwrap();
        assert_eq!(cuda12, dir.join("backends/_cudart/cuda-12"));
        assert_eq!(cuda13, dir.join("backends/_cudart/cuda-13"));
        // Не-CUDA семейства CUDA-рантайма не имеют
        assert!(cudart_dir(dir, EngineFamily::Cpu).is_none());
        assert!(cudart_dir(dir, EngineFamily::Vulkan).is_none());
        assert!(cudart_dir(dir, EngineFamily::Hip).is_none());
        // Ключ обязателен и для куста CUDA 12.x/13.x — набор DLL в мажоре один
        assert_eq!(
            cudart_dir(dir, EngineFamily::from_variant("cuda-12.4")).unwrap(),
            cuda12
        );
        assert_eq!(
            cudart_dir(dir, EngineFamily::from_variant("cuda-13.7")).unwrap(),
            cuda13
        );
    }

    #[test]
    fn _cudart_dir_is_not_mistaken_for_a_source_or_variant() {
        // Миграции перебирают содержимое backends/ — общая папка CUDA не должна
        // превращаться ни в «источник», ни в «плоский вариант».
        let tmp = std::env::temp_dir().join(format!("kingorch_cudart_skip_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(cudart_dir(&tmp, EngineFamily::Cuda12).unwrap()).unwrap();
        assert_eq!(migrate_sources_layout(&tmp), 0);
        assert!(list_installed_sources(&tmp).is_empty());
        assert!(!has_any_installed(&tmp));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cudart_ready_accepts_shared_dir_legacy_variant_dir_and_skips_non_cuda() {
        let tmp =
            std::env::temp_dir().join(format!("kingorch_cudart_ready_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let variant = tmp.join("backends/ggml-org/cuda-12.4");
        fs::create_dir_all(&variant).unwrap();

        // Нигде нет рантайма — ошибка
        let err = cudart_ready(&tmp, EngineFamily::Cuda12, &variant).unwrap_err();
        assert!(err.contains("cublas64_12.dll"), "{}", err);

        // Общая папка — основной путь (SSOT)
        let shared = cudart_dir(&tmp, EngineFamily::Cuda12).unwrap();
        fs::create_dir_all(&shared).unwrap();
        fs::write(shared.join("cublas64_12.dll"), "dll").unwrap();
        assert!(cudart_ready(&tmp, EngineFamily::Cuda12, &variant).is_ok());

        // Legacy-установка: DLL в папке варианта (до появления _cudart) — тоже ок
        let tmp2 =
            std::env::temp_dir().join(format!("kingorch_cudart_legacy_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp2);
        let v2 = tmp2.join("backends/ggml-org/cuda-12.4");
        fs::create_dir_all(&v2).unwrap();
        assert!(cudart_ready(&tmp2, EngineFamily::Cuda12, &v2).is_err());
        fs::write(v2.join("cublas64_12.dll"), "dll").unwrap();
        assert!(cudart_ready(&tmp2, EngineFamily::Cuda12, &v2).is_ok());

        // Не-CUDA вариант: проверка не выполняется вовсе
        assert!(cudart_ready(&tmp, EngineFamily::Cpu, &variant).is_ok());
        assert!(cudart_ready(&tmp, EngineFamily::Vulkan, &variant).is_ok());

        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(&tmp2);
    }

    #[test]
    fn child_path_puts_shared_cudart_before_system_path() {
        let tmp = std::env::temp_dir().join(format!("kingorch_cudart_path_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        // Общей папки нет — PATH процесса не трогаем
        assert!(child_path_with_cudart(&tmp, EngineFamily::Cuda12).is_none());

        let shared = cudart_dir(&tmp, EngineFamily::Cuda12).unwrap();
        fs::create_dir_all(&shared).unwrap();
        let p = child_path_with_cudart(&tmp, EngineFamily::Cuda12).unwrap();
        assert!(p.starts_with(&shared.to_string_lossy().to_string()), "{p}");
        // Остальной PATH сохранён (иначе движок не найдёт системные библиотеки)
        assert!(p.contains(';'), "{p}");
        assert!(p.len() > shared.to_string_lossy().len() + 1, "{p}");

        // Не-CUDA — не подкладываем ничего
        assert!(child_path_with_cudart(&tmp, EngineFamily::Cpu).is_none());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn lift_server_files_moves_nested_binaries() {
        let tmp = std::env::temp_dir().join(format!("kingorch_lift_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let nested = tmp.join("backends/b9967/win-cuda-13-common_cpus-x64/build/bin");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("llama-server.exe"), "bin").unwrap();
        fs::write(nested.join("ggml-cuda.dll"), "dll").unwrap();

        let log_cb = |_: String| {};
        lift_server_files(&tmp, &log_cb).unwrap();
        assert!(tmp.join("llama-server.exe").exists());
        assert!(tmp.join("ggml-cuda.dll").exists());
        assert!(!nested.join("llama-server.exe").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    fn release_with_tag(tag: &str, names: &[&str]) -> GitHubRelease {
        GitHubRelease {
            tag_name: tag.to_string(),
            prerelease: tag.contains("preview"),
            assets: names
                .iter()
                .map(|n| GitHubAsset {
                    name: n.to_string(),
                    browser_download_url: format!("https://example.com/{}", n),
                    size: 1000,
                    digest: None,
                })
                .collect(),
        }
    }

    #[test]
    fn first_release_skips_source_only_stable_and_picks_nightly() {
        // Имитация реальной ситуации: "последний" релиз v0.3.0 — source-only
        // (только nightly-tag.txt), а бинарники лежат в nightly b10621.
        let releases = vec![
            release_with_tag("v0.3.0", &["nightly-tag.txt"]),
            release_with_tag(
                "b10621",
                &[
                    "llama-b10621-bin-win-cuda-12.4-x64.zip",
                    "cudart-llama-bin-win-cuda-12.4-x64.zip",
                ],
            ),
        ];
        let rel = first_release_with_engine(&releases, &ggml(), VARIANT_CUDA).unwrap();
        assert_eq!(rel.tag_name, "b10621");
    }

    #[test]
    fn first_release_picks_hip_rocm_variant() {
        let releases = vec![release_with_tag(
            "b10621",
            &["llama-b10621-bin-win-rocm-7.14-x64.zip"],
        )];
        let rel = first_release_with_engine(&releases, &ggml(), VARIANT_HIP).unwrap();
        assert_eq!(rel.tag_name, "b10621");
        let (_asset, actual) = find_engine_asset(&rel, &ggml(), VARIANT_HIP).unwrap();
        assert_eq!(actual, "hip-radeon");
    }

    #[test]
    fn first_release_picks_vulkan_variant() {
        let releases = vec![release_with_tag(
            "b10621",
            &["llama-b10621-bin-win-vulkan-x64.zip"],
        )];
        assert_eq!(
            first_release_with_engine(&releases, &ggml(), VARIANT_VULKAN)
                .unwrap()
                .tag_name,
            "b10621"
        );
    }

    #[test]
    fn find_engine_asset_resilient_to_renamed_tag() {
        // Если llama.cpp сменит схему имён (тег v9.9.9, минорная версия CUDA 12.4→12.9)
        // — движок всё равно должен найтись по семейству -win-cuda-12.
        let release = release_with_tag("v9.9.9", &["llama-v9.9.9-bin-win-cuda-12.9-x64.zip"]);
        let (asset, actual) = find_engine_asset(&release, &ggml(), VARIANT_CUDA).unwrap();
        assert_eq!(asset.name, "llama-v9.9.9-bin-win-cuda-12.9-x64.zip");
        assert_eq!(actual, "cuda-12.9");
    }

    #[test]
    fn first_release_none_when_no_binary_release() {
        let releases = vec![release_with_tag("v0.3.0", &["nightly-tag.txt"])];
        assert!(first_release_with_engine(&releases, &ggml(), VARIANT_CUDA).is_none());
    }
}
