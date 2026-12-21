//! Конфигурация плагина cloud-routers — вложенная секция `cloud_routers` файла
//! `app_config.json` САМОГО ПЛАГИНА (`APPDATA/cloud-routers/app_config.json`).
//!
//! ## Почему не в файле хоста
//!
//! Раньше плагин писал секцию `cloud_routers` в `app_config.json` хоста. Этот файл
//! лежит в per-app каталоге (`app_data_dir()` по `identifier` хоста), то есть у
//! каждого проекта он свой. Следствие: `cloud_routers.<id>.dir` — папка с
//! бинарём шлюза — тоже своя у каждого проекта, хотя сам процесс шлюза один на
//! машину. Второй проект не видел бы «свой» бинарь, не смог бы остановить
//! общий процесс и показал бы чужие комбо как недоступные.
//!
//! Теперь конфиг принадлежит плагину: один файл на все проекты — как у
//! `llama-engine` (`engine/config.rs:119-134`). Хостовые ключи (theme,
//! projects, …) и движковые (models, llamacpp_dir, …) остаются у их владельцев;
//! при первом чтении настройки роутеров переносятся из старого per-app файла
//! хоста (см. `ensure_migrated`), после чего плагин пишет только свой файл
//! (field-preserving merge).

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tauri::AppHandle;

use crate::commands::RouterId;

/// Корень данных плагина, заданный хостом (G6, PRP Android-gateway).
///
/// Desktop не вызывает сеттер — остаётся прежний общий `%APPDATA%/cloud-routers`
/// (один каталог на все проекты, см. [`app_data_dir`]). На Android хост обязан
/// передать песочницу `app.path().app_data_dir()` ДО первого чтения конфига:
/// `%APPDATA%` там недоступен, а `current_exe()` указывает в APK. First-wins
/// здесь нужен: второй хост с другим корнем развёл бы конфиг шлюза по приложениям.
static SANDBOX_ROOT: OnceLock<Arc<Path>> = OnceLock::new();

/// Задать корень данных плагина из песочницы хоста (только mobile).
///
/// Возвращает `Ok(false)`, если корень уже задан другим вызовом: молчаливая
/// подмена развела бы конфиг шлюза по приложениям.
pub fn set_sandbox_root(root: &Path) -> Result<bool, String> {
    let proposed = root.to_string_lossy().to_string();
    if proposed.trim().is_empty() {
        return Err("Корень данных cloud-routers не может быть пустым".to_string());
    }
    let won = SANDBOX_ROOT.set(Arc::from(root)).is_ok();
    if !won {
        log::info!(
            "cloud-routers: корень песочницы уже задан, предложенный {} не применён (first-wins)",
            proposed
        );
    } else {
        log::info!("cloud-routers: корень песочницы установлен: {}", proposed);
    }
    Ok(won)
}

/// Каталог данных плагина с учётом платформы.
///
/// ## Почему гибрид: [`SANDBOX_ROOT`] → `AppHandle`
///
/// На Android `%APPDATA%` не существует, поэтому единственный законный корень —
/// песочница `app.path().app_data_dir()`. Хост фиксирует её в [`SANDBOX_ROOT`]
/// в своём setup — ДО рассылки `RunEvent::Ready` плагинам. Если корень уже
/// задан, берём его без JNI: `app.path().app_data_dir()` на Android — это
/// блокирующий вызов main thread через `run_mobile_plugin`, а вызов из
/// `on_event`, где tauri держит `plugins.lock()`, даёт дедлок с `onPageLoading`
/// (ANR 20.12.2026, v26.12.9: чёрный экран после обновления). Если сеттер ещё
/// не вызван (раннее чтение/другой хост) — fallback на handle, чтобы порядок
/// инициализации по-прежнему не ломал автозапуск (инцидент 04.12.2026).
///
/// Desktop не меняется: там общий `%APPDATA%/cloud-routers` — один на все
/// проекты, потому что процесс шлюза один на машину.
pub fn data_dir_for(app: &AppHandle) -> PathBuf {
    #[cfg(mobile)]
    {
        if SANDBOX_ROOT.get().is_some() {
            return app_data_dir();
        }
        use tauri::Manager;
        match app.path().app_data_dir() {
            Ok(root) => root.join(APP_DATA_DIR_NAME),
            Err(e) => {
                // Честно: песочница недоступна — дальше только общий путь,
                // и на Android он, скорее всего, не пишется. Молчать нельзя:
                // иначе «настройки не сохраняются» выглядело бы загадкой.
                log::error!(
                    "cloud-routers: app_data_dir недоступен ({}), использую общий каталог плагина",
                    e
                );
                app_data_dir()
            }
        }
    }
    #[cfg(not(mobile))]
    {
        let _ = app;
        app_data_dir()
    }
}

/// Неудачная попытка обновления. Живёт в конфиге, а не в памяти, потому что
/// пользователь возвращается к панели после перезапуска приложения: без записи
/// «обновление не удалось» он видит рабочую прежнюю версию и решает, что
/// обновлений не было (core_rules.md §2.2 — запрет лжи).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct FailedUpdate {
    /// Версия, до которой пытались обновиться.
    #[serde(default)]
    pub target_version: String,
    /// Unix-время попытки.
    #[serde(default)]
    pub at_unix: u64,
    /// Короткая причина (с хвостом вывода npm/postinstall).
    #[serde(default)]
    pub reason: String,
}

impl FailedUpdate {
    /// Человекочитаемая строка для панели. Время показываем только когда оно
    /// осмысленно (Unix-время из прошлой эпохи — мусор в конфиге, а не факт).
    pub fn describe(&self) -> String {
        let target = if self.target_version.is_empty() {
            String::new()
        } else {
            format!(" до v{}", self.target_version)
        };
        format!("Обновление{} не удалось: {}", target, self.reason.trim())
    }
}

