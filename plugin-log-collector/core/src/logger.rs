//! Единый кастомный `log::Log` (core rules §2.5), общий для всех проектов.
//!
//! Каждая запись:
//! 1. дублируется в stderr;
//! 2. дописывается в exe-файл лога (`king_orch.log`, если настроен; прошлый
//!    файл уезжает в `<имя>.prev.log` — см. `crate::session`) и в dev-зеркало
//!    `test/last_logs.txt` (если есть каталог `test/`, truncate на старте);
//! 3. кладётся в кольцевой буфер flight-recorder (`<имя>.crash.log`);
//! 4. эмитится фронту как событие `logs:message` (вкладка «Логи»).
//!
//! Ранний pre-Tauri период пишется через `early_init` / `early_log` — краш-лог
//! живёт с первой миллисекунды, даже если приложение падает до запуска GUI.
//!
//! На `ERROR`/панике/необработанной ошибке фронта буфер сбрасывается в
//! постоянный `crash_dump.log` (см. `crate::flight`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once, OnceLock};

use log::{Level, LevelFilter, Log, Metadata, Record};
use std::sync::Arc;

/// Хост-колбэк live-строки лога (Tauri-плагин эмитит `logs:message`,
/// GPUI-хост кладёт строку в свою панель; пер-сессионный архив King Orch
/// дописывает строку в файл сессии). Подписчики живут списком — см.
/// `push_emit_hook` / `set_emit_hook`.
pub type EmitHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Live-подписчики строк лога. Исторически был single-slot (`set_emit_hook`),
/// стал списком (19.11.26): у строки несколько потребителей (UI-вкладка
/// плагина + пер-сессионный архив хоста), и порядок установки подписчиков
/// (хост-код в main vs plugin setup) не должен решать, кто выживет.
static EMIT_HOOKS: OnceLock<Mutex<Vec<EmitHook>>> = OnceLock::new();
static FILE_LOCK: Mutex<()> = Mutex::new(());
static LOG_FILE: OnceLock<std::path::PathBuf> = OnceLock::new();
static LAST_LOGS: OnceLock<std::path::PathBuf> = OnceLock::new();
static PANIC_HOOK_INSTALLED: Once = Once::new();
const MAX_LOG_MESSAGE_CHARS: usize = 2000;

fn bounded_message(msg: &str) -> String {
    if msg.chars().count() <= MAX_LOG_MESSAGE_CHARS {
        return msg.to_string();
    }
    let mut bounded: String = msg.chars().take(MAX_LOG_MESSAGE_CHARS - 1).collect();
    bounded.push('…');
    bounded
}

/// Контракт читаемого лога (11.11.26): одна строка сообщения = одна запись
/// `[ts] [LEVEL] …`. Мультистрочные сообщения (отчёт анализа) разрезаются:
/// каждое продолжение несёт полный префикс и в файле, и в live-событии, а
/// bound (MAX_LOG_MESSAGE_CHARS) считается ПО СТРОКЕ, а не по сообщению —
/// хвост длинного отчёта больше не теряется. Пустые строки не пишутся
/// (в истории панели их всё равно нет: read_tail их фильтрует), отступы
/// содержательных строк сохраняются.
fn bounded_lines(msg: &str) -> Vec<String> {
    msg.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| bounded_message(line))
        .collect()
}

/// Читаемый локальный таймстамп `YYYY-MM-DD HH:MM:SS`.
pub fn timestamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn lock<T>(guard: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    guard.lock().unwrap_or_else(|p| p.into_inner())
}

fn append_file(file: &Path, line: &str) {
    if let Some(parent) = file.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Открыть файл начисто (create + truncate). Каждый файл лога начинается с
/// чистого состояния на старте сессии (core rules §2.5.1). Родительские
/// каталоги создаём: явный путь хоста (quant-bot, install_standalone_at)
/// может лежать в ещё не существующих каталогах — файл обязан появиться
/// «по явному пути, с каталогами».
fn fresh_file(path: &Path) {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path);
}

/// Сборка записей из сообщения: одна строка сообщения = одна запись
/// `[ts] [LEVEL] …` (общая для write_regular / write_files / early_log).
/// Один timestamp на всё сообщение.
fn entries_for(level: &str, msg: &str) -> Vec<String> {
    let ts = timestamp();
    bounded_lines(msg)
        .into_iter()
        .map(|line| format!("[{}] [{}] {}", ts, level, line))
        .collect()
}

