//! Tauri-команды плагина cloud-routers. Тонкий слой: вся логика — в `crate::router`.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::{AppHandle, Emitter};

pub use crate::router::config::FailedUpdate;
use crate::router::{
    client::{self, ChatMessage, ChatRequest},
    combos,
    config::{self, dist_dir, node_exe, router_dir, server_script},
    gateway_process, installer, process,
};
pub use crate::spec::{RouterId, RouterKind, RouterSpec, ROUTERS};

/// Состояние шлюза для UI (индикатор + кнопки).
#[derive(Serialize, Clone)]
pub struct RouterStatus {
    /// Роутер установлен (для node-роутера: node.exe + бандл; для шлюза: бинарь).
    pub installed: bool,
    /// Порт отвечает (сервер жив).
    pub running: bool,
    /// Версия роутера.
    pub version: Option<String>,
    /// Версия портативного Node.js. Для шлюза — `None`: у него нет Node.
    pub node_version: Option<String>,
    pub port: u16,
    pub base_url: String,
    /// Папка установки.
    pub path: String,
    /// Каталог данных (DATA_DIR).
    pub data_dir: String,
    /// Наличие файла базы данных (только для node-роутеров).
    pub db_present: bool,
    /// Наличие портативного Node.js (только для node-роутеров).
    pub node_present: bool,
    /// Наличие серверного скрипта / бинаря шлюза.
    pub server_present: bool,
    /// Человеко-читаемое сообщение для UI.
    pub message: String,
    /// Вид роутера: `node-bundle` | `native-gateway`.
    ///
    /// UI обязан знать вид роутера, а не угадывать его по наличию полей:
    /// «Node —» и «нет ключей» выглядят одинаково, а кнопки у них разные.
    pub kind: &'static str,
    /// Нужна ли кнопка установки (у нашего шлюза — да: бинарь качается из сети).
    pub can_install: bool,
    /// Есть ли смысл в проверке обновления (только у npm-роутеров).
    pub can_check_update: bool,
    /// Есть ли смысл показывать строку Node и БД.
    pub has_npm_runtime: bool,
    /// Последняя неудачная попытка обновления. `None` — обновление не
    /// проваливалось. Панель показывает её отдельной плашкой: иначе после
    /// сбоя состояние неотличимо от «обновлений не было».
    pub failed_update: Option<FailedUpdate>,
    /// Автозапуск при старте хоста (чекбокс в панели). Читается из того же
    /// конфига, что и остальные настройки: у UI один контракт состояния —
    /// этот статус, отдельного геттера нет (§0.7).
    pub start_on_launch: bool,
    /// Автообновление нативного шлюза при старте хоста (чекбокс в панели).
    /// Источник правды — конфиг плагина, как у `start_on_launch`.
    pub auto_update: bool,
}

fn kind_str(router_id: RouterId) -> &'static str {
    match router_id.kind() {
        RouterKind::NodeBundle { .. } => "node-bundle",
        RouterKind::NativeGateway { .. } => "native-gateway",
    }
}

/// Текущий статус роутера (сборка по виду роутера и платформе).
///
/// `pub(crate)` — нужен автозапуску при старте (`lib.rs`): он проверяет
/// `running`, чтобы не поднимать второй экземпляр на занятом порту.
pub(crate) fn build_status(app: &AppHandle, router_id: RouterId) -> RouterStatus {
    #[cfg(mobile)]
    {
        build_status_mobile(app, router_id)
    }
    #[cfg(not(mobile))]
    {
        build_status_desktop(app, router_id)
    }
}

/// Статус на мобильных ОС.
///
/// Отличия от desktop продиктованы тем, чего на телефоне нет: внешнего
/// бинаря, `server.json` и Node.js. Собственный шлюз встроен в приложение,
/// поэтому «установлен» для него — всегда `true`, а «запущен» — по реестру
/// in-process серверов.
#[cfg(mobile)]
fn build_status_mobile(app: &AppHandle, router_id: RouterId) -> RouterStatus {
    let cfg = config::load_config(app, router_id);
    let dir = router_dir(app, router_id);
    let data_dir = config::router_data_dir(app, router_id);

    // Node-роутер на телефоне отсутствует по решению владельца: отдельный
    // процесс Node.js там не нужен и не устанавливается.
    if !router_id.is_native_gateway() {
        return RouterStatus {
            installed: false,
            running: false,
            version: None,
            node_version: None,
            port: router_id.default_port(),
            base_url: cfg.base_url(router_id),
            path: dir.to_string_lossy().to_string(),
            data_dir: data_dir.to_string_lossy().to_string(),
            db_present: false,
            node_present: false,
            server_present: false,
            message: crate::mobile::unavailable_router_message(router_id),
            kind: kind_str(router_id),
            can_install: false,
            can_check_update: false,
            has_npm_runtime: false,
            failed_update: None,
            start_on_launch: cfg.start_on_launch,
            auto_update: cfg.auto_update,
        };
    }

    let live = crate::mobile::in_process::endpoint();
    let running = live.is_some();
    let (port, base_url) = match &live {
        Some((url, port)) => (*port, url.clone()),
        None => (0, String::new()),
    };
    let message = match &live {
        Some((url, port)) => format!("Активен на порту {} ({})", port, url),
        None => "Встроенный шлюз готов к запуску".to_string(),
    };
    RouterStatus {
        // Бинарь встроен в приложение: устанавливать нечего.
        installed: true,
        running,
        version: Some(cloud_routers_core::VERSION.to_string()),
        node_version: None,
        port,
        base_url,
        path: dir.to_string_lossy().to_string(),
        data_dir: data_dir.to_string_lossy().to_string(),
        db_present: false,
        node_present: false,
        server_present: true,
        message,
        kind: kind_str(router_id),
        can_install: false,
        can_check_update: false,
        has_npm_runtime: false,
        failed_update: None,
        start_on_launch: cfg.start_on_launch,
        auto_update: cfg.auto_update,
    }
}