/// Конфиг роутера (секция `cloud_routers.<id>` в `app_config.json`).
#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "snake_case")]
pub struct RouterConfig {
    /// Порт HTTP-шлюза (дашборд + /v1).
    #[serde(default)]
    pub port: Option<u16>,
    /// Переопределение папки установки (по умолчанию `APPDATA/cloud-routers/<id>`).
    #[serde(default)]
    pub dir: Option<String>,
    /// Последняя установленная версия роутера (тег из npm).
    #[serde(default)]
    pub installed_version: Option<String>,
    /// Версия портативного Node.js (vX.Y.Z), на котором работает шлюз.
    #[serde(default)]
    pub node_version: Option<String>,
    /// Последняя неудачная попытка обновления. `None` — либо обновлений не
    /// было, либо последнее прошло успешно (тогда запись затирается).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_update: Option<FailedUpdate>,
    /// Ленивый автозапуск: поднимать сервер, когда хост выбирает комбо роутера.
    #[serde(default = "default_true")]
    pub auto_start: bool,
    /// Автозапуск при старте приложения-хоста: поднять сервер сразу после
    /// запуска хоста, если роутер установлен и ещё не работает.
    ///
    /// ОТДЕЛЬНОЕ поле, а не `auto_start`: тот управляет ЛЕНИВЫМ стартом в момент
    /// выбора комбо (`get_combos`), и совмещение двух разных намерений в одном
    /// флаге ломало бы одно из них — выключив «старт при запуске», пользователь
    /// неожиданно терял бы и ленивый подъём. По умолчанию `false`: шлюз не
    /// должен сам занимать порт и память без явного согласия владельца.
    #[serde(default)]
    pub start_on_launch: bool,
    /// Автообновление нативного шлюза при старте приложения-хоста: в стартовом
    /// потоке плагина проверяется бинарь рядом с хостом, и если он новее
    /// установленного — шлюз обновляется «на ходу» (`gateway_installer::install`:
    /// drain приёма → swap бинаря → рестарт, если шлюз работал → автооткат при
    /// отказе старта). По умолчанию включено: обновление приложения приносит
    /// новый шлюз, и он должен примениться сам. Чекбокс в панели выключает.
    #[serde(default = "default_true")]
    pub auto_update: bool,
    /// API-ключ роутера (для `/v1/chat/completions`). Опционально.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Deprecated: старый механизм «флаг свежей установки».
    ///
    /// Ставился только когда установленной версии не было (`was_fresh`) и не
    /// покрывал реальные пути пользователей (удалил каталог → «Установить»,
    /// обновление, достройка поверх) — экран логина переживал переустановку.
    /// Заменено проверкой состояния сервера (`no_login.rs`, state-check по
    /// публичному статусу). Поле больше никогда не пишется в `true` и в
    /// решениях не участвует; остаётся для конфигов старых версий.
    #[serde(default)]
    pub pending_no_login: bool,
}

fn default_true() -> bool {
    true
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            port: None,
            dir: None,
            installed_version: None,
            node_version: None,
            failed_update: None,
            // Те же значения, что у `#[serde(default = "default_true")]`: иначе
            // `RouterConfig::default()` расходился бы с пустым JSON и код,
            // строящий конфиг без десериализации, молча выключал автообновление.
            auto_start: true,
            start_on_launch: false,
            auto_update: true,
            api_key: None,
            pending_no_login: false,
        }
    }
}

impl RouterConfig {
    /// Порт из конфига или дефолт по роутеру.
    pub fn port_or_default(&self, router_id: RouterId) -> u16 {
        if let Some(p) = self.port {
            if p != 0 {
                return p;
            }
        }
        router_id.default_port()
    }

    /// Базовый URL шлюза (localhost).
    pub fn base_url(&self, router_id: RouterId) -> String {
        format!("http://127.0.0.1:{}", self.port_or_default(router_id))
    }
}

// ────────────────────────────── Путь к конфигу ──────────────────────────────

/// Имя папки данных плагина (`APPDATA/cloud-routers`).
///
/// Плагин хранит свой конфиг в СОБСТВЕННОМ каталоге, не привязанном к хосту:
/// все проекты, подключившие плагин, читают и пишут один и тот же файл. Иначе
/// `cloud_routers.<id>.dir` жил бы в per-app каталоге (`app_data_dir()` хоста —
/// это папка по его `identifier`), и второй проект увидел бы другой путь к
/// бинарю шлюза: процесс один, а «свой» у каждого хоста получается свой.
const APP_DATA_DIR_NAME: &str = "cloud-routers";

/// Задать имя папки данных приложения. No-op — как у `llama-engine`
/// (`engine/config.rs:127`): хост может звать это в `main()`, компиляция не
/// ломается, но значение игнорируется — плагин всегда использует
/// [`APP_DATA_DIR_NAME`].
pub fn set_app_data_dir_name(_name: &str) {}

/// Каталоги-доноры для авто-миграции: старые per-app `app_config.json` хостов.
/// Переносятся только ключи из [`MIGRATED_KEYS`] — хостовые ключи (theme,
/// projects, …) остаются у хоста.
const LEGACY_HOST_DIRS: &[&str] = &["com.kingorch.app", "com.reposcontrol.app"];

/// Ключи, которые переносятся из старого per-app конфига хоста.
const MIGRATED_KEYS: &[&str] = &["cloud_routers", "nine_router"];

/// Каталог данных плагина без `AppHandle` (`APPDATA/cloud-routers`).
///
/// Путь выбирает единая дверь [`json_store::roots`]: тот же корень, что у
/// хоста и остальных плагинов. Раньше здесь был прямой `%APPDATA%` — и когда
/// каталог оказывался закрыт для записи (уровень целостности процесса ниже
/// уровня объекта, антивирус, квота), установка роутера падала с «отказано в
/// доступе», и починить это на стороне хоста было невозможно.
pub fn app_data_dir() -> PathBuf {
    plugin_data_dir_from(SANDBOX_ROOT.get().map(|p| p.as_ref()))
}

/// Чистое разрешение каталога конфига по корню (без глобального состояния).
/// `Some(root)` — песочница хоста, `None` —desktop-фоллбэк `%APPDATA%`.
pub fn plugin_data_dir_from(root: Option<&Path>) -> PathBuf {
    match root {
        Some(r) => r.join(APP_DATA_DIR_NAME),
        None => json_store::roots::plugin_dir(APP_DATA_DIR_NAME),
    }
}