/// Запись готовых записей в файлы + flight под FILE_LOCK НА ВЕСЬ блок
/// сообщения: строки одного сообщения не перемешиваются с чужими записями
/// других потоков. stderr и событие `logs:message` — вне лока, на усмотрение
/// вызывающего.
fn write_entries_to_files(entries: &[String]) {
    let _guard = lock(&FILE_LOCK);
    let text: String = entries.iter().map(|entry| format!("{entry}\n")).collect();
    if let Some(path) = LAST_LOGS.get() {
        append_file(path, &text);
    }
    if let Some(path) = LOG_FILE.get() {
        append_file(path, &text);
    }
    for entry in entries {
        crate::flight::push(&format!("{entry}\n"));
    }
}

/// Запись только в файлы (без stderr и события) — для panic-hook, early-пути
/// и WARN о прошлой сессии (`session::report_previous_session`), чтобы не
/// рисковать вторичной паникой внутри уже паникующего потока.
pub(crate) fn write_files(level: &str, msg: &str) {
    let entries = entries_for(level, msg);
    if entries.is_empty() {
        return;
    }
    write_entries_to_files(&entries);
}

/// Полная запись: stderr + файлы + кольцевой буфер + событие `logs:message`.
/// Контракт читаемого лога (11.11.26): одна строка сообщения = одна запись;
/// мультистроку режем на записи с полным префиксом (см. `bounded_lines`).
pub fn write_regular(level: &str, msg: &str) {
    let entries = entries_for(level, msg);
    if entries.is_empty() {
        return;
    }
    for entry in &entries {
        eprintln!("{entry}");
    }
    write_entries_to_files(&entries);
    // Клон списка под коротким локом: подписчик вызывается вне лока,
    // поэтому медленный подписчик не блокирует запись и другие потоки.
    let hooks = EMIT_HOOKS
        .get()
        .map(|cell| lock(cell).clone())
        .unwrap_or_default();
    if !hooks.is_empty() {
        for entry in &entries {
            for hook in &hooks {
                hook(entry);
            }
        }
    }
}

pub fn log_file_path() -> Option<std::path::PathBuf> {
    LOG_FILE.get().cloned()
}

pub fn last_logs_path() -> Option<std::path::PathBuf> {
    LAST_LOGS.get().cloned()
}

