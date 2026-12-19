//! Управление процессом собственного шлюза (`cloud-routers-gateway`).
//!
//! ## Отличие от `router::process` (node-роутеры)
//!
//! | | node-роутер | наш шлюз |
//! |---|---|---|
//! | Что запускается | `node.exe` + JS-файл | один бинарь |
//! | Путь | `<dir>/runtime/node.exe`, `<dir>/dist/…` | `<dir>/cloud-routers-gateway.exe` |
//! | Логи | `server.log` рядом с роутером | `<data_dir>/gateway.log` |
//! | Как найти «свой» процесс | сверка exe с `node.exe` | сверка exe с бинарём шлюза |
//!
//! ## Безопасность остановки
//!
//! [`stop_server`] **обязан** сверить исполняемый файл целевого pid с бинарём
//! шлюза и только потом вызывать `taskkill`. Без сверки испорченный
//! `server.json` (или pid, переиспользованный ОС) привёл бы к убийству
//! постороннего процесса — вплоть до работающего приложения-хоста. Правило
//! жёсткое: нет подтверждения — нет kill. Тест
//! `refuses_to_kill_process_with_foreign_exe` это фиксирует.
//!
//! ## Жизненный цикл
//!
//! Шлюз запускается **отсоединённым** (`DETACHED_PROCESS`) и переживает
//! закрытие приложения-хоста: он обслуживает внешние IDE, которые работают
//! независимо. Поэтому `reconcile` на старте хоста шлюз **не убивает**, а
//! принимает в работу — и предупреждает, если версия устарела.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tauri::AppHandle;

use crate::commands::RouterId;
use crate::router::config::{self, RouterConfig};
use crate::router::gateway_installer::BuildInfo;
use crate::router::process::{kill_pid_tree, pid_alive, port_open, wait_port, GatewayState};

/// Сколько ждём готовности порта после запуска бинаря.
const START_TIMEOUT: Duration = Duration::from_secs(25);

/// Сколько ждём самозавершения шлюза после HTTP-остановки (`try_http_shutdown`).
const HTTP_STOP_WAIT: Duration = Duration::from_secs(3);

/// Сколько максимум ждём завершения текущих запросов при обновлении на ходу.
///
/// Число — не таймаут качества, а потолок ожидания: генерация в IDE идёт
/// минутами, и 10 минут покрывают типичный ответ. Обновление, которое не
/// уложилось, НЕ обрывает запросы: оно возвращает ошибку, снимает drain и
/// оставляет шлюз работать — пользователь повторит обновление позже.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(600);

/// Период опроса счётчика активных запросов при drain.
const DRAIN_POLL: Duration = Duration::from_millis(250);

/// Исход запроса на graceful-drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainOutcome {
    /// Приём новых запросов закрыт, активных не осталось — можно останавливать.
    Drained,
    /// Старая версия шлюза не знает `/api/drain` (404). Ждать нечего; остановка
    /// оборвёт текущие запросы. Это происходит ровно один раз — при обновлении
    /// с версии, где drain ещё не было.
    Unsupported,
}

/// Начать drain и дождаться, пока не останется активных прокси-запросов.
///
/// Контракт обновления «на ходу»: уже начатые ответы дорабатывают, новым
/// клиентам шлюз отвечает `503 gateway_updating` + `Retry-After`. Хост обязан
/// дождаться нуля, а не останавливать процесс сразу: иначе текущая генерация
/// оборвётся, ради чего обновление и переделывалось.
///
/// `Err` — НЕ сигнал «продолжай остановку»: вызывающий обязан отменить drain
/// (`cancel_drain`) и не перезапускать шлюз.
pub fn drain_gateway(
    port: u16,
    timeout: Duration,
    progress: &mut dyn FnMut(usize),
) -> Result<DrainOutcome, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(2000))
        .build()
        .map_err(|e| format!("шлюз: HTTP-клиент drain не собрался: {}", e))?;
    let base = format!("http://127.0.0.1:{}", port);

    match client.post(format!("{}/api/drain", base)).send() {
        Ok(resp) if resp.status().is_success() => {}
        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
            log::warn!(
                "🔄 шлюз: версия не поддерживает обновление на ходу (нет /api/drain) — \
                 обновляемся старым способом, текущие запросы будут прерваны"
            );
            return Ok(DrainOutcome::Unsupported);
        }
        Ok(resp) => {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(format!(
                "шлюз отказал в graceful-drain: HTTP {} {}",
                status,
                body.chars().take(200).collect::<String>().trim()
            ));
        }
        Err(e) => return Err(format!("шлюз не принял graceful-drain: {}", e)),
    }

    let started = std::time::Instant::now();
    loop {
        let inflight = match client.get(format!("{}/api/drain", base)).send() {
            Ok(resp) => {
                let text = resp
                    .text()
                    .map_err(|e| format!("шлюз: статус drain не прочитан: {}", e))?;
                let value: serde_json::Value = serde_json::from_str(&text)
                    .map_err(|e| format!("шлюз: статус drain не разобран ({}): {}", e, text))?;
                value.get("inflight").and_then(|v| v.as_u64()).unwrap_or(0) as usize
            }
            Err(e) => {
                return Err(format!(
                    "шлюз перестал отвечать во время обновления: {}. Обновление отменено, \
                     шлюз не останавливался.",
                    e
                ))
            }
        };
        progress(inflight);
        if inflight == 0 {
            log::info!("🔄 шлюз: drain завершён — активных запросов нет");
            return Ok(DrainOutcome::Drained);
        }
        if started.elapsed() >= timeout {
            return Err(format!(
                "за {} сек не завершились текущие запросы ({} в работе). Обновление отменено: \
                 запросы не оборваны, шлюз работает. Повторите, когда ответы завершатся.",
                timeout.as_secs(),
                inflight
            ));
        }
        std::thread::sleep(DRAIN_POLL);
    }
}

