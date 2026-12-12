//! Установка собственного бинаря шлюза (`RouterKind::NativeGateway`).
//!
//! ## Почему это отдельный модуль, а не флаг в `installer.rs`
//!
//! `installer.rs` обслуживает node-роутеров: версия берётся из npm registry,
//! дистрибутив — из tgz, рядом кладётся портативный `node.exe`. Шлюзу всё это
//! неприменимо: он не публикуется в npm, у него нет версии на сервере и нет
//! распаковки. Общая точка входа — [`crate::router::installer::install_or_update`],
//! которая по виду роутера уходит сюда. Флаг внутри npm-логики заставил бы
//! каждое её место таскать `Option` и вспоминать про `None` (ровно то, чего
//! [`RouterKind`] и был создан, чтобы не допустить).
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

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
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

/// Кандидаты на путь к готовому бинарю, в порядке приоритета.
///
/// Возвращаются все, а не только существующие: сообщение об ошибке обязано
/// показывать, что именно проверялось.
pub fn source_candidates(exe_file: &str) -> Vec<PathBuf> {
    let name = gateway_binary_name(exe_file);
    let mut out = Vec::new();

    // Рядом с exe хоста — сюда бинарь попадает, если сборка хоста включила его
    // в `tauri.conf.json → bundle.resources`.
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        out.push(exe_dir.join(&name));
    }

    // Каталог сборки этого workspace. Адрес берётся из `CARGO_MANIFEST_DIR` —
    // он зашит при компиляции крейта, поэтому указывает именно на ту машину,
    // где плагин собирали. На машине пользователя такой папки нет, кандидат
    // просто не найдётся — это не тишина, а отсутствие файла.
    if let Some(workspace) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
        let target = workspace.join("target");
        out.push(target.join("release").join(&name));
        out.push(target.join("debug").join(&name));
    }

    // Глобальный target-dir cargo: 16.11.2026 на этой машине `build.target-dir`
    // в `~/.cargo/config.toml` уводит ВСЕ сборки в общий каталог, и workspace
    // `target/` остаётся пустым. Без этих кандидатов «Проверить обновления»
    // перечисляла пути, мимо которых бинарь собран (кейс Задачи 1, 19.11.2026).
    for dir in cargo_target_dirs() {
        out.push(dir.join("release").join(&name));
        out.push(dir.join("debug").join(&name));
    }

    out
}

