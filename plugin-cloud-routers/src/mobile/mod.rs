//! Мобильные адаптеры плагина cloud-routers (PRP Android-gateway).
//!
//! ## Зачем отдельный модуль
//!
//! На мобильных ОС плагин не устанавливает и не запускает внешние процессы:
//! отдельного бинаря шлюза там нет и скачать его неоткуда, а Node.js-роутер
//! (9Router) на телефоне не нужен вовсе (решение владельца). Единственный
//! рабочий роутер — встроенный шлюз.
//!
//! Держать платформенные ветки в одном месте, а не распылять `cfg(mobile)` по
//! `commands.rs`/`lib.rs`, — требование PRP: `cfg(mobile)` живёт ТОЛЬКО в
//! адаптерах, доменная логика остаётся общей.

pub mod in_process;

use tauri::Manager;

use crate::spec::RouterId;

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
    let (base_url, _port) = in_process::ensure_started(&data_dir)?;
    let config = crate::router::config::load_config(app, router_id);
    Ok((base_url, config.api_key))
}

/// Проверка, что роутер поддерживается на мобильных (для хоста).
pub fn router_supported(router_id: RouterId) -> bool {
    router_id.is_native_gateway()
}

/// Честный отказ для роутеров, которых на мобильных нет.
///
/// Текст называет причину, а не «недоступно»: пользователь должен понимать,
/// что дело не в сбое, а в том, что Node.js-роутер не имеет смысла на телефоне.
pub fn unavailable_router_message(router_id: crate::spec::RouterId) -> String {
    format!(
        "{} недоступен на Android: это отдельный процесс Node.js, которого нет на телефоне. \
         Используйте встроенный Gateway.",
        router_id
    )
}