#[cfg(not(mobile))]
fn build_status_desktop(app: &AppHandle, router_id: RouterId) -> RouterStatus {
    // `mut` — gateway-ветка может кэшировать probe-версию бинаря в конфиге.
    let mut cfg = config::load_config(&app, router_id);
    let dir = router_dir(app, router_id);
    let data_dir = config::router_data_dir(app, router_id);
    let port = cfg.port_or_default(router_id);
    // Проверка состояния — по виду роутера. У node-роутера «наш процесс»
    // определяется по `node.exe`, у шлюза — по его собственному бинарю
    // (`gateway_process::gateway_state`). Раньше здесь звалась node-версия для
    // всех: сверка шла с `node_exe()`, и шлюз, запущенный другим проектом,
    // отдавался панели как «порт занят посторонним процессом», а его бинарь —
    // как файл чужой установки.
    let gw = match router_id.kind() {
        RouterKind::NativeGateway { .. } => gateway_process::gateway_state(port, &dir, &data_dir),
        RouterKind::NodeBundle { .. } => process::gateway_state(router_id, port, &dir, &data_dir),
    };

    // Критерий «установлен» и текст статуса зависят от вида роутера: у node-роутера
    // это наличие node.exe + бандла + зависимостей, у шлюза — наличие бинаря.
    // Раньше критерий был один и общий, из-за чего шлюз навсегда оставался бы
    // «не установлен».
    let (installed, running, version, node_present, server_present, message) = match router_id
        .kind()
    {
        RouterKind::NativeGateway { .. } => {
            let exe_present = gateway_process::gateway_exe(&dir).exists();
            let running = exe_present && gw == process::GatewayState::OursRunning;
            let rec = gateway_process::read_record(&data_dir);
            // Версия для показа: живая (server_record) приоритетнее запомненной
            // при установке — при остановке `clear_server_record` затирает рекорд,
            // и панель без fallback показывала бы пустоту (баг 23.10.2026).
            let mut version = gateway_process::display_version(
                rec.as_ref().and_then(|r| r.version.clone()),
                cfg.installed_version.clone(),
            );
            if version.is_none() && exe_present && !running {
                // Конфиги до 23.10.2026 могли не иметь `installed_version`:
                // один раз спрашиваем сам бинарь и кэшируем ответ в конфиге —
                // build_status опрашивается панелью постоянно, повторять спавн
                // `--version` на каждом запросе нельзя.
                if let Ok(v) = crate::router::gateway_installer::probe_info_cached(
                    &gateway_process::gateway_exe(&dir),
                ) {
                    cfg.installed_version = Some(v.version.clone());
                    config::save_config(app, router_id, &cfg).ok();
                    version = Some(v.version);
                }
            }
            let message = if !exe_present {
                format!("{} не установлен. Нажмите «Установить».", router_id)
            } else if running {
                format!(
                    "Активен на порту {}{}",
                    port,
                    version
                        .as_deref()
                        .map(|v| format!(" (v{})", v))
                        .unwrap_or_default()
                )
            } else if let process::GatewayState::ForeignOccupant(pid) = gw {
                if pid == 0 {
                    format!(
                        "Порт {} открыт, но шлюз не отвечает. Смените порт в настройках шлюза.",
                        port
                    )
                } else {
                    format!(
                        "Порт {} занят посторонним процессом (pid {}). Остановите его или смените порт.",
                        port, pid
                    )
                }
            } else {
                format!(
                    "Установлен, не запущен{}",
                    version
                        .as_deref()
                        .map(|v| format!(" (v{v})"))
                        .unwrap_or_default()
                )
            };
            (exe_present, running, version, false, exe_present, message)
        }
        RouterKind::NodeBundle { .. } => {
            let node_present = node_exe(&dir).exists();
            let server_present = server_script(&dist_dir(&dir), router_id).exists();
            // node.exe + server.js НЕ означают «установлено»: у OmniRoute
            // зависимости ставятся отдельным `npm install`, и прерванная
            // установка оставляет server.js без `next`. Без этой проверки UI
            // врал бы «установлено», а get_combos поднимал бы заведомо падающий
            // сервер.
            let deps_ok = installer::deps_present(&dir, router_id);
            let installed = node_present && server_present && deps_ok;
            let running = installed && gw == process::GatewayState::OursRunning;

            let message = if !installed {
                if node_present && server_present && !deps_ok {
                    // Не «не установлен», а «установка неполная» — разные действия
                    // пользователя, значит и сообщение должно быть разным (§2.2 «no lies»).
                    format!(
                        "{}: установка неполная — зависимости не установлены. Нажмите «Установить» заново.",
                        router_id
                    )
                } else {
                    format!("{} не установлен. Нажмите «Установить».", router_id)
                }
            } else if running {
                format!(
                    "Активен на порту {}{}",
                    port,
                    cfg.installed_version
                        .as_deref()
                        .map(|v| format!(" (v{})", v))
                        .unwrap_or_default()
                )
            } else if let process::GatewayState::ForeignOccupant(pid) = gw {
                if pid != 0 {
                    if process::process_exe_matches(pid, &node_exe(&dir)) {
                        format!(
                            "Порт {} держит {}, запущенный не из этого каталога данных (тот же node.exe). Нажмите «Остановить», чтобы поднять свой.",
                            port, router_id
                        )
                    } else {
                        format!(
                            "Порт {} занят чужим процессом (pid {}). Остановите внешний роутер или смените порт.",
                            port, pid
                        )
                    }
                } else {
                    format!(
                        "Порт {} открыт, но {} не отвечает. Возможно, порт занят другим сервисом — смените порт в настройках.",
                        port, router_id
                    )
                }
            } else {
                "Установлен, не запущен".to_string()
            };
            (
                installed,
                running,
                cfg.installed_version.clone(),
                node_present,
                server_present,
                message,
            )
        }
    };

    RouterStatus {
        installed,
        running,
        version,
        node_version: cfg.node_version.clone(),
        port,
        base_url: cfg.base_url(router_id),
        path: dir.to_string_lossy().to_string(),
        data_dir: data_dir.to_string_lossy().to_string(),
        db_present: !router_id.is_native_gateway()
            && (data_dir.join("db").join("data.sqlite").exists()
                || data_dir.join("storage.sqlite").exists()
                || data_dir.join("omniroute.db").exists()),
        node_present,
        server_present,
        message,
        kind: kind_str(router_id),
        can_install: true,
        can_check_update: true,
        has_npm_runtime: router_id.is_node_bundle(),
        failed_update: cfg.failed_update.clone(),
        start_on_launch: cfg.start_on_launch,
        auto_update: cfg.auto_update,
    }
}

/// Статус шлюза (для индикатора в UI). Не запускает сервер.
#[tauri::command]
pub async fn get_status(app: AppHandle, router: String) -> Result<RouterStatus, String> {
    let router_id = router.parse::<RouterId>()?;
    tauri::async_runtime::spawn_blocking(move || build_status(&app, router_id))
        .await
        .map_err(|e| format!("status task join error: {}", e))
}

/// Установить / обновить роутера. Прогресс шлётся событием `cloud-routers-progress`
/// (`{router, stage, done, total, text}`).
#[tauri::command]
pub async fn install_or_update(
    app: AppHandle,
    router: String,
    force: Option<bool>,
) -> Result<RouterStatus, String> {
    let router_id = router.parse::<RouterId>()?;
    #[cfg(mobile)]
    {
        // Устанавливать нечего: шлюз встроен в приложение, Node.js-роутера нет.
        // Отказ, а не тихий «успех»: иначе UI показал бы ложное «установлено».
        let _ = force;
        if router_id.is_native_gateway() {
            return Err("Встроенный шлюз не требует установки: он уже в приложении.".to_string());
        }
        return Err(crate::mobile::unavailable_router_message(router_id));
    }
    #[cfg(not(mobile))]
    {
        let app_evt = app.clone();
        let force = force.unwrap_or(false);
        let app_work = app.clone();
        let router_id_for_closure = router_id;
        let info = tauri::async_runtime::spawn_blocking(move || {
            // Держим блокировку установки весь прогон: сервер не должен
            // стартовать поверх полураспакованного dist.
            let _guard = installer::install_guard(router_id);
            let progress: installer::ProgressFn = progress_emitter(app_evt, router_id_for_closure);
            installer::install_or_update(&app_work, router_id, force, progress)
        })
        .await
        .map_err(|e| format!("install task join error: {}", e))??;

        log::info!("{} установлен: {}", router_id, info.version);
        Ok(build_status(&app, router_id))
    }
}