/// Хвост лога текущей сессии (последние `max_lines` строк) — источник для
/// вкладки «Логи»: на момент подключения панели большая часть сессии уже
/// записана (pre-Tauri старт, setup), и live-события `logs:message` её не
/// содержат. Без этого вкладка выглядит пустой (core §2.5).
pub fn read_tail(max_lines: usize) -> String {
    let path = LAST_LOGS.get().or_else(|| LOG_FILE.get());
    let Some(path) = path else {
        return String::new();
    };
    let Ok(content) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// Exe-файл лога (`king_orch.log`, если настроен): настраиваем ОДИН раз.
/// Прошлая сессия переезжает в `<имя>.prev.log` и анализируется на обрыв
/// (WARN в новый лог при внешнем kill — см. `crate::session`); `test/last_logs.txt`
/// по-прежнему обнуляется на старте (dev-зеркало).
fn ensure_log_file(name: &str) {
    if LOG_FILE.get().is_none() {
        let path = crate::path::resolve_log_file(name);
        if LOG_FILE.set(path.clone()).is_ok() {
            let report = crate::session::prepare_log_session(&path);
            fresh_file(&path);
            crate::session::report_previous_session(&report);
        }
    }
}

/// Dev-зеркало `test/last_logs.txt`: настраиваем ОДИН раз (truncate в начале
/// сессии, дальше только append). Каталог `test/` обязан уже существовать.
fn ensure_last_logs() {
    if LAST_LOGS.get().is_some() {
        return;
    }
    if let Some(path) = crate::path::resolve_last_logs_file() {
        if LAST_LOGS.set(path.clone()).is_ok() {
            fresh_file(&path);
        }
    }
}

pub struct AppLogger;

static LOGGER: AppLogger = AppLogger;

/// Таргеты HTTP-стека, чьи DEBUG/TRACE не пишем в лог: их
/// «starting new connection: …» сыпался в файл на каждом флаше aptabase
/// (общий клиент убрал регулярные коннекты; одиночные — остаточная шуршня).
/// WARN/ERROR от этих же таргетов проходят — сетевые сбои терять нельзя.
const NOISY_HTTP_TARGET_PREFIXES: [&str; 4] = ["hyper", "hyper_util", "reqwest", "hyper_rustls"];

fn is_noisy_http_debug(metadata: &Metadata) -> bool {
    if !matches!(metadata.level(), Level::Debug | Level::Trace) {
        return false;
    }
    NOISY_HTTP_TARGET_PREFIXES
        .iter()
        .any(|prefix| metadata.target().starts_with(prefix))
}

/// Таргеты headless-Chrome-крейта: INFO/DEBUG-шум lifecycle (~13 строк на
/// каждый анализ: Launching/Started/Navigating/Dropping/Killing/transport…,
/// инцидент 11.11.26 — лог «в кашу»). Lifecycle браузера-пробы пишет сам хост
/// (dpi_gui analyzer.rs) одной компактной строкой на запуск и на остановку.
/// WARN/ERROR от крейта проходят — реальный сбой запуска терять нельзя.
const NOISY_BROWSER_TARGET_PREFIXES: [&str; 1] = ["headless_chrome"];

fn is_noisy_browser_info(metadata: &Metadata) -> bool {
    if !matches!(metadata.level(), Level::Info | Level::Debug | Level::Trace) {
        return false;
    }
    NOISY_BROWSER_TARGET_PREFIXES
        .iter()
        .any(|prefix| metadata.target().starts_with(prefix))
}

/// Таргеты GPU-стека под egui (wgpu/naga): DEBUG/TRACE — это дампы
/// naga-валидации шейдеров (таблицы типов WGSL, IR-листинги), сотни килобайт
/// при каждом запуске окна (инцидент 12.11.26 — vibebridge.log 133 КБ за
/// секунду). WARN/ERROR от этих же таргетов проходят — сбой рендера
/// терять нельзя.
const NOISY_GPU_TARGET_PREFIXES: [&str; 4] = ["wgpu", "naga", "egui_wgpu", "egui-wgpu"];

fn is_noisy_gpu_debug(metadata: &Metadata) -> bool {
    if !matches!(metadata.level(), Level::Debug | Level::Trace) {
        return false;
    }
    NOISY_GPU_TARGET_PREFIXES
        .iter()
        .any(|prefix| metadata.target().starts_with(prefix))
}

/// Таргеты крейта `ignore` (движок обхода ripgrep): DEBUG/TRACE — внутренняя
/// кухня gitignore («opened gitignore file», «glob … converted to regex»,
/// «built glob set», построчные «ignoring …»): на крупном проекте сотни
/// килобайт за один скан (инцидент 12.11.26 — vibebridge.log 128 КБ).
/// WARN/ERROR от крейта проходят — реальный сбой каскада игноров терять нельзя.
const NOISY_WALK_TARGET_PREFIXES: [&str; 2] = ["ignore", "globset"];

fn is_noisy_walk_debug(metadata: &Metadata) -> bool {
    if !matches!(metadata.level(), Level::Debug | Level::Trace) {
        return false;
    }
    NOISY_WALK_TARGET_PREFIXES
        .iter()
        .any(|prefix| metadata.target().starts_with(prefix))
}

/// Таргеты GPUI: DEBUG `Sending a11y tree update: N nodes` пишется каждый
/// кадр при активном accessibility-клиенте (инцидент 30.11.26 — файл лога
/// заполнился тысячами одинаковых строк, полезные записи утонули). INFO/
/// WARN/ERROR GPUI проходят: активация accessibility и реальные сбои окна
/// остаются в логе.
const NOISY_GPUI_DEBUG_TARGET_PREFIXES: [&str; 1] = ["gpui"];

fn is_noisy_gpui_debug(metadata: &Metadata) -> bool {
    if !matches!(metadata.level(), Level::Debug | Level::Trace) {
        return false;
    }
    NOISY_GPUI_DEBUG_TARGET_PREFIXES
        .iter()
        .any(|prefix| metadata.target().starts_with(prefix))
}

/// Итоговое решение «пишем ли запись». Единая точка для `log()` и `enabled()`.
fn writes(record: &Record) -> bool {
    !is_noisy_http_debug(record.metadata())
        && !is_noisy_browser_info(record.metadata())
        && !is_noisy_gpu_debug(record.metadata())
        && !is_noisy_walk_debug(record.metadata())
        && !is_noisy_gpui_debug(record.metadata())
}

/// ERROR-записи зеркала шлюза cloud-routers — это внешние события шлюза,
/// отзеркаленные в лог хоста (`plugin_cloud_routers::router::gateway_events`),
/// а не сбой самого приложения. Строка в логе остаётся, но crash-дамп под них
/// не пишем: 49 дампов/сутки от спама шлюза вытесняли чужие и свои дампы из
/// общего файла (диагноз 28.11.26, PRP «Тихие вылеты», шаг 2).
fn is_gateway_mirror(target: &str) -> bool {
    target.contains("gateway_events")
}

impl Log for AppLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        !is_noisy_http_debug(metadata)
            && !is_noisy_browser_info(metadata)
            && !is_noisy_gpu_debug(metadata)
            && !is_noisy_walk_debug(metadata)
            && !is_noisy_gpui_debug(metadata)
    }

    fn log(&self, record: &Record) {
        // Фильтр шума обязан стоять ЗДЕСЬ, а не только в `enabled()`:
        // `log!`-макрос крейта `log` вызывает только `Log::log`
        // (log-0.4 `__private_api::log_impl`), метод `enabled()` на этом пути
        // НЕ вызывается вовсе. Фильтр в одном `enabled()` не удержал ни одной
        // строки — тест проверял его прямым вызовом и дал ложную уверенность
        // (инцидент 25.10.2026: «starting new connection» часами сыпался в
        // файл при зелёном тесте).
        if !writes(record) {
            return;
        }
        let raw = record.args().to_string();
        write_regular(record.level().as_str(), &raw);
        if record.level() == Level::Error {
            let location = record
                .file()
                .map(|f| {
                    record
                        .line()
                        .map(|l| format!("{}:{}", f, l))
                        .unwrap_or_else(|| f.to_string())
                })
                .unwrap_or_else(|| "<нет файла:строка>".to_string());
            // Дамп контекста в постоянный `<имя>.crash.log` (переживает рестарт),
            // кроме внешних событий шлюза (см. `is_gateway_mirror`). Стек
            // извлекаем на месте — единственная здоровая точка захвата
            // (ошибки редки, ловим все), поэтому только когда дампим.
            if !is_gateway_mirror(record.target()) {
                let bt = capture_backtrace();
                crate::flight::dump_error(&format!("{} ({})", location, record.target()), &bt);
            }
            crate::error_reporting::report_handled(record.target(), &bounded_message(&raw));
        }
    }

    fn flush(&self) {}
}

