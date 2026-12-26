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
    config::{self, router_dir},
    gateway_process, installer, process,
};
pub use crate::spec::{RouterId, RouterSpec, ROUTERS};

/// Состояние шлюза для UI (индикатор + кнопки).
#[derive(Serialize, Clone)]
pub struct RouterStatus {
    /// Роутер установлен (бинарь шлюза на месте).
    pub installed: bool,
    /// Порт отвечает (сервер жив).
    pub running: bool,
    /// Версия роутера.
    pub version: Option<String>,
    /// Deprecated: у шлюза нет Node, всегда `None` (оставлено для контракта UI).
    pub node_version: Option<String>,
    pub port: u16,
    pub base_url: String,
    /// Папка установки.
    pub path: String,
    /// Каталог данных (DATA_DIR).
    pub data_dir: String,
    /// Устарело: у шлюза нет отдельной БД, всегда `false` (контракт UI).
    pub db_present: bool,
    /// Устарело: у шлюза нет Node, всегда `false` (контракт UI).
    pub node_present: bool,
    /// Наличие серверного скрипта / бинаря шлюза.
    pub server_present: bool,
    /// Человеко-читаемое сообщение для UI.
    pub message: String,
    /// Вид роутера: всегда `native-gateway` (node-роутеры выпилены 21.12.2026).
    pub kind: &'static str,
    /// Нужна ли кнопка установки (у нашего шлюза — да: бинарь качается из сети).
    pub can_install: bool,
    /// Есть ли смысл в проверке обновления шлюза.
    pub can_check_update: bool,
    /// Устарело: всегда `false` (строки Node и БД шлюзу не нужны).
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

fn kind_str(_router_id: RouterId) -> &'static str {
    // Единственный роутер — нативный шлюз. Поле оставлено в контракте UI.
    "native-gateway"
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
    // «Наш процесс» определяется по собственному бинарю шлюза
    // (`gateway_process::gateway_state`). Раньше здесь звалась node-версия для
    // всех: сверка шла с `node.exe`, и шлюз, запущенный другим проектом,
    // отдавался панели как «порт занят посторонним процессом», а его бинарь —
    // как файл чужой установки.
    let gw = gateway_process::gateway_state(port, &dir, &data_dir);

    // Критерий «установлен» и текст статуса — наличие бинаря шлюза. Раньше
    // критерий был общий с node-роутером, из-за чего шлюз навсегда оставался бы
    // «не установлен».
    let (installed, running, version, node_present, server_present, message) = {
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
    };

    RouterStatus {
        installed,
        running,
        version,
        node_version: None,
        port,
        base_url: cfg.base_url(router_id),
        path: dir.to_string_lossy().to_string(),
        data_dir: data_dir.to_string_lossy().to_string(),
        db_present: false,
        node_present,
        server_present,
        message,
        kind: kind_str(router_id),
        can_install: true,
        can_check_update: true,
        has_npm_runtime: false,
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
        // Устанавливать нечего: шлюз встроен в приложение.
        // Отказ, а не тихий «успех»: иначе UI показал бы ложное «установлено».
        let _ = force;
        return Err("Встроенный шлюз не требует установки: он уже в приложении.".to_string());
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

/// Ленивый автозапуск по требованию: если сервер не запущен и установлен —
/// поднять; если уже жив — no-op. Ошибка, если не установлен.
#[tauri::command]
pub async fn ensure_started(app: AppHandle, router: String) -> Result<RouterStatus, String> {
    let router_id = router.parse::<RouterId>()?;
    #[cfg(mobile)]
    {
        let data_dir = config::router_data_dir(&app, router_id);
        if let Err(e) = crate::router::host_client::provision_host_client(&app, router_id) {
            log::warn!(
                "{}: не удалось подготовить источник «{}» ({}); запросы уйдут без подписи",
                router_id,
                crate::router::host_client::HOST_CLIENT_NAME,
                e
            );
        }
        tauri::async_runtime::spawn_blocking(move || {
            crate::mobile::prepare_local_proxy(&data_dir)?;
            crate::mobile::in_process::ensure_started(&data_dir)?;
            Ok::<(), String>(())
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
    gateway_process::start_server(app, router_id, cfg)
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
        let data_dir = config::router_data_dir(app, router_id);
        if let Err(e) = crate::router::host_client::provision_host_client(app, router_id) {
            log::warn!(
                "{}: не удалось подготовить источник «{}» ({}); запросы уйдут без подписи",
                router_id,
                crate::router::host_client::HOST_CLIENT_NAME,
                e
            );
        }
        crate::mobile::prepare_local_proxy(&data_dir)?;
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
fn normalize_router_dir(path: &str, _router_id: RouterId) -> Result<PathBuf, String> {
    if path.trim().is_empty() {
        return Err("Путь установки не может быть пустым".to_string());
    }
    let buf = PathBuf::from(path);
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
    let dir = router_dir(app, router_id);
    gateway_process::stop_server(&dir, port, data_dir)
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
        return Err(
            "Встроенный шлюз работает в папке приложения: папку установки менять не нужно."
                .to_string(),
        );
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
        // Причина: хост дёргает `get_combos` при открытии настроек. Поднимать
        // процесс ради чтения списка незачем: это замедляло бы открытие
        // настроек на время ожидания порта и поднимало бы сервер даже у того,
        // кто шлюзом не пользуется.
        let combos = gateway_process::read_combos_from_config(&app, router_id)?;
        log::info!(
            "get_combos: {} отдал {} комбо из конфига (без старта сервера)",
            router_id,
            combos.len()
        );
        Ok(combos)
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

/// Проверить наличие обновления шлюза.
///
/// Обновление проверяется сравнением версии исходника (`find_source` +
/// `probe_version`) с записанной при установке, без mtime/размера.
#[tauri::command]
pub async fn check_router_update(
    app: AppHandle,
    router: String,
) -> Result<RouterUpdateInfo, String> {
    let router_id = router.parse::<RouterId>()?;
    #[cfg(mobile)]
    {
        // Обновлений нет: шлюз встроен в приложение и обновляется вместе с
        // ним. Честный ответ «обновлений нет», а не отказ: UI просто не
        // покажет бейдж.
        let _ = &app;
        let installed = Some(cloud_routers_core::VERSION.to_string());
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
        tauri::async_runtime::spawn_blocking(move || {
            use crate::router::gateway_installer::{
                decide_update, find_best_source, gateway_binary_name, probe_info, UpdateKind,
            };
            let exe_file = router_id.exe_file();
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
        // На телефоне есть только встроенный шлюз.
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
    let _ = (app, key);
    Err(format!(
        "{} не использует общий API-ключ роутера: ключи провайдеров задаются в его собственном дашборде (кнопка «Открыть Web UI»).",
        router_id
    ))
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
    fn normalize_router_dir_keeps_path_as_is() {
        // У нативного шлюза подпапка не добавляется: бинарь лежит прямо в
        // выбранной папке.
        let tmp = crate::router::test_scratch::scratch_dir("cr_test_gateway");
        let _ = fs::remove_dir_all(&tmp);
        let result = normalize_router_dir(tmp.to_str().unwrap(), RouterId::Gateway).unwrap();
        assert_eq!(result, tmp);
        assert!(result.exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn normalize_router_dir_empty_path_errors() {
        assert!(normalize_router_dir("", RouterId::Gateway).is_err());
        assert!(normalize_router_dir("   ", RouterId::Gateway).is_err());
    }
}