/// Прогресс установки/переустановки → событие `cloud-routers-progress`.
fn progress_emitter(app_evt: AppHandle, router_id: RouterId) -> installer::ProgressFn {
    Box::new(move |stage: &str, done: u64, total: u64, text: &str| {
        let _ = app_evt.emit(
            "cloud-routers-progress",
            json!({ "router": router_id.as_str(), "stage": stage, "done": done, "total": total, "text": text }),
        );
    })
}

/// Переустановить роутер «с нуля»: остановить сервер, снести папку установки и
/// каталог данных (настройки дашборда, включая пароль; комбо), поставить
/// последнюю версию заново. Возвращает статус после установки.
///
/// ВАЖНО: операция уничтожает данные роутера — фронт обязан предупредить
/// пользователя до вызова (панель делает это двойным подтверждением).
#[tauri::command]
pub async fn reinstall(app: AppHandle, router: String) -> Result<RouterStatus, String> {
    let router_id = router.parse::<RouterId>()?;
    #[cfg(mobile)]
    {
        // Переустановка стирает каталог данных роутера и ставит бинарь заново.
        // На телефоне ни того, ни другого нет; стирание конфига встроенного
        // шлюза — отдельное осознанное действие, а не побочный эффект кнопки,
        // которой в мобильном UI не будет.
        if router_id.is_native_gateway() {
            return Err(
                "Встроенный шлюз не переустанавливается: удалите его данные через настройки приложения."
                    .to_string(),
            );
        }
        return Err(crate::mobile::unavailable_router_message(router_id));
    }
    #[cfg(not(mobile))]
    {
        let app_evt = app.clone();
        let app_work = app.clone();
        let router_id_for_closure = router_id;
        tauri::async_runtime::spawn_blocking(move || {
            // Единая блокировка: параллельная установка, запуск сервера или второй
            // проход переустановки не должны сойтись на полуснесённых папках.
            let _guard = installer::install_guard(router_id);
            let progress = progress_emitter(app_evt, router_id_for_closure);
            crate::router::reinstall::reinstall(&app_work, router_id, progress)
        })
        .await
        .map_err(|e| format!("reinstall task join error: {}", e))??;

        Ok(build_status(&app, router_id))
    }
}

/// Ленивый автозапуск по требованию: если сервер не запущен и установлен —
/// поднять; если уже жив — no-op. Ошибка, если не установлен.
#[tauri::command]
pub async fn ensure_started(app: AppHandle, router: String) -> Result<RouterStatus, String> {
    let router_id = router.parse::<RouterId>()?;
    #[cfg(mobile)]
    {
        // Node-роутера на телефоне нет: честный отказ, а не «не установлен».
        if !router_id.is_native_gateway() {
            return Err(crate::mobile::unavailable_router_message(router_id));
        }
        let data_dir = config::router_data_dir(&app, router_id);
        let app_work = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            crate::mobile::in_process::ensure_started(&data_dir)
        })
        .await
        .map_err(|e| format!("start task join error: {}", e))??;
        return Ok(build_status(&app, router_id));
    }
    #[cfg(not(mobile))]
    {
        let status = build_status(&app, router_id);
        if !status.installed {
            return Err(format!(
                "{} не установлен. Откройте Настройки и нажмите «Установить».",
                router_id
            ));
        }
        if status.running {
            return Ok(status);
        }
        let app_work = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            // Ждём завершения установки, если она идёт: иначе сервер поднимется
            // на неполном dist и упадёт с MODULE_NOT_FOUND.
            let _guard = installer::install_guard(router_id);
            let cfg = config::load_config(&app_work, router_id);
            start_server_for(&app_work, router_id, &cfg)
        })
        .await
        .map_err(|e| format!("start task join error: {}", e))??;

        Ok(build_status(&app, router_id))
    }
}

/// Запуск сервера роутера с учётом его вида.
fn start_server_for(
    app: &AppHandle,
    router_id: RouterId,
    cfg: &config::RouterConfig,
) -> Result<u32, String> {
    match router_id.kind() {
        RouterKind::NodeBundle { .. } => process::start_server(app, router_id, cfg),
        RouterKind::NativeGateway { .. } => gateway_process::start_server(app, router_id, cfg),
    }
}

/// Синхронный старт роутера из потока, НЕ принадлежащего Tauri-runtime.
///
/// Единая точка для автозапуска при старте хоста (`lib.rs::spawn_startup_tasks`):
/// команда `ensure_started` асинхронная и требует runtime, а `setup()` живёт в
/// другом контексте — здесь повторён её отказ/старт без async-обвязки, чтобы не
/// строить второй механизм запуска (§0.7). Возвращает `Ok`, если шлюз работает
/// (в том числе если он уже работал).
pub(crate) fn start_for_host(app: &AppHandle, router_id: RouterId) -> Result<(), String> {
    #[cfg(mobile)]
    {
        if !router_id.is_native_gateway() {
            return Err(crate::mobile::unavailable_router_message(router_id));
        }
        let data_dir = config::router_data_dir(app, router_id);
        crate::mobile::in_process::ensure_started(&data_dir)?;
        Ok(())
    }
    #[cfg(not(mobile))]
    {
        let status = build_status(app, router_id);
        if !status.installed {
            // Не установлен — это не ошибка автозапуска, а его невозможность:
            // честный отказ с действием, которое может сделать пользователь.
            return Err(format!(
                "{} не установлен. Откройте Настройки и нажмите «Установить».",
                router_id
            ));
        }
        if status.running {
            return Ok(());
        }
        let _guard = installer::install_guard(router_id);
        let cfg = config::load_config(app, router_id);
        start_server_for(app, router_id, &cfg)?;
        Ok(())
    }
}

/// Остановить сервер роутера.
///
/// Ошибка остановки прокидывается наружу (а не глотается в всегда-`Ok`): иначе
/// кнопка «Остановить» молчит при живом процессе, а фронт показывает тост только
/// в `catch`, который никогда не срабатывает. Статус после неудачи перечитывается
/// и показывает «активен», а не ложный «остановлен».
#[tauri::command]
pub fn stop(app: AppHandle, router: String) -> Result<RouterStatus, String> {
    let router_id = router.parse::<RouterId>()?;
    #[cfg(mobile)]
    {
        if !router_id.is_native_gateway() {
            return Err(crate::mobile::unavailable_router_message(router_id));
        }
        // Остановка идемпотентна: кнопка обязана работать и когда сервер уже
        // погашен (иначе UI залипает в «активен»).
        crate::mobile::in_process::stop();
        return Ok(build_status(&app, router_id));
    }
    #[cfg(not(mobile))]
    {
        let cfg = config::load_config(&app, router_id);
        let port = cfg.port_or_default(router_id);
        log::info!("🛑 {}: запрос остановки (порт {})", router_id, port);
        let data_dir = config::router_data_dir(&app, router_id);
        stop_server_for(&app, router_id, port, &data_dir)?;
        Ok(build_status(&app, router_id))
    }
}