/// Захват стектрейса ошибки. Возвращает пустую строку, если символизация
/// недоступна (например, RUST_BACKTRACE не дал адресов) — дамп всё равно пишется.
fn capture_backtrace() -> String {
    if std::env::var("RUST_BACKTRACE")
        .map(|v| v == "0")
        .unwrap_or(true)
    {
        return String::new();
    }
    let bt = std::backtrace::Backtrace::capture();
    if bt.status() != std::backtrace::BacktraceStatus::Captured {
        return String::new();
    }
    // Не раздуваем дамп: первые 12 фреймов достаточно, чтобы найти виновника.
    let text = format!("{bt}");
    let lines: Vec<&str> = text.lines().take(12).collect();
    lines.join("\n")
}

fn install_logger() {
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(LevelFilter::Debug);
    }
    // Heartbeat: sidecar `<stem>.heartbeat` раз в минуту — точное окно смерти
    // приложения при внешнем/job-убийстве, когда никакие маркеры не успевают
    // писаться (диагноз 28.11.26). В основной лог НЕ пишется: минутная
    // пульсация — состояние, а не событие (30.11.26).
    crate::session::start_heartbeat();
}

/// Ранняя (pre-Tauri) инициализация — вызывается в самом начале `main()` хоста,
/// чтобы краш-лог существовал до запуска Tauri:
/// ```ignore
/// plugin_log_collector::early_init("king_orch.log");
/// plugin_log_collector::early_log("INFO", "=== запуск ===");
/// ```
pub fn early_init(log_file_name: &str) {
    // Стектрейсы на ERROR-путях — с первой секунды (см. AppLogger::log).
    std::env::set_var("RUST_BACKTRACE", "1");
    ensure_log_file(log_file_name);
    ensure_last_logs();
    crate::flight::clear();
    install_panic_hook();
    write_files("INFO", &format!("=== старт процесса (pre-Tauri) ==="));
}

/// Ранняя запись строки в файлы (только files + stderr, без события — GUI ещё нет).
pub fn early_log(level: &str, msg: &str) {
    let entries = entries_for(level, msg);
    for entry in &entries {
        eprintln!("{entry}");
    }
    write_entries_to_files(&entries);
}

/// Установить ЕДИНСТВЕННОГО live-подписчика лога (совместимость): заменяет
/// весь список; `None` отключает доставку live-событий. Для добавления
/// потребителя без затирания соседей — `push_emit_hook`.
pub fn set_emit_hook(hook: Option<EmitHook>) {
    let cell = EMIT_HOOKS.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = lock(cell);
    *guard = hook.map(|h| vec![h]).unwrap_or_default();
}

