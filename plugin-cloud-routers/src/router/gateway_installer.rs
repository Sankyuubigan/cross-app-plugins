//! Установка собственного бинаря шлюза (`cloud-routers-gateway`).
//!
//! ## Почему это отдельный модуль
//!
//! `installer.rs` — общий владелец гардов и точки входа
//! [`crate::router::installer::install_or_update`]: он делегирует сюда
//! скачивание релиза бинаря шлюза, проверку и раскладку в папку роутера.
//!
//! ([`RouterKind`] и node-роутеры выпилены 21.12.2026.)
//!
//! ## Что значит «установка» здесь
//!
//! Копирование готового бинаря в папку роутера плюс **настоящая** проверка:
//! запустить `--version` и убедиться, что файл жив. Проверка обязательна —
//! без неё прерванное копирование дало бы «установлено», а шлюз не поднялся бы.
//!
//! ## Откуда берётся бинарь
//!
//! Список кандидатов — [`source_candidates`]. Первый пункт (рядом с exe хоста)
//! срабатывает, когда сборка хоста кладёт шлюз в комплект как ресурс. Второй
//! (каталог `target` этого workspace) — на машине, где плагин собирается из
//! исходников при workspace-выводе cargo. Третий — глобальный target-dir cargo
//! (env `CARGO_TARGET_DIR` / `~/.cargo/config.toml → build.target-dir`):
//! 16.11.2026 все проекты этой машины собираются в `D:/Programs/cargo-target`,
//! и без этого кандидата «Проверить обновления» падало «не найден бинарь» при
//! живой release-сборке (кейс Задачи 1, 19.11.2026). Ни один не найден →
//! ошибка со **всеми** проверенными путями: молчаливый отказ выглядел бы в UI
//! как «установлено».

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use tauri::AppHandle;

use crate::commands::RouterId;
use crate::router::config;
use crate::router::gateway_versions;
use crate::router::installer::{InstalledInfo, ProgressFn};

/// Имя файла бинаря с расширением: `cloud-routers-gateway` → `….exe`.
///
/// Имя берётся из таблицы роутеров (`spec.rs`), а не пишется строкой: иначе
/// переименование крейта тихо оставило бы установщик искать несуществующий файл.
pub fn gateway_binary_name(exe_file: &str) -> String {
    format!("{}.exe", exe_file)
}

/// Каталог cargo home (для чтения `config.toml`): env `CARGO_HOME`, иначе
/// профиль пользователя. Крейт `dirs` ради одного пути не тянем.
fn cargo_home() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("CARGO_HOME") {
        if !home.trim().is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    let profile = if cfg!(windows) {
        std::env::var("USERPROFILE").ok()
    } else {
        std::env::var("HOME").ok()
    };
    profile
        .filter(|p| !p.trim().is_empty())
        .map(|h| PathBuf::from(h).join(".cargo"))
}

/// Значение TOML-строки: кавычки (двойные/одинарные) снимаются до закрывающей,
/// голое значение обрезается по inline-комменту. `None` — пусто.
fn quoted_value(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some(rest[..end].to_string());
    }
    if let Some(rest) = raw.strip_prefix('\'') {
        let end = rest.find('\'')?;
        return Some(rest[..end].to_string());
    }
    let bare = raw.split('#').next().unwrap_or("").trim();
    if bare.is_empty() {
        None
    } else {
        Some(bare.to_string())
    }
}

/// Распарсить `build.target-dir` из текста cargo-конфига. Полный TOML-парсер
/// ради одной строки не нужен: секция `[build]`, в ней `target-dir = "…"`.
/// Секции заголовками перещёлкиваются, поэтому ключ из другой секции не примет.
fn parse_build_target_dir(text: &str) -> Option<PathBuf> {
    let mut in_build = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_build = line == "[build]";
            continue;
        }
        if in_build {
            if let Some(rest) = line.strip_prefix("target-dir") {
                if let Some(value) = rest.trim_start().strip_prefix('=') {
                    if let Some(dir) = quoted_value(value) {
                        if !dir.trim().is_empty() {
                            return Some(PathBuf::from(dir));
                        }
                    }
                }
            }
        }
    }
    None
}

/// Глобальный target-dir cargo, если он переопределён: env `CARGO_TARGET_DIR`,
/// затем `config.toml` из [`cargo_home`] (`[build] target-dir`). Порядок — как
/// у самого cargo (env сильнее конфига). Пустой результат = сборки идут в
/// workspace `target/`, дополнительный кандидат не нужен.
fn cargo_target_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(dir) = std::env::var("CARGO_TARGET_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            out.push(PathBuf::from(dir));
        }
    }
    let Some(home) = cargo_home() else {
        return out;
    };
    let Ok(text) = std::fs::read_to_string(home.join("config.toml")) else {
        return out;
    };
    if let Some(dir) = parse_build_target_dir(&text) {
        if !out.iter().any(|d| d == &dir) {
            out.push(dir);
        }
    }
    out
}

/// Вид кандидата на источник бинаря.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// Рядом с exe хоста — комплект приложения.
    Bundled,
    /// `target/release` workspace или глобального target-dir.
    Release,
}

/// Кандидат-источник: путь и его происхождение (для лога и приоритета).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceCandidate {
    pub path: PathBuf,
    pub kind: SourceKind,
}

/// Добавить кандидата, если такого пути ещё нет.
///
/// Дедуп по каноническому пути: при запуске хоста из `cargo-target/release`
/// «рядом с exe» и «глобальный target-dir» — один и тот же файл, и опрашивать
/// его дважды (два спавна процесса) незачем.
fn push_unique(
    out: &mut Vec<SourceCandidate>,
    seen: &mut HashSet<PathBuf>,
    path: PathBuf,
    kind: SourceKind,
) {
    let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    if seen.insert(key) {
        out.push(SourceCandidate { path, kind });
    }
}

/// Кандидаты на путь к готовому бинарю, в порядке приоритета.
///
/// Возвращаются все, а не только существующие: сообщение об ошибке обязано
/// показывать, что именно проверялось.
///
/// **Только release и комплект.** Debug-сборки в обновления не попадают
/// (решение владельца, 19.12.2026): отладочный бинарь медленнее и не является
/// «более новой» версией. Раньше `target/debug` был кандидатом, и свежая
/// debug-сборка могла перебить нормальную release.
pub fn source_candidates(exe_file: &str) -> Vec<SourceCandidate> {
    let name = gateway_binary_name(exe_file);
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // Рядом с exe хоста — сюда бинарь попадает, если сборка хоста включила его
    // в `tauri.conf.json → bundle.resources`.
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        push_unique(
            &mut out,
            &mut seen,
            exe_dir.join(&name),
            SourceKind::Bundled,
        );
    }

    // Каталог сборки этого workspace. Адрес берётся из `CARGO_MANIFEST_DIR` —
    // он зашит при компиляции крейта, поэтому указывает именно на ту машину,
    // где плагин собирали. На машине пользователя такой папки нет, кандидат
    // просто не найдётся — это не тишина, а отсутствие файла.
    if let Some(workspace) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
        push_unique(
            &mut out,
            &mut seen,
            workspace.join("target").join("release").join(&name),
            SourceKind::Release,
        );
    }

    // Глобальный target-dir cargo: 16.11.2026 на этой машине `build.target-dir`
    // в `~/.cargo/config.toml` уводит ВСЕ сборки в общий каталог, и workspace
    // `target/` остаётся пустым. Без этих кандидатов «Проверить обновления»
    // перечисляла пути, мимо которых бинарь собран (кейс Задачи 1, 19.11.2026).
    for dir in cargo_target_dirs() {
        push_unique(
            &mut out,
            &mut seen,
            dir.join("release").join(&name),
            SourceKind::Release,
        );
    }

    out
}

/// Метаданные сборки бинаря — единый тип для check/install/reconcile.
///
/// `content_id` — идентификатор кода (хэш), `built_at_unix` — порядок сборки.
/// Старые бинари (`0.1.9`, `dev+hash` без `--build-info`) дают `None` в
/// `built_at_unix`: их порядок определяется эпохой (см. [`compare_build_order`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildInfo {
    pub version: String,
    pub host_base: Option<String>,
    pub content_id: String,
    pub built_at_unix: Option<u64>,
    /// `"release"` | `"debug"`; `None` — старый бинарь без `--build-info`.
    pub profile: Option<String>,
}

impl BuildInfo {
    /// Метаданные из строки `--version` (старый бинарь без `--build-info`).
    pub fn from_legacy_version(version: &str) -> Self {
        let version = version.trim().to_string();
        Self {
            content_id: cloud_routers_core::content_id(&version).to_string(),
            host_base: version
                .split_once('+')
                .map(|(base, _)| base.to_string())
                .filter(|b| !b.is_empty()),
            built_at_unix: None,
            profile: None,
            version,
        }
    }

    /// Отладочная сборка — в обновления не предлагается.
    pub fn is_debug(&self) -> bool {
        self.profile.as_deref() == Some("debug")
    }
}