/// Первый существующий кандидат или ошибка с перечислением проверенных путей.
pub fn find_source(exe_file: &str) -> Result<PathBuf, String> {
    let candidates = source_candidates(exe_file);
    for c in &candidates {
        if c.is_file() {
            return Ok(c.clone());
        }
    }
    Err(format!(
        "Не найден собранный бинарь {}. Проверены пути: {}. \
         Соберите его командой `cargo build -p cloud-routers-gateway` \
         или положите файл рядом с приложением.",
        gateway_binary_name(exe_file),
        candidates
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Вывести версию бинаря: запустить `--version` и забрать второе слово.
///
/// Формат печати задаёт сам шлюз (`main.rs`: `cloud-routers-gateway <версия>`),
/// поэтому версия читается из его вывода, а не выдумывается плагином.
pub fn probe_version(exe: &Path) -> Result<String, String> {
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--version");
    // CREATE_NO_WINDOW: иначе из GUI-приложения на секунду мигнёт чёрное окно
    // консоли (global_ai_docs/desktop_rust_tauri_rules.md §6.8).
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("Не удалось запустить {}: {}", exe.display(), e))?;
    if !out.status.success() {
        return Err(format!(
            "{} --version завершился с кодом {:?}",
            exe.display(),
            out.status.code()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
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
    version
        .rsplit_once('+')
        .map(|(_, hash)| hash)
        .unwrap_or(version)
}

/// Единственный признак обновления — РАЗЛИЧИЕ СОДЕРЖИМОГО (хэша исходников),
/// а не строки версии целиком. Одна формула для двух точек:
/// `commands::check_router_update` (бейдж) и `install` (перезапись при
/// force=false), чтобы они не расходились во мнении об «актуальности».
///
/// Дата хоста в версии меняется при каждом релизе приложения; сравнение
/// полной строки давало бы вечный бейдж при неизменном коде шлюза. mtime и
/// размер не признак (30.11.2026): содержимое уже отражено хэшем.
/// «Dest отсутствует» — отдельное условие вызывающего (у check это
/// плюс-критерий, у install файл уже существует).
pub fn binary_differs(source_version: &str, installed_version: Option<&str>) -> bool {
    match installed_version {
        None => true,
        Some(installed) => content_id(installed) != content_id(source_version),
    }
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
    let exe_file = router_id
        .gateway_exe_file()
        .ok_or_else(|| format!("{} не является нативным роутером", router_id))?;
    let dir = config::router_dir(app, router_id);
    let dest = dir.join(gateway_binary_name(exe_file));

    // Повтор без force: файл на месте И сам отвечает `--version` → перезаписи
    // не требуется. Проверка ответом процесса, а не существованием файла:
    // прерванная прошлая копия дала бы «установлено» и падение при старте.
    if !force && dest.exists() {
        match probe_version(&dest) {
            Ok(version) => {
                // Нужна ли перезапись: та же формула, что в check_router_update —
                // строгое сравнение версий. mtime/size больше не признак.
                let mut need_update = false;
                if let Ok(source) = find_source(exe_file) {
                    if let Ok(source_ver) = probe_version(&source) {
                        if binary_differs(&source_ver, Some(&version)) {
                            need_update = true;
                        }
                    }
                }

                if !need_update {
                    progress(
                        "installed",
                        0,
                        0,
                        &format!("{} v{} уже установлен", router_id, version),
                    );
                    log::info!(
                        "{} v{} уже установлен ({})",
                        router_id,
                        version,
                        dest.display()
                    );
                    let mut cfg = config::load_config(app, router_id);
                    if cfg.installed_version.as_deref() != Some(version.as_str()) {
                        cfg.installed_version = Some(version.clone());
                        config::save_config(app, router_id, &cfg)?;
                    }
                    return Ok(InstalledInfo::of(version, &dir));
                } else {
                    log::info!("{}: найден более свежий бинарь, обновляем...", router_id);
                }
            }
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
        probe_version(&dest).ok()
    } else {
        None
    };

    // Гейт хоста: его облачные вызовы ждут конца обновления. RAII снимает
    // ожидание на ЛЮБОМ выходе (ошибка `?`, паника), иначе хост навсегда
    // перестал бы отправлять запросы.
    let _update_gate = crate::update_gate::UpdatingGuard::new();
    let was_running = drain_and_stop(&dir, &data_dir, port, &progress)?;

    let installed = (|| -> Result<InstalledInfo, String> {
        progress(
            "binary",
            0,
            0,
            &format!("Ищем собранный бинарь {}...", exe_file),
        );
        let source = find_source(exe_file)?;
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

        let version = probe_version(&dest)?;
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

        let mut cfg = cfg_now;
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
    let exe_file = router_id
        .gateway_exe_file()
        .ok_or_else(|| format!("{} не является нативным роутером", router_id))?;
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
    let exe_file = router_id
        .gateway_exe_file()
        .ok_or_else(|| format!("{} не является нативным роутером", router_id))?;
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

        let mut cfg = cfg_now;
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
        let exe_file = RouterId::Gateway.gateway_exe_file().expect("exe_file");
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
        assert_eq!(
            cands.first().expect("кандидаты не пусты"),
            &host_exe_dir.join("cloud-routers-gateway.exe"),
            "первым идёт путь рядом с exe хоста — куда его кладёт сборка"
        );
    }

    #[test]
    fn source_candidates_include_workspace_target_dirs() {
        let cands = source_candidates("cloud-routers-gateway");
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace");
        assert!(cands.contains(
            &workspace
                .join("target")
                .join("release")
                .join("cloud-routers-gateway.exe")
        ));
        assert!(cands.contains(
            &workspace
                .join("target")
                .join("debug")
                .join("cloud-routers-gateway.exe")
        ));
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
        for tail in ["release", "debug"] {
            assert!(err.contains(tail), "ошибка не упоминает {}: {err}", tail);
        }
        assert!(err.contains("no-such-binary-xyz.exe"), "{err}");
    }

    #[test]
    fn probe_version_fails_loudly_for_non_executable_file() {
        // Файл, который не отвечает, обязан дать ошибку с его путём.
        let tmp = TempDir::new("notexec");
        let fake = tmp.path().join("cloud-routers-gateway.exe");
        fs::write(&fake, b"not a pe file").unwrap();
        let err = probe_version(&fake).expect_err("запуск обязан провалиться");
        assert!(!err.is_empty());
    }

    /// Формула сравнения: признак только различие СОДЕРЖИМОГО (хэша), дата
    /// хоста слева от `+` не участвует. Равный хэш = актуально при любых
    /// mtime/размерах и при любом бампе версии хоста (30.11.2026).
    #[test]
    fn binary_differs_compares_content_hash_only() {
        // Нет записи об установленной версии — обновление предлагаем.
        assert!(binary_differs("26.11.20+d3d13a12", None));
        // Legacy-версия без хэша отличается от любой версии с хэшем.
        assert!(binary_differs("26.11.20+d3d13a12", Some("0.1.9")));
        // Другой хэш — код шлюза изменился, обновление нужно.
        assert!(binary_differs(
            "26.11.21+aaaaaaaa",
            Some("26.11.20+bbbbbbbb")
        ));
        // Тот же хэш, другая дата хоста — код не менялся, шума нет.
        assert!(!binary_differs(
            "26.11.21+d3d13a12",
            Some("26.11.20+d3d13a12")
        ));
        // Полное совпадение — актуально.
        assert!(!binary_differs(
            "26.11.20+d3d13a12",
            Some("26.11.20+d3d13a12")
        ));
        // Legacy-сравнение без `+` остаётся строгим.
        assert!(!binary_differs("0.1.9", Some("0.1.9")));
        assert!(binary_differs("0.1.9", Some("0.1.8")));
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
        assert!(base_ok, "неожиданный префикс версии {:?} в {:?}", base, version);
        assert_eq!(hash.len(), 8, "hash8 в версии обязан быть длиной 8: {version:?}");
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
