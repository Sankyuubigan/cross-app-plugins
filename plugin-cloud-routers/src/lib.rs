//! plugin-cloud-routers — переиспользуемый шлюз облачных LLM.
//!
//! Поддерживает два облачных роутера (9Router + Gateway) через единый
//! интерфейс: 9Router — локальный node-роутер (Next.js standalone на Node.js),
//! Gateway — наш нативный бинарь шлюза. Соединяет AI-инструменты с
//! провайдерами и моделями с авто-fallback.
//!
//! Плагин владеет:
//! - **Установкой без системных зависимостей**: портативный `node.exe`
//!   (официальный zip с nodejs.org) + готовый standalone-билд роутера
//!   (тарболл с registry.npmjs.org). Юзеру не нужен ни Node.js, ни терминал.
//! - **Ленивый автозапуск по требованию**: сервер стартует только когда хост
//!   реально использует выбор (комбо роутера в чате), и продолжает работать
//!   после закрытия приложения (управляется через `server.json` и порты).
//! - **Доступом к комбо**: список комбо из `/api/combos` для дропдауна чата.
//! - **OpenAI-совместимым chat completions** со стримингом через Tauri-события.
//!
//! ## Подключение в хосте
//!
//! `Cargo.toml`:
//! ```toml
//! plugin-cloud-routers = { path = "../../cross-app-plugins/plugin-cloud-routers" }
//! ```
//!
//! `main.rs`:
//! ```ignore
//! fn main() {
//!     tauri::Builder::default()
//!         .plugin(plugin_cloud_routers::init())
//!         // ...
//!         .run(tauri::generate_context!())
//! }
//! ```
//!
//! `capabilities/default.json`: добавить `"cloud-routers:default"`.
//!
//! Папка установки по умолчанию — `APPDATA/cloud-routers/<id>`: конфиг и
//! бинарники принадлежат плагину, а не хосту, поэтому путь одинаков из любого
//! проекта (переопределяется ключом `<id>.dir` в `APPDATA/cloud-routers/app_config.json`).

pub mod commands;
#[cfg(mobile)]
pub mod mobile;
pub mod router;
pub mod spec;
pub mod update_gate;

pub use commands::RouterId;
pub use router::config::{set_app_data_dir_name, set_default_install_root, set_sandbox_root};
pub use spec::{RouterKind, RouterSpec, ROUTERS};

use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::plugin::{Builder, TauriPlugin};
use tauri::Wry;

/// Конфиг плагина (`plugins.cloud-routers` в `tauri.conf.json` хоста).
///
/// Устойчив к отсутствию секции: если ключа `cloud-routers` в `plugins` нет, Tauri
/// передаёт `null`, и наивная десериализация в структуру паникует на старте
/// хоста ("invalid type: null, expected struct Config"). Здесь `null`
/// трактуется как конфиг по умолчанию.
#[derive(Clone, Default)]
pub struct Config {
    /// Имя папки app-data (как у llama-engine). Пусто — значение хоста из
    /// `set_app_data_dir_name` (или fallback `com.kingorch.app`).
    pub data_dir_name: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ConfigInner {
    data_dir_name: Option<String>,
}

impl<'de> Deserialize<'de> for Config {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(Option::<ConfigInner>::deserialize(deserializer)?
            .map(|c| Config {
                data_dir_name: c.data_dir_name,
            })
            .unwrap_or_default())
    }
}

/// Событие, на котором плагин выполняет стартовую работу (миграция + автозапуск).
///
/// `RunEvent::Ready` — единственная точка, где хост-setup ГАРАНТИРОВАННО уже
/// выполнен: Tauri зовёт `setup` хоста в обработчике `RuntimeRunEvent::Ready`
/// (`app.rs`), и только ПОСЛЕ этого рассылает событие плагинам
/// (`on_event_loop_event` → `plugins.on_event`). Значит песочница, которую хост
/// задаёт в своём setup, к этому моменту уже установлена.
fn is_startup_event(event: &tauri::RunEvent) -> bool {
    matches!(event, tauri::RunEvent::Ready)
}