/// Нормализует пользовательский путь: гарантирует, что последний компонент
/// совпадает с именем папки роутера (регистронезависимо). Если пользователь
/// выбрал родительскую папку — добавляет подпапку роутера. Создаёт папку.
///
/// Для нашего шлюза нормализация **выключена**: его бинарь лежит прямо в
/// выбранной папке (`<папка>/cloud-routers-gateway.exe`), и добавление подпапки
/// означало бы, что пользователь указал папку с бинарником, а шлюз искал бы его
/// во вложенной и не нашёл.
fn normalize_router_dir(path: &str, router_id: RouterId) -> Result<PathBuf, String> {
    if path.trim().is_empty() {
        return Err("Путь установки не может быть пустым".to_string());
    }
    let mut buf = PathBuf::from(path);
    if !router_id.is_native_gateway() {
        let needs_subdir = buf
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| !n.eq_ignore_ascii_case(router_id.dir_name()))
            .unwrap_or(true);
        if needs_subdir {
            buf.push(router_id.dir_name());
        }
    }
    fs::create_dir_all(&buf).map_err(|e| format!("Не удалось создать папку установки: {}", e))?;
    Ok(buf)
}

/// Остановить сервер роутера с учётом его вида. Единая точка остановки:
/// кнопка «Остановить», смена папки, переустановка и установка идут через
/// этот контракт с верификацией, а не каждый своим путём.
pub(crate) fn stop_server_for(
    app: &AppHandle,
    router_id: RouterId,
    port: u16,
    data_dir: &std::path::Path,
) -> Result<(), String> {
    match router_id.kind() {
        RouterKind::NodeBundle { .. } => {
            let dir = router_dir(app, router_id);
            process::stop_server(router_id, &dir, port, data_dir)
        }
        RouterKind::NativeGateway { .. } => {
            let dir = router_dir(app, router_id);
            gateway_process::stop_server(&dir, port, data_dir)
        }
    }
}

/// Сменить папку установки роутера.
#[tauri::command]
pub fn set_router_dir(
    app: AppHandle,
    router: String,
    path: String,
) -> Result<RouterStatus, String> {
    let router_id = router.parse::<RouterId>()?;
    #[cfg(mobile)]
    {
        // Папка установки — понятие desktop: на телефоне нет ни внешнего
        // бинаря, ни выбираемой пользователем папки (песочница приложения).
        let _ = path;
        if router_id.is_native_gateway() {
            return Err(
                "Встроенный шлюз работает в папке приложения: папку установки менять не нужно."
                    .to_string(),
            );
        }
        return Err(crate::mobile::unavailable_router_message(router_id));
    }
    #[cfg(not(mobile))]
    {
        let normalized = normalize_router_dir(&path, router_id)?;
        let data_dir = config::router_data_dir(&app, router_id);
        let cfg_curr = config::load_config(&app, router_id);
        stop_server_for(
            &app,
            router_id,
            cfg_curr.port_or_default(router_id),
            &data_dir,
        )?;
        let mut cfg = cfg_curr;
        cfg.dir = Some(normalized.to_string_lossy().to_string());
        config::save_config(&app, router_id, &cfg)?;
        log::info!(
            "{}: папка установки изменена: {}",
            router_id,
            cfg.dir.as_deref().unwrap_or("")
        );
        Ok(build_status(&app, router_id))
    }
}

/// Список комбо роутера (только LLM). Если сервер не запущен и установлен —
/// стартует лениво, но только когда включён автозапуск.
#[tauri::command]
pub async fn get_combos(app: AppHandle, router: String) -> Result<Vec<combos::ComboInfo>, String> {
    let router_id = router.parse::<RouterId>()?;
    #[cfg(mobile)]
    {
        if !router_id.is_native_gateway() {
            return Err(crate::mobile::unavailable_router_message(router_id));
        }
        // У встроенного шлюза комбо читаются из его конфига (общая
        // desktop-ветка ниже): сервер поднимать ради списка не нужно.
        let combos = gateway_process::read_combos_from_config(&app, router_id)?;
        log::info!(
            "get_combos: {} отдал {} комбо из конфига (mobile, без старта сервера)",
            router_id,
            combos.len()
        );
        return Ok(combos);
    }
    #[cfg(not(mobile))]
    {
        let status = build_status(&app, router_id);
        if !status.installed {
            log::warn!("get_combos: {} не установлен", router_id);
            return Err(format!("{} не установлен.", router_id));
        }

        // Свой шлюз отвечает на `/api/combos` из КОНФИГА, без HTTP-запроса.
        //
        // Причина: хост дёргает `get_combos` для каждого роутера при открытии
        // настроек. У node-роутеров это означает поднять сервер — там без него
        // не получить список. У нашего шлюза конфиг лежит на диске, поэтому
        // поднимать процесс ради чтения списка незачем: это замедляло бы открытие
        // настроек на время ожидания порта и поднимало бы сервер даже у того, кто
        // шлюзом не пользуется.
        if router_id.is_native_gateway() {
            let combos = gateway_process::read_combos_from_config(&app, router_id)?;
            log::info!(
                "get_combos: {} отдал {} комбо из конфига (без старта сервера)",
                router_id,
                combos.len()
            );
            return Ok(combos);
        }

        let cfg = config::load_config(&app, router_id);
        if !status.running {
            if !cfg.auto_start {
                log::warn!("get_combos: {} остановлен и автозапуск выключен", router_id);
                return Err(format!("{} остановлен и автозапуск выключен.", router_id));
            }
            log::info!("get_combos: {} не запущен, автозапуск...", router_id);
            let app_work = app.clone();
            let cfg_work = cfg.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let _guard = installer::install_guard(router_id);
                start_server_for(&app_work, router_id, &cfg_work)
            })
            .await
            .map_err(|e| format!("start task join error: {}", e))??;
        }

        let base = cfg.base_url(router_id);
        let api_key = cfg.api_key.clone();
        log::info!("get_combos: запрос к {} ...", base);
        let base_clone = base.clone();
        match tauri::async_runtime::spawn_blocking(move || {
            combos::get_combos(&base_clone, api_key.as_deref())
        })
        .await
        {
            Ok(Ok(combos)) => {
                log::info!("get_combos: получено {} комбо от {}", combos.len(), base);
                Ok(combos)
            }
            Ok(Err(e)) => {
                log::error!("get_combos: ошибка получения комбо от {}: {}", base, e);
                Err(e)
            }
            Err(e) => {
                log::error!("get_combos: ошибка задачи: {}", e);
                Err(format!("combos task join error: {}", e))
            }
        }
    }
}