/// Сколько ждём ответа `--build-info` / `--version`.
///
/// Без таймаута зависший бинарь (битый PE, ожидание ввода) вешал проверку
/// обновления навсегда: `Command::output()` ждёт выхода процесса.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_POLL: Duration = Duration::from_millis(25);

/// Почему проба не дала результата.
#[derive(Debug)]
enum ProbeFailure {
    /// Процесс не запустился или не уложился в таймаут — повторять бессмысленно.
    Fatal(String),
    /// Процесс ответил, но не тем, что ждём (старый бинарь без флага).
    Unsupported(String),
}

/// Запустить бинарь с одним аргументом и вернуть stdout, не дольше `timeout`.
///
/// stderr — в `null`: иначе переполнение пайпа заблокировало бы процесс, а
/// диагностика старого бинаря нам не нужна. На Windows — `CREATE_NO_WINDOW`,
/// иначе из GUI-приложения мигает консоль
/// (global_ai_docs/desktop_rust_tauri_rules.md §6.8).
fn run_with_timeout(exe: &Path, args: &[&str], timeout: Duration) -> Result<String, ProbeFailure> {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let shown = args.join(" ");
    let mut child = cmd.spawn().map_err(|e| {
        ProbeFailure::Fatal(format!(
            "Не удалось запустить {} {}: {}",
            exe.display(),
            shown,
            e
        ))
    })?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = child.wait_with_output().map_err(|e| {
                    ProbeFailure::Fatal(format!(
                        "{} {}: чтение вывода: {}",
                        exe.display(),
                        shown,
                        e
                    ))
                })?;
                if !status.success() {
                    return Err(ProbeFailure::Unsupported(format!(
                        "{} {} завершился с кодом {:?}",
                        exe.display(),
                        shown,
                        status.code()
                    )));
                }
                return Ok(String::from_utf8_lossy(&out.stdout).to_string());
            }
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ProbeFailure::Fatal(format!(
                        "{} {} не ответил за {} мс — процесс убит",
                        exe.display(),
                        shown,
                        timeout.as_millis()
                    )));
                }
                std::thread::sleep(PROBE_POLL);
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ProbeFailure::Fatal(format!(
                    "{} {}: ожидание процесса: {}",
                    exe.display(),
                    shown,
                    e
                )));
            }
        }
    }
}

/// Разобрать JSON `--build-info`. `None` — не наш формат (старый бинарь).
fn parse_build_info(text: &str) -> Option<BuildInfo> {
    let value: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
    let version = value.get("version")?.as_str()?.trim().to_string();
    let content_id = value.get("content_id")?.as_str()?.trim().to_string();
    if version.is_empty() || content_id.is_empty() {
        return None;
    }
    Some(BuildInfo {
        host_base: value
            .get("host_base")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        built_at_unix: value.get("built_at_unix").and_then(|v| v.as_u64()),
        profile: value
            .get("profile")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        version,
        content_id,
    })
}

/// Метаданные бинаря с дедлайном: `--build-info`, иначе `--version`.
///
/// Таймаут и ошибка запуска — сразу `Err`: второй процесс на заведомо
/// зависшем/битом файле только удвоил бы ожидание.
pub fn probe_info_with_timeout(exe: &Path, timeout: Duration) -> Result<BuildInfo, String> {
    match run_with_timeout(exe, &["--build-info"], timeout) {
        Ok(text) => match parse_build_info(&text) {
            Some(info) => return Ok(info),
            None => log::warn!(
                "{}: --build-info вернул не JSON, пробуем --version",
                exe.display()
            ),
        },
        Err(ProbeFailure::Fatal(e)) => return Err(e),
        Err(ProbeFailure::Unsupported(e)) => log::debug!(
            "{}: --build-info не поддержан ({}), пробуем --version",
            exe.display(),
            e
        ),
    }
    let version = probe_version_with_timeout(exe, timeout)?;
    Ok(BuildInfo::from_legacy_version(&version))
}

/// Метаданные бинаря с дефолтным таймаутом [`PROBE_TIMEOUT`].
pub fn probe_info(exe: &Path) -> Result<BuildInfo, String> {
    probe_info_with_timeout(exe, PROBE_TIMEOUT)
}

/// Кэш проб для частого опроса (`build_status_desktop` раз в 15 с).
///
/// Ключ — канонический путь; значение — `(mtime, размер, метаданные)`. Файл
/// изменился → перепроверяем. Ошибки не кэшируются: «не ответил» — не факт
/// о файле, а состояние момента.
fn probe_cache() -> &'static Mutex<HashMap<PathBuf, (Option<SystemTime>, u64, BuildInfo)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (Option<SystemTime>, u64, BuildInfo)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Метаданные бинаря с кэшем по `(mtime, размер)`.
pub fn probe_info_cached(exe: &Path) -> Result<BuildInfo, String> {
    let meta =
        fs::metadata(exe).map_err(|e| format!("Не удалось прочитать {}: {}", exe.display(), e))?;
    let mtime = meta.modified().ok();
    let size = meta.len();
    let key = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());

    if let Ok(cache) = probe_cache().lock() {
        if let Some((cached_mtime, cached_size, info)) = cache.get(&key) {
            if *cached_mtime == mtime && *cached_size == size {
                return Ok(info.clone());
            }
        }
    }

    let info = probe_info(exe)?;
    if let Ok(mut cache) = probe_cache().lock() {
        cache.insert(key, (mtime, size, info.clone()));
    }
    Ok(info)
}

/// Эпоха версии — грубая ось порядка, когда точного времени сборки нет.
///
/// 0 — legacy без `+` (`0.1.9`): заведомо старее любой `+`-версии;
/// 1 — `+hash` без `built_at` (`dev+9a40efc7`): между legacy и эпохой 2;
/// 2 — `+hash` с `built_at`: сравнивается по времени.
fn build_epoch(info: &BuildInfo) -> u8 {
    if !info.version.contains('+') {
        0
    } else if info.built_at_unix.is_none() {
        1
    } else {
        2
    }
}

/// Порядок двух сборок: `None` — доказать «новее/старее» нельзя.
///
/// Равный `content_id` — всегда `Equal` (тот же код, даже если база хоста или
/// время сборки отличаются). Внутри эпохи 2 при равном времени и разном коде —
/// `None`: по хэшу порядок не угадывается.
pub fn compare_build_order(a: &BuildInfo, b: &BuildInfo) -> Option<Ordering> {
    if a.content_id == b.content_id {
        return Some(Ordering::Equal);
    }
    let (ea, eb) = (build_epoch(a), build_epoch(b));
    if ea != eb {
        return Some(ea.cmp(&eb));
    }
    match ea {
        2 => {
            let (ta, tb) = (a.built_at_unix?, b.built_at_unix?);
            if ta == tb {
                None
            } else {
                Some(ta.cmp(&tb))
            }
        }
        // Эпоха 1 (хэш без времени) и эпоха 0 (legacy): порядка нет.
        _ => None,
    }
}

/// Решение об обновлении — единственная формула для бейджа и установки.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateKind {
    /// Источник новее установленного (или шлюз не установлен).
    Update,
    /// Источник старше установленного — «Обновить» запрещено.
    Downgrade,
    /// Тот же код (content_id совпадает).
    None,
    /// Порядок доказать нельзя (нет метки времени сборки).
    Unknown,
}

/// Что делать с найденным источником относительно установленного бинаря.
pub fn decide_update(source: &BuildInfo, installed: Option<&BuildInfo>) -> UpdateKind {
    let Some(installed) = installed else {
        return UpdateKind::Update;
    };
    if source.content_id == installed.content_id {
        return UpdateKind::None;
    }
    match compare_build_order(source, installed) {
        Some(Ordering::Greater) => UpdateKind::Update,
        Some(Ordering::Less) => UpdateKind::Downgrade,
        Some(Ordering::Equal) | None => UpdateKind::Unknown,
    }
}

/// Лучший из проверенных кандидатов.
///
/// Строго более новый вытесняет текущего; при `None` (порядок не определён)
/// и равенстве остаётся более ранний по приоритету списка — приоритет
/// `source_candidates` и есть разрешение ничьей.
fn pick_best(probed: Vec<(PathBuf, BuildInfo)>) -> Option<(PathBuf, BuildInfo)> {
    let mut iter = probed.into_iter();
    let mut best = iter.next()?;
    for candidate in iter {
        if compare_build_order(&candidate.1, &best.1) == Some(Ordering::Greater) {
            best = candidate;
        }
    }
    Some(best)
}