/// Отменить drain (обновление не состоялось): шлюз снова принимает запросы.
///
/// Best-effort: если процесс уже остановлен, отменять нечего. Ошибка только
/// логируется — она не должна перекрывать исходную причину отказа обновления.
pub fn cancel_drain(port: u16) {
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(1500))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            log::warn!("шлюз: HTTP-клиент отмены drain не собрался: {}", e);
            return;
        }
    };
    match client
        .post(format!("http://127.0.0.1:{}/api/drain/cancel", port))
        .send()
    {
        Ok(resp) if resp.status().is_success() => {
            log::info!("🔄 шлюз: drain отменён, приём запросов возобновлён")
        }
        Ok(resp) => log::warn!(
            "шлюз: отмена drain вернула HTTP {} (возможно, процесс уже остановлен)",
            resp.status()
        ),
        Err(e) => log::warn!("шлюз: отмена drain не доставлена: {}", e),
    }
}

/// HTTP-самозавершение: просим шлюз завершить **сам себя**.
///
/// Задача «убить чужой процесс» на Windows упирается в политику
/// TerminateProcess: процесс, созданный повышенным (админским) хостом, нельзя
/// остановить из не-повышенного — реальный кейс 22.10.26 (pid старой копии,
/// taskkill «Отказано в доступе» ×3, журналы dev-сессии). Задача «процесс сам
/// себя закрывает» этих прав не требует, поэтому HTTP-остановка — первый шаг,
/// а `taskkill` остаётся запасом на зависший процесс.
fn try_http_shutdown(port: u16) -> bool {
    let url = format!("http://127.0.0.1:{port}/api/shutdown");
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(1500))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            log::warn!(
                "🛑 шлюз: HTTP-клиент остановки не собрался ({}), дальше taskkill",
                e
            );
            return false;
        }
    };
    match client.post(&url).send() {
        Ok(resp) => {
            log::info!(
                "🛑 шлюз: команда самозавершения доставлена ({})",
                resp.status()
            );
            true
        }
        Err(e) => {
            log::warn!(
                "🛑 шлюз: самозавершение не принято/не доставлено ({}), дальше taskkill",
                e
            );
            false
        }
    }
}

/// Флаги `CreateProcess` для лончера `cmd` (см. [`gateway_launch_args`]).
///
/// * `CREATE_NO_WINDOW` (0x08000000) — не мигать чёрным окном консоли.
///
/// `DETACHED_PROCESS` здесь НЕ нужен и обманчив: он отвязывает только консоль,
/// а родство в таблице процессов Windows (`InheritedFromUniqueProcessId`)
/// оставляет прежним. Именно из-за этого `taskkill /T` по хосту доставал до
/// шлюза и убивал его (инцидент 27.11.2026). Живучесть даёт не флаг, а то, что
/// лончер завершается сразу и шлюз остаётся сиротой — см. [`gateway_launch_args`].
#[cfg(windows)]
const LAUNCHER_FLAGS: u32 = 0x08000000;

/// Аргументы запуска шлюза ЧЕРЕЗ ЛОНЧЕР `cmd /C start "" /B …`.
///
/// ## Зачем лончер, а не прямой `spawn`
///
/// Контракт плагина: шлюз переживает закрытие приложения-хоста (он обслуживает
/// внешние IDE). Прямой `Command::new(exe).spawn()` делает шлюз РЕБЁНКОМ хоста,
/// и тогда `taskkill /T` по хосту убивает и шлюз — ровно это случилось
/// 27.11.2026 при сборке установщика (`killApp` в rust-build-toolkit).
///
/// `cmd /C start "" /B <exe>` запускает процесс и **немедленно выходит**, поэтому
/// `ParentProcessId` шлюза указывает на мёртвый pid. Обход дерева процессов
/// (`taskkill /T`, «завершить дерево» в диспетчере задач) на мёртвом родителе
/// останавливается и до шлюза не доходит.
///
/// `/B` — без нового окна консоли. Поток вывода при этом НАСЛЕДУЕТСЯ от лончера,
/// поэтому `stdout`/`stderr`, переданные лончеру, продолжают работать
/// (проверено экспериментом: лог пишется полностью при мёртвом лончере).
///
/// Пустой элемент — заголовок окна: `start` съедает первый аргумент в кавычках
/// как title, и без него путём оказался бы сам exe.
pub(crate) fn gateway_launch_args(exe: &Path, data_dir: &Path, port: u16) -> Vec<String> {
    vec![
        "/C".to_string(),
        "start".to_string(),
        String::new(),
        "/B".to_string(),
        exe.to_string_lossy().into_owned(),
        "--data-dir".to_string(),
        data_dir.to_string_lossy().into_owned(),
        "--port".to_string(),
        port.to_string(),
    ]
}