/// Tauri-событие «открой дашборд вкладкой внутри приложения».
///
/// Payload: `{ router, base_url }`. Адрес уже проверен и роутер поднят —
/// хосту остаётся только показать вкладку.
pub const OPEN_DASHBOARD_EVENT: &str = "cloud-routers-open-dashboard";

/// Открыть веб-дашборд роутера вкладкой внутри приложения-хоста.
///
/// ГАТ: событие хосту уходит ТОЛЬКО на проверенно живой адрес. Раньше
/// `start_server` возвращал `Ok(pid)` даже когда порт так и не открылся
/// (`wait_port` истёк — антивирус, падение бинаря), событие улетало на
/// мёртвый порт, и вкладка навсегда показывала страницу ошибки браузера
/// «127.0.0.1 отказано в подключении» (инцидент 25.10.2026).
#[tauri::command]
pub async fn open_dashboard(app: AppHandle, router: String) -> Result<(), String> {
    let router_id = router.parse::<RouterId>()?;
    #[cfg(mobile)]
    {
        if !router_id.is_native_gateway() {
            return Err(crate::mobile::unavailable_router_message(router_id));
        }
        // На телефоне дашборд шлюза открывается тем же событием, но адрес —
        // из реестра встроенного сервера (эферный порт, а не конфиг), и
        // сервер при необходимости поднимается здесь же.
        let data_dir = config::router_data_dir(&app, router_id);
        let (base_url, _) = tauri::async_runtime::spawn_blocking(move || {
            crate::mobile::in_process::ensure_started(&data_dir)
        })
        .await
        .map_err(|e| format!("start task join error: {}", e))??;
        let verify_url = base_url.clone();
        let verified = tauri::async_runtime::spawn_blocking(move || {
            wait_health(&verify_url, HEALTH_VERIFY_TIMEOUT)
        })
        .await
        .map_err(|e| format!("health task join error: {}", e))?;
        if !verified {
            return Err(format!(
                "Встроенный шлюз не отвечает на {} — вкладка не открыта.",
                base_url
            ));
        }
        let _ = app.emit(
            OPEN_DASHBOARD_EVENT,
            json!({ "router": router_id.as_str(), "base_url": base_url }),
        );
        return Ok(());
    }
    #[cfg(not(mobile))]
    {
        let cfg = config::load_config(&app, router_id);
        let base_url = cfg.base_url(router_id);
        let health_url = base_url.clone();
        let healthy = tauri::async_runtime::spawn_blocking(move || combos::is_healthy(&health_url))
            .await
            .map_err(|e| format!("health task join error: {}", e))?;
        if !healthy {
            let status = build_status(&app, router_id);
            if !status.installed {
                return Err(format!("{} не установлен.", router_id));
            }
            if !status.running {
                let app_work = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    let _guard = installer::install_guard(router_id);
                    let cfg = config::load_config(&app_work, router_id);
                    start_server_for(&app_work, router_id, &cfg)
                })
                .await
                .map_err(|e| format!("start task join error: {}", e))??;
            }
        }
        // Верификация с ограниченными повторами: TCP-порт мог открыться только что
        // (bind-лаг после `wait_port`), а у только что запущенного — догонять нечего,
        // старт уже потратил свои 25 с. Не отвечает и после окна — честная ошибка
        // вместо события на мёртвый порт.
        let verify_url = base_url.clone();
        let verified = tauri::async_runtime::spawn_blocking(move || {
            wait_health(&verify_url, HEALTH_VERIFY_TIMEOUT)
        })
        .await
        .map_err(|e| format!("health task join error: {}", e))?;
        if !verified {
            let port = cfg.port_or_default(router_id);
            log::error!(
                "{}: дашборд не открыт — {} не отвечает (порт {}), событие хосту не отправлено",
                router_id,
                base_url,
                port
            );
            return Err(format!(
                "{} не отвечает на {} — вкладка не открыта. Проверьте статус роутера и логи.",
                router_id, base_url
            ));
        }
        // Дашборд открывает ХОСТ, вкладкой внутри приложения: внешний браузер
        // отдавал дашборд пользователю в стороннем окне, где он терял контекст
        // приложения (и не был виден в списке вкладок). Поэтому наружу уходит
        // событие с готовым адресом, а не запуск браузера: адрес уже проверен
        // health-вызовом выше, роутер при необходимости поднят.
        let _ = app.emit(
            OPEN_DASHBOARD_EVENT,
            json!({ "router": router_id.as_str(), "base_url": base_url }),
        );
        Ok(())
    }
}

/// Окно верификации адреса перед открытием вкладки: порт локальный, если
/// процесса нет — это констатируется быстро; окно нужно только чтобы
/// перекрыть bind-лаг живого старта.
const HEALTH_VERIFY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Опрашивать `is_healthy` до успеха или истечения окна. Одна точка правды
/// «адрес жив» — та же `combos::is_healthy`, что у панельного статуса.
fn wait_health(base_url: &str, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if combos::is_healthy(base_url) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

/// Ответ проверки обновления роутера.
///
/// Две версии и причина — не «украшение»: старый контракт `Option<String>`
/// давал `🔥 Доступно обновление: v0.1.9` при уже установленной v0.1.9, и
/// человеку было нечего сравнить. `reason` объясняет, почему бейдж горит
/// (или почему нет), не заставляя догадываться.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouterUpdateInfo {
    pub has_update: bool,
    /// Установленная версия (с диска/живого процесса) — `null`, если неизвестна.
    pub installed: Option<String>,
    /// Версия, которую предлагаем поставить — `null`, если обновления нет.
    pub available: Option<String>,
    /// Причина решения, читаемая человеком.
    pub reason: String,
    /// Решение установщика: `update` / `downgrade` / `none` / `unknown`.
    /// UI рисует «Обновить» только при `update`; даунгрейд — не обновление.
    pub kind: crate::router::gateway_installer::UpdateKind,
    /// Время сборки установленного бинаря (эпоха 2), если известно.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_built_at: Option<u64>,
    /// Время сборки найденного источника, если известно.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_built_at: Option<u64>,
}