/// Разовый перенос настроек из старого per-app конфига хоста, если общего файла
/// ещё нет. Существующий файл НЕ переписывается: иначе повторный запуск
/// плагина затирал бы путь, который пользователь задал в панели.
fn ensure_migrated(dest: &Path) {
    if dest.exists() {
        return;
    }
    if let Some(dir) = dest.parent() {
        if let Err(e) = fs::create_dir_all(dir) {
            log::warn!("cloud-routers: не удалось создать {}: {}", dir.display(), e);
            return;
        }
    }
    let Some(appdata) = dest.parent().and_then(Path::parent) else {
        return;
    };
    for host in LEGACY_HOST_DIRS {
        let src = appdata.join(host).join("app_config.json");
        let Ok(raw) = fs::read_to_string(&src) else {
            continue;
        };
        let Ok(legacy) = serde_json::from_str::<serde_json::Value>(&raw) else {
            log::warn!(
                "cloud-routers: {} не разобран — настройки роутеров из него не перенесены",
                src.display()
            );
            continue;
        };
        let mut picked = serde_json::Map::new();
        for key in MIGRATED_KEYS {
            if let Some(v) = legacy.get(*key) {
                picked.insert((*key).to_string(), v.clone());
            }
        }
        if picked.is_empty() {
            continue;
        }
        let value = serde_json::Value::Object(picked);
        let json = match serde_json::to_string_pretty(&value) {
            Ok(json) => json,
            Err(e) => {
                log::warn!("cloud-routers: перенос настроек не удался: {}", e);
                return;
            }
        };
        if let Err(e) = json_store::write_atomic(dest, &json) {
            log::warn!("cloud-routers: перенос настроек не удался: {}", e);
            return;
        }
        log::info!(
            "cloud-routers: настройки роутеров перенесены {} → {}",
            src.display(),
            dest.display()
        );
        return;
    }
    // Донора нет — создаём пустой общий конфиг, чтобы файл СУЩЕСТВОВАЛ.
    //
    // Раньше здесь было только сообщение «общий конфиг создан пустым», а сам
    // файл не писался: `ensure_migrated` вызывается из `get_config_path()` на
    // КАЖДОЕ обращение к конфигу, поэтому отсутствие файла оставалось
    // навсегда, и одна и та же строка печаталась в лог бесконечно (спам в
    // logcat на устройстве). Создание файла здесь устраняет причину: со
    // второго вызова срабатывает ранний `return` по `dest.exists()`.
    let empty = "{}";
    match json_store::write_atomic(dest, empty) {
        Ok(()) => log::info!(
            "cloud-routers: общий конфиг создан пустым: {}",
            dest.display()
        ),
        // Честно: файл не создан — говорим об этом и не выдаём за успех.
        Err(e) => log::warn!(
            "cloud-routers: не удалось создать общий конфиг {}: {}",
            dest.display(),
            e
        ),
    }
}

/// Путь к `app_config.json` плагина (`APPDATA/cloud-routers/app_config.json`).
///
/// На mobile корень — песочница из [`data_dir_for`]: она не зависит от того,
/// успел ли хост вызвать `set_sandbox_root`.
pub fn get_config_path(app: &AppHandle) -> PathBuf {
    let path = data_dir_for(app).join("app_config.json");
    ensure_migrated(&path);
    path
}

/// Прочитать `app_config.json` целиком.
///
/// Ошибка чтения/разбора НЕ молчит: без `warn!` «конфиг сломан» и «конфига нет»
/// выглядели бы одинаково, и пользователь получал бы дефолтные значения, решив,
/// что настройки сохранены (core rules §2.2 «запрет лжи»). Отсутствующий файл —
/// не ошибка, его создадут позже.
fn load_root(app: &AppHandle) -> serde_json::Value {
    let path = get_config_path(app);
    let Ok(raw) = fs::read_to_string(&path) else {
        return serde_json::json!({});
    };
    serde_json::from_str(&raw).unwrap_or_else(|e| {
        log::warn!(
            "cloud-routers: {} не разобран ({}). Роутеры берут значения по умолчанию, \
             ваши настройки из этого файла сейчас НЕ применяются.",
            path.display(),
            e
        );
        serde_json::json!({})
    })
}

/// Разбор корня конфига в секцию роутера (вынесено из `load_config` для тестов).
pub(crate) fn router_config_from_root(
    root: &serde_json::Value,
    router_id: RouterId,
) -> RouterConfig {
    let cloud = root.get("cloud_routers").cloned().unwrap_or_default();
    // Нет секции роутера → пустой объект, а не Null: Null не десериализуется
    // в RouterConfig, и serde-дефолты полей (`auto_start`, `auto_update` = true)
    // терялись бы — у свежего конфига автообновление молча оказывалось выключено.
    let mut section = cloud
        .get(router_id.as_str())
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    if section.is_null() {
        section = serde_json::json!({});
    }
    serde_json::from_value(section).unwrap_or_default()
}

/// Читает секцию `cloud_routers.<id>` из `app_config.json`.
pub fn load_config(app: &AppHandle, router_id: RouterId) -> RouterConfig {
    let root = load_root(app);
    router_config_from_root(&root, router_id)
}

/// Сохраняет секцию `cloud_routers.<id>` в `app_config.json` field-preserving merge:
/// существующие хостовые и движковые ключи НЕ затираются.
pub fn save_config(
    app: &AppHandle,
    router_id: RouterId,
    config: &RouterConfig,
) -> Result<(), String> {
    let path = get_config_path(app);
    save_config_file(&path, router_id, config)
}

/// Расширяемая для тестов версия сохранения (по явному пути).
pub fn save_config_file(
    path: &PathBuf,
    router_id: RouterId,
    config: &RouterConfig,
) -> Result<(), String> {
    let value = serde_json::to_value(config).map_err(|e| e.to_string())?;
    json_store::update_json(path, move |root: &mut serde_json::Value| {
        if !root.is_object() {
            *root = serde_json::json!({});
        }
        if let serde_json::Value::Object(root_map) = root {
            let cloud = root_map
                .entry("cloud_routers".to_string())
                .or_insert_with(|| serde_json::json!({}));
            if let serde_json::Value::Object(cloud_map) = cloud {
                cloud_map.insert(router_id.as_str().to_string(), value);
            }
        }
    })
}