/// Папка установки нашего шлюза.
///
/// По умолчанию — каталог плагина (`APPDATA/cloud-routers/gateway`), общий для
/// всех проектов. Именно общий, а не папка приложения: процесс шлюза один на
/// машину, и папка с его бинарём обязана совпадать у всех, иначе сверка «свой
/// pid / чужой» (`stop_server`, `gateway_state`) откажется работать во втором
/// проекте. Переопределяется ключом `cloud_routers.gateway.dir` в конфиге
/// плагина — как и у остальных роутеров.
pub fn router_dir(app: &AppHandle, router_id: RouterId) -> PathBuf {
    config::router_dir(app, router_id)
}

/// Путь к бинарю шлюза (`<dir>/cloud-routers-gateway.exe`).
pub fn gateway_exe(dir: &Path) -> PathBuf {
    let name = match crate::spec::RouterId::ALL
        .iter()
        .find(|r| r.is_native_gateway())
        .and_then(|r| r.gateway_exe_file())
    {
        Some(n) => n,
        None => "cloud-routers-gateway",
    };
    dir.join(format!("{}.exe", name))
}

/// Прочитать запись о процессе шлюза (pid/порт/версия).
pub fn read_record(data_dir: &Path) -> Option<config::ServerRecord> {
    config::read_server_record(data_dir)
}

/// Версия для показа в панели: живой `server_record` приоритетнее запомненной
/// при установке `RouterConfig.installed_version` (конфиг может отстать, если
/// процесс заменён свежим бинарём). При остановке рекорд затёрт — остаётся
/// конфиг; если и его нет, показывает `None` (build_status сам решает, спавнить
/// ли `--version` — side-effect, поэтому в чистую функцию не входит).
///
/// Чистая формула выделена отдельно ради тестов (`stopped_status_shows_installed_
/// version` в commands.rs).
pub fn display_version(rec_version: Option<String>, installed: Option<String>) -> Option<String> {
    rec_version.or(installed)
}

/// Ответ ли `/v1/models` наш шлюз: значит, процесс жив и отвечает.
///
/// `401`/`403` тоже считаются «жив» — как и в `client::is_healthy`: сервер
/// есть, просто требует авторизацию.
fn gateway_answers(base_url: &str) -> bool {
    let url = format!("{}/v1/models", base_url.trim_end_matches('/'));
    let Ok(c) = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
    else {
        return false;
    };
    match c.get(&url).send() {
        Ok(resp) => {
            let s = resp.status();
            s.is_success()
                || s == reqwest::StatusCode::UNAUTHORIZED
                || s == reqwest::StatusCode::FORBIDDEN
        }
        Err(_) => false,
    }
}

/// Запустить шлюз, если он ещё не работает. Возвращает pid (0 — уже был запущен).
pub fn start_server(
    app: &AppHandle,
    router_id: RouterId,
    cfg: &RouterConfig,
) -> Result<u32, String> {
    let port = cfg.port_or_default(router_id);
    let dir = router_dir(app, router_id);
    let data_dir = config::router_data_dir(app, router_id);
    let base_url = cfg.base_url(router_id);

    if port_open(port, Duration::from_millis(400)) {
        if gateway_answers(&base_url) {
            log::info!("🟢 {} уже запущен на порту {}", router_id, port);
            return Ok(0);
        }
        // Порт занят, но наш шлюз не отвечает: чужой процесс или наш битый.
        return Err(format!(
            "Порт {} занят, но шлюз на нём не отвечает. Остановите посторонний процесс или смените порт.",
            port
        ));
    }

    let exe = gateway_exe(&dir);
    if !exe.exists() {
        return Err(format!(
            "Установите {} (нет файла {}).",
            router_id,
            exe.display()
        ));
    }

    // Запуск через лончер `cmd /C start "" /B …`: шлюз обязан переживать
    // закрытие хоста, а прямой spawn делает его ребёнком хоста (см.
    // [`gateway_launch_args`] — там же разбор инцидента 27.11.2026).
    //
    // Каталог данных: порт передаём явно, чтобы не зависеть от того, что новый
    // экземпляр успел прочитать конфиг (он может подниматься поверх старого при
    // самоперезапуске).
    let mut cmd = std::process::Command::new("cmd");
    cmd.args(gateway_launch_args(&exe, &data_dir, port))
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(log_stdio(&data_dir))
        .stderr(log_stdio(&data_dir));

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(LAUNCHER_FLAGS);
    }

    log::info!(
        "🚀 Запуск {}: {} (data_dir={}, порт={})",
        router_id,
        exe.display(),
        data_dir.display(),
        port
    );
    // Лончер выходит сразу после `start`, поэтому его pid — НЕ pid шлюза.
    // pid шлюза берём из `server.json`, который бинарь пишет сам при старте
    // (`crates/gateway/src/main.rs:190`, `std::process::id()`).
    cmd.spawn()
        .map_err(|e| format!("Не удалось запустить {}: {}", router_id, e))?;

    let pid = if wait_port(port, START_TIMEOUT) {
        config::read_server_record(&data_dir)
            .map(|r| r.pid)
            .unwrap_or(0)
    } else {
        log::warn!(
            "⚠️ {} не открыл порт {} за {} сек",
            router_id,
            port,
            START_TIMEOUT.as_secs()
        );
        0
    };
    if pid != 0 {
        // Запись уже написана самим бинарём; здесь только фиксируем в логе,
        // что связка «порт ↔ pid» сошлась (иначе панель покажет «не запущен»).
        log::info!("{}: шлюз жив (pid {}, порт {})", router_id, pid, port);
    }
    Ok(pid)
}