/// Проверить наличие обновления роутера.
///
/// Только для npm-роутеров: у нашего шлюза нет npm-пакета, и поход в registry
/// по выдуманному имени молча проверял бы несуществующий адрес. Для шлюза
/// обновление проверяется сравнением версии исходника (`find_source` +
/// `probe_version`) с записанной при установке, без mtime/размера.
#[tauri::command]
pub async fn check_router_update(
    app: AppHandle,
    router: String,
) -> Result<RouterUpdateInfo, String> {
    let router_id = router.parse::<RouterId>()?;
    #[cfg(mobile)]
    {
        // Обновлений нет ни у кого: шлюз встроен в приложение и обновляется
        // вместе с ним, а Node.js-роутера на телефоне нет вовсе. Честный
        // ответ «обновлений нет», а не отказ: UI просто не покажет бейдж.
        let _ = &app;
        let installed = if router_id.is_native_gateway() {
            Some(cloud_routers_core::VERSION.to_string())
        } else {
            None
        };
        if !router_id.is_native_gateway() {
            return Err(crate::mobile::unavailable_router_message(router_id));
        }
        return Ok(RouterUpdateInfo {
            has_update: false,
            installed,
            available: None,
            reason: "Обновления встроенного шлюза приходят вместе с приложением".to_string(),
            kind: crate::router::gateway_installer::UpdateKind::None,
            installed_built_at: None,
            available_built_at: None,
        });
    }
    #[cfg(not(mobile))]
    {
        if router_id.is_native_gateway() {
            return tauri::async_runtime::spawn_blocking(move || {
                use crate::router::gateway_installer::{
                    decide_update, find_best_source, gateway_binary_name, probe_info, UpdateKind,
                };
                let exe_file = router_id
                    .gateway_exe_file()
                    .ok_or_else(|| "not native".to_string())?;
                // Источник — самый свежий release (debug не предлагается).
                let (_source_path, source_info) = find_best_source(exe_file)?;
                let cfg = config::load_config(&app, router_id);

                let dir = config::router_dir(&app, router_id);
                let dest = dir.join(gateway_binary_name(exe_file));
                // SSOT установленной версии — бинарь на диске, а не запись в конфиге.
                let installed_info = if dest.exists() {
                    match probe_info(&dest) {
                        Ok(info) => Some(info),
                        Err(e) => {
                            log::warn!(
                                "check_router_update: установленный бинарь не отвечает: {}",
                                e
                            );
                            None
                        }
                    }
                } else {
                    None
                };
                let kind = decide_update(&source_info, installed_info.as_ref());
                let has_update = kind == UpdateKind::Update;
                let installed = installed_info
                    .as_ref()
                    .map(|i| i.version.clone())
                    .or_else(|| cfg.installed_version.clone());

                let reason = match kind {
                    UpdateKind::Update if installed_info.is_none() => {
                        format!(
                            "Шлюз не установлен: доступна версия {}",
                            source_info.version
                        )
                    }
                    UpdateKind::Update => format!(
                        "Код шлюза изменился: установлено {}, доступно {}",
                        installed.as_deref().unwrap_or("?"),
                        source_info.version
                    ),
                    UpdateKind::Downgrade => format!(
                        "Установлена более новая версия {} (найдена {}). Понижение через \
                     «Обновить» запрещено — используйте «Откатить…».",
                        installed.as_deref().unwrap_or("?"),
                        source_info.version
                    ),
                    UpdateKind::Unknown => format!(
                        "Порядок версий {} и {} не определён (нет метки времени сборки). \
                     Обновление не предлагается.",
                        installed.as_deref().unwrap_or("?"),
                        source_info.version
                    ),
                    UpdateKind::None => format!(
                        "Установленная версия {} совпадает с исходником",
                        installed.as_deref().unwrap_or("?")
                    ),
                };

                Ok(RouterUpdateInfo {
                    has_update,
                    installed,
                    available: match kind {
                        UpdateKind::None => None,
                        _ => Some(source_info.version.clone()),
                    },
                    reason,
                    kind,
                    installed_built_at: installed_info.as_ref().and_then(|i| i.built_at_unix),
                    available_built_at: source_info.built_at_unix,
                })
            })
            .await
            .map_err(|e| format!("check update task error: {}", e))?;
        }

        let Some(_npm_package) = router_id.npm_package() else {
            log::debug!(
                "check_router_update: {} не в npm, обновление не проверяем",
                router_id
            );
            return Ok(RouterUpdateInfo {
                has_update: false,
                installed: config::load_config(&app, router_id).installed_version,
                available: None,
                reason: "Для этого роутера нет источника обновлений".to_string(),
                kind: crate::router::gateway_installer::UpdateKind::None,
                installed_built_at: None,
                available_built_at: None,
            });
        };
        tauri::async_runtime::spawn_blocking(move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()
                .map_err(|e| format!("HTTP client: {}", e))?;
            let latest = installer::latest_npm_version(&client, router_id)?;
            let cfg = config::load_config(&app, router_id);
            let installed = cfg.installed_version.clone();
            let has_update = installed.as_deref() != Some(&latest);
            let reason = if has_update {
                match &installed {
                    Some(v) => format!(
                        "npm registry предлагает {} вместо установленной {}",
                        latest, v
                    ),
                    None => format!(
                        "Установленная версия неизвестна: npm registry предлагает {}",
                        latest
                    ),
                }
            } else {
                format!(
                    "Установленная версия {} совпадает с версией в npm registry",
                    latest
                )
            };
            Ok(RouterUpdateInfo {
                has_update,
                installed,
                available: has_update.then_some(latest),
                reason,
                kind: if has_update {
                    crate::router::gateway_installer::UpdateKind::Update
                } else {
                    crate::router::gateway_installer::UpdateKind::None
                },
                installed_built_at: None,
                available_built_at: None,
            })
        })
        .await
        .map_err(|e| format!("check update task error: {}", e))?
    }
}

/// Список версий, на которые можно откатить нативный шлюз.
///
/// Только desktop: у встроенного мобильного шлюза нет отдельного бинаря.
/// Каждый кандидат проверяется запуском `--version` — битые записи архива и
/// несуществующий бинарь комплекта в список не попадают.
#[tauri::command]
pub async fn list_gateway_versions(
    app: AppHandle,
    router: String,
) -> Result<Vec<crate::router::gateway_installer::GatewayVersionInfo>, String> {
    let router_id = router.parse::<RouterId>()?;
    if !router_id.is_native_gateway() {
        return Err(format!(
            "{} не является нативным шлюзом: откат доступен только ему",
            router_id
        ));
    }
    #[cfg(mobile)]
    {
        let _ = app;
        Err("Встроенный шлюз не откатывается: он уже в приложении.".to_string())
    }
    #[cfg(not(mobile))]
    {
        tauri::async_runtime::spawn_blocking(move || {
            crate::router::gateway_installer::list_versions(&app, router_id)
        })
        .await
        .map_err(|e| format!("list gateway versions task join error: {}", e))?
    }
}

/// Откатить нативный шлюз на версию с указанным `content_id` (хэш содержимого).
///
/// Сравнение по хэшу, а не по полной строке версии: дата хоста у двух записей
/// одного кода может отличаться. Возвращает статус после отката.
#[tauri::command]
pub async fn rollback_gateway(
    app: AppHandle,
    router: String,
    content_id: String,
) -> Result<RouterStatus, String> {
    let router_id = router.parse::<RouterId>()?;
    if !router_id.is_native_gateway() {
        return Err(format!(
            "{} не является нативным шлюзом: откат доступен только ему",
            router_id
        ));
    }
    #[cfg(mobile)]
    {
        let _ = (app, content_id);
        Err("Встроенный шлюз не откатывается: он уже в приложении.".to_string())
    }
    #[cfg(not(mobile))]
    {
        let app_evt = app.clone();
        let app_work = app.clone();
        let info = tauri::async_runtime::spawn_blocking(move || {
            // Та же блокировка, что у установки: сервер не должен подняться
            // поверх подменяемого файла.
            let _guard = installer::install_guard(router_id);
            let progress: installer::ProgressFn = progress_emitter(app_evt, router_id);
            crate::router::gateway_installer::rollback(&app_work, router_id, &content_id, progress)
        })
        .await
        .map_err(|e| format!("rollback task join error: {}", e))??;

        log::info!("{} откатан: {}", router_id, info.version);
        Ok(build_status(&app, router_id))
    }
}

