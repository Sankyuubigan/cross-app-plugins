//! `cloud-routers-core` — доменный слой шлюза `cloud-routers`.
//!
//! Крейт существует по одной причине: **разделить «знание о конфигурации» от
//! «исполнения прокси»**. Tauri-плагину (`plugin-cloud-routers`) нужны типы
//! конфигурации и умение прочитать список комбо, чтобы отвечать на `get_combos`
//! **без поднятия HTTP-сервера**. Серверному бинарю (`cloud-routers-gateway`)
//! нужны те же типы плюс HTTP-клиент к апстримам.
//!
//! Если смешать их в одном крейте, `axum`/`reqwest` попадут в бинарь хоста через
//! path-зависимость плагина. Поэтому здесь **нет ни axum, ни reqwest, ни tauri** —
//! только `serde` + атомарная запись JSON. Это проверено `cargo tree` хоста.
//!
//! ## Разделение состояния
//!
//! | Слой | Где живёт | Что содержит |
//! |---|---|---|
//! | Конфигурация | `<data_dir>/gateway.json` | провайдеры, ключи, модели, релей |
//! | Рантайм | память процесса | round-robin, кулдауны ключей |
//!
//! Кулдаун **никогда** не попадает на диск (тип `Instant` не сериализуется, и
//! переживать перезапуск ему не нужно). См. [`keys`].
//!
//! ## Форматы комбо
//!
//! Два формата идентификаторов, не пересекающиеся по инварианту «`/` в имени
//! пользовательской связки запрещён»:
//!
//! - **Per-provider комбо** — пара «провайдер + конкретная модель»:
//!   `"{provider_id}/{model_id}"`, например `groq/llama-3.3-70b-versatile`.
//!   Детерминизм здесь принципиален: один и тот же id всегда означает один и тот же
//!   апстрим, поэтому маршрутизация не зависит от скрытого состояния.
//! - **Пользовательские связки** ([`config::ComboConfig`]) — именованная цепочка
//!   участников с fallback (как у 9Router): `name` без `/`, участники в порядке
//!   приоритета, у каждого — опциональное подмножество ключей. Список строит
//!   [`models::list_all_combos`], разбор запроса — [`models::resolve_user_combo`].

pub mod config;
// Повисшие ссылки участников связок (модель исчезла, провайдер или ключ
// удалены): отчёт о состоянии, отдельный от структурной валидации.
pub mod dangling;
pub mod keys;
// Карантин участника комбо-связки: память отказов, не привязанных к ключу.
pub mod member_health;
pub mod models;
pub mod presets;
pub mod protocol;
pub mod relay_token;
pub mod store;
// Маркеры error-кадров SSE: SSOT для шлюза (формирует кадр) и клиента
// (решает, повторять ли запрос). См. [`stream_contract`].
pub mod stream_contract;
// Бухгалтерия токенов по ключам (`token_usage.json`): только данные и
// атомарная запись, без HTTP и таймеров — таймер флаша живёт в шлюзе.
pub mod usage;

pub use config::{
    new_client_key, new_client_uid, AccountKey, AmbiguousRetryPolicy, ClientConfig, ComboConfig,
    ComboMember, ComboRetryOverrides, DiscoveredModel, GatewayConfig, KeyMode, ProviderConfig,
};
pub use dangling::{DanglingKind, DanglingMember};
pub use keys::{FailureKind, KeyRotation, MemberKeysStatus};
pub use member_health::MemberFailure;
pub use models::{combo_id, list_all_combos, resolve_combo, resolve_user_combo};
pub use presets::{ProviderPreset, ProviderPresetsCatalog};
pub use protocol::{OAuthMethod, OAuthSession, OAuthSessionDto, ProviderAuth, VendorProtocol};
pub use relay_token::{generate_relay_token, is_usable_token, TokenError};
pub use store::{load as load_config, save as save_config, ServerRecord};

/// Версия шлюза (SSOT для `--version`, `/api/status`, `/api/health` и проверки
/// обновления). Формат `<host-base YY.M.P>+<hash8 исходников gateway+core>`;
/// вычисляется build.rs крейта. Сборка без rust-build-toolkit получает
/// `dev+<hash8>` — это не релиз, а честная метка ручной сборки.
/// См. crates/core/build.rs.
pub const VERSION: &str = env!("GATEWAY_VERSION");

/// База версии хоста — левая часть до `+` (`26.12.7` от toolkit, `dev` при
/// прямой сборке). Вычисляется тем же build.rs, что и [`VERSION`].
pub const HOST_BASE: &str = env!("GATEWAY_HOST_BASE");

/// Unix-время сборки (секунды) — вторая ось порядка версий. `0`, если
/// build.rs не смог его вычислить (не должно случаться на живой сборке).
pub const BUILT_AT_UNIX: &str = env!("GATEWAY_BUILT_AT");

/// Идентификатор содержимого версии: часть после `+` (хэш исходников
/// gateway+core). Версия без `+` (legacy `0.1.9`) целиком считается
/// идентификатором. Единственная формула — её же использует установщик.
pub fn content_id(version: &str) -> &str {
    version
        .rsplit_once('+')
        .map(|(_, hash)| hash)
        .unwrap_or(version)
}

/// Метаданные сборки одной строкой JSON — ответ `--build-info`.
///
/// `profile` — SSOT типа сборки: `debug_assertions` знает только сам бинарь,
/// снаружи (по имени папки `target/debug`) это угадывание.
pub fn build_info_json() -> String {
    let built_at: u64 = BUILT_AT_UNIX.trim().parse().unwrap_or(0);
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    serde_json::json!({
        "version": VERSION,
        "host_base": HOST_BASE,
        "content_id": content_id(VERSION),
        "built_at_unix": built_at,
        "profile": profile,
    })
    .to_string()
}