/// Добавить live-подписчика строк лога (19.11.26): строка может быть нужна
/// нескольким потребителям одновременно (UI-вкладка + пер-сессионный архив),
/// single-slot затирал раннего подписчика (кейс King Orch: хост ставит
/// архивный хук в main(), plugin setup позже ставит UI-хук). Вызов хуков —
/// по порядку добавления. ЗАПРЕЩЕНО звать push/set_emit_hook изнутри хука.
pub fn push_emit_hook(hook: EmitHook) {
    let cell = EMIT_HOOKS.get_or_init(|| Mutex::new(Vec::new()));
    lock(cell).push(hook);
}

/// Установка логгера для хостов без Tauri (GPUI-фронтенд и др.): тот же
/// единый `log::Log`; live-события шлются только если хост ставит
/// `set_emit_hook`, файл лога, `last_logs` и panic-hook работают как
/// обычно. Повторные вызовы безвредны.
pub fn install_standalone(last_logs: bool, log_file_name: Option<&str>) {
    if last_logs {
        ensure_last_logs();
    }
    if let Some(name) = log_file_name {
        ensure_log_file(name);
    }
    install_panic_hook();
    install_logger();
}

/// Установка логгера с **явными** путями (26.11.26, кейс quant-bot).
///
/// Авто-резолв (`path::resolve_log_file` / `resolve_last_logs_file`) ищет
/// файл рядом с exe и поднимается вверх от него. Если exe лежит в общем
/// target-dir (`D:/Programs/cargo-target/release`), а dev-зеркало должно
/// жить в корне проекта — эти пути не находятся никогда. Хост передаёт их
/// сам; старый API продолжает работать как раньше.
///
/// Оба пути создаются заново; для лог-файла прошлый уезжает в `.prev.log` с
/// анализом обрыва — как в авто-резолве (`ensure_log_file`). Зеркало —
/// truncate. `None` — соответствующий приёмник не настраивается вовсе
/// (например, в релизе dev-зеркало не нужно).
pub fn install_standalone_at(log_file: Option<&Path>, last_logs: Option<&Path>) {
    apply_explicit_paths(&GlobalSlots, log_file, last_logs);
    install_panic_hook();
    install_logger();
}

/// Слоты приёмников лога (`LOG_FILE` — exe-файл, `LAST_LOGS` — dev-зеркало).
///
/// В проде это process-wide `OnceLock`-и (`GlobalSlots`): приёмник занимается
/// один раз за процесс. В тестах — локальные слоты (`LocalSlots`), чтобы
/// проверка явных путей не зависела от того, какой соседний тест первым занял
/// глобальные приёмники (флак `explicit_paths_are_used_verbatim_and_truncated`:
/// сосед `install_standalone_is_idempotent_and_sets_level` звал
/// `install_standalone(true, ..)` → `ensure_last_logs()` → занимал `LAST_LOGS`
/// реальным `<cwd>/test/last_logs.txt`, после чего явный вызов становился
/// no-op и зеркало оставалось нетронутым).
pub trait SinkSlots {
    /// Занять слот лог-файла; `false` — слот уже занят кем-то раньше.
    fn claim_log_file(&self, path: &Path) -> bool;
    /// Занять слот dev-зеркала; `false` — слот уже занят кем-то раньше.
    fn claim_last_logs(&self, path: &Path) -> bool;
}

/// Продакшен-слоты: process-wide `OnceLock`-и модуля.
struct GlobalSlots;

impl SinkSlots for GlobalSlots {
    fn claim_log_file(&self, path: &Path) -> bool {
        LOG_FILE.get().is_none() && LOG_FILE.set(path.to_path_buf()).is_ok()
    }

    fn claim_last_logs(&self, path: &Path) -> bool {
        LAST_LOGS.get().is_none() && LAST_LOGS.set(path.to_path_buf()).is_ok()
    }
}

/// Приёмники, реально занятые вызовом `apply_explicit_paths`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Sinks {
    pub log_file: Option<PathBuf>,
    pub last_logs: Option<PathBuf>,
}

/// Ядро `install_standalone_at`: занимает слоты приёмников по явным путям и
/// обнуляет соответствующие файлы. Порядок прежний: сначала зеркало
/// (truncate), затем лог-файл (прошлая сессия уезжает в `.prev.log` с
/// анализом обрыва — `session::prepare_log_session`). Уже занятый слот
/// (повторный вызов или авто-резолв успел раньше) не трогается: файл остаётся
/// как есть. Инъекция слотов делает поведение проверяемым без захвата
/// process-wide `OnceLock`-ов.
pub fn apply_explicit_paths(
    slots: &dyn SinkSlots,
    log_file: Option<&Path>,
    last_logs: Option<&Path>,
) -> Sinks {
    let mut sinks = Sinks::default();
    if let Some(path) = last_logs {
        if slots.claim_last_logs(path) {
            fresh_file(path);
            sinks.last_logs = Some(path.to_path_buf());
        }
    }
    if let Some(path) = log_file {
        if slots.claim_log_file(path) {
            let report = crate::session::prepare_log_session(path);
            fresh_file(path);
            crate::session::report_previous_session(&report);
            sinks.log_file = Some(path.to_path_buf());
        }
    }
    sinks
}