/// Один раз за процесс. `on_event` вызывается на КАЖДОЕ событие event loop
/// (окно, мышь, кадры), поэтому без защёлки автозапуск порождал бы поток на
/// каждый кадр и пытался стартовать шлюз заново.
///
/// Вынесено в тип, а не в голый `static`, чтобы правило «ровно один раз»
/// проверялось юнит-тестом без запуска Tauri.
struct StartupLatch(AtomicBool);

impl StartupLatch {
    const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// `true` — вызывающий выиграл гонку и обязан выполнить стартовую работу.
    fn claim(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }
}

/// Защёлка [`StartupLatch`] процесса — стартовая работа уже запущена.
static STARTUP: StartupLatch = StartupLatch::new();

/// Стартовые задачи роутеров: автообновление шлюза и автозапуск при старте.
///
/// Вызывается из стартового фонового потока (см. `on_event(RunEvent::Ready)`):
/// сеть, конфиг и каталоги данных к этому моменту уже готовы. Сама работа идёт
/// в ФОНОВОМ потоке — проверка обновления, drain и спавн процесса занимают
/// секунды, а окно хоста не должно ждать шлюз.
///
/// Один поток на роутер, а не общий цикл: `install_guard` — мьютекс на роутер,
/// поэтому роутеры друг друга не блокируют, а общий поток ждал бы их по очереди.
fn spawn_startup_tasks(app: &tauri::AppHandle) {
    for router_id in spec::RouterId::ALL.iter().copied() {
        let cfg = router::config::load_config(app, router_id);
        // Автообновление — только у нативного шлюза: у node-роутера обновление
        // тянется из npm и является явным действием пользователя.
        let do_update = cfg!(not(mobile)) && cfg.auto_update && router_id.is_native_gateway();
        if !cfg.start_on_launch && !do_update {
            continue;
        }
        let handle = app.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("startup-{}", router_id.as_str()))
            .spawn(move || {
                if do_update {
                    #[cfg(not(mobile))]
                    auto_update_gateway_at_startup(&handle, router_id);
                }
                if !cfg.start_on_launch {
                    return;
                }
                // Уже работает — автозапуск ничего не делает (идемпотентность
                // важнее скорости: повторный старт занял бы занятый порт).
                if commands::build_status(&handle, router_id).running {
                    log::info!(
                        "{}: автозапуск при старте — уже работает, пропускаю",
                        router_id
                    );
                    return;
                }
                log::info!("{}: автозапуск при старте приложения…", router_id);
                let result = commands::start_for_host(&handle, router_id);
                match result {
                    Ok(()) => log::info!("{}: автозапуск выполнен", router_id),
                    // Отказ не глотаем: пользователь включил галочку и обязан
                    // увидеть причину в логе, а не молчание.
                    Err(e) => log::warn!("{}: автозапуск при старте не удался: {}", router_id, e),
                }
            });
        if let Err(e) = spawned {
            log::warn!("{}: стартовый поток не создан: {}", router_id, e);
        }
    }
}

/// Автообновление установленного нативного шлюза при старте хоста.
///
/// Только «мягкое» обновление на ходу: `install(force=false)` сам решает по
/// версиям (`decide_update`), актуальный бинарь не трогает, а при обновлении
/// закрывает приём новых запросов, дожидается начатых, подменяет бинарь и
/// перезапускает шлюз, если он работал; отказ старта новой версии откатывается
/// (`restore_last_good`). Не установленный шлюз не ставим — установка с нуля
/// остаётся явным действием пользователя.
#[cfg(not(mobile))]
fn auto_update_gateway_at_startup(app: &tauri::AppHandle, router_id: spec::RouterId) {
    if !commands::build_status(app, router_id).installed {
        log::info!(
            "{}: автообновление при старте — шлюз не установлен, пропускаю",
            router_id
        );
        return;
    }
    log::info!("{}: автообновление при старте — проверяю обновление…", router_id);
    // Та же блокировка, что у установки из UI: сервер не должен подняться
    // поверх подменяемого файла.
    let _guard = router::installer::install_guard(router_id);
    let progress: router::installer::ProgressFn = Box::new(|_, _, _, _| {});
    match router::installer::install_or_update(app, router_id, false, progress) {
        Ok(info) => log::info!(
            "{}: автообновление при старте завершено — шлюз v{}",
            router_id,
            info.version
        ),
        Err(e) => log::warn!(
            "{}: автообновление при старте не выполнено: {}",
            router_id,
            e
        ),
    }
}