/// Поток для журнала шлюза: `<data_dir>/gateway.log` или «в никуда».
///
/// Файл обрезается при каждом старте: журнал сессионный, а не архивный
/// (правило `core_rules.md` §2.5.1). Полный лог остаётся в этом же файле и не
/// дублируется в лог приложения — два файла об одном событии были бы двумя
/// правдами.
///
/// Возвращается [`Stdio`], а не `File`, потому что `Stdio::null()` — единственный
/// вариант, работающий всегда. Если журнал недоступен (нет прав на папку, файл
/// держит антивирус), шлюз всё равно должен стартовать: ломать
/// функциональность из-за второстепенной функции нельзя.
fn log_stdio(data_dir: &Path) -> std::process::Stdio {
    let path = cloud_routers_core::store::log_path(data_dir);
    match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)
    {
        Ok(file) => std::process::Stdio::from(file),
        Err(e) => {
            log::warn!(
                "не удалось открыть {} для журнала шлюза ({}); вывод будет потерян",
                path.display(),
                e
            );
            std::process::Stdio::null()
        }
    }
}

/// Остановить шлюз с проверкой результата.
///
/// Убивает **только** процесс, чей исполняемый файл совпадает с бинарём
/// шлюза. Совпадение проверяется по-прежнему — см. предупреждение в заголовке
/// модуля.
///
/// Контракт — тот же, что у node-роутеров (`process::stop_server`): успех
/// подтверждается закрытием порта, при неудаче запись НЕ стирается и
/// возвращается `Err`. Всегда-`Ok` без проверки означал бы ложный «остановлен»
/// при живом процессе — тот же класс лжи, что чинился у node-роутеров.
pub fn stop_server(dir: &Path, port: u16, data_dir: &Path) -> Result<(), String> {
    let Some(rec) = config::read_server_record(data_dir) else {
        log::info!(
            "cloud-routers: у шлюза нет server.json — нечего останавливать (порт {})",
            port
        );
        return Ok(());
    };
    if rec.pid == 0 {
        // Запись без pid — мусор (так пишется, когда процесс не успел стартовать).
        // Убираем её, иначе статус вечно показывал бы «установлен, но не
        // запущен», хотя на самом деле запускать нечего.
        config::clear_server_record(data_dir);
        return Ok(());
    }
    if !pid_alive(rec.pid) {
        log::info!("🧹 шлюз уже не жив (pid {}), убираем запись", rec.pid);
        config::clear_server_record(data_dir);
        return Ok(());
    }
    let exe = gateway_exe(dir);
    if !crate::router::process::process_exe_matches(rec.pid, &exe) {
        // Ключевая защита: pid из файла может принадлежать чему угодно.
        // Убивать наугад нельзя — под удар попадёт чужой процесс, возможно
        // приложение-хост.
        //
        // Сверка идёт с `dir`, а не с папкой по умолчанию: пользователь мог
        // перенести установку через «Изменить путь», и сверка с дефолтом
        // заставила бы отказаться убивать собственный шлюз.
        //
        // Исключение — протухшая запись с переиспользованным pid (реальный
        // кейс 25.10.2026: шлюз умер, его pid 32884 отошёл браузеру thorium).
        // Живой шлюз ВСЕГДА слушает свой порт; если порт свободен, нашего
        // шлюза нет в принципе, и записью в чужой живой процесс является
        // мусор, а не сирота — сирота держал бы порт. Чистим и считаем
        // остановку успешной: удалять чужой процесс всё равно не требуется.
        // Порт занят, но не нами — прежний отказ без снятия записи.
        if !port_open(port, Duration::from_millis(200)) {
            config::clear_server_record(data_dir);
            log::warn!(
                "🧹 запись шлюза указывала на pid {}, но это не наш бинарь, и порт {} свободен \
                 — pid переиспользован ОС, запись протухла и убрана",
                rec.pid,
                port
            );
            return Ok(());
        }
        // Запись при этом НЕ снимается: pid жив, и снеся её, мы оставили бы
        // процесс-сироту — записи нет, останавливать нечем, статус врёт. Раньше
        // запись стиралась, и шлюз, запущенный ДРУГИМ проектом (папка у него
        // своя), становился неуправляемым навсегда. Теперь запись переживает
        // отказ, и как только пользователь освободит порт, следующая проверка
        // уберёт её сама (см. ветку «pid не жив» выше).
        log::warn!(
            "🚫 pid {} не принадлежит бинарю шлюза ({}). Остановка пропущена, запись оставлена.",
            rec.pid,
            exe.display()
        );
        return Err(format!(
            "Порт {} держит чужой процесс (pid {}), не шлюз. Остановите его или смените порт.",
            port, rec.pid
        ));
    }
    log::info!("🛑 Остановка шлюза (pid {})", rec.pid);

    // Порт уже свободен (умер сам) — фиксируем успех без kill.
    if !port_open(port, Duration::from_millis(200)) {
        config::clear_server_record(data_dir);
        log::info!("✅ шлюз остановлен (порт {} уже свободен)", port);
        return Ok(());
    }

    // Первый шаг — самозавершение по HTTP: elevated-процесс всегда может
    // закрыть сам себя, политика TerminateProcess на этот путь не влияет.
    // taskkill ниже остаётся запасом на зависший/неответивший процесс.
    if try_http_shutdown(port) && crate::router::process::wait_port_closed(port, HTTP_STOP_WAIT) {
        config::clear_server_record(data_dir);
        log::info!(
            "✅ шлюз сам завершился по HTTP-остановке (порт {} закрыт)",
            port
        );
        return Ok(());
    }
    log::warn!(
        "шлюз не завершился сам (pid {}), принудительное завершение",
        rec.pid
    );

    let report = kill_pid_tree(rec.pid);
    if !report.succeeded {
        log::warn!("шлюз: kill pid {} не удался: {}", rec.pid, report.detail);
    }
    if crate::router::process::wait_port_closed(port, crate::router::process::STOP_WAIT) {
        config::clear_server_record(data_dir);
        log::info!("✅ шлюз остановлен (порт {} закрыт)", port);
        Ok(())
    } else {
        log::warn!(
            "⚠️ шлюз: порт {} не закрылся за {} сек (pid {} жив)",
            port,
            crate::router::process::STOP_WAIT.as_secs(),
            rec.pid
        );
        Err(format!(
            "Шлюз не остановился за {} сек: порт {} остался открыт (pid {} жив{}). Повторите остановку или убейте процесс вручную.",
            crate::router::process::STOP_WAIT.as_secs(),
            port,
            rec.pid,
            if report.succeeded { "" } else { "; kill тоже отказал" }
        ))
    }
}