/// Самый свежий release-источник: путь + метаданные.
///
/// Ошибки проб собираются в сообщение: «не найдено» обязано отличать
/// «файла нет» от «файл есть, но не запускается».
pub fn find_best_source(exe_file: &str) -> Result<(PathBuf, BuildInfo), String> {
    let candidates = source_candidates(exe_file);
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf);
    let mut probed: Vec<(PathBuf, BuildInfo)> = Vec::new();
    let mut rejected: Vec<String> = Vec::new();

    for candidate in &candidates {
        let note = if workspace
            .as_deref()
            .map(|w| candidate.path.starts_with(w))
            .unwrap_or(false)
        {
            " (путь машины сборки)"
        } else {
            ""
        };
        if !candidate.path.is_file() {
            rejected.push(format!("{} — файла нет{}", candidate.path.display(), note));
            continue;
        }
        match probe_info(&candidate.path) {
            Ok(info) if info.is_debug() => rejected.push(format!(
                "{} — debug-сборка, не предлагается{}",
                candidate.path.display(),
                note
            )),
            Ok(info) => probed.push((candidate.path.clone(), info)),
            Err(e) => rejected.push(format!("{} — {}{}", candidate.path.display(), e, note)),
        }
    }

    let Some((path, info)) = pick_best(probed) else {
        return Err(format!(
            "Не найден собранный release-бинарь {}. Проверены пути: {}. \
             Соберите его командой `cargo build -p cloud-routers-gateway --release` \
             или положите файл рядом с приложением.",
            gateway_binary_name(exe_file),
            rejected.join("; ")
        ));
    };
    log::info!(
        "источник обновления: {} (v{}, built_at {:?}, profile {:?})",
        path.display(),
        info.version,
        info.built_at_unix,
        info.profile
    );
    Ok((path, info))
}

/// Первый существующий кандидат — совместимость для мест, которым нужен путь.
pub fn find_source(exe_file: &str) -> Result<PathBuf, String> {
    find_best_source(exe_file).map(|(path, _)| path)
}

/// Вывести версию бинаря: запустить `--version` и забрать второе слово.
///
/// Формат печати задаёт сам шлюз (`main.rs`: `cloud-routers-gateway <версия>`),
/// поэтому версия читается из его вывода, а не выдумывается плагином.
pub fn probe_version(exe: &Path) -> Result<String, String> {
    probe_version_with_timeout(exe, PROBE_TIMEOUT)
}

/// `--version` с дедлайном (для тестов и [`probe_info_with_timeout`]).
pub fn probe_version_with_timeout(exe: &Path, timeout: Duration) -> Result<String, String> {
    let text = run_with_timeout(exe, &["--version"], timeout).map_err(|e| match e {
        ProbeFailure::Fatal(message) | ProbeFailure::Unsupported(message) => message,
    })?;
    text.split_whitespace()
        .nth(1)
        .map(|s| s.to_string())
        .ok_or_else(|| {
            format!(
                "{} --version не вывел версию (получено: {:?})",
                exe.display(),
                text.trim()
            )
        })
}

/// Идентификатор содержимого версии: часть после `+` (хэш исходников
/// gateway+core). Дата хоста слева от `+` — только для чтения человеком:
/// бамп версии хоста не должен зажигать бейдж, если код шлюза не менялся.
/// Версия без `+` (legacy 0.1.9) целиком считается идентификатором.
pub fn content_id(version: &str) -> &str {
    cloud_routers_core::content_id(version)
}

/// Версия, доступная для отката (ответ `list_gateway_versions`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayVersionInfo {
    /// Полная версия, как её печатает сам бинарь.
    pub version: String,
    /// Идентификатор содержимого — аргумент `rollback_gateway`.
    pub content_id: String,
    /// `archive` — сохранена установщиком; `bundled` — версия комплекта хоста.
    pub source: &'static str,
    /// Unix-время архивации; у `bundled` отсутствует.
    pub archived_at: Option<u64>,
}

/// Бинарь, встроенный в комплект приложения (рядом с exe хоста).
///
/// В установленной раскладке он есть всегда (`tauri.windows.conf.json` кладёт
/// его в корень, cleanup его не трогает). В dev-раскладке может отсутствовать —
/// тогда кандидата просто нет, а не выдумывается путь.
fn bundled_gateway_path(file_name: &str) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let path = exe_dir.join(file_name);
    path.is_file().then_some(path)
}

/// Сколько ждём, пока Windows отпустит `.exe` после остановки процесса.
///
/// `stop_server` подтверждает закрытие порта, но файловый лок снимается только
/// при полном выходе процесса: переименование сразу после возврата может упасть
/// с sharing violation (os error 32). Ждём не «на глаз», а до 2 с с повтором.
const BINARY_FREE_WAIT: Duration = Duration::from_secs(2);
const RENAME_RETRY_STEP: Duration = Duration::from_millis(100);

/// Sharing violation / access denied — файл ещё держит процесс.
fn file_is_busy(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(5) | Some(32))
}

/// Переименование с повтором: Windows держит `.exe` до полного выхода процесса.
fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let started = Instant::now();
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if file_is_busy(&e) && started.elapsed() < BINARY_FREE_WAIT => {
                std::thread::sleep(RENAME_RETRY_STEP);
            }
            Err(e) => return Err(e),
        }
    }
}

/// Атомарная подмена бинаря — единственный путь записи файла шлюза для
/// установки и отката.
///
/// Копия сначала идёт во временный `.part` рядом с целью: обрыв на середине
/// копирования не должен оставить «наполовину установленный» бинарь. Затем
/// `dest → .old` и `.part → dest`: между удалением и переименованием нет окна,
/// в котором рабочего бинаря нет вообще, а при сбое прежний файл возвращается.
///
/// Возвращает путь уходящего бинаря (`.old`), если он был: вызывающий решает,
/// архивировать его или удалить.
pub(crate) fn swap_binary(
    dir: &Path,
    source: &Path,
    dest: &Path,
    file_name: &str,
) -> Result<Option<PathBuf>, String> {
    fs::create_dir_all(dir).map_err(|e| {
        format!(
            "Не удалось создать папку установки {}: {}",
            dir.display(),
            e
        )
    })?;
    let staged = dir.join(format!("{}.part", file_name));
    fs::copy(source, &staged).map_err(|e| {
        format!(
            "Не удалось скопировать {} -> {}: {}",
            source.display(),
            staged.display(),
            e
        )
    })?;

    let backup = dir.join(format!("{}.old", file_name));
    let had_dest = dest.exists();
    if had_dest {
        let _ = fs::remove_file(&backup);
        rename_with_retry(dest, &backup).map_err(|e| {
            format!(
                "Не удалось освободить место под новый бинарь ({} -> {}): {}. \
                 Прежний бинарь не тронут.",
                dest.display(),
                backup.display(),
                e
            )
        })?;
    }
    if let Err(e) = rename_with_retry(&staged, dest) {
        let restore = if !dest.exists() && had_dest && backup.exists() {
            rename_with_retry(&backup, dest).err()
        } else {
            None
        };
        return Err(match restore {
            Some(r) => format!(
                "Не удалось подставить новый бинарь ({}): {}. Откат не удался: {}. \
                 Прежний бинарь остался в {}.",
                staged.display(),
                e,
                r,
                backup.display()
            ),
            None => format!(
                "Не удалось подставить новый бинарь ({}): {}. Прежний бинарь \
                 восстановлен и продолжает работать.",
                staged.display(),
                e
            ),
        });
    }
    Ok(had_dest.then_some(backup))
}

/// Вернуть последний рабочий бинарь из `<файл>.bak` после неудачного старта.
///
/// `.bak` — копия бинаря, который работал ДО обновления. Она обновляется на
/// каждой установке и НЕ участвует в архиве версий: цель — не история, а
/// гарантия, что юзер не останется с мёртвым шлюзом, если новый бинарь не
/// стартует (битый комплект, несовместимый билд).
fn restore_last_good(
    app: &AppHandle,
    router_id: RouterId,
    dir: &Path,
    dest: &Path,
    file_name: &str,
    bak: &Path,
) -> Result<String, String> {
    log::warn!(
        "{}: новый бинарь не запустился — возвращаем последний рабочий {}",
        router_id,
        bak.display()
    );
    swap_binary(dir, bak, dest, file_name)?;
    let version = probe_version(dest)?;
    let mut cfg = config::load_config(app, router_id);
    cfg.installed_version = Some(version.clone());
    config::save_config(app, router_id, &cfg)?;
    Ok(version)
}

/// Сохранить уходящий бинарь в архив версий.
///
/// Сбой архивации не проваливает установку/откат: файл остаётся `.old` на
/// месте, а в лог уходит причина. Проглотить ошибку нельзя — иначе «истории
/// нет» выглядела бы как норма.
fn archive_outgoing(
    router_id: RouterId,
    backup: &Path,
    file_name: &str,
    version: Option<&str>,
    data_dir: &Path,
    source: &str,
) {
    let Some(version) = version else {
        log::warn!(
            "{}: прежний бинарь не ответил на --version, архив не создан; файл оставлен как {}",
            router_id,
            backup.display()
        );
        return;
    };
    let root = gateway_versions::versions_root(data_dir);
    match gateway_versions::archive(&root, backup, file_name, version, source) {
        Ok(dir) => {
            log::info!(
                "{}: прежняя версия v{} сохранена для отката ({})",
                router_id,
                version,
                dir.display()
            );
            let removed =
                gateway_versions::prune(&root, file_name, gateway_versions::KEEP_VERSIONS);
            if removed > 0 {
                log::info!(
                    "{}: архив версий сокращён на {} записей",
                    router_id,
                    removed
                );
            }
            if let Err(e) = fs::remove_file(backup) {
                log::warn!(
                    "{}: архивный файл {} не удалён: {}",
                    router_id,
                    backup.display(),
                    e
                );
            }
        }
        Err(e) => log::warn!(
            "{}: не удалось сохранить прежнюю версию ({}); файл оставлен как {}",
            router_id,
            e,
            backup.display()
        ),
    }
}