/// Инициализация плагина: `.plugin(plugin_cloud_routers::init())`.
pub fn init() -> TauriPlugin<Wry, Config> {
    Builder::<Wry, Config>::new("cloud-routers")
        .setup(|app, api| {
            if let Some(name) = &api.config().data_dir_name {
                if !name.is_empty() {
                    router::config::set_app_data_dir_name(name);
                }
            }
            // `handle` нужен только платформенным наблюдателям (desktop): на
            // мобильном их нет, и переменная была бы неиспользуемой.
            #[cfg(not(mobile))]
            let handle = app.clone();
            // На мобильных ОС внешних процессов нет: ни node-роутера, ни
            // отдельного бинаря шлюза. Сверка состояния процессов там
            // бессмысленна (проверять нечего), а супервизор/зеркала читали бы
            // `server.json`, который embedded-режим намеренно не пишет, — то
            // есть вечно сообщали бы «шлюз мёртв». Поэтому платформенные
            // наблюдатели поднимаются только на desktop.
            #[cfg(not(mobile))]
            {
                for router_id in spec::RouterId::ALL.iter().copied() {
                    match router_id.kind() {
                        // Node-роутер: бесхозный инстанс останавливаем, чтобы не
                        // держать на порту процесс из прошлой сессии.
                        spec::RouterKind::NodeBundle { .. } => {
                            router::process::reconcile_server_state(&handle, router_id)
                        }
                        // Свой шлюз переживает закрытие хоста — значит, в новой
                        // сессии он закономерно остаётся живым, и его нужно принять,
                        // а не убить.
                        spec::RouterKind::NativeGateway { .. } => {
                            router::gateway_process::reconcile(&handle, router_id)
                        }
                    }
                }
            }
            // Зеркала журналов и супервизор читают файлы процессов и
            // `server.json` — на мобильных их не существует (см. выше).
            #[cfg(not(mobile))]
            {
                // Зеркало журнала шлюза в лог приложения (запрос 25.10.2026):
                // отказы и проверки ключей из процесса шлюза видны во вкладке
                // «Логи», а не только в gateway.log и дашборде.
                router::gateway_events::spawn_mirror(&handle);
                // Зеркало server.log node-роутеров (инцидент 25.10.2026):
                // обрывы стримов и фолбэки провайдера видны в логе приложения —
                // без отдельной выгрузки консоли 9router у юзера.
                router::server_log_mirror::spawn_mirror(&handle);
                // Супервизор жизни шлюза: смерть/воскресение становятся событиями
                // (лог хоста + `cloud-routers-status`), а не тишиной, которую
                // замечают через 15-секундный опрос или страницу ошибки в iframe
                // (инцидент 25.10.2026: тихая смерть 0.1.7 + застрявшая вкладка).
                router::gateway_supervisor::spawn_supervisor(&handle);
            }
            // Автозапуск при старте приложения (чекбокс в панели): фоновый поток,
            // чтобы не задерживать открытие окна — подъём шлюза занимает до
            // нескольких секунд (спавн процесса + ожидание порта). Ошибки честно
            // попадают в лог хоста: тихий отказ выглядел бы как «галочка не работает».
            //
            // НЕ здесь: setup плагина идёт в `Builder::build()` — раньше setup'а
            // хоста, где на Android задаётся песочница. Перенесено в
            // `on_event(Ready)`, см. [`is_startup_event`]. На mobile setup вообще
            // ничего не делает — только конфиг имени каталога выше.
            #[cfg(mobile)]
            let _ = app;
            Ok(())
        })
        .on_event(|app, event| {
            // Стартовая работа (миграция конфига + автозапуск) выполняется здесь,
            // а не в `setup`: к `RunEvent::Ready` setup хоста уже отработал, и
            // песочница Android задана. Без этого конфиг читался по
            // desktop-фолбэку и автозапуск молча не срабатывал (04.12.2026).
            if !is_startup_event(event) || !STARTUP.claim() {
                return;
            }
            // Стартовая работа НЕ на event-loop потоке: tauri держит
            // `plugins.lock()` на всё время рассылки on_event (app.rs:2812),
            // а `data_dir_for` на Android зовёт `app.path().app_data_dir()` —
            // блокирующий JNI-раундтрип на main thread. Main thread в этот
            // момент ждёт тот же `plugins.lock()` в onPageLoading → дедлок и
            // ANR с чёрным экраном (20.12.2026, v26.12.9). Фоновый поток
            // снимает lock-порядок: plugins.lock() больше не удерживается
            // во время ожидания main thread.
            let handle = app.clone();
            let spawned = std::thread::Builder::new()
                .name("cloud-routers-startup".to_string())
                .spawn(move || {
                    router::config::migrate_legacy_config(&handle);
                    spawn_startup_tasks(&handle);
                });
            if let Err(e) = spawned {
                log::warn!("cloud-routers: стартовый поток не создан: {}", e);
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_status,
            commands::install_or_update,
            commands::reinstall,
            commands::ensure_started,
            commands::stop,
            commands::set_router_dir,
            commands::set_start_on_launch,
            commands::set_auto_update,
            commands::get_combos,
            commands::set_api_key,
            commands::open_dashboard,
            commands::chat_completion,
            commands::chat_completion_content,
            commands::cancel_chat_completion,
            commands::check_router_update,
            commands::list_gateway_versions,
            commands::rollback_gateway,
        ])
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Стартовая работа обязана выполниться РОВНО ОДИН раз: `on_event` зовётся
    /// на каждое событие event loop, а автозапуск порождает поток на роутер.
    /// Без защёлки шлюз пытались бы стартовать на каждый кадр окна.
    #[test]
    fn startup_latch_claims_exactly_once() {
        let latch = StartupLatch::new();
        assert!(latch.claim(), "первый вызов обязан выиграть защёлку");
        for i in 0..1000 {
            assert!(!latch.claim(), "вызов {} не должен выигрывать повторно", i);
        }
    }

    /// Защёлка потокобезопасна: гонка нескольких потоков (события могут
    /// прийти с разных потоков event loop) обязана дать РОВНО одного
    /// победителя — иначе автозапуск выполнился бы дважды.
    #[test]
    fn startup_latch_is_race_safe() {
        use std::sync::Arc;
        let latch = Arc::new(StartupLatch::new());
        let winners = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let latch = latch.clone();
            let winners = winners.clone();
            handles.push(std::thread::spawn(move || {
                if latch.claim() {
                    winners.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for h in handles {
            h.join().expect("поток защёлки не должен паниковать");
        }
        assert_eq!(
            winners.load(Ordering::SeqCst),
            1,
            "победитель защёлки обязан быть ровно один"
        );
    }

    /// Стартовая работа привязана именно к `Ready`: Tauri зовёт setup хоста
    /// в обработчике `RuntimeRunEvent::Ready` и только ПОСЛЕ этого рассылает
    /// событие плагинам. Если привязать к другому событию (`MainEventsCleared`,
    /// `WindowEvent`, …), порядок снова станет негарантированным.
    #[test]
    fn startup_is_bound_to_ready_event() {
        assert!(is_startup_event(&tauri::RunEvent::Ready));
        assert!(!is_startup_event(&tauri::RunEvent::MainEventsCleared));
        assert!(!is_startup_event(&tauri::RunEvent::Exit));
        assert!(!is_startup_event(&tauri::RunEvent::Resumed));
    }
}