/// Состояние шлюза для UI (без поднятия сервера).
///
/// `install_dir` сверяется с исполняемым файлом процесса: только так «наш» шлюз
/// отличается от постороннего процесса, случайно занявшего тот же порт. Без
/// сверки UI написал бы «активен» для чужого процесса.
pub fn gateway_state(port: u16, install_dir: &Path, data_dir: &Path) -> GatewayState {
    if !port_open(port, Duration::from_millis(400)) {
        return GatewayState::NotListening;
    }
    if let Some(rec) = config::read_server_record(data_dir) {
        if pid_alive(rec.pid) {
            let exe = gateway_exe(install_dir);
            if crate::router::process::process_exe_matches(rec.pid, &exe) {
                return GatewayState::OursRunning;
            }
            // pid жив, но это не наш бинарь: запись устарела или подменена.
            // Считаем порт занятым посторонним — иначе UI предложил бы «Запустить»
            // поверх чужого процесса.
            return GatewayState::ForeignOccupant(rec.pid);
        }
    } else if let Some(pid) = crate::router::process::listener_pid(port) {
        // При self-restart старый шлюз мог стереть запись уже слушающего
        // преемника (инцидент 14.12.2026). Восстанавливаем её по ФАКТИЧЕСКОМУ
        // владельцу порта, а не подменяем статус «порт открыт = наш шлюз»:
        // exe обязан совпадать с нашей установленной копией. Тот же паттерн
        // recovery уже применяется к node-роутерам в process::start_server.
        if gateway_exe(install_dir).exists()
            && pid_alive(pid)
            && crate::router::process::process_exe_matches(pid, &gateway_exe(install_dir))
        {
            config::write_server_record(data_dir, pid, port, None);
            log::info!(
                "cloud-routers: server.json восстановлен по владельцу порта {} (pid {})",
                port,
                pid
            );
            return GatewayState::OursRunning;
        }
    }
    GatewayState::ForeignOccupant(0)
}

/// Разбор комбо нашего шлюза **из конфига**, без запуска сервера.
///
/// Хост вызывает `get_combos` для каждого роутера при открытии настроек.
/// У node-роутеров это требует живого сервера, у шлюза достаточно прочитать
/// `gateway.json`: тот же список вернула бы его `/api/combos`. Источник тот
/// же (`cloud-routers-core`), поэтому расхождение между тем, что показали
/// настройки, и тем, что отдаёт сервер, невозможно по построению.
pub fn read_combos_from_config(
    app: &AppHandle,
    router_id: RouterId,
) -> Result<Vec<crate::router::combos::ComboInfo>, String> {
    let data_dir = config::router_data_dir(app, router_id);
    let cfg = cloud_routers_core::load_config(&data_dir);
    // Один построитель списка с сервером: и пользовательские связки, и
    // per-provider комбо — иначе настройки показали бы одно, а сервер другое.
    let combos = cloud_routers_core::models::list_all_combos(&cfg);
    if combos.is_empty() {
        return Err(format!(
            "У шлюза нет комбо: добавьте провайдера с ключом и нажмите «Обновить модели» (кнопка «Открыть Web UI»)."
        ));
    }
    Ok(combos
        .into_iter()
        .map(|c| crate::router::combos::ComboInfo {
            name: c.name,
            kind: Some(c.kind),
            models: c.models,
        })
        .collect())
}

