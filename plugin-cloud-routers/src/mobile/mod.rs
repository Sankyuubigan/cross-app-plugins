//! Мобильные адаптеры плагина cloud-routers (PRP Android-gateway).
//!
//! ## Зачем отдельный модуль
//!
//! На мобильных ОС плагин не устанавливает и не запускает внешние процессы:
//! отдельного бинаря шлюза там нет и скачать его неоткуда. Единственный
//! рабочий роутер — встроенный шлюз.
//!
//! Держать платформенные ветки в одном месте, а не распылять `cfg(mobile)` по
//! `commands.rs`/`lib.rs`, — требование PRP: `cfg(mobile)` живёт ТОЛЬКО в
//! адаптерах, доменная логика остаётся общей.

pub mod in_process;

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use tauri::Manager;

use crate::spec::RouterId;

/// Id локального SOCKS5-слота, через который embedded gateway Android ходит
/// к провайдерам (совпадает с combo-слотом desktop-конфига Phase 2).
pub const MOBILE_PROXY_SLOT_ID: &str = "hydra-combo";

/// Сессия локального прокси (порт + auth) для gateway. Не сериализуется и не
/// логируется: пароль живёт только в памяти и в `gateway.json`.
#[derive(Clone)]
pub struct LocalProxySession {
    pub port: u16,
    pub user: String,
    pub password: String,
    pub channel: String,
    /// `"proxyhydra"` — сессия ProxyHydra по signature-AIDL, `"local"` — своя
    /// proxy-only сессия plugin-proxy-channels.
    pub source: &'static str,
}

type ProxyResolver = Box<dyn Fn() -> Result<LocalProxySession, String> + Send + Sync>;

static PROXY_RESOLVER: OnceLock<ProxyResolver> = OnceLock::new();
/// Последняя применённая сессия: при смене порта/auth живой embedded-шлюз
/// обязан перезапуститься, иначе он держит старый прокси в памяти.
static LAST_APPLIED: Mutex<Option<(u16, String, String)>> = Mutex::new(None);

/// Зарегистрировать источник локальной прокси-сессии (Android-хост связывает
/// plugin-proxy-channels: ProxyHydra AIDL → иначе собственная proxy-only).
/// First-wins; `false` — резолвер уже был установлен.
pub fn set_local_proxy_resolver<F>(f: F) -> bool
where
    F: Fn() -> Result<LocalProxySession, String> + Send + Sync + 'static,
{
    PROXY_RESOLVER.set(Box::new(f)).is_ok()
}

/// Записать локальную прокси-сессию в `gateway.json` (слот `hydra-combo`).
///
/// Ошибка сохранения не глотается: без неё шлюз ушёл бы напрямую мимо прокси.
pub fn apply_local_proxy_session(
    data_dir: &Path,
    session: &LocalProxySession,
) -> Result<(), String> {
    std::fs::create_dir_all(data_dir).map_err(|e| {
        format!(
            "Не удалось создать каталог данных gateway {}: {}",
            data_dir.display(),
            e
        )
    })?;
    let (mut cfg, _migrated) = cloud_routers_core::store::load_migrated(data_dir);
    cloud_routers_core::config::apply_local_proxy_slot(
        &mut cfg,
        MOBILE_PROXY_SLOT_ID,
        session.port,
        &session.user,
        &session.password,
    );
    cloud_routers_core::store::save(data_dir, &cfg)
}

/// Подготовить локальный прокси перед стартом embedded gateway.
///
/// Если хост не зарегистрировал резолвер (не Android-интеграция) — no-op.
/// Если сессия сменилась, живой шлюз останавливается: вызывающий код затем
/// поднимает его заново уже с новым `gateway.json`.
pub fn prepare_local_proxy(data_dir: &Path) -> Result<(), String> {
    let Some(resolver) = PROXY_RESOLVER.get() else {
        return Ok(());
    };
    let session = resolver()?;
    let key = (
        session.port,
        session.user.clone(),
        session.password.clone(),
    );
    let same = LAST_APPLIED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        == Some(&key);
    let running = in_process::is_running();
    if running && same {
        return Ok(());
    }
    if running {
        in_process::stop();
    }
    apply_local_proxy_session(data_dir, &session)?;
    *LAST_APPLIED.lock().unwrap_or_else(|e| e.into_inner()) = Some(key);
    log::info!(
        "cloud-routers: Android gateway направлен через локальный SOCKS5 127.0.0.1:{} (канал «{}», источник {})",
        session.port,
        session.channel,
        session.source
    );
    Ok(())
}

/// Адрес встроенного gateway для хоста (G3, PRP Android-gateway).
///
/// Единственная публичная точка, через которую хост получает облачный
/// endpoint на телефоне. Плагин сам стартует шлюз (если ещё не поднят),
/// дожидается фак bind'а и возвращает фактический loopback-адрес. Порт
/// эферный — конфиг-порт здесь НЕ используется (на телефоне нет внешних
/// IDE, ради которых он существует на desktop).
///
/// `api_key` — ключ доступа к самому шлюзу (не ключи провайдеров): он живёт
/// в конфиге Gateway и передаётся клиенту как Bearer. На текущем этапе он
/// опционален: встроенный шлюз слушает только loopback.
pub fn gateway_endpoint(app: &tauri::AppHandle) -> Result<(String, Option<String>), String> {
    let router_id = RouterId::Gateway;
    // Важно: не зовём Tauri-команду (`commands::ensure_started`) напрямую —
    // она асинхронная и требует runtime. Старт синхронный, через поток-
    // владелец in_process, и безопасен из любого контекста хоста.
    let data_dir = crate::router::config::router_data_dir(app, router_id);
    if let Err(e) = crate::router::host_client::provision_host_client(app, router_id) {
        log::warn!(
            "cloud-routers: не удалось подготовить источник «{}» ({}); запросы уйдут без подписи",
            crate::router::host_client::HOST_CLIENT_NAME,
            e
        );
    }
    prepare_local_proxy(&data_dir)?;
    let (base_url, _port) = in_process::ensure_started(&data_dir)?;
    let config = crate::router::config::load_config(app, router_id);
    Ok((base_url, config.api_key))
}