/// Реестр активных отменяемых запросов content-only чата: `request_id` → флаг.
/// Хост ставит флаг через `cancel_chat_completion`, стрим-ядро поллит каждые
/// ~250 мс и завершает запрос ошибкой `Cancelled` (маркер `[cloud_cancelled]`).
static ACTIVE_CHAT_CANCELS: std::sync::OnceLock<
    std::sync::Mutex<
        std::collections::HashMap<String, std::sync::Arc<std::sync::atomic::AtomicBool>>,
    >,
> = std::sync::OnceLock::new();

fn chat_cancel_registry() -> &'static std::sync::Mutex<
    std::collections::HashMap<String, std::sync::Arc<std::sync::atomic::AtomicBool>>,
> {
    ACTIVE_CHAT_CANCELS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Чат через роутер (OpenAI-совместимый, стриминг).
/// Каждая порция текста шлётся событием `cloud-routers-chunk` (`{router, text, author, kind}`).
#[tauri::command]
pub async fn chat_completion(
    app: AppHandle,
    router: String,
    model: String,
    messages: Vec<ChatMessage>,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
    author: Option<String>,
) -> Result<String, String> {
    let router_id = router.parse::<RouterId>()?;
    #[cfg(mobile)]
    {
        // На телефоне есть только встроенный шлюз; Node-роутера нет.
        if !router_id.is_native_gateway() {
            return Err(crate::mobile::unavailable_router_message(router_id));
        }
        let data_dir = config::router_data_dir(&app, router_id);
        let (base_url, port) = tauri::async_runtime::spawn_blocking(move || {
            crate::mobile::in_process::ensure_started(&data_dir)
        })
        .await
        .map_err(|e| format!("start task join error: {}", e))??;
        log::info!(
            "gateway: чат через встроенный шлюз {} (порт {})",
            base_url,
            port
        );
        let req = ChatRequest {
            model,
            messages,
            max_tokens,
            temperature,
            tools: None,
            tool_choice: None,
            reasoning_effort: None,
            stream: true,
        };
        let author = author.unwrap_or_default();
        // Встроенный шлюз аутентификации не требует: он слушает loopback, а
        // ключи провайдеров живут в его конфиге, а не в запросе.
        let full = tauri::async_runtime::spawn_blocking(move || {
            client::chat_completion_stream(&base_url, None, &req, |delta| {
                let _ = app.emit(
                    "cloud-routers-chunk",
                    json!({ "router": router_id, "text": delta, "author": author, "kind": "message" }),
                );
            })
        })
        .await
        .map_err(|e| format!("chat task join error: {}", e))??;
        return Ok(full);
    }
    #[cfg(not(mobile))]
    {
        let cfg = config::load_config(&app, router_id);
        if !build_status(&app, router_id).installed {
            return Err(format!("{} не установлен.", router_id));
        }
        let api_key = cfg.api_key.clone();
        let app_work = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let _guard = installer::install_guard(router_id);
            let cfg_inner = config::load_config(&app_work, router_id);
            start_server_for(&app_work, router_id, &cfg_inner)
        })
        .await
        .map_err(|e| format!("start task join error: {}", e))??;

        let base = cfg.base_url(router_id);
        let req = ChatRequest {
            model,
            messages,
            max_tokens,
            temperature,
            tools: None,
            tool_choice: None,
            reasoning_effort: None,
            stream: true,
        };
        let author = author.unwrap_or_default();
        let full = tauri::async_runtime::spawn_blocking(move || {
            client::chat_completion_stream(&base, api_key.as_deref(), &req, |delta| {
                let _ = app.emit(
                    "cloud-routers-chunk",
                    json!({ "router": router_id, "text": delta, "author": author, "kind": "message" }),
                );
            })
        })
        .await
        .map_err(|e| format!("chat task join error: {}", e))??;

        Ok(full)
    }
}

/// Content-only чат для машинных JSON-задач хостов (НЕ UI-стрим): возвращает
/// строку без примеси reasoning, потоково не эмитит, поддерживает отмену по
/// `request_id` (флаг в реестре → `cancel_chat_completion`). Пустой `length`
/// приходит как Err с маркером `[cloud_length_no_content]`, отмена —
/// `[cloud_cancelled]`; для всех остальных ошибок — классифицированный
/// `CloudStreamError` в виде строки. Политика ретраев/бюджетов — у хоста.
#[tauri::command]
pub async fn chat_completion_content(
    app: AppHandle,
    router: String,
    model: String,
    messages: Vec<ChatMessage>,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
    reasoning_effort: Option<serde_json::Value>,
    request_id: Option<String>,
) -> Result<String, String> {
    let router_id = router.parse::<RouterId>()?;
    let request_id = request_id.unwrap_or_default();
    let cancel_flag = {
        let mut guard = chat_cancel_registry()
            .lock()
            .map_err(|_| "реестр отмены чата повреждён".to_string())?;
        let flag = guard.entry(request_id.clone()).or_default();
        flag.clone()
    };
    let req = ChatRequest {
        model,
        messages,
        max_tokens,
        temperature,
        tools: None,
        tool_choice: None,
        reasoning_effort,
        stream: true,
    };
    let result = async move {
        #[cfg(mobile)]
        {
            if !router_id.is_native_gateway() {
                return Err(crate::mobile::unavailable_router_message(router_id));
            }
            let data_dir = config::router_data_dir(&app, router_id);
            let (base_url, _port) = tauri::async_runtime::spawn_blocking(move || {
                crate::mobile::in_process::ensure_started(&data_dir)
            })
            .await
            .map_err(|e| format!("start task join error: {}", e))??;
            tauri::async_runtime::spawn_blocking(move || {
                client::chat_completion_content_only(&base_url, None, &req, Some(cancel_flag))
            })
            .await
            .map_err(|e| format!("chat task join error: {}", e))?
            .map_err(|e| e.to_string())
        }
        #[cfg(not(mobile))]
        {
            let cfg = config::load_config(&app, router_id);
            if !build_status(&app, router_id).installed {
                return Err(format!("{} не установлен.", router_id));
            }
            let api_key = cfg.api_key.clone();
            let app_work = app.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let _guard = installer::install_guard(router_id);
                let cfg_inner = config::load_config(&app_work, router_id);
                start_server_for(&app_work, router_id, &cfg_inner)
            })
            .await
            .map_err(|e| format!("start task join error: {}", e))??;
            let base = cfg.base_url(router_id);
            tauri::async_runtime::spawn_blocking(move || {
                client::chat_completion_content_only(
                    &base,
                    api_key.as_deref(),
                    &req,
                    Some(cancel_flag),
                )
            })
            .await
            .map_err(|e| format!("chat task join error: {}", e))?
            .map_err(|e| e.to_string())
        }
    }
    .await;
    if let Ok(mut guard) = chat_cancel_registry().lock() {
        guard.remove(&request_id);
    }
    result
}