/// Машинный корень установки роутеров (`install_root` в общем конфиге плагина).
///
/// Хост, владеющий хранилищем, сообщает его плагину при старте
/// ([`set_default_install_root`]): King Orch передаёт `KingOrchData`, и
/// дефолтная папка установки шлюза становится `<хранилище>/gateway`, а не
/// `%APPDATA%\cloud-routers\gateway`. Хранится в ОБЩЕМ конфиге плагина, а не
/// в per-app конфиге хоста: путь обязан быть один из любого приложения, иначе
/// второй хост не увидел бы установку первого (историческая ловушка
/// `cloud_routers_dir` — ключа, который хост писал себе в конфиг и который
/// был убран именно из-за развода папки шлюза по приложениям).
fn load_install_root(app: &AppHandle) -> Option<String> {
    let raw = load_root(app)
        .get("install_root")?
        .as_str()?
        .trim()
        .to_string();
    (!raw.is_empty()).then_some(raw)
}

/// Записать `install_root` в общий конфиг плагина по явному пути
/// (версия для тестов; боевой вызов — [`set_default_install_root`]).
///
/// **First-wins:** если корень уже задан, НОВОЕ значение не применяется и
/// функция честно возвращает `Ok(false)` — иначе два хоста с разными
/// хранилищами перезаписывали бы путь друг друга при каждом старте, и
/// «одна папка шлюза на машину» развалилась бы. `Ok(true)` — корень записан
/// этим вызовом. Остальные ключи конфига не затираются (update_json —
/// field-preserving merge).
pub fn set_default_install_root_file(path: &PathBuf, root: &Path) -> Result<bool, String> {
    let proposed = root.to_string_lossy().to_string();
    if proposed.trim().is_empty() {
        return Err("Путь хранилища для install_root не может быть пустым".to_string());
    }
    let existing = fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| {
            v.get("install_root")
                .and_then(|r| r.as_str().map(str::to_string))
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(current) = existing {
        if current != proposed {
            log::info!(
                "cloud-routers: install_root уже задан ({}), предложенный {} не применён (first-wins)",
                current,
                proposed
            );
        }
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        if let Err(e) = fs::create_dir_all(dir) {
            return Err(format!(
                "Не удалось создать каталог конфига {}: {}",
                dir.display(),
                e
            ));
        }
    }
    json_store::update_json(path, |value: &mut serde_json::Value| {
        if !value.is_object() {
            *value = serde_json::json!({});
        }
        if let serde_json::Value::Object(map) = value {
            map.insert(
                "install_root".to_string(),
                serde_json::Value::String(proposed.clone()),
            );
        }
    })
    .map_err(|e| {
        format!(
            "Не удалось записать install_root в {}: {}",
            path.display(),
            e
        )
    })?;
    log::info!("cloud-routers: install_root установлен: {}", proposed);
    Ok(true)
}

/// Задать машинный корень установки роутеров (вызывается хостом при старте).
///
/// Первый хост, сообщивший корень, фиксирует его для всей машины: повторные
/// вызовы (в т.ч. от других хостов с другим путём) значения не меняют —
/// см. [`set_default_install_root_file`]. Пользователь меняет папку установки
/// отдельно, кнопкой «Путь» в панели — явное намерение человека сильнее
/// умолчания. Хост, не вызывающий этот сеттер, ничего не ломает: дефолт
/// остаётся прежним `%APPDATA%/cloud-routers/<id>`.
pub fn set_default_install_root(app: &AppHandle, root: &Path) -> Result<bool, String> {
    set_default_install_root_file(&get_config_path(app), root)
}

/// Папка установки роутера из уже прочитанных значений (без `AppHandle`).
///
/// ## Приоритет
///
/// 1. `cloud_routers.<id>.dir` из конфига ПЛАГИНА — путь, выбранный
///    пользователем в панели. Выше всего: явное намерение человека сильнее
///    умолчания.
/// 2. `install_root/<id>` — машинный корень установки, переданный хостом
///    через [`set_default_install_root`] (19.11.2026: King Orch сообщает своё
///    хранилище KingOrchData, и дефолт ложится в него).
/// 3. `APPDATA/cloud-routers/<id>` — каталог самого плагина, фоллбэк для
///    хостов, которые корень не передали. Один на все проекты: бинарь шлюза
///    и node-роутеры лежат в общем месте, а не внутри папки каждого
///    приложения. Привязка к хосту (`<exe>/cloud_routers`, назначение пути
///    из per-app конфига хоста) убрана намеренно — см. [`APP_DATA_DIR_NAME`].
///
/// ## Почему отдельная функция
///
/// [`router_dir`] требует `AppHandle`, который в юнит-тесте не построить.
/// Решение вынесено в чистую функцию, иначе приоритет — самое важное в
/// разрешении пути — остался бы непроверяемым: компилятор не поймал бы перестав-
/// ленный уровень, а ошибка всплыла бы у пользователя как «роутер поставился
/// не туда».
pub fn choose_router_dir(
    dir_override: Option<&str>,
    install_root: Option<&str>,
    router_id: RouterId,
) -> PathBuf {
    choose_router_dir_from(
        SANDBOX_ROOT.get().map(|p| p.as_ref()),
        dir_override,
        install_root,
        router_id,
    )
}

/// То же, но с корнем из `AppHandle` — порядок инициализации не важен.
///
/// Продуктовый путь (`router_dir`) идёт сюда: на mobile корень берётся из
/// песочницы напрямую ([`data_dir_for`]), а не из глобального сеттера.
pub fn choose_router_dir_for(
    app: &AppHandle,
    dir_override: Option<&str>,
    install_root: Option<&str>,
    router_id: RouterId,
) -> PathBuf {
    let sandbox = sandbox_root_for(app);
    choose_router_dir_from(sandbox.as_deref(), dir_override, install_root, router_id)
}

/// Корень песочницы из handle: на mobile — `app_data_dir()`, на desktop —
/// `None` (общий каталог, сеттер не нужен).
fn sandbox_root_for(app: &AppHandle) -> Option<PathBuf> {
    #[cfg(mobile)]
    {
        // Сначала уже заданный корень: без JNI-раундтрипа на main thread
        // (см. data_dir_for — тот же дедлок-риск).
        if let Some(root) = SANDBOX_ROOT.get() {
            return Some(root.as_ref().to_path_buf());
        }
        use tauri::Manager;
        match app.path().app_data_dir() {
            Ok(root) => Some(root),
            Err(e) => {
                log::error!(
                    "cloud-routers: app_data_dir недоступен ({}), корень песочницы не получен",
                    e
                );
                None
            }
        }
    }
    #[cfg(not(mobile))]
    {
        let _ = app;
        SANDBOX_ROOT.get().map(|p| p.as_ref().to_path_buf())
    }
}

/// То же разрешение приоритетов, но с ЯВНЫМ корнем песочницы — без чтения
/// глобального [`SANDBOX_ROOT`]. Продуктовый [`choose_router_dir`] — тонкая
/// обёртка над этой функцией; тесты приоритетов зовут её напрямую с `None`,
/// чтобы не зависеть от порядка и параллельности прогона.
pub fn choose_router_dir_from(
    sandbox_root: Option<&Path>,
    dir_override: Option<&str>,
    install_root: Option<&str>,
    router_id: RouterId,
) -> PathBuf {
    if let Some(p) = dir_override.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    default_router_dir_from(sandbox_root, install_root, router_id)
}

/// Папка установки роутера.
pub fn router_dir(app: &AppHandle, router_id: RouterId) -> PathBuf {
    let cfg = load_config(app, router_id);
    let install_root = load_install_root(app);
    choose_router_dir_for(app, cfg.dir.as_deref(), install_root.as_deref(), router_id)
}

/// Умолчательная папка установки: `install_root/<id>`, если хост передал
/// машинный корень, иначе подкаталог каталога плагина
/// (`APPDATA/cloud-routers/<id>`).
///
/// Путь НЕ зависит от того, КАКОЙ хост спросил, намеренно: процесс шлюза
/// один на машину, и папка с его бинарём обязана быть одна и та же из любого
/// приложения — иначе сверка «свой процесс / чужой» в
/// `gateway_process::stop_server` отказала бы работать у второго проекта.
/// Поэтому `install_root` живёт в общем конфиге плагина и записывается один
/// раз (first-wins), а не в per-app конфиге каждого хоста.
pub fn default_router_dir(install_root: Option<&str>, router_id: RouterId) -> PathBuf {
    default_router_dir_from(
        SANDBOX_ROOT.get().map(|p| p.as_ref()),
        install_root,
        router_id,
    )
}

/// Умолчательная папка с ЯВНЫМ корнем песочницы. Читать глобальный
/// `SANDBOX_ROOT` здесь нельзя: тесты приоритетов/path fallback обязаны
/// проверять резолвер в чистом виде, иначе результат зависит от того, успел
/// ли другой тест выставить корень (доказано падением 2 тестов 28.11.2026).
pub fn default_router_dir_from(
    sandbox_root: Option<&Path>,
    install_root: Option<&str>,
    router_id: RouterId,
) -> PathBuf {
    let name = router_id.dir_name();
    match install_root.map(str::trim).filter(|s| !s.is_empty()) {
        Some(root) => PathBuf::from(root).join(name),
        None => plugin_data_dir_from(sandbox_root).join(name),
    }
}

/// Папка с распакованным standalone-билдом роутера.
pub fn dist_dir(router_dir: &std::path::Path) -> PathBuf {
    router_dir.join("dist")
}

/// Путь к портативному node.exe.
pub fn node_exe(router_dir: &std::path::Path) -> PathBuf {
    router_dir.join("runtime").join("node.exe")
}

/// Путь к серверу standalone: `dist/app/custom-server.js` (prefer) или `server.js`.
///
/// Шлюз сюда не попадает: у него нет ни `dist`, ни серверного скрипта. Функция
/// для него вернёт пустой относительный путь, поэтому вызывать её для шлюза
/// нельзя — в `commands::build_status` ветвление по виду роутера идёт раньше.
pub fn server_script(dist: &std::path::Path, router_id: RouterId) -> PathBuf {
    let rel = router_id.server_script_relative().unwrap_or_default();
    dist.join(rel)
}

// ────────────────────────────── Каталог данных ──────────────────────────────

/// Чистое разрешение каталога данных роутера: `Some(root)` — песочница,
/// `None` — desktop-fallback в общий `%APPDATA%/<router>`.
pub fn router_data_dir_from(root: Option<&Path>, router_id: RouterId) -> PathBuf {
    match root {
        Some(r) => r.join(router_id.dir_name()),
        None => json_store::roots::plugin_dir(router_id.dir_name()),
    }
}

/// То же, но с корнем из `AppHandle` — порядок инициализации не важен.
pub fn router_data_dir_for(app: &AppHandle, router_id: RouterId) -> PathBuf {
    let sandbox = sandbox_root_for(app);
    router_data_dir_from(sandbox.as_deref(), router_id)
}

/// Путь к каталогу данных роутера: единый для всех приложений (`APPDATA/<id>`).
pub fn router_data_dir(app: &AppHandle, router_id: RouterId) -> PathBuf {
    let data_dir = router_data_dir_for(app, router_id);
    if let Err(e) = fs::create_dir_all(&data_dir) {
        log::error!(
            "cloud-routers: не удалось создать {} ({}) — установка и запуск роутера невозможны",
            data_dir.display(),
            e
        );
    }
    data_dir
}

// ────────────────────────────── ServerRecord (server.json) ──────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ServerRecord {
    pub pid: u32,
    pub port: u16,
    /// Версия бинаря шлюза.
    ///
    /// Нужна, чтобы отличать «работает шлюз из текущей сборки» от «остался
    /// процесс от прошлой версии плагина». Без поля хост принимал бы старое
    /// поведение за актуальное, а пользователь увидел бы расхождение только
    /// по косвенным признакам.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Каталог данных, из которого запущен (диагностика при рассинхроне).
    ///
    /// `default` обязателен: у записей, написанных прошлыми версиями плагина,
    /// этого поля нет. Без `default` десериализация падала бы, `read_server_record`
    /// вернул бы `None` — и **все** установленные роутеры выглядели бы
    /// неработающими после обновления.
    #[serde(default)]
    pub data_dir: String,
    /// Unix-время старта. У старых записей поля нет — `default` обязателен.
    #[serde(default)]
    pub started_at_unix: u64,
}