/// Привести состояние шлюза к актуальному на старте хоста.
///
/// В отличие от node-роутеров, шлюз здесь **не убивается**: он переживает
/// закрытие приложения, и это его raison d'être. Вместо этого проверяем версию:
/// если работает бинарь из прошлой сборки, пользователь узнаёт об этом
/// прямо, а не обнаружит странности в поведении.
pub fn reconcile(app: &AppHandle, router_id: RouterId) {
    let data_dir = config::router_data_dir(app, router_id);
    let Some(rec) = config::read_server_record(&data_dir) else {
        return;
    };
    if !pid_alive(rec.pid) {
        config::clear_server_record(&data_dir);
        return;
    }
    log::info!(
        "cloud-routers: шлюз уже работает (pid {}) на порту {}",
        rec.pid,
        rec.port
    );
    let Some(running) = rec.version.as_deref() else {
        return;
    };
    // Сверяем работающий процесс с бинарём НА ДИСКЕ, а не с версией плагина:
    // `CARGO_PKG_VERSION` (0.1.9) не имеет отношения к содержимому шлюза и
    // давал ложное «версии не совпадают» на каждом старте хоста.
    let dir = config::router_dir(app, router_id);
    let dest = gateway_exe(&dir);
    if !dest.is_file() {
        return;
    }
    let Ok(disk) = crate::router::gateway_installer::probe_info(&dest) else {
        log::warn!(
            "cloud-routers: бинарь на диске ({}) не отвечает — сверка версии пропущена",
            dest.display()
        );
        return;
    };
    if let Some(warning) = reconcile_version_warning(running, &disk) {
        log::warn!("{}", warning);
    }
}