/// Копия данных шлюза перед откатом (best-effort).
///
/// Сбой бэкапа логируется, но откат не блокирует: его цель — вернуть рабочий
/// бинарь. Путь копии попадает в лог, поэтому ручной возврат данных возможен.
fn backup_data_before_rollback(data_dir: &Path) -> Result<PathBuf, String> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = data_dir.join("rollback_backup").join(ts.to_string());
    fs::create_dir_all(&dir).map_err(|e| format!("Не удалось создать {}: {}", dir.display(), e))?;
    for name in ["gateway.json", "oauth_sessions.json"] {
        let src = data_dir.join(name);
        if src.is_file() {
            let dst = dir.join(name);
            fs::copy(&src, &dst).map_err(|e| {
                format!(
                    "Не удалось скопировать {} -> {}: {}",
                    src.display(),
                    dst.display(),
                    e
                )
            })?;
        }
    }
    Ok(dir)
}

/// Закрыть приём и остановить шлюз, не обрывая начатые ответы.
///
/// Возвращает `true`, если шлюз работал до вызова: тогда его нужно поднять
/// обратно после подмены бинаря. `Unsupported` (старая версия без `/api/drain`)
/// не ошибка: ждать нечего, но текущие ответы при остановке оборвутся — это
/// разовая миграция, пользователь видит текст в прогрессе.
///
/// Любой отказ отменяет drain: иначе шлюз навсегда отвечал бы новым клиентам
/// `503`, хотя обновление не состоялось.
fn drain_and_stop(
    dir: &Path,
    data_dir: &Path,
    port: u16,
    progress: &ProgressFn,
) -> Result<bool, String> {
    use crate::router::gateway_process::{
        cancel_drain, drain_gateway, DrainOutcome, DRAIN_TIMEOUT,
    };

    let was_running = matches!(
        crate::router::gateway_process::gateway_state(port, dir, data_dir),
        crate::router::process::GatewayState::OursRunning
    );
    // pid запоминаем ДО остановки: `stop_server` снимает server.json, а нам
    // нужно дождаться полного выхода процесса, иначе Windows продолжит держать
    // файл `.exe` (файловый лок живёт до завершения процесса, а не порта).
    let stopping_pid = config::read_server_record(data_dir)
        .map(|r| r.pid)
        .unwrap_or(0);
    if was_running {
        progress(
            "drain",
            0,
            0,
            "Обновление: закрываем приём новых запросов, ждём текущие...",
        );
        match drain_gateway(port, DRAIN_TIMEOUT, &mut |inflight| {
            progress(
                "drain",
                0,
                0,
                &format!(
                    "Обновление: ждём завершения текущих запросов ({} в работе)...",
                    inflight
                ),
            );
        }) {
            Ok(DrainOutcome::Drained) => {}
            Ok(DrainOutcome::Unsupported) => progress(
                "drain",
                0,
                0,
                "Шлюз старой версии не умеет ждать текущие запросы — обновление может прервать ответы",
            ),
            Err(e) => {
                cancel_drain(port);
                return Err(e);
            }
        }
    }
    if let Err(e) = crate::router::gateway_process::stop_server(dir, port, data_dir) {
        if was_running {
            cancel_drain(port);
        }
        return Err(e);
    }
    wait_process_exit(stopping_pid);
    Ok(was_running)
}

/// Дождаться полного выхода процесса, чтобы Windows отпустил `.exe`.
///
/// Порт закрывается раньше, чем процесс исчезает; подмена файла в этот момент
/// падает с sharing violation. Ждём до [`BINARY_FREE_WAIT`].
fn wait_process_exit(pid: u32) {
    if pid == 0 {
        return;
    }
    let started = Instant::now();
    while crate::router::process::pid_alive(pid) && started.elapsed() < BINARY_FREE_WAIT {
        std::thread::sleep(Duration::from_millis(50));
    }
    if crate::router::process::pid_alive(pid) {
        log::warn!(
            "шлюз: pid {} жив спустя {} мс после остановки — пробуем подмену с повтором",
            pid,
            BINARY_FREE_WAIT.as_millis()
        );
    }
}

/// Установить / обновить бинарь шлюза (блокирующая; вызывать из spawn_blocking).
pub fn install(
    app: &AppHandle,
    router_id: RouterId,
    force: bool,
    progress: ProgressFn,
) -> Result<InstalledInfo, String> {
    let exe_file = router_id.exe_file();
    let dir = config::router_dir(app, router_id);
    let dest = dir.join(gateway_binary_name(exe_file));

    // Источник ищем ОДИН раз — до остановки шлюза. Раньше `find_source` звался
    // дважды (до и после stop): между вызовами файл мог измениться, и решение
    // принималось по одному бинарю, а копировался другой (TOCTOU).
    progress(
        "binary",
        0,
        0,
        &format!("Ищем собранный бинарь {}...", exe_file),
    );
    let (source, source_info) = find_best_source(exe_file)?;

    // Повтор без force: файл на месте и сам отвечает → перезаписи не требуется,
    // если он не старше источника. Проверка ответом процесса, а не
    // существованием файла: прерванная прошлая копия дала бы «установлено» и
    // падение при старте.
    if !force && dest.exists() {
        match probe_info(&dest) {
            Ok(installed_info) => match decide_update(&source_info, Some(&installed_info)) {
                UpdateKind::Update => log::info!(
                    "{}: найден более новый бинарь v{} (установлен v{}), обновляем...",
                    router_id,
                    source_info.version,
                    installed_info.version
                ),
                UpdateKind::None => {
                    progress(
                        "installed",
                        0,
                        0,
                        &format!("{} v{} уже установлен", router_id, installed_info.version),
                    );
                    log::info!(
                        "{} v{} уже установлен ({})",
                        router_id,
                        installed_info.version,
                        dest.display()
                    );
                    let mut cfg = config::load_config(app, router_id);
                    if cfg.installed_version.as_deref() != Some(installed_info.version.as_str()) {
                        cfg.installed_version = Some(installed_info.version.clone());
                        config::save_config(app, router_id, &cfg)?;
                    }
                    return Ok(InstalledInfo::of(installed_info.version, &dir));
                }
                UpdateKind::Downgrade => {
                    return Err(format!(
                        "Найденный бинарь v{} старше установленного v{}. Понижение через \
                         «Обновить» запрещено — используйте «Откатить…».",
                        source_info.version, installed_info.version
                    ))
                }
                UpdateKind::Unknown => {
                    return Err(format!(
                        "Невозможно определить порядок версий v{} и v{} (нет метки времени \
                         сборки). Обновление отменено.",
                        source_info.version, installed_info.version
                    ))
                }
            },
            Err(e) => log::warn!(
                "{}: установленный бинарь не отвечает ({}), переустанавливаем",
                router_id,
                e
            ),
        }
    }

    // Работающий процесс держит свой файл: перезапись на Windows кончилась бы
    // sharing violation. Останавливаем ДО копирования, но «на ходу»: сначала
    // закрыть приём и дождаться начатых ответов (drain), потом стоп.
    let cfg_now = config::load_config(app, router_id);
    let data_dir = config::router_data_dir(app, router_id);
    let file_name = gateway_binary_name(exe_file);
    // Последний рабочий бинарь: обновляется на каждой установке. Живёт вне
    // архива версий — он нужен не для истории, а для автоотката, если новый
    // бинарь не стартует (юзер не должен остаться с мёртвым шлюзом).
    let bak = dir.join(format!("{}.bak", file_name));
    let port = cfg_now.port_or_default(router_id);
    // Версию уходящего снимаем ДО остановки: файл ещё на месте и отвечает.
    let outgoing_version = if dest.exists() {
        probe_info(&dest).ok().map(|info| info.version)
    } else {
        None
    };

    // Гейт хоста: его облачные вызовы ждут конца обновления. RAII снимает
    // ожидание на ЛЮБОМ выходе (ошибка `?`, паника), иначе хост навсегда
    // перестал бы отправлять запросы.
    let _update_gate = crate::update_gate::UpdatingGuard::new();
    let was_running = drain_and_stop(&dir, &data_dir, port, &progress)?;

    let installed = (|| -> Result<InstalledInfo, String> {
        log::info!(
            "{}: копируем {} -> {}",
            router_id,
            source.display(),
            dest.display()
        );

        let backup = swap_binary(&dir, &source, &dest, &file_name)?;
        if let Some(backup) = backup.as_ref() {
            // Сначала — стабильная копия `.bak` для автоотката, потом архив:
            // `archive_outgoing` забирает `.old` из папки установки.
            if let Err(e) = fs::copy(backup, &bak) {
                log::warn!(
                    "{}: копия последнего рабочего бинаря не создана ({}): автооткат будет недоступен",
                    router_id,
                    e
                );
            }
        }
        if let Some(backup) = backup {
            // Прежний бинарь больше не удаляется молча: он становится первой
            // записью архива версий (иначе откатываться было бы некуда).
            archive_outgoing(
                router_id,
                &backup,
                &file_name,
                outgoing_version.as_deref(),
                &data_dir,
                "install",
            );
        }

        let version = probe_info(&dest)?.version;
        progress(
            "done",
            0,
            0,
            &format!("✅ {} v{} установлен", router_id, version),
        );
        log::info!(
            "✅ {} v{} установлен ({})",
            router_id,
            version,
            dest.display()
        );

        // Свежий конфиг, а не снимок до drain: пока шлюз обновлялся, пользователь
        // мог переключить чекбоксы в панели (`auto_update` / `start_on_launch`).
        // Запись снимка затирала бы эту правку.
        let mut cfg = config::load_config(app, router_id);
        cfg.installed_version = Some(version.clone());
        config::save_config(app, router_id, &cfg)?;

        Ok(InstalledInfo::of(version, &dir))
    })();

    let info = installed?;

    if was_running {
        // Шлюз работал до обновления — обязан продолжить: пользователь просил
        // «обновить», а не «остановить». Старт сразу, в этом же прогоне: иначе
        // гейт хоста ждал бы, пока кто-то не поднимет шлюз вручную.
        let cfg_after = config::load_config(app, router_id);
        if let Err(e) = crate::router::gateway_process::start_server(app, router_id, &cfg_after) {
            // Новый бинарь не стартует (битый комплект, несовместимый билд):
            // возвращаем последний рабочий из `.bak`, иначе юзер остался бы с
            // мёртвым шлюзом и без доступа к моделям.
            if bak.is_file() {
                progress(
                    "rollback",
                    0,
                    0,
                    "Новая версия не запустилась — автоматически возвращаем прежнюю...",
                );
                return match restore_last_good(app, router_id, &dir, &dest, &file_name, &bak) {
                    Ok(old_version) => {
                        let cfg_rb = config::load_config(app, router_id);
                        match crate::router::gateway_process::start_server(app, router_id, &cfg_rb)
                        {
                            Ok(_) => {
                                progress(
                                    "done",
                                    0,
                                    0,
                                    &format!(
                                        "⚠️ v{} не запустилась — откат на v{} выполнен, шлюз работает",
                                        info.version, old_version
                                    ),
                                );
                                Err(format!(
                                    "Новая версия v{} не запустилась: {}. Автоматически возвращена v{} — шлюз работает.",
                                    info.version, e, old_version
                                ))
                            }
                            Err(e2) => Err(format!(
                                "Новая версия v{} не запустилась: {}. Откат на v{} выполнен, \
                                 но и прежняя не стартовала: {}. Запустите шлюз в панели.",
                                info.version, e, old_version, e2
                            )),
                        }
                    }
                    Err(restore_err) => Err(format!(
                        "Новая версия v{} не запустилась: {}. Автооткат не удался: {}. \
                         Запустите шлюз в панели.",
                        info.version, e, restore_err
                    )),
                };
            }
            return Err(format!(
                "{} v{} установлен, но не запустился: {}. Запустите шлюз в панели.",
                router_id, info.version, e
            ));
        }
        progress(
            "done",
            0,
            0,
            &format!(
                "✅ {} v{} установлен и перезапущен",
                router_id, info.version
            ),
        );
    }

    Ok(info)
}