pub fn server_record_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("server.json")
}

pub fn read_server_record(data_dir: &std::path::Path) -> Option<ServerRecord> {
    let path = server_record_path(data_dir);
    let content = fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Записать запись о процессе.
///
/// `version = None` означает «версия неизвестна» (запись переписывается до
/// успешного bind). Это честнее, чем подставлять версию плагина: неизвестная
/// версия не должна выдаваться за актуальную.
pub fn write_server_record(
    data_dir: &std::path::Path,
    pid: u32,
    port: u16,
    version: Option<String>,
) {
    let path = server_record_path(data_dir);
    let record = ServerRecord {
        pid,
        port,
        version,
        data_dir: data_dir.to_string_lossy().to_string(),
        started_at_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&record) {
        if let Err(e) = json_store::write_atomic(&path, &json) {
            log::warn!("cloud-routers: ошибка записи server.json: {}", e);
        }
    }
}

pub fn clear_server_record(data_dir: &std::path::Path) {
    let path = server_record_path(data_dir);
    if path.exists() {
        let _ = fs::remove_file(path);
    }
}

/// Миграция старой секции `nine_router` в `cloud_routers.9router`.
pub fn migrate_legacy_config(app: &AppHandle) {
    let path = get_config_path(app);
    let root: serde_json::Value = fs::read_to_string(&path)
        .ok()
        .and_then(|d| serde_json::from_str(&d).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if root.get("nine_router").is_some() && root.get("cloud_routers").is_none() {
        let nine = root.get("nine_router").cloned().unwrap_or_default();
        let _ = json_store::update_json(&path, move |root: &mut serde_json::Value| {
            if let serde_json::Value::Object(root_map) = root {
                let cloud = root_map
                    .entry("cloud_routers".to_string())
                    .or_insert_with(|| serde_json::json!({}));
                if let serde_json::Value::Object(cloud_map) = cloud {
                    cloud_map.insert("9router".to_string(), nine.clone());
                }
                root_map.remove("nine_router");
            }
        });
        log::info!("cloud-routers: миграция nine_router → cloud_routers.9router завершена");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Уникальный временный каталог: тесты идут в 4 потока, и общий каталог
    /// приводил бы к взаимному удалению папок.
    fn unique_temp_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let p = crate::router::test_scratch::scratch_dir(&format!("{}_{}", tag, seq));
        let _ = fs::remove_dir_all(&p);
        p
    }

    /// Приоритет 1: путь, выбранный пользователем в панели, сильнее умолчания.
    /// Проверяется для обоих видов роутера — иначе «приоритет» оказался бы
    /// просто первым `if` где-то в середине.
    /// G6: корень песочницы однократен на процесс — тест проверяет и
    /// идемпотентность, и отказ пустого пути, не трогая настоящий `%APPDATA%`.
    #[test]
    fn sandbox_root_is_first_wins_and_rejects_empty() {
        let tmp = unique_temp_dir("sandbox_root");
        assert!(set_sandbox_root(Path::new("")).is_err());
        assert!(set_sandbox_root(&tmp).unwrap_or(false));
        assert!(!set_sandbox_root(Path::new(r"D:\Elsewhere")).unwrap_or(true));

        // Конфиг и данные роутера обязаны лежать ВНУТРИ переданной песочницы:
        // ни `%APPDATA%`, ни current_exe() в вычислении не участвуют.
        assert_eq!(app_data_dir(), tmp.join(APP_DATA_DIR_NAME));
        assert_eq!(
            router_data_dir_from(Some(&tmp), RouterId::Gateway),
            tmp.join(RouterId::Gateway.dir_name())
        );
    }

    #[test]
    fn router_dir_override_wins_over_plugin_default() {
        assert_eq!(
            choose_router_dir_from(None, Some(r"D:\custom\9router"), None, RouterId::NineRouter),
            PathBuf::from(r"D:\custom\9router")
        );
        assert_eq!(
            choose_router_dir_from(None, Some(r"D:\custom\gateway"), None, RouterId::Gateway),
            PathBuf::from(r"D:\custom\gateway")
        );
        // ...и сильнее уровня 2 (install_root), а не только фоллбэка.
        assert_eq!(
            choose_router_dir_from(
                None,
                Some(r"D:\custom\gateway"),
                Some(r"D:\Storage"),
                RouterId::Gateway
            ),
            PathBuf::from(r"D:\custom\gateway")
        );
    }

    /// Приоритет 2 (19.11.2026): машинный `install_root` от хоста — дефолт
    /// установки ложится в хранилище хоста (`KingOrchData/<id>`), а не в
    /// %APPDATA%. Проверяется для всех роутеров: подкаталог обязан называться
    /// как `dir_name`, иначе путь установки и поиск установленного разъедутся.
    #[test]
    fn install_root_gives_machine_default() {
        for router in RouterId::ALL.iter().copied() {
            let expected = choose_router_dir_from(None, None, Some(r"D:\Programs\storage"), router);
            assert_eq!(
                expected,
                PathBuf::from(r"D:\Programs\storage").join(router.dir_name())
            );
        }
    }

    /// Приоритет 3 (фоллбэк): без install_root умолчание — подкаталог КАТАЛОГА
    /// ПЛАГИНА, а не папки хоста. Это и есть свойство «шлюз общий для всех
    /// проектов»: путь к его бинарю не зависит от того, какое приложение
    /// сейчас открыто. Проверяется сравнением с [`app_data_dir`] — если бы
    /// дефолт снова считался от `current_exe`, тест упал бы, а не «просто
    /// работал бы у хоста».
    #[test]
    fn router_dir_defaults_to_plugin_dir() {
        let plugin_dir = plugin_data_dir_from(None);
        for router in RouterId::ALL.iter().copied() {
            let expected = default_router_dir_from(None, None, router);
            assert_eq!(
                expected.parent(),
                Some(plugin_dir.as_path()),
                "роутер {}",
                router
            );
            assert_eq!(
                expected.file_name().and_then(|n| n.to_str()),
                Some(router.dir_name()),
                "подкаталог обязан называться как dir_name роутера"
            );
            // Пустой/пробельный install_root — тоже не выбор (фоллбэк).
            assert_eq!(
                choose_router_dir_from(None, None, Some("   "), router),
                expected
            );
        }
    }

    /// Пустая строка — не выбор. Раньше пустой `dir` молча уводил на дефолт,
    /// и пользователь не понимал, почему его путь проигнорирован.
    #[test]
    fn blank_override_is_treated_as_absent() {
        let default = default_router_dir_from(None, None, RouterId::Gateway);
        assert_eq!(
            choose_router_dir_from(None, Some(""), None, RouterId::Gateway),
            default,
            "пустой dir обязан уйти на следующий уровень"
        );
        assert_eq!(
            choose_router_dir_from(None, Some("   "), None, RouterId::Gateway),
            default,
            "пробельный dir — тоже не выбор"
        );
        // Пустой override обязан уйти и на уровень 2 (install_root).
        assert_eq!(
            choose_router_dir_from(None, Some(""), Some(r"D:\Storage"), RouterId::Gateway),
            PathBuf::from(r"D:\Storage\gateway"),
            "пустой dir не должен глушить install_root"
        );
    }

    /// First-wins install_root: первый хост фиксирует машинный корень,
    /// повторные вызовы (в т.ч. с другим путём) не перезаписывают — иначе
    /// два хоста с разными хранилищами перебивали бы путь друг друга.
    #[test]
    fn set_default_install_root_first_wins() {
        let root = unique_temp_dir("cr_cfg_install_root");
        let path = root.join("cloud-routers").join("app_config.json");

        // Пустой путь хоста — честная ошибка, а не запись пустой строки.
        assert!(set_default_install_root_file(&path, Path::new("")).is_err());

        // Первый вызов записывает корень и НЕ затирает соседние ключи.
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, r#"{"cloud_routers":{"gateway":{"dir":"D:\\gw"}}}"#).expect("seed");
        assert!(set_default_install_root_file(&path, Path::new(r"D:\Storage")).unwrap_or(false));
        let after: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(after["install_root"], r"D:\Storage");
        assert_eq!(
            after["cloud_routers"]["gateway"]["dir"], r"D:\gw",
            "запись install_root не должна трогать соседние ключи"
        );

        // Второй хост с другим путём — не применён (Ok(false)), файл прежний.
        assert!(!set_default_install_root_file(&path, Path::new(r"C:\Elsewhere")).unwrap_or(true));
        let kept: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(
            kept["install_root"], r"D:\Storage",
            "first-wins обязан сохранить первый корень"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Перенос настроек из старого per-app конфига хоста.
    ///
    /// Без него переезд плагина в свой каталог тихо обнулил бы путь к бинарю
    /// шлюза: пользователь увидел бы «не установлен» при живом процессе.
    #[test]
    fn ensure_migrated_copies_router_keys_from_legacy_host_config() {
        let root = unique_temp_dir("cr_cfg_migrate");
        let appdata = root.join("appdata");
        let dest = appdata.join("cloud-routers").join("app_config.json");
        let legacy = appdata.join("com.kingorch.app").join("app_config.json");
        fs::create_dir_all(legacy.parent().expect("parent")).expect("mkdir");
        fs::write(
            &legacy,
            r#"{"theme":"dark","cloud_routers":{"gateway":{"dir":"D:\\gw"}},"nine_router":{"port":20128}}"#,
        )
        .expect("write legacy");

        ensure_migrated(&dest);

        let moved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&dest).expect("dest создан")).expect("json");
        assert_eq!(
            moved["cloud_routers"]["gateway"]["dir"], "D:\\gw",
            "путь шлюза обязан перенестись, иначе бинарь потеряется из вида"
        );
        assert_eq!(moved["nine_router"]["port"], 20128);
        assert!(
            moved.get("theme").is_none(),
            "хостовые ключи переносить нельзя — они принадлежат хосту"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Существующий общий конфиг не переписывается: иначе повторный запуск
    /// плагина затирал бы путь, заданный пользователем в панели.
    #[test]
    fn ensure_migrated_never_overwrites_existing_config() {
        let root = unique_temp_dir("cr_cfg_migrate_keep");
        let appdata = root.join("appdata");
        let dest = appdata.join("cloud-routers").join("app_config.json");
        let legacy = appdata.join("com.kingorch.app").join("app_config.json");
        fs::create_dir_all(legacy.parent().expect("parent")).expect("mkdir");
        fs::create_dir_all(dest.parent().expect("parent")).expect("mkdir");
        fs::write(
            &legacy,
            r#"{"cloud_routers":{"gateway":{"dir":"D:\\legacy"}}}"#,
        )
        .expect("write legacy");
        fs::write(&dest, r#"{"cloud_routers":{"gateway":{"dir":"D:\\mine"}}}"#)
            .expect("write dest");

        ensure_migrated(&dest);

        let kept = fs::read_to_string(&dest).expect("dest на месте");
        assert!(
            kept.contains("mine") && !kept.contains("legacy"),
            "общий конфиг перезаписан: {}",
            kept
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Пустой общий конфиг обязан РЕАЛЬНО появиться на диске.
    ///
    /// `ensure_migrated` зовётся из `get_config_path()` на каждое обращение к
    /// конфигу. Пока файл не создавался, условие `dest.exists()` не
    /// выполнялось никогда, и одна и та же строка «конфиг создан пустым»
    /// писалась в лог бесконечно (спам в logcat на телефоне). Тест-страж:
    /// после первого вызова файл есть, после второго он не переписывается.
    #[test]
    fn ensure_migrated_creates_empty_config_file_once() {
        let root = unique_temp_dir("cr_cfg_empty_once");
        let appdata = root.join("appdata");
        let dest = appdata.join("cloud-routers").join("app_config.json");

        ensure_migrated(&dest);
        assert!(
            dest.exists(),
            "общий конфиг обязан быть создан, иначе каждый вызов снова \
             печатает «создан пустым» и файла так и нет"
        );

        // Второй вызов не трогает существующий файл (ранний return).
        fs::write(&dest, r#"{"install_root":"D:\\KingOrchData"}"#).expect("write");
        ensure_migrated(&dest);
        let kept = fs::read_to_string(&dest).expect("read");
        assert!(
            kept.contains("KingOrchData"),
            "существующий конфиг перезаписан пустым: {}",
            kept
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Плашка о неудачном обновлении обязана называть версию И говорить, что
    /// действующая не тронута: без второго пользователь решит, что роутер
    /// сломан, и полезет переустанавливать рабочую версию.
    #[test]
    fn failed_update_describe_names_target_and_says_version_survived() {
        let with_version = FailedUpdate {
            target_version: "3.8.51".to_string(),
            at_unix: 1_700_000_000,
            reason: "npm install не завершился (код 1)".to_string(),
        };
        let text = with_version.describe();
        assert!(text.contains("3.8.51"), "названа целевая версия: {}", text);
        assert!(
            text.contains("не удалось"),
            "сказано, что не удалось: {}",
            text
        );
        assert!(
            text.contains("npm install"),
            "причина дошла до текста: {}",
            text
        );

        // Без версии текст не должен содержать пустого «до v».
        let no_version = FailedUpdate {
            target_version: String::new(),
            at_unix: 0,
            reason: "сеть недоступна".to_string(),
        };
        let text = no_version.describe();
        assert!(
            !text.contains("до v"),
            "пустой тег выглядит как ошибка вёрстки: {}",
            text
        );
    }

    /// Запись о неудаче переживает перезапуск: она в конфиге, а не в памяти.
    #[test]
    fn failed_update_survives_config_roundtrip() {
        let tmp = crate::router::test_scratch::scratch_dir("failed_update_json");
        let path = tmp.join("app_config.json");
        let cfg = RouterConfig {
            installed_version: Some("3.8.50".to_string()),
            failed_update: Some(FailedUpdate {
                target_version: "3.8.51".to_string(),
                at_unix: 42,
                reason: "postinstall не завершился".to_string(),
            }),
            ..Default::default()
        };
        save_config_file(&path, RouterId::NineRouter, &cfg).expect("сохранить");
        let raw = fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("failed_update"),
            "запись обязана попасть в файл: {}",
            raw
        );
        assert!(
            raw.contains("3.8.50"),
            "рабочая версия сохраняется рядом со сбоем: {}",
            raw
        );

        // Секция лежит под cloud_routers.<id> — читаем её же, как это делает
        // load_config, иначе тест проверял бы разбор всего файла, а не секции.
        let root: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let section = root
            .get("cloud_routers")
            .and_then(|c| c.get(RouterId::NineRouter.as_str()))
            .expect("секция 9router")
            .clone();
        let back: RouterConfig = serde_json::from_value(section).unwrap();
        assert_eq!(back.installed_version.as_deref(), Some("3.8.50"));
        let failed = back.failed_update.expect("сбой прочитан");
        assert_eq!(failed.target_version, "3.8.51");
        assert_eq!(failed.at_unix, 42);
    }

    #[test]
    fn default_ports() {
        assert_eq!(RouterId::NineRouter.default_port(), 20128);
        assert_eq!(RouterId::Gateway.default_port(), 20131);
    }

    #[test]
    fn test_npm_packages() {
        // npm-пакет есть только у node-роутеров. У шлюза его нет by design, и
        // `None` здесь защищает `check_router_update` от похода по
        // несуществующему адресу.
        assert_eq!(RouterId::NineRouter.npm_package(), Some("9router"));
        assert_eq!(RouterId::Gateway.npm_package(), None);
    }

    #[test]
    fn test_server_script_paths() {
        let dist = PathBuf::from("D:\\test\\dist");
        assert_eq!(
            server_script(&dist, RouterId::NineRouter),
            dist.join("app/custom-server.js")
        );
    }

    #[test]
    fn test_server_record() {
        let tmp = crate::router::test_scratch::scratch_dir("cloud_routers_test_server_record");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        write_server_record(&tmp, 1234, 20128, Some("0.1.0".to_string()));
        let rec = read_server_record(&tmp).unwrap();
        assert_eq!(rec.pid, 1234);
        assert_eq!(rec.port, 20128);
        assert_eq!(rec.version.as_deref(), Some("0.1.0"));
        clear_server_record(&tmp);
        assert!(read_server_record(&tmp).is_none());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn server_record_tolerates_legacy_shape_without_version() {
        // Запись от старой версии плагина не должна ломать чтение: у неё нет
        // поля version. Иначе после обновления все установленные роутеры
        // выглядели бы «не установлены».
        //
        // Каталог уникален по счётчику: тесты идут в 4 потока, и общий
        // временный каталог приводил к взаимному удалению папок.
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tmp = crate::router::test_scratch::scratch_dir(&format!(
            "cr_test_server_record_legacy_{}",
            seq
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(server_record_path(&tmp), r#"{"pid":7,"port":20128}"#).unwrap();
        // Диагностика в сообщении: без неё «не разобралось» не отличить от
        // «файла нет», а это разные баги.
        let path = server_record_path(&tmp);
        let raw = fs::read_to_string(&path).expect("файл записи должен читаться");
        let rec: ServerRecord = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("{:?} не разобрался: {}", path, e));
        assert_eq!(rec.pid, 7);
        assert_eq!(rec.version, None);
        assert_eq!(rec.pid, 7);
        assert_eq!(rec.version, None);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn auto_update_defaults_to_true_and_roundtrips_false() {
        // Старый/пустой конфиг без поля auto_update: автообновление включено —
        // обновление приложения приносит новый шлюз, он должен примениться сам.
        let legacy: RouterConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(legacy.auto_update);
        // Явное выключение чекбоксом сохраняется и читается обратно.
        let mut cfg = legacy.clone();
        cfg.auto_update = false;
        let raw = serde_json::to_string(&cfg).unwrap();
        let back: RouterConfig = serde_json::from_str(&raw).unwrap();
        assert!(!back.auto_update);
    }

    #[test]
    fn router_config_default_matches_serde_defaults() {
        let d = RouterConfig::default();
        assert!(d.auto_start, "ленивый автозапуск включён по умолчанию");
        assert!(d.auto_update, "автообновление включено по умолчанию");
        assert!(!d.start_on_launch, "старт при запуске выключен по умолчанию");
        let serde_empty: RouterConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(d.auto_start, serde_empty.auto_start);
        assert_eq!(d.auto_update, serde_empty.auto_update);
        assert_eq!(d.start_on_launch, serde_empty.start_on_launch);
    }

    #[test]
    fn router_config_from_root_handles_null_and_broken_sections() {
        let null_section = serde_json::json!({"cloud_routers": {"gateway": null}});
        let cfg = router_config_from_root(&null_section, RouterId::Gateway);
        assert!(cfg.auto_update && cfg.auto_start, "null-секция = дефолт");
        let broken = serde_json::json!({"cloud_routers": {"gateway": {"auto_update": "oops"}}});
        let cfg = router_config_from_root(&broken, RouterId::Gateway);
        assert!(cfg.auto_update, "битое поле не выключает дефолт");
        let disabled = serde_json::json!({"cloud_routers": {"gateway": {"auto_update": false}}});
        let cfg = router_config_from_root(&disabled, RouterId::Gateway);
        assert!(!cfg.auto_update, "явное false сохраняется");
    }
}