/// Предупреждение о расхождении работающего процесса и файла на диске.
///
/// Чистая функция: одинаковый `content_id` — молчим (база хоста и время
/// сборки не важны), разный — говорим обе версии и что делать.
pub fn reconcile_version_warning(running: &str, disk: &BuildInfo) -> Option<String> {
    if cloud_routers_core::content_id(running) == disk.content_id {
        return None;
    }
    Some(format!(
        "⚠️ Работает шлюз версии {}, на диске установлена {} — перезапустите шлюз.",
        running, disk.version
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_exe_is_inside_router_dir() {
        let dir = PathBuf::from(r"D:\app\cloud_routers\gateway");
        let exe = gateway_exe(&dir);
        assert_eq!(exe.parent(), Some(dir.as_path()));
        assert_eq!(exe.file_name().expect("name"), "cloud-routers-gateway.exe");
    }

    #[test]
    fn reconcile_warning_compares_content_not_plugin_version() {
        let disk = BuildInfo {
            version: "26.12.7+c40d7df3".to_string(),
            host_base: Some("26.12.7".to_string()),
            content_id: "c40d7df3".to_string(),
            built_at_unix: Some(100),
            profile: Some("release".to_string()),
        };
        // Тот же код, другая база хоста — молчим (раньше сравнивали с 0.1.9
        // и пугали ложным «версии не совпадают» на каждом старте).
        assert_eq!(reconcile_version_warning("dev+c40d7df3", &disk), None);
        let warning = reconcile_version_warning("dev+9a40efc7", &disk).expect("расхождение");
        assert!(warning.contains("dev+9a40efc7"), "{warning}");
        assert!(warning.contains("26.12.7+c40d7df3"), "{warning}");
        assert!(!warning.contains("0.1.9"), "{warning}");
    }

    #[test]
    fn gateway_exe_name_comes_from_spec_not_hardcoded() {
        // Имя бинаря живёт в таблице роутеров. Здесь проверяем, что функция
        // реально читает оттуда, а не содержит своей копии строки.
        let spec_exe = crate::spec::RouterId::Gateway
            .gateway_exe_file()
            .expect("exe_file");
        assert!(gateway_exe(Path::new("D"))
            .to_string_lossy()
            .contains(spec_exe));
    }

    #[test]
    fn stop_without_server_record_is_a_noop() {
        // Нет записи → нечего останавливать. Важно: НЕ убиваем «случайный» pid.
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let data_dir =
            crate::router::test_scratch::scratch_dir(&format!("cr_gwproc_norecord_{}", seq));
        let install_dir =
            crate::router::test_scratch::scratch_dir(&format!("cr_gwproc_norecord_inst_{}", seq));
        let _ = std::fs::remove_dir_all(&data_dir);
        stop_server(&install_dir, 59999, &data_dir).expect("без записи — Ok"); // не должно паниковать
        assert!(!config::server_record_path(&data_dir).exists());
    }

    /// Ключевая гарантия безопасности: остановка **не убивает** процесс, чей
    /// исполняемый файл не совпадает с бинарём шлюза.
    ///
    /// Без этой проверки испорченный `server.json` (или переиспользованный ОС
    /// pid) привёл бы к `taskkill` постороннего процесса — вплоть до
    /// работающего приложения-хоста. Здесь pid принадлежит самому тестовому
    /// процессу, то есть заведомо не шлюзу: остановка обязана его пощадить.
    #[test]
    fn refuses_to_kill_process_with_foreign_exe() {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let data_dir =
            crate::router::test_scratch::scratch_dir(&format!("cr_gwproc_foreign_{}", seq));
        let install_dir =
            crate::router::test_scratch::scratch_dir(&format!("cr_gwproc_foreign_inst_{}", seq));
        std::fs::create_dir_all(&data_dir).expect("mkdir");

        let my_pid = std::process::id();
        config::write_server_record(&data_dir, my_pid, 59998, Some("test".into()));

        // Порт обязан быть ЗАНЯТ: сценарий теста — «порт держит чужой процесс».
        // Со свободным портом это легальная протухшая запись (см. тест
        // stale_record_with_reused_pid_and_free_port_is_cleared), а не отказ.
        let occupant =
            std::net::TcpListener::bind("127.0.0.1:59998").expect("порт занят под оккупанта");

        // Вызов обязан завершиться отказом, не убив тестовый процесс. Если бы
        // проверки не было, `taskkill /F /T /PID <наш pid>` оборвал бы весь прогон.
        // Отказ (а не молчаливый Ok) — чтобы кнопка показала ошибку, а не
        // «остановлено» при живом процессе.
        let err =
            stop_server(&install_dir, 59998, &data_dir).expect_err("чужой pid убивать нельзя");
        drop(occupant);
        assert!(
            err.contains("чужой"),
            "ошибка обязана называть причину: {}",
            err
        );

        // Запись остаётся: pid жив, и снеся её, мы превратили бы живой процесс
        // в сироту — записи нет, останавливать нечем, статус врёт. Убирается она
        // сама, когда pid перестанет жить (см. следующий тест).
        let rec = config::read_server_record(&data_dir);
        assert_eq!(
            rec.map(|r| r.pid),
            Some(my_pid),
            "запись о живом процессе обязана пережить отказ в остановке"
        );
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&install_dir);
    }

    /// Регресс 25.10.2026: шлюз умер, его pid переиспользовала ОС (реально —
    /// браузер thorium). Запись вела на чужой ЖИВОЙ процесс, порт шлюза был
    /// свободен. Старый код вечными попытками «остановить» чужой pid блокировал
    /// установку обновления. Теперь: чужой pid + свободный порт = запись мусор
    /// (живой шлюз всегда слушает порт), она убирается, остановка — Ok.
    #[test]
    fn stale_record_with_reused_pid_and_free_port_is_cleared() {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let data_dir =
            crate::router::test_scratch::scratch_dir(&format!("cr_gwproc_reusedpid_{}", seq));
        let install_dir =
            crate::router::test_scratch::scratch_dir(&format!("cr_gwproc_reusedpid_inst_{}", seq));
        let _ = std::fs::remove_dir_all(&data_dir);
        std::fs::create_dir_all(&data_dir).expect("mkdir");

        // Плежём запись на СВОЙ живой процесс (тестовый pid) — заведомо не шлюз,
        // как браузер в реальном кейсе. Порт фиксированно свободный (как 59998/59999
        // в соседних тестах).
        let my_pid = std::process::id();
        config::write_server_record(&data_dir, my_pid, 59997, Some("0.1.7".into()));

        stop_server(&install_dir, 59997, &data_dir).expect("свободный порт — останавливать нечего");
        assert!(
            !config::server_record_path(&data_dir).exists(),
            "протухшая запись обязана быть убрана, иначе установка обновления блокируется навсегда"
        );
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&install_dir);
    }

    #[test]
    fn stop_clears_record_when_pid_is_already_dead() {
        // Каталоги уникальны по счётчику: тесты идут в 4 потока, и общий
        // временный каталог приводил к взаимному удалению папок.
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let data_dir =
            crate::router::test_scratch::scratch_dir(&format!("cr_gwproc_deadpid_{}", seq));
        let install_dir =
            crate::router::test_scratch::scratch_dir(&format!("cr_gwproc_deadpid_inst_{}", seq));
        let _ = std::fs::remove_dir_all(&data_dir);
        std::fs::create_dir_all(&data_dir).expect("mkdir");
        // pid 0 — заведомо несуществующий, `pid_alive` вернёт false.
        config::write_server_record(&data_dir, 0, 20131, None);
        stop_server(&install_dir, 20131, &data_dir).expect("протухшая запись — Ok");
        assert!(
            !config::server_record_path(&data_dir).exists(),
            "запись о мёртвом процессе должна быть убрана, иначе статус будет врать"
        );
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&install_dir);
    }

    /// Шлюз обязан переживать закрытие хоста — это его raison d'être.
    ///
    /// Прямой `spawn` делал бы шлюз РЕБЁНКОМ хоста, и `taskkill /T` по хосту
    /// убивал бы его (инцидент 27.11.2026: сборка установщика убила работающий
    /// шлюз). Живучесть даёт лончер: `cmd /C start "" /B <exe>` выходит сразу,
    /// поэтому шлюз остаётся сиротой и обход дерева до него не доходит.
    ///
    /// `DETACHED_PROCESS` тут был бы ложной защитой: он отвязывает только
    /// консоль, а родство в таблице процессов не меняет.
    #[test]
    fn launch_args_go_through_a_short_lived_launcher() {
        let args = gateway_launch_args(
            Path::new(r"D:\app\gateway\cloud-routers-gateway.exe"),
            Path::new(r"C:\Users\u\AppData\Roaming\gateway"),
            20131,
        );

        assert_eq!(args[0], "/C", "лончер — cmd /C");
        assert_eq!(
            args[1], "start",
            "процесс запускает встроенная команда start"
        );
        assert_eq!(
            args[2], "",
            "пустой title: иначе start съест exe как заголовок окна"
        );
        assert_eq!(args[3], "/B", "без /B мигало бы окно консоли");
        assert_eq!(
            args[4], r"D:\app\gateway\cloud-routers-gateway.exe",
            "exe идёт сразу после /B"
        );
        assert_eq!(
            &args[5..],
            [
                "--data-dir",
                r"C:\Users\u\AppData\Roaming\gateway",
                "--port",
                "20131"
            ]
        );
    }

    /// Флаги лончера не должны содержать `DETACHED_PROCESS`: он не даёт
    /// живучести, но создаёт ложное впечатление защиты (см. тест выше).
    #[test]
    fn launcher_flags_do_not_pretend_to_detach_the_process() {
        #[cfg(windows)]
        {
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            assert_eq!(
                LAUNCHER_FLAGS & DETACHED_PROCESS,
                0,
                "DETACHED_PROCESS не отвязывает родство — живучесть даёт лончер, а не флаг"
            );
            assert_ne!(
                LAUNCHER_FLAGS & 0x0800_0000,
                0,
                "нужен CREATE_NO_WINDOW, иначе мигает консоль"
            );
        }
        #[cfg(not(windows))]
        {
            assert!(true, "проверка только для Windows");
        }
    }

    #[test]
    fn gateway_state_reports_not_listening_for_free_port() {
        let dir = crate::router::test_scratch::scratch_dir("cr_gwproc_state");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        // Порт 1 на loopback свободен у обычного пользователя.
        assert_eq!(gateway_state(1, &dir, &dir), GatewayState::NotListening);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Регресс 14.12.2026: record, удалённый старым экземпляром после
    /// self-restart, восстанавливается по реальному владельцу порта.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn recovery_listener_child() {
        let Some(port_file) = std::env::var_os("CR_GW_RECOVERY_PORT_FILE") else {
            return;
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let port = listener.local_addr().expect("addr").port();
        std::fs::write(&port_file, port.to_string()).expect("сообщить порт родителю");
        std::thread::sleep(Duration::from_secs(30));
    }

    /// Opt-in smoke на УЖЕ работающем шлюзе. Ничего не запускает и не убивает:
    /// единственный допустимый side effect — восстановить его server.json.
    /// Переменные — явный контракт именно живого процесса, а не установки теста.
    #[test]
    #[ignore]
    fn live_gateway_recovery_smoke() {
        let install = std::env::var_os("CR_LIVE_GATEWAY_INSTALL")
            .expect("CR_LIVE_GATEWAY_INSTALL — существующая папка установки");
        let data = std::env::var_os("CR_LIVE_GATEWAY_DATA")
            .expect("CR_LIVE_GATEWAY_DATA — существующий data-dir шлюза");
        let port = std::env::var("CR_LIVE_GATEWAY_PORT")
            .expect("CR_LIVE_GATEWAY_PORT")
            .parse::<u16>()
            .expect("port");
        let expected_pid = crate::router::process::listener_pid(port)
            .expect("тест разрешён только на работающем слушателе");
        let before = config::read_server_record(Path::new(&data));
        assert_eq!(
            gateway_state(port, Path::new(&install), Path::new(&data)),
            GatewayState::OursRunning
        );
        let after = config::read_server_record(Path::new(&data))
            .expect("боевой путь статуса обязан оставить PID живого шлюза");
        assert_eq!(after.pid, expected_pid);
        assert_eq!(after.port, port);
        assert!(
            before.is_none() || before.as_ref().map(|r| r.pid) == Some(expected_pid),
            "smoke не должен переназначать запись другому процессу"
        );
    }

    #[cfg(windows)]
    #[test]
    fn missing_record_is_restored_from_port_owner() {
        let data_dir = crate::router::test_scratch::scratch_dir("cr_gwproc_recovery");
        let install_dir = crate::router::test_scratch::scratch_dir("cr_gwproc_recovery_inst");
        let installed_exe = gateway_exe(&install_dir);
        std::fs::copy(
            std::env::current_exe().expect("current exe"),
            &installed_exe,
        )
        .expect("тестовый exe копируется под именем gateway");
        let port_file = data_dir.join("listener-port");
        // Исполняемый путь — не хеш binary. Поэтому listener именно СПАВНИТСЯ
        // из install_dir, как настоящий шлюз: сверка «наш процесс» честна.
        let mut child = std::process::Command::new(&installed_exe)
            .args([
                "--exact",
                "router::gateway_process::tests::recovery_listener_child",
                "--ignored",
            ])
            .env("CR_GW_RECOVERY_PORT_FILE", &port_file)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("listener из установленного gateway exe");
        let mut port = None;
        for _ in 0..50 {
            if let Ok(text) = std::fs::read_to_string(&port_file) {
                port = text.trim().parse::<u16>().ok();
                if port.is_some() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let port = port.expect("дочерний listener обязан сообщить порт");

        assert_eq!(
            gateway_state(port, &install_dir, &data_dir),
            GatewayState::OursRunning
        );
        assert_eq!(
            config::read_server_record(&data_dir).map(|r| (r.pid, r.port)),
            Some((child.id(), port)),
            "идентичность процесса восстановлена на диске, а не только в ответе UI"
        );

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&install_dir);
    }
}