/// Список версий, доступных для отката: архив + бинарь комплекта хоста.
///
/// Активное содержимое в список не попадает — откатываться на него некуда.
/// Каждый кандидат проверяется запуском `--version`: `meta.json` — не
/// доказательство, что файл жив.
pub fn list_versions(
    app: &AppHandle,
    router_id: RouterId,
) -> Result<Vec<GatewayVersionInfo>, String> {
    let exe_file = router_id.exe_file();
    let file_name = gateway_binary_name(exe_file);
    let dest = config::router_dir(app, router_id).join(&file_name);
    let data_dir = config::router_data_dir(app, router_id);

    let active = if dest.exists() {
        probe_version(&dest)
            .ok()
            .map(|v| content_id(&v).to_string())
    } else {
        None
    };

    let root = gateway_versions::versions_root(&data_dir);
    let mut out = Vec::new();
    for entry in gateway_versions::list(&root, &file_name) {
        match probe_version(&entry.binary) {
            Ok(version) => {
                let cid = content_id(&version).to_string();
                if active.as_deref() == Some(cid.as_str()) {
                    continue;
                }
                out.push(GatewayVersionInfo {
                    version,
                    content_id: cid,
                    source: "archive",
                    archived_at: Some(entry.meta.archived_at),
                });
            }
            Err(e) => log::warn!(
                "{}: архивная версия {} не отвечает и в список не попала: {}",
                router_id,
                entry.meta.version,
                e
            ),
        }
    }

    if let Some(bundled) = bundled_gateway_path(&file_name) {
        match probe_version(&bundled) {
            Ok(version) => {
                let cid = content_id(&version).to_string();
                if active.as_deref() != Some(cid.as_str())
                    && !out.iter().any(|i| i.content_id == cid)
                {
                    out.push(GatewayVersionInfo {
                        version,
                        content_id: cid,
                        source: "bundled",
                        archived_at: None,
                    });
                }
            }
            Err(e) => log::warn!(
                "{}: бинарь комплекта {} не отвечает и в список не попал: {}",
                router_id,
                bundled.display(),
                e
            ),
        }
    }
    Ok(out)
}

/// Откатить шлюз на версию с заданным содержимым.
///
/// Порядок важен: содержимое кандидата проверяется ДО остановки шлюза — ошибка
/// выбора не должна гасить работающий процесс. Затем бэкап данных, штатный
/// `stop_server` (тот же, что у обновления), общий `swap_binary`, архивация
/// уходящей версии, повторная проверка и запись `installed_version`.
pub fn rollback(
    app: &AppHandle,
    router_id: RouterId,
    requested_content: &str,
    progress: ProgressFn,
) -> Result<InstalledInfo, String> {
    let exe_file = router_id.exe_file();
    let file_name = gateway_binary_name(exe_file);
    let dir = config::router_dir(app, router_id);
    let dest = dir.join(&file_name);
    let data_dir = config::router_data_dir(app, router_id);
    // Та же страховка, что у установки: если откатываемая версия не стартует,
    // возвращаем бинарь, который работал до отката.
    let bak = dir.join(format!("{}.bak", file_name));
    let requested = requested_content.trim();
    if requested.is_empty() {
        return Err("Не указан идентификатор версии для отката".to_string());
    }

    progress("rollback", 0, 0, "Ищем версию для отката...");
    let candidate = find_rollback_candidate(&file_name, &data_dir, requested)?;
    let candidate_version = probe_version(&candidate)?;
    if content_id(&candidate_version) != requested {
        return Err(format!(
            "Кандидат {} имеет содержимое {}, а запрошено {}. Откат отменён, шлюз не тронут.",
            candidate.display(),
            content_id(&candidate_version),
            requested
        ));
    }

    let outgoing_version = if dest.exists() {
        probe_version(&dest).ok()
    } else {
        None
    };
    if outgoing_version.as_deref().map(content_id) == Some(requested) {
        return Err(format!("Версия с содержимым {} уже установлена", requested));
    }

    match backup_data_before_rollback(&data_dir) {
        Ok(path) => log::info!(
            "{}: данные перед откатом сохранены в {}",
            router_id,
            path.display()
        ),
        Err(e) => log::warn!("{}: бэкап данных перед откатом не создан: {}", router_id, e),
    }

    let cfg_now = config::load_config(app, router_id);
    let port = cfg_now.port_or_default(router_id);

    // Откат — тоже подмена бинаря: гейт хоста и drain те же, что у установки.
    // Иначе откат «на ходу» обрывал бы ответы и ронял турны хоста.
    let _update_gate = crate::update_gate::UpdatingGuard::new();
    let was_running = drain_and_stop(&dir, &data_dir, port, &progress)?;

    let rolled_back = (|| -> Result<InstalledInfo, String> {
        progress(
            "binary",
            0,
            0,
            &format!("Возвращаем версию {}...", candidate_version),
        );
        log::info!(
            "{}: откат v{} -> v{}",
            router_id,
            outgoing_version.as_deref().unwrap_or("?"),
            candidate_version
        );
        let backup = swap_binary(&dir, &candidate, &dest, &file_name)?;
        if let Some(backup) = backup.as_ref() {
            if let Err(e) = fs::copy(backup, &bak) {
                log::warn!(
                    "{}: копия последнего рабочего бинаря не создана ({}): автооткат будет недоступен",
                    router_id,
                    e
                );
            }
        }
        if let Some(backup) = backup {
            archive_outgoing(
                router_id,
                &backup,
                &file_name,
                outgoing_version.as_deref(),
                &data_dir,
                "rollback",
            );
        }

        let version = probe_version(&dest)?;
        if content_id(&version) != requested {
            return Err(format!(
                "После отката бинарь отвечает версией {} (содержимое {}), ожидалось {}. \
                 Проверьте папку {}.",
                version,
                content_id(&version),
                requested,
                dir.display()
            ));
        }

        progress(
            "done",
            0,
            0,
            &format!("✅ {} откатан на v{}", router_id, version),
        );
        log::info!(
            "✅ {} откатан на v{} ({})",
            router_id,
            version,
            dest.display()
        );

        // Свежий конфиг по той же причине, что у установки: снимок до drain
        // мог разойтись с правкой пользователя в панели.
        let mut cfg = config::load_config(app, router_id);
        cfg.installed_version = Some(version.clone());
        config::save_config(app, router_id, &cfg)?;

        Ok(InstalledInfo::of(version, &dir))
    })();

    let info = rolled_back?;

    if was_running {
        // Шлюз работал до отката — возвращаем его в работу немедленно, иначе
        // гейт хоста ждал бы ручного запуска.
        let cfg_after = config::load_config(app, router_id);
        if let Err(e) = crate::router::gateway_process::start_server(app, router_id, &cfg_after) {
            if bak.is_file() {
                progress(
                    "rollback",
                    0,
                    0,
                    "Откатываемая версия не запустилась — возвращаем прежнюю...",
                );
                return match restore_last_good(app, router_id, &dir, &dest, &file_name, &bak) {
                    Ok(restored) => {
                        let cfg_rb = config::load_config(app, router_id);
                        match crate::router::gateway_process::start_server(app, router_id, &cfg_rb)
                        {
                            Ok(_) => {
                                progress(
                                    "done",
                                    0,
                                    0,
                                    &format!(
                                        "⚠️ v{} не запустилась — возвращена v{}, шлюз работает",
                                        info.version, restored
                                    ),
                                );
                                Err(format!(
                                    "Версия v{} не запустилась: {}. Возвращена прежняя v{} — шлюз работает.",
                                    info.version, e, restored
                                ))
                            }
                            Err(e2) => Err(format!(
                                "Версия v{} не запустилась: {}. Возврат прежней v{} выполнен, \
                                 но и она не стартовала: {}. Запустите шлюз в панели.",
                                info.version, e, restored, e2
                            )),
                        }
                    }
                    Err(restore_err) => Err(format!(
                        "Версия v{} не запустилась: {}. Возврат прежней не удался: {}. \
                         Запустите шлюз в панели.",
                        info.version, e, restore_err
                    )),
                };
            }
            return Err(format!(
                "{} откатан на v{}, но не запустился: {}. Запустите шлюз в панели.",
                router_id, info.version, e
            ));
        }
        progress(
            "done",
            0,
            0,
            &format!(
                "✅ {} откатан на v{} и перезапущен",
                router_id, info.version
            ),
        );
    }

    Ok(info)
}