/// Отменить активный content-only запрос (`chat_completion_content`) по id.
#[tauri::command]
pub fn cancel_chat_completion(request_id: String) -> Result<(), String> {
    let guard = chat_cancel_registry()
        .lock()
        .map_err(|_| "реестр отмены чата повреждён".to_string())?;
    match guard.get(&request_id) {
        Some(flag) => {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        None => Err(format!(
            "активного запроса с id «{request_id}» нет — возможно, он уже завершён"
        )),
    }
}

/// Сохранить API-ключ роутера (для `/v1/chat/completions`).
///
/// У нашего шлюза такого поля нет: ключи провайдеров живут в его собственном
/// конфиге (`gateway.json`) и правятся в его же дашборде. Здесь команда
/// возвращает ошибку, а UI прячет поле по `RouterStatus::kind`.
#[tauri::command]
pub fn set_api_key(
    app: AppHandle,
    router: String,
    key: Option<String>,
) -> Result<RouterStatus, String> {
    let router_id = router.parse::<RouterId>()?;
    if router_id.is_native_gateway() {
        return Err(format!(
            "{} не использует общий API-ключ роутера: ключи провайдеров задаются в его собственном дашборде (кнопка «Открыть Web UI»).",
            router_id
        ));
    }
    let mut cfg = config::load_config(&app, router_id);
    cfg.api_key = key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
    if let Err(e) = config::save_config(&app, router_id, &cfg) {
        log::error!("{}: ошибка сохранения API-ключа: {}", router_id, e);
    }
    if cfg.api_key.is_some() {
        log::info!("{}: API-ключ сохранён", router_id);
    } else {
        log::info!("{}: API-ключ очищен", router_id);
    }
    Ok(build_status(&app, router_id))
}

/// Включить/выключить автозапуск роутера при старте приложения-хоста.
///
/// Отдельно от `auto_start` (ленивый подъём при выборе комбо): см. комментарий
/// к `RouterConfig::start_on_launch`. Сам старт выполняет `lib.rs` в стартовом
/// потоке — команда только сохраняет намерение. Ошибка записи возвращается наружу:
/// молчаливое «сохранено», которого нет в файле, — ложь (§2.2).
#[tauri::command]
pub fn set_start_on_launch(
    app: AppHandle,
    router: String,
    enabled: bool,
) -> Result<RouterStatus, String> {
    let router_id = router.parse::<RouterId>()?;
    let mut cfg = config::load_config(&app, router_id);
    cfg.start_on_launch = enabled;
    config::save_config(&app, router_id, &cfg)?;
    log::info!(
        "{}: автозапуск при старте приложения {}",
        router_id,
        if enabled {
            "включён"
        } else {
            "выключен"
        }
    );
    Ok(build_status(&app, router_id))
}

/// Включить/выключить автообновление нативного шлюза при старте приложения.
///
/// См. комментарий к `RouterConfig::auto_update`. Само обновление выполняет
/// стартовый поток `lib.rs` — команда только сохраняет намерение. Ошибка записи
/// возвращается наружу (§2.2).
#[tauri::command]
pub fn set_auto_update(
    app: AppHandle,
    router: String,
    enabled: bool,
) -> Result<RouterStatus, String> {
    let router_id = router.parse::<RouterId>()?;
    if !router_id.is_native_gateway() {
        return Err(format!(
            "{}: автообновление при старте доступно только нативному шлюзу",
            router_id
        ));
    }
    #[cfg(mobile)]
    {
        let _ = (app, enabled);
        Err("Встроенный шлюз обновляется вместе с приложением: автообновление при старте недоступно."
            .to_string())
    }
    #[cfg(not(mobile))]
    {
        let mut cfg = config::load_config(&app, router_id);
        cfg.auto_update = enabled;
        config::save_config(&app, router_id, &cfg)?;
        log::info!(
            "{}: автообновление при старте приложения {}",
            router_id,
            if enabled {
                "включено"
            } else {
                "выключено"
            }
        );
        Ok(build_status(&app, router_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_status_shows_installed_version() {
        // PRP 23.10.2026 шаг 1: при остановке `clear_server_record` затирает
        // рекорд, и панель месяцами врала «Установлен, не запущен» без версии,
        // хотя установщик её запоминал в конфиге. Формула приоритета:
        use crate::router::gateway_process::display_version as dv;
        assert_eq!(
            dv(Some("0.1.3".into()), Some("0.1.2".into())),
            Some("0.1.3".into()),
            "живая запись важнее конфига: отражает реальный процесс"
        );
        assert_eq!(
            dv(None, Some("0.1.2".into())),
            Some("0.1.2".into()),
            "остановлен → рекорд пуст, показываем запомненную из конфига"
        );
        assert_eq!(
            dv(None, None),
            None,
            "нет ни одного источника — не выдумываем"
        );
    }

    #[test]
    fn normalize_router_dir_appends_subdir_for_parent_path() {
        let tmp = crate::router::test_scratch::scratch_dir("cr_test_parent");
        let _ = fs::remove_dir_all(&tmp);
        let result = normalize_router_dir(tmp.to_str().unwrap(), RouterId::NineRouter).unwrap();
        assert_eq!(result, tmp.join("9router"));
        assert!(result.exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn normalize_router_dir_keeps_correct_subdir() {
        let tmp = crate::router::test_scratch::scratch_dir("cr_test_correct");
        let _ = fs::remove_dir_all(&tmp);
        let target = tmp.join("9router");
        fs::create_dir_all(&target).unwrap();
        let result = normalize_router_dir(target.to_str().unwrap(), RouterId::NineRouter).unwrap();
        assert_eq!(result, target);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn normalize_router_dir_case_insensitive() {
        let tmp = crate::router::test_scratch::scratch_dir("cr_test_case");
        let _ = fs::remove_dir_all(&tmp);
        let target = tmp.join("9ROUTER");
        fs::create_dir_all(&target).unwrap();
        let result = normalize_router_dir(target.to_str().unwrap(), RouterId::NineRouter).unwrap();
        assert_eq!(result, target);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn normalize_router_dir_empty_path_errors() {
        assert!(normalize_router_dir("", RouterId::NineRouter).is_err());
        assert!(normalize_router_dir("   ", RouterId::NineRouter).is_err());
    }

    #[test]
    fn server_script_relative_paths() {
        // 9router — единственный оставшийся node-роутер; у шлюза точки входа
        // относительно dist/ нет by design (он не распаковывается).
        assert_eq!(
            RouterId::NineRouter.server_script_relative(),
            Some("app/custom-server.js")
        );
        assert_eq!(RouterId::Gateway.server_script_relative(), None);
    }
}