pub fn install_panic_hook() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let msg = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "неизвестная паника".to_string());
            let loc = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_default();
            let bt = std::backtrace::Backtrace::force_capture();
            write_files("PANIC", &format!("{} | {} | backtrace:\n{}", msg, loc, bt));
            crate::flight::dump_panic(&format!("{} | {}", msg, loc));
            crate::error_reporting::report_fatal("Backend Panic", &msg, &loc);
            default_hook(info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_format_is_local_yyyymmdd_hhmmss() {
        let ts = timestamp();
        assert!(
            ts.len() >= 19,
            "формат YYYY-MM-DD HH:MM:SS, получено: {}",
            ts
        );
        assert!(
            ts.chars().nth(4) == Some('-') && ts.chars().nth(7) == Some('-'),
            "дата YYYY-MM-DD"
        );
        assert!(
            ts.chars().nth(10) == Some(' '),
            "пробел между датой и временем"
        );
        assert!(
            ts.chars().nth(13) == Some(':') && ts.chars().nth(16) == Some(':'),
            "время HH:MM:SS"
        );
        let secs = chrono::Local::now();
        assert_eq!(
            format!("{}", secs.format("%Y-%m-%d %H:%M:%S")),
            ts,
            "совпадает с chrono-форматом локального времени"
        );
    }

    #[test]
    fn append_line_writes_timestamped_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("log.txt");
        append_file(&file, "some line\n");
        append_file(&file, "another line\n");
        let content = std::fs::read_to_string(&file).unwrap();
        assert_eq!(content, "some line\nanother line\n");
    }

    #[test]
    fn fresh_file_starts_session_with_empty_log() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("king_orch.log");
        // «прошлая сессия» уже что-то записала в файл
        append_file(&file, "old session line\n");
        append_file(&file, "another old line\n");
        assert!(std::fs::metadata(&file).unwrap().len() > 0);

        // новый запуск — файл обнуляется (create+truncate), дальше append
        fresh_file(&file);
        assert_eq!(
            std::fs::metadata(&file).unwrap().len(),
            0,
            "старт сессии обязан обнулить файл"
        );

        append_file(&file, "current session\n");
        let content = std::fs::read_to_string(&file).unwrap();
        assert_eq!(content, "current session\n");
    }

    #[test]
    fn emit_hooks_push_set_and_none_semantics() {
        // Тесты одного процесса делят static EMIT_HOOKS — семантику push/set/None
        // проверяем в одном тесте последовательно.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));

        push_emit_hook({
            let hits = Arc::clone(&hits);
            Arc::new(move |_e: &str| {
                hits.fetch_add(1, Ordering::SeqCst);
            })
        });
        push_emit_hook({
            let hits = Arc::clone(&hits);
            Arc::new(move |_e: &str| {
                hits.fetch_add(1, Ordering::SeqCst);
            })
        });
        write_regular("INFO", "первая");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "оба push-подписчика получили строку"
        );

        set_emit_hook(Some({
            let hits = Arc::clone(&hits);
            Arc::new(move |_e: &str| {
                hits.fetch_add(10, Ordering::SeqCst);
            })
        }));
        write_regular("INFO", "вторая");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            12,
            "set заменяет весь список одним подписчиком"
        );

        set_emit_hook(None);
        write_regular("INFO", "третья");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            12,
            "None отключает доставку live-событий"
        );
    }

    #[test]
    fn bounded_lines_splits_multiline_and_drops_empty() {
        let lines = bounded_lines("первая\n\nвторая\r\n\n\nтретья");
        assert_eq!(lines, vec!["первая", "вторая", "третья"]);
    }

    #[test]
    fn bounded_lines_limits_each_long_line() {
        let long = "x".repeat(MAX_LOG_MESSAGE_CHARS + 100);
        let lines = bounded_lines(&format!("шапка\n{long}\nхвост"));
        assert_eq!(
            lines.len(),
            3,
            "хвост отчёта не теряется: bound по строке, не по сообщению"
        );
        assert_eq!(lines[0], "шапка");
        assert_eq!(lines[1].chars().count(), MAX_LOG_MESSAGE_CHARS);
        assert!(lines[1].ends_with('…'));
        assert_eq!(lines[2], "хвост");
    }

    #[test]
    fn entries_for_prefixes_every_line_of_multiline_message() {
        let entries = entries_for("INFO", "=== АНАЛИЗ ===\n\n  причина — вторая строка");
        assert_eq!(entries.len(), 2, "пустые строки не пишутся");
        assert!(entries[0].starts_with('['), "префикс [ts] на каждой записи");
        assert!(entries[0].ends_with(" [INFO] === АНАЛИЗ ==="));
        assert!(
            entries[1].ends_with(" [INFO]   причина — вторая строка"),
            "отступ содержательной строки отчёта сохранён"
        );
    }

    #[test]
    fn noisy_http_debug_is_filtered_but_errors_pass() {
        // Функция с единым lifetime: Metadata<'_> держит ссылку target,
        // замыкание здесь собьёт два независимых lifetime (E0521).
        fn make(level: Level, target: &str) -> Metadata<'_> {
            Metadata::builder().level(level).target(target).build()
        }
        let logger = AppLogger;
        // Коннект-шум HTTP-стека на DEBUG/TRACE — заглушен.
        assert!(!logger.enabled(&make(Level::Debug, "hyper_util::client::legacy::pool")));
        assert!(!logger.enabled(&make(Level::Debug, "hyper::client::connect::http")));
        assert!(!logger.enabled(&make(Level::Trace, "reqwest::connect")));
        // Сетевые сбои на WARN/ERROR — проходят (диагностику не теряем).
        assert!(logger.enabled(&make(Level::Error, "hyper_util::client::legacy::pool")));
        assert!(logger.enabled(&make(Level::Warn, "hyper")));
        // Собственные таргеты приложения не фильтруются вовсе.
        assert!(logger.enabled(&make(Level::Debug, "app_core::media")));
        assert!(logger.enabled(&make(Level::Trace, "plugin_media_gen_engine")));
        // Префикс должен совпасть С НАЧАЛА: «superhyper» — не шум.
        assert!(logger.enabled(&make(Level::Debug, "superhyper")));
    }

    #[test]
    fn noisy_browser_info_is_filtered_but_warn_passes() {
        fn make(level: Level, target: &str) -> Metadata<'_> {
            Metadata::builder().level(level).target(target).build()
        }
        let logger = AppLogger;
        // Lifecycle-шум headless_chrome на INFO/DEBUG/TRACE — заглушен.
        assert!(!logger.enabled(&make(Level::Info, "headless_chrome::browser")));
        assert!(!logger.enabled(&make(Level::Info, "headless_chrome::browser::tab::manager")));
        assert!(!logger.enabled(&make(Level::Debug, "headless_chrome")));
        assert!(!logger.enabled(&make(Level::Trace, "headless_chrome::transport")));
        // Реальные сбои запуска на WARN/ERROR — проходят (диагностику не теряем).
        assert!(logger.enabled(&make(Level::Warn, "headless_chrome::browser")));
        assert!(logger.enabled(&make(Level::Error, "headless_chrome")));
        // Префикс должен совпасть С НАЧАЛА: «xheadless_chrome» — не шум.
        assert!(logger.enabled(&make(Level::Info, "xheadless_chrome")));
    }

    #[test]
    fn noisy_walk_debug_is_filtered_but_warn_passes() {
        fn make(level: Level, target: &str) -> Metadata<'_> {
            Metadata::builder().level(level).target(target).build()
        }
        let logger = AppLogger;
        // Внутренняя кухня gitignore на DEBUG/TRACE — заглушена.
        assert!(!logger.enabled(&make(Level::Debug, "ignore::gitignore")));
        assert!(!logger.enabled(&make(Level::Trace, "ignore::walk")));
        // Реальный сбой каскада игноров на WARN/ERROR — проходит.
        assert!(logger.enabled(&make(Level::Warn, "ignore::walk")));
        assert!(logger.enabled(&make(Level::Error, "ignore")));
        // Префикс должен совпасть С НАЧАЛА: «signature» — не шум.
        assert!(logger.enabled(&make(Level::Debug, "signature")));
    }

    #[test]
    fn noisy_gpui_debug_is_filtered_but_info_passes() {
        fn make(level: Level, target: &str) -> Metadata<'_> {
            Metadata::builder().level(level).target(target).build()
        }
        let logger = AppLogger;
        // a11y-шум GPUI на DEBUG/TRACE — заглушён (инцидент 30.11.26).
        assert!(!logger.enabled(&make(Level::Debug, "gpui::window")));
        assert!(!logger.enabled(&make(Level::Trace, "gpui_windows::platform")));
        // INFO о доступности и реальные сбои на WARN/ERROR — проходят.
        assert!(logger.enabled(&make(Level::Info, "gpui::window")));
        assert!(logger.enabled(&make(Level::Warn, "gpui::window")));
        assert!(logger.enabled(&make(Level::Error, "gpui_windows::platform")));
        // Префикс должен совпасть С НАЧАЛА: «quant_gpui» — не шум.
        assert!(logger.enabled(&make(Level::Debug, "quant_gpui::app")));
    }

    #[test]
    fn install_standalone_is_idempotent_and_sets_level() {
        // Двойной вызов не паникует: повторный set_logger возвращает Err (no-op).
        // После установки единый маршрут log:: активен (уровень Debug).
        // last_logs=false: авто-резолв зеркала занял бы process-wide LAST_LOGS
        // реальным `<cwd>/test/last_logs.txt` и обнулил файл в репозитории, а
        // соседний тест явных путей получил бы no-op вместо своего зеркала.
        install_standalone(false, None);
        install_standalone(false, None);
        assert_eq!(log::max_level(), LevelFilter::Debug);
    }

    #[test]
    fn gateway_mirror_target_is_detected_by_substring() {
        // Таргет log::error! в зеркале шлюза — module path, содержит
        // `gateway_events`; именно его фильтруем из crash-дампов.
        assert!(is_gateway_mirror(
            "plugin_cloud_routers::router::gateway_events"
        ));
        assert!(is_gateway_mirror("gateway_events"));
        // Свои таргеты приложения и чужие модули — не зеркало.
        assert!(!is_gateway_mirror("app_core::domain"));
        assert!(!is_gateway_mirror("plugin_cloud_routers::router::other"));
        assert!(!is_gateway_mirror(""));
    }

    /// Локальные слоты для герметичного теста явных путей: не трогают
    /// process-wide `LOG_FILE`/`LAST_LOGS` и не зависят от порядка тестов.
    #[derive(Default)]
    struct LocalSlots {
        log_file: std::cell::RefCell<Option<PathBuf>>,
        last_logs: std::cell::RefCell<Option<PathBuf>>,
    }

    impl SinkSlots for LocalSlots {
        fn claim_log_file(&self, path: &Path) -> bool {
            let mut slot = self.log_file.borrow_mut();
            if slot.is_some() {
                return false;
            }
            *slot = Some(path.to_path_buf());
            true
        }

        fn claim_last_logs(&self, path: &Path) -> bool {
            let mut slot = self.last_logs.borrow_mut();
            if slot.is_some() {
                return false;
            }
            *slot = Some(path.to_path_buf());
            true
        }
    }

    #[test]
    fn explicit_paths_are_used_verbatim_and_truncated() {
        // Явные пути (кейс quant-bot): файлы создаются ровно там, где сказал
        // хост, и старт сессии обнуляет их — даже если exe в общем target-dir.
        // Тест герметичен: свой temp-dir, свои слоты (не process-wide
        // LAST_LOGS/LOG_FILE), никаких дескрипторов дольше вызова — fresh_file
        // закрывает файл сразу, поэтому чтение видит уже сброшенное на диск
        // содержимое.
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("nested").join("app.log");
        let mirror = tmp.path().join("test").join("last_logs.txt");
        std::fs::create_dir_all(mirror.parent().unwrap()).unwrap();
        std::fs::write(&mirror, "прошлая сессия\n").unwrap();

        let slots = LocalSlots::default();
        let sinks = apply_explicit_paths(&slots, Some(&log), Some(&mirror));

        assert_eq!(
            sinks.log_file.as_deref(),
            Some(log.as_path()),
            "лог-файл занят ровно по явному пути"
        );
        assert_eq!(
            sinks.last_logs.as_deref(),
            Some(mirror.as_path()),
            "зеркало занято ровно по явному пути"
        );
        assert!(
            log.exists(),
            "файл лога создан по явному пути (с каталогами)"
        );
        assert_eq!(
            std::fs::read_to_string(&mirror).unwrap(),
            "",
            "зеркало обнулено на старте"
        );

        // Повторный вызов: слоты уже заняты — файлы не трогаются.
        std::fs::write(&mirror, "сессия идёт\n").unwrap();
        let again = apply_explicit_paths(&slots, Some(&log), Some(&mirror));
        assert_eq!(again, Sinks::default(), "повторный вызов — no-op");
        assert_eq!(
            std::fs::read_to_string(&mirror).unwrap(),
            "сессия идёт\n",
            "занятое зеркало повторно не обнуляется"
        );
    }
}