/// Источник для отката: архив (ключ — `content_id`) либо бинарь комплекта.
///
/// Комплект — «заводская» версия, парная текущему хосту; в установленной
/// раскладке доступна всегда и не занимает диска. Содержимое проверяет
/// вызывающий: отсюда возвращается путь, а не обещание.
fn find_rollback_candidate(
    file_name: &str,
    data_dir: &Path,
    requested: &str,
) -> Result<PathBuf, String> {
    let root = gateway_versions::versions_root(data_dir);
    let archive_err = match gateway_versions::resolve(&root, requested, file_name) {
        Ok(path) => return Ok(path),
        Err(e) => e,
    };
    if let Some(bundled) = bundled_gateway_path(file_name) {
        return Ok(bundled);
    }
    Err(format!(
        "Не найдено, куда откатываться: {}. Бинарь комплекта рядом с приложением также отсутствует.",
        archive_err
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let p = crate::router::test_scratch::scratch_dir(&format!("cr_gwinst_{}_{}", tag, seq));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("создать temp");
            TempDir(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn binary_name_comes_from_spec() {
        let exe_file = RouterId::Gateway.exe_file();
        assert_eq!(gateway_binary_name(exe_file), "cloud-routers-gateway.exe");
    }

    #[test]
    fn source_candidates_start_with_dir_next_to_host_exe() {
        let cands = source_candidates("cloud-routers-gateway");
        let host_exe_dir = std::env::current_exe()
            .expect("тестовый бинарь запущен с реального пути")
            .parent()
            .expect("у exe есть родитель")
            .to_path_buf();
        let first = cands.first().expect("кандидаты не пусты");
        assert_eq!(
            first.path,
            host_exe_dir.join("cloud-routers-gateway.exe"),
            "первым идёт путь рядом с exe хоста — куда его кладёт сборка"
        );
        assert_eq!(first.kind, SourceKind::Bundled);
    }

    #[test]
    fn source_candidates_are_release_only_and_deduplicated() {
        let cands = source_candidates("cloud-routers-gateway");
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace");
        assert!(cands.iter().any(|c| c.path
            == workspace
                .join("target")
                .join("release")
                .join("cloud-routers-gateway.exe")));
        // Debug-сборки не предлагаются вообще (решение владельца, 19.12.2026):
        // ни workspace `target/debug`, ни глобальный `<target>/debug`.
        // (Каталог `debug/deps` рядом с тестовым exe — не кандидат: его
        // отбрасывает `find_best_source` по `profile == "debug"`.)
        assert!(
            !cands.iter().any(|c| c
                .path
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n == "debug")
                .unwrap_or(false)),
            "debug-кандидатов быть не должно: {:?}",
            cands
        );
        // Дубликаты путей (exe_dir == глобальный target-dir) не опрашиваются дважды.
        let mut keys: Vec<PathBuf> = cands
            .iter()
            .map(|c| fs::canonicalize(&c.path).unwrap_or_else(|_| c.path.clone()))
            .collect();
        let before = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(
            before,
            keys.len(),
            "дубликаты путей в кандидатах: {:?}",
            cands
        );
    }

    #[test]
    fn parse_build_target_dir_reads_global_config_format() {
        // Формат реального `~/.cargo/config.toml` этой машины (16.11.2026):
        // секция [build] с комментариями и соседними ключами.
        let text = r#"
[build]
rustc-wrapper = "sccache"
# ОБЩИЙ target-dir (16.11.2026): все проекты строятся в одну папку.
target-dir = "D:/Programs/cargo-target"
jobs = 12
"#;
        assert_eq!(
            parse_build_target_dir(text).as_deref(),
            Some(std::path::Path::new("D:/Programs/cargo-target")),
            "глобальный target-dir — источник кандидатов для find_source"
        );
    }

    #[test]
    fn parse_build_target_dir_honest_none_cases() {
        assert_eq!(parse_build_target_dir(""), None, "пустой конфиг");
        assert_eq!(
            parse_build_target_dir("[env]\ntarget-dir = \"elsewhere\"\n"),
            None,
            "ключ вне [build] не принимается"
        );
        assert_eq!(
            parse_build_target_dir("[build]\nrustc-wrapper = \"sccache\"\n"),
            None,
            "секция есть, ключа нет — workspace target/ остаётся источником"
        );
        assert_eq!(
            parse_build_target_dir("[build]\ntarget-dir = 'D:/x'\n").as_deref(),
            Some(std::path::Path::new("D:/x")),
            "одинарные кавычки — тоже TOML-строка"
        );
        assert_eq!(
            parse_build_target_dir("[build]\ntarget-dir = D:/bare # comment\n").as_deref(),
            Some(std::path::Path::new("D:/bare")),
            "голое значение обрезается по inline-комменту"
        );
    }

    #[test]
    fn find_source_error_lists_every_checked_path() {
        // Имя, которого нет нигде: ошибка обязана перечислять, что проверялось,
        // иначе «не найдено» не отличить от «сломалось копирование».
        let err = find_source("no-such-binary-xyz").expect_err("источника нет");
        assert!(
            err.contains("release"),
            "ошибка не упоминает release: {err}"
        );
        assert!(
            err.contains("машины сборки"),
            "путь workspace должен быть помечен как путь машины сборки: {err}"
        );
        assert!(err.contains("no-such-binary-xyz.exe"), "{err}");
    }

    /// Fake-шлюз для проб: `.cmd`, который стартует и падает с кодом 1.
    ///
    /// Именно `.cmd`, а НЕ `.exe` с мусорными байтами: запуск невалидного PE в
    /// интерактивной сессии Windows поднимает системное окно «Это приложение не
    /// может быть запущено» и ждёт клика — процесс не завершается, и тест висел
    /// до таймаута post-merge прогона. `.cmd` детерминированно завершается кодом
    /// 1 без окон (`run_with_timeout` ставит CREATE_NO_WINDOW).
    ///
    /// Только Windows: fake — батник, а сам шлюз (`cloud-routers-gateway.exe`) —
    /// Windows-бинарь, на других ОС эти пробы смысла не имеют.
    #[cfg(windows)]
    fn write_failing_gateway(dir: &Path) -> PathBuf {
        let fake = dir.join("cloud-routers-gateway.cmd");
        fs::write(&fake, "@echo off\r\nexit /b 1\r\n").expect("fake-шлюз");
        fake
    }

    #[cfg(windows)]
    #[test]
    fn probe_version_fails_loudly_for_non_executable_file() {
        // Файл, который не отвечает, обязан дать ошибку с его путём.
        let tmp = TempDir::new("notexec");
        let fake = write_failing_gateway(tmp.path());
        let started = Instant::now();
        let err = probe_version(&fake).expect_err("запуск обязан провалиться");
        let elapsed = started.elapsed();
        // Имя в ошибке — базовое: расширение fake-файла (.cmd) не совпадает с
        // боевым (.exe), поэтому проверяем именно имя шлюза.
        assert!(err.contains("cloud-routers-gateway"), "{err}");
        // Процесс обязан РЕАЛЬНО стартовать и упасть, а не «не запуститься»:
        // иначе тест зеленел бы на отказе CreateProcess, ничего не проверив.
        assert!(
            err.contains("завершился с кодом"),
            "fake-шлюз не стартовал: {err}"
        );
        // Падающий fake обязан падать сразу, а не дотягивать до PROBE_TIMEOUT
        // (5 с): иначе зависание снова замаскируется зелёным тестом.
        assert!(
            elapsed < Duration::from_secs(5),
            "проба падающего файла ждала {elapsed:?} — fake-процесс не упал сразу"
        );
    }

    /// Сборка для тестов: `built_at` — `None` у эпох 0/1.
    fn build(version: &str, built_at: Option<u64>) -> BuildInfo {
        BuildInfo {
            version: version.to_string(),
            host_base: version
                .split_once('+')
                .map(|(base, _)| base.to_string())
                .filter(|b| !b.is_empty()),
            content_id: content_id(version).to_string(),
            built_at_unix: built_at,
            profile: Some("release".to_string()),
        }
    }

    /// Таблица решений — SSOT «только новее». 11 кейсов из ТЗ спеца.
    #[test]
    fn decide_update_table() {
        // 1. Шлюз не установлен — ставим что есть (первичная установка).
        assert_eq!(
            decide_update(&build("26.12.7+aaaaaaaa", Some(100)), None),
            UpdateKind::Update
        );
        // 2. Тот же код, другая база хоста и время — обновления нет.
        assert_eq!(
            decide_update(
                &build("26.12.7+aaaaaaaa", Some(200)),
                Some(&build("26.12.6+aaaaaaaa", Some(100)))
            ),
            UpdateKind::None
        );
        // 3. Эпоха 2 новее по времени сборки.
        assert_eq!(
            decide_update(
                &build("26.12.7+bbbbbbbb", Some(200)),
                Some(&build("26.12.7+aaaaaaaa", Some(100)))
            ),
            UpdateKind::Update
        );
        // 4. Эпоха 2 старее по времени — даунгрейд запрещён.
        assert_eq!(
            decide_update(
                &build("26.12.7+aaaaaaaa", Some(100)),
                Some(&build("26.12.7+bbbbbbbb", Some(200)))
            ),
            UpdateKind::Downgrade
        );
        // 5. Равное время, разный код — порядок не доказан.
        assert_eq!(
            decide_update(
                &build("26.12.7+bbbbbbbb", Some(100)),
                Some(&build("26.12.7+aaaaaaaa", Some(100)))
            ),
            UpdateKind::Unknown
        );
        // 6. Legacy 0.1.9 никогда не «новее» +-версии.
        assert_eq!(
            decide_update(&build("0.1.9", None), Some(&build("dev+9a40efc7", None))),
            UpdateKind::Downgrade
        );
        // 7. Legacy против эпохи 2 — тоже даунгрейд.
        assert_eq!(
            decide_update(
                &build("0.1.9", None),
                Some(&build("26.12.7+aaaaaaaa", Some(100)))
            ),
            UpdateKind::Downgrade
        );
        // 8. Эпоха 1 против эпохи 2 — обновление.
        assert_eq!(
            decide_update(
                &build("26.12.7+bbbbbbbb", Some(100)),
                Some(&build("dev+9a40efc7", None))
            ),
            UpdateKind::Update
        );
        // 9. Эпоха 2 против эпохи 1 — даунгрейд.
        assert_eq!(
            decide_update(
                &build("dev+9a40efc7", None),
                Some(&build("26.12.7+bbbbbbbb", Some(100)))
            ),
            UpdateKind::Downgrade
        );
        // 10. Эпоха 1 против эпохи 1 — порядок не доказан.
        assert_eq!(
            decide_update(
                &build("dev+bbbbbbbb", None),
                Some(&build("dev+aaaaaaaa", None))
            ),
            UpdateKind::Unknown
        );
        // 11. Legacy против legacy с разным кодом — порядок не доказан.
        assert_eq!(
            decide_update(&build("0.1.9", None), Some(&build("0.1.8", None))),
            UpdateKind::Unknown
        );
    }

    #[test]
    fn compare_build_order_is_symmetric_and_honest() {
        let a = build("26.12.7+aaaaaaaa", Some(100));
        let b = build("26.12.7+bbbbbbbb", Some(200));
        assert_eq!(compare_build_order(&a, &b), Some(Ordering::Less));
        assert_eq!(compare_build_order(&b, &a), Some(Ordering::Greater));
        assert_eq!(compare_build_order(&a, &a), Some(Ordering::Equal));
        // Равное время при разном коде — не угадываем.
        let c = build("26.12.7+cccccccc", Some(100));
        assert_eq!(compare_build_order(&a, &c), None);
    }

    #[test]
    fn pick_best_prefers_newer_and_keeps_priority_on_tie() {
        let picked = pick_best(vec![
            (PathBuf::from("old"), build("26.12.7+aaaaaaaa", Some(100))),
            (PathBuf::from("new"), build("26.12.7+bbbbbbbb", Some(200))),
        ])
        .expect("кандидат есть");
        assert_eq!(
            picked.0,
            PathBuf::from("new"),
            "новее по времени — побеждает"
        );

        // Порядок не определён — остаётся первый по приоритету списка.
        let tie = pick_best(vec![
            (PathBuf::from("first"), build("dev+aaaaaaaa", None)),
            (PathBuf::from("second"), build("dev+bbbbbbbb", None)),
        ])
        .expect("кандидат есть");
        assert_eq!(tie.0, PathBuf::from("first"));
    }

    #[test]
    fn build_info_from_legacy_version_has_no_timestamp() {
        let legacy = BuildInfo::from_legacy_version("0.1.9");
        assert_eq!(legacy.content_id, "0.1.9");
        assert_eq!(legacy.built_at_unix, None);
        assert_eq!(legacy.host_base, None);
        let hashed = BuildInfo::from_legacy_version("dev+9a40efc7");
        assert_eq!(hashed.content_id, "9a40efc7");
        assert_eq!(hashed.host_base.as_deref(), Some("dev"));
    }

    #[cfg(windows)]
    #[test]
    fn probe_info_rejects_non_executable_file() {
        let tmp = TempDir::new("probe_notexec");
        let fake = write_failing_gateway(tmp.path());
        let started = Instant::now();
        let err = probe_info(&fake).expect_err("запуск обязан провалиться");
        let elapsed = started.elapsed();
        // Базовое имя шлюза, без расширения: fake — `.cmd`, боевой файл — `.exe`.
        assert!(err.contains("cloud-routers-gateway"), "{err}");
        assert!(
            err.contains("завершился с кодом"),
            "fake-шлюз не стартовал: {err}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "проба падающего файла ждала {elapsed:?} — fake-процесс не упал сразу"
        );
    }

    #[cfg(windows)]
    #[test]
    fn run_with_timeout_kills_hung_process() {
        // cmd.exe с долгим ping: процесс живёт дольше таймаута и обязан быть убит.
        let started = Instant::now();
        let err = run_with_timeout(
            Path::new("cmd.exe"),
            &["/c", "ping -n 6 127.0.0.1 >nul"],
            Duration::from_millis(200),
        )
        .expect_err("долгий процесс обязан упасть по таймауту");
        assert!(matches!(err, ProbeFailure::Fatal(_)), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "таймаут не сработал: {:?}",
            started.elapsed()
        );
    }

    #[cfg(windows)]
    #[test]
    fn probe_info_cached_invalidates_on_file_change() {
        let tmp = TempDir::new("probe_cache");

        // 1. Настоящий бинарь (если собран): проба Ok и повторная проба из кэша.
        if let Ok(source) = find_source("cloud-routers-gateway") {
            let copy = tmp.path().join("cloud-routers-gateway.exe");
            fs::copy(&source, &copy).expect("копия бинаря");
            let first = probe_info_cached(&copy).expect("первая проба");
            assert_eq!(
                probe_info_cached(&copy).expect("проба из кэша"),
                first,
                "неизменённый файл отдаётся из кэша"
            );
        } else {
            eprintln!("skip: cloud-routers-gateway не собран — проверяем кэш на fake-шлюзе");
        }

        // 2. Сброс кэша на изменении файла. Путь ОДИН и тот же (иначе ключ кэша
        //    сменился бы и проверка стала бы пустой), поэтому fake — `.cmd`:
        //    сначала он отвечает валидным `--build-info`, потом падает кодом 1.
        //    Перезаписать настоящий `.exe` мусором нельзя — невалидный PE
        //    поднимает системное окно и вешает тест (см. write_failing_gateway).
        let fake = tmp.path().join("cloud-routers-gateway.cmd");
        fs::write(
            &fake,
            concat!(
                "@echo off\r\n",
                "echo {\"version\":\"dev+aaaaaaaa\",\"content_id\":\"aaaaaaaa\",",
                "\"built_at_unix\":1,\"profile\":\"release\"}\r\n",
                "exit /b 0\r\n"
            ),
        )
        .expect("fake-шлюз с валидным --build-info");
        let first = probe_info_cached(&fake).expect("первая проба fake-шлюза");
        assert_eq!(first.content_id, "aaaaaaaa", "{first:?}");
        assert_eq!(
            probe_info_cached(&fake).expect("проба из кэша"),
            first,
            "неизменённый файл отдаётся из кэша"
        );

        // Содержимое изменилось (размер и mtime) → кэш обязан сброситься и
        // перепроверить файл, а не отдать прежние метаданные.
        fs::write(&fake, "@echo off\r\nexit /b 1\r\n").expect("fake-шлюз, который падает");
        let started = Instant::now();
        let err = probe_info_cached(&fake)
            .expect_err("изменённый файл перепроверяется, а не отдаётся из кэша");
        let elapsed = started.elapsed();
        assert!(err.contains("cloud-routers-gateway"), "{err}");
        assert!(
            elapsed < Duration::from_secs(5),
            "проба падающего файла ждала {elapsed:?} — fake-процесс не упал сразу"
        );
    }

    /// Smoke на НАСТОЯЩЕМ бинаре: `--build-info` обязан отдавать валидные
    /// метаданные release-сборки. Бинарь не собран — честный skip.
    #[test]
    fn probe_info_reads_real_gateway_build_info() {
        let Ok(source) = find_source("cloud-routers-gateway") else {
            eprintln!("skip: cloud-routers-gateway не собран");
            return;
        };
        let info = probe_info(&source).expect("--build-info настоящего бинаря");
        assert!(
            info.built_at_unix.unwrap_or(0) > 0,
            "built_at_unix обязан быть > 0 (бинарь {}): {:?}",
            source.display(),
            info
        );
        assert_eq!(
            info.profile.as_deref(),
            Some("release"),
            "release-сборка: {:?}",
            info
        );
        assert_eq!(info.content_id.len(), 8, "{:?}", info);
        assert_eq!(info.content_id, content_id(&info.version));
    }

    /// Настоящий разбор вывода настоящего бинаря.
    ///
    /// Тест проверяет ровно ту цепочку, которой пользуется установщик: если
    /// формат `--version` в шлюзе изменится, установка перестанет видеть
    /// версию, а этот тест упадёт. Если бинарь ещё не собран (чистый checkout
    /// или CI без Rust-тулчейна шлюза) — тест честно молчит, а не подставляет
    /// выдуманный вывод: разбирать в тесте собственную строку означало бы
    /// проверить `split_whitespace`, а не наш код.
    #[test]
    fn probe_version_parses_real_gateway_binary() {
        let Ok(source) = find_source("cloud-routers-gateway") else {
            eprintln!(
                "skip: cloud-routers-gateway не собран — `cargo build -p cloud-routers-gateway`"
            );
            return;
        };
        let version = probe_version(&source).expect("настоящий бинарь обязан печатать свою версию");
        assert!(
            !version.trim().is_empty(),
            "версия пуста — разбор вывода сломался (бинарь {})",
            source.display()
        );
        // SSOT версии (crates/core/build.rs): "<host-base>+<hash8>", где
        // host-base — YY.M.P от rust-build-toolkit либо "dev" при прямой
        // сборке без toolkit. Тест обязан принимать оба честных префикса:
        // раньше тут ждали цифру, и dev-сборка (`dev+hash`) вечно краснила
        // гейт, хотя формат --version был намеренным (коммит c5db688).
        let (base, hash) = version
            .split_once('+')
            .unwrap_or_else(|| panic!("версия без '+hash': {version:?}"));
        let base_ok = base == "dev"
            || base
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
        assert!(
            base_ok,
            "неожиданный префикс версии {:?} в {:?}",
            base, version
        );
        assert_eq!(
            hash.len(),
            8,
            "hash8 в версии обязан быть длиной 8: {version:?}"
        );
        assert!(
            hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "hash8 обязан быть hex: {version:?}"
        );
    }

    #[test]
    fn swap_binary_replaces_and_returns_outgoing() {
        let tmp = TempDir::new("swap");
        let dir = tmp.path().join("install");
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("cloud-routers-gateway.exe");
        fs::write(&dest, b"old-content").unwrap();
        let source = tmp.path().join("new.exe");
        fs::write(&source, b"new-content").unwrap();

        let backup = swap_binary(&dir, &source, &dest, "cloud-routers-gateway.exe")
            .expect("swap обязан пройти");
        assert_eq!(
            fs::read(&dest).unwrap(),
            b"new-content",
            "на месте новый бинарь"
        );
        let backup = backup.expect("прежний файл сохраняется как .old");
        assert_eq!(fs::read(&backup).unwrap(), b"old-content");
        assert!(
            !dir.join("cloud-routers-gateway.exe.part").exists(),
            "временный файл не остаётся после успешной подмены"
        );
    }

    #[test]
    fn swap_binary_without_previous_file_returns_none() {
        let tmp = TempDir::new("swap_first");
        let dir = tmp.path().join("install");
        let dest = dir.join("cloud-routers-gateway.exe");
        let source = tmp.path().join("new.exe");
        fs::write(&source, b"new-content").unwrap();

        let backup = swap_binary(&dir, &source, &dest, "cloud-routers-gateway.exe").expect("swap");
        assert_eq!(fs::read(&dest).unwrap(), b"new-content");
        assert!(
            backup.is_none(),
            "уходящего файла не было — архивировать нечего"
        );
    }

    #[test]
    fn archive_outgoing_preserves_previous_binary() {
        let tmp = TempDir::new("archive_out");
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        let backup = tmp.path().join("cloud-routers-gateway.exe.old");
        fs::write(&backup, b"old-binary").unwrap();

        archive_outgoing(
            RouterId::Gateway,
            &backup,
            "cloud-routers-gateway.exe",
            Some("26.11.20+aaaabbbb"),
            &data,
            "install",
        );

        let root = gateway_versions::versions_root(&data);
        let listed = gateway_versions::list(&root, "cloud-routers-gateway.exe");
        assert_eq!(listed.len(), 1, "уходящая версия стала записью архива");
        assert_eq!(listed[0].meta.version, "26.11.20+aaaabbbb");
        assert!(
            !backup.exists(),
            "после успешного архива .old больше не нужен"
        );
    }

    #[test]
    fn archive_outgoing_keeps_old_file_when_version_unknown() {
        let tmp = TempDir::new("archive_unknown");
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        let backup = tmp.path().join("cloud-routers-gateway.exe.old");
        fs::write(&backup, b"old-binary").unwrap();

        archive_outgoing(
            RouterId::Gateway,
            &backup,
            "cloud-routers-gateway.exe",
            None,
            &data,
            "install",
        );

        assert!(backup.exists(), "неизвестную версию не выбрасываем");
        let root = gateway_versions::versions_root(&data);
        assert!(gateway_versions::list(&root, "cloud-routers-gateway.exe").is_empty());
    }

    #[test]
    fn backup_data_copies_gateway_state() {
        let tmp = TempDir::new("data_backup");
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("gateway.json"), b"{\"a\":1}").unwrap();
        fs::write(data.join("oauth_sessions.json"), b"{}").unwrap();

        let dir = backup_data_before_rollback(&data).expect("бэкап данных");
        assert_eq!(fs::read(dir.join("gateway.json")).unwrap(), b"{\"a\":1}");
        assert_eq!(fs::read(dir.join("oauth_sessions.json")).unwrap(), b"{}");
    }

    /// Smoke на НАСТОЯЩЕМ бинаре: архив → resolve по хэшу → тот же swap, что у
    /// отката → версия совпадает. Всё в sandbox-каталоге; установленный шлюз
    /// пользователя и его процесс не трогаются. Бинарь не собран — честный
    /// skip, а не выдуманный результат.
    #[test]
    fn real_binary_survives_archive_and_swap() {
        let Ok(source) = find_source("cloud-routers-gateway") else {
            eprintln!("skip: cloud-routers-gateway не собран");
            return;
        };
        let version = probe_version(&source).expect("версия источника");
        let tmp = TempDir::new("real_smoke");
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();

        let root = gateway_versions::versions_root(&data);
        gateway_versions::archive(
            &root,
            &source,
            "cloud-routers-gateway.exe",
            &version,
            "install",
        )
        .expect("архив реального бинаря");
        let archived =
            gateway_versions::resolve(&root, content_id(&version), "cloud-routers-gateway.exe")
                .expect("resolve по хэшу реального бинаря");

        let install = tmp.path().join("install");
        let dest = install.join("cloud-routers-gateway.exe");
        let backup = swap_binary(&install, &archived, &dest, "cloud-routers-gateway.exe")
            .expect("подмена реального бинаря");
        assert!(
            backup.is_none(),
            "в пустой sandbox-папке уходящего файла нет"
        );
        assert_eq!(
            probe_version(&dest).expect("проба после подмены"),
            version,
            "откат обязан вернуть ровно то содержимое, что запрошено"
        );
    }
}
