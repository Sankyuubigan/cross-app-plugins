// Заготовки Kiro-протокола: активная разработка (PRP 16.11.26), не мёртвый код.
#![allow(dead_code)]

//! Построение исходящего запроса к провайдеру: URL, заголовки, тело.
//!
//! ## Три решения, которые здесь зафиксированы
//!
//! ### 1. Заголовки — по белому списку, а не по чёрному
//!
//! Чёрный список («убери hop-by-hop») оставляет в запросе **всё, о чём не
//! подумали**: cookie браузера, `x-api-key` локального IDE, авторизацию от
//! внутреннего сервиса. Шлюз пересылает это третьей стороне — провайдеру.
//! Белый список из трёх точных имён и трёх префиксов делает утечку
//! конструктивно невозможной: заголовок, который не перечислен, не уйдёт.
//!
//! ### 2. `Authorization` клиента **всегда** заменяется
//!
//! IDE шлёт свой локальный токен (`Authorization: Bearer ...`). Если бы он
//! дошёл до провайдера, ключ провайдера не подставился бы вообще, а локальный
//! токен ушёл бы третьей стороне. Поэтому `authorization` и `x-api-key` не
//! переносятся **никогда** — они не в белом списке.
//!
//! ### 3. Релей получает **абсолютный** URL в заголовке
//!
//! В исходном ТЗ было `x-target-host: {base_url}` + путь запроса. Склейка базы
//! с версионным сегментом (`https://openrouter.ai/api/v1`,
//! `https://api.groq.com/openai/v1`) с путём вида `/v1/chat/completions`
//! давала `.../v1/v1/chat/completions` — двойной `/v1` и `404` от провайдера
//! (кейс OpenRouter 08.11.2026: Google-база `.../v1beta/openai` лишний сегмент
//! прощала, OpenRouter — строг). Шлюз считает **полный** URL апстрима сам и
//! кладёт его в `x-target-url`; воркер делает ровно один `fetch` без склейки
//! путей.
//!
//! ## Тело
//!
//! Тело **не** проксируется байт-в-байт: единственное изменение — подстановка
//! `model` (`groq/llama-3.3-70b` → `llama-3.3-70b`). Всё остальное (`tools`,
//! `tool_choice`, `response_format`, `stream_options`, любые будущие поля)
//! сохраняется как есть: это и есть «zero-maintenance passthrough» из ТЗ —
//! мы не переводим протоколы между вендорами, мы только подставляем
//! routing-заголовок.

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use cloud_routers_core::config::{
    GatewayConfig, ProviderConfig, RelayComboConfig, RelaySlot, ResolvedRelayRef,
    PROXY_TYPE_HTTP, PROXY_TYPE_SOCKS5, RELAY_ID_DEFAULT, RELAY_KIND_PROXY,
};

/// Префикс пути релея, под которым живёт Edge-воркер.
pub const RELAY_PATH_PREFIX: &str = "/api/gateway";

/// Конвенция путей апстрима (SSOT, кейс 08.11.2026): `base_url` провайдера
/// **всегда** включает версионный сегмент (`https://openrouter.ai/api/v1`,
/// `https://api.groq.com/openai/v1`), поэтому путь ресурса НЕ содержит `/v1` —
/// версия уже в базе. Раньше chat-запрос дописывал `/v1/chat/completions`, и
/// склейка давала `.../api/v1/v1/chat/completions` → 404 OpenRouter
/// (`direct_route_appends_path_without_double_slash` — регресс-тест).
pub const MODELS_PATH: &str = "/models";
/// Путь chat-completions относительно `base_url` (см. конвенцию выше).
pub const CHAT_COMPLETIONS_PATH: &str = "/chat/completions";

/// Заголовок с абсолютным URL апстрима (для воркера релея).
pub const HDR_TARGET_URL: &str = "x-target-url";
/// Секрет релея.
pub const HDR_RELAY_TOKEN: &str = "x-relay-token";

/// Заголовки, переносимые дословно.
const FORWARD_EXACT: &[&str] = &["content-type", "accept", "accept-language"];
/// Префиксы заголовков, переносимые целиком.
///
/// `openai-*` и `anthropic-*` — служебные заголовки SDK (organization, project,
/// beta-флаги). `x-stainless-*` — телеметрия клиента, безопасна и полезна для
/// провайдера (он по ней видит, что запрос пришёл из совместимого SDK).
const FORWARD_PREFIXES: &[&str] = &["openai-", "anthropic-", "x-stainless-"];

/// Спецификация сетевого прокси (слот вида [`RELAY_KIND_PROXY`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ProxySpec {
    /// Тип: [`PROXY_TYPE_SOCKS5`] или [`PROXY_TYPE_HTTP`].
    pub kind: String,
    /// Хост прокси-сервера (имя или IP).
    pub host: String,
    /// Порт прокси-сервера.
    pub port: u16,
    /// Логин прокси (не задан/пуст — без авторизации).
    pub user: Option<String>,
    /// Пароль прокси (опционален).
    pub password: Option<String>,
}

impl ProxySpec {
    /// Человекочитаемый адрес для логов, вида «socks5://host:port».
    pub fn describe(&self) -> String {
        format!("{}://{}:{}", self.kind, self.host, self.port)
    }
}

/// Куда уходит запрос: напрямую, через воркер-релей или через сетевой прокси.
#[derive(Debug, Clone, PartialEq)]
pub enum Route {
    /// Прямое подключение.
    Direct { url: String },
    /// Через воркер-релей (Vercel/Cloudflare): запрос уходит на релей, цель —
    /// абсолютным URL в заголовке `x-target-url`.
    Relay {
        url: String,
        target_url: String,
        token: Option<String>,
    },
    /// Через сетевой прокси: URL остаётся прямым, но соединение идёт через
    /// прокси-сервер (SOCKS5/HTTP). Проксируется только трафик к провайдерам.
    Proxied { url: String, proxy: ProxySpec },
}

impl Route {
    /// URL, который будет запрошен у релея или у провайдера.
    pub fn request_url(&self) -> &str {
        match self {
            Route::Direct { url } | Route::Proxied { url, .. } => url,
            Route::Relay { url, .. } => url,
        }
    }

    /// Целевой URL апстрима: для воркер-релея — то, что уйдёт в
    /// `x-target-url`; для прямых и прокси-маршрутов — сам URL.
    pub fn target_url(&self) -> &str {
        match self {
            Route::Relay { target_url, .. } => target_url,
            Route::Direct { url } | Route::Proxied { url, .. } => url,
        }
    }

    pub fn is_relay(&self) -> bool {
        matches!(self, Route::Relay { .. })
    }

    /// Короткое описание маршрута для журнала: «через релей <id слота>
    /// (<хост>)» / «через прокси …» / «напрямую».
    ///
    /// Пишется в КАЖДОЕ событие отказа (`proxy.rs`): по журналу должно быть
    /// видно, шёл ли запрос через релей и через какой — иначе «транспортная
    /// ошибка» не отличить от «релей нестабилен, работает через раз»
    /// (запрос владельца 24.11.2026: нужна стабильность самих релеев).
    /// `provider_relay_id` — привязка провайдера к слоту (`relay_id`).
    pub fn describe(&self, provider_relay_id: Option<&str>) -> String {
        match self {
            Route::Relay { url, .. } => {
                let slot = provider_relay_id.unwrap_or("?");
                // Хост релея без пути и схемы: по нему узнаётся слот в UI
                // (например, «relay-abc123.vercel.app»).
                let host = url
                    .split("://")
                    .nth(1)
                    .unwrap_or(url.as_str())
                    .split('/')
                    .next()
                    .unwrap_or("");
                format!("через релей «{slot}» ({host})")
            }
            Route::Proxied { proxy, .. } => format!("через прокси {}", proxy.describe()),
            Route::Direct { .. } => "напрямую".to_string(),
        }
    }

    /// Сетевой прокси маршрута, если он есть.
    pub fn proxy(&self) -> Option<&ProxySpec> {
        match self {
            Route::Proxied { proxy, .. } => Some(proxy),
            _ => None,
        }
    }
}

/// Готовый маршрут вместе с идентичностью фактического слота (None для Direct).
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedRoute {
    /// Id фактического слота релея (None для прямого маршрута).
    pub slot_id: Option<String>,
    /// Имя комбо релеев, если цепочка раскрыта через комбо.
    pub combo_name: Option<String>,
    pub route: Route,
}

impl ResolvedRoute {
    pub fn direct(url: String) -> Self {
        Self {
            slot_id: None,
            combo_name: None,
            route: Route::Direct { url },
        }
    }

    pub fn request_url(&self) -> &str {
        self.route.request_url()
    }

    pub fn target_url(&self) -> &str {
        self.route.target_url()
    }

    pub fn is_relay(&self) -> bool {
        self.route.is_relay()
    }

    pub fn proxy(&self) -> Option<&ProxySpec> {
        self.route.proxy()
    }

    /// Секрет воркер-релея этого кандидата (`None` для прямого/прокси/без секрета).
    pub fn relay_token(&self) -> Option<&str> {
        match &self.route {
            Route::Relay { token, .. } => token.as_deref(),
            _ => None,
        }
    }

    /// Ключ здоровья маршрута — SSOT: всегда по фактическому слоту.
    pub fn route_key(&self) -> String {
        match &self.route {
            Route::Direct { .. } => "direct".to_string(),
            Route::Proxied { proxy, .. } => format!("proxy:{}", proxy.describe()),
            Route::Relay { .. } => format!(
                "relay:{}",
                self.slot_id.as_deref().unwrap_or("?")
            ),
        }
    }

    /// Описание для журнала: реальный слот + имя комбо, если запрос шёл через него.
    pub fn describe(&self, via_combo: Option<&str>) -> String {
        let combo = via_combo.or(self.combo_name.as_deref());
        let base = match &self.route {
            Route::Direct { .. } => "напрямую".to_string(),
            Route::Relay { url, .. } => {
                let slot = self.slot_id.as_deref().unwrap_or("?");
                let host = url
                    .split("://")
                    .nth(1)
                    .unwrap_or(url.as_str())
                    .split('/')
                    .next()
                    .unwrap_or("");
                format!("через релей «{slot}» ({host})")
            }
            Route::Proxied { proxy, .. } => {
                let slot = self.slot_id.as_deref().unwrap_or("?");
                format!("через прокси «{slot}» ({})", proxy.describe())
            }
        };
        match combo {
            Some(c) => format!("{base} [комбо «{c}»]"),
            None => base,
        }
    }
}

/// Раскрыть ссылку релея в упорядоченный список слотов и имя комбо (если это комбо).
pub fn relay_slots_for_ref<'a>(
    config: &'a GatewayConfig,
    id: &str,
) -> Result<(Vec<&'a RelaySlot>, Option<String>), String> {
    if id == RELAY_ID_DEFAULT {
        return Err(format!(
            "«{RELAY_ID_DEFAULT}» резолвится через active_relay, а не напрямую"
        ));
    }
    match config.resolve_relay_ref(id) {
        Some(ResolvedRelayRef::Slot(slot)) => Ok((vec![slot], None)),
        Some(ResolvedRelayRef::Combo(combo)) => {
            let mut slots = Vec::with_capacity(combo.members.len());
            for member in &combo.members {
                match config.relays.iter().find(|s| s.id == *member) {
                    Some(slot) => slots.push(slot),
                    None => {
                        return Err(format!(
                            "комбо релеев «{}» ссылается на слот «{member}», которого нет среди релеев",
                            combo.name
                        ));
                    }
                }
            }
            if slots.is_empty() {
                return Err(format!(
                    "комбо релеев «{id}» пуст — добавьте хотя бы один слот"
                ));
            }
            Ok((slots, Some(combo.name.clone())))
        }
        None => Err(format!("релей «{id}» не найден среди слотов и комбо релеев")),
    }
}

/// Упорядоченные слоты провайдера: None — напрямую; `__default__` — активный
/// слот или комбо; имя комбо — его участники; id слота — один слот.
pub fn provider_relay_slots<'a>(
    provider: &ProviderConfig,
    config: &'a GatewayConfig,
) -> Result<Option<(Vec<&'a RelaySlot>, Option<String>)>, String> {
    let Some(slot_id) = provider.relay_id.as_deref() else {
        return Ok(None);
    };
    if slot_id == RELAY_ID_DEFAULT {
        let Some(active) = config.active_relay.as_deref() else {
            return Err(format!(
                "Провайдер «{}» ходит через релей по умолчанию, но активного релея нет: назначьте слот по умолчанию на вкладке «Релей»",
                provider.id
            ));
        };
        let (slots, combo) = relay_slots_for_ref(config, active).map_err(|e| {
            format!(
                "Провайдер «{}» ходит через релей по умолчанию («{active}»): {e}",
                provider.id
            )
        })?;
        return Ok(Some((slots, combo)));
    }
    let (slots, combo) = relay_slots_for_ref(config, slot_id).map_err(|e| {
        format!(
            "Провайдер «{}» привязан к релею «{slot_id}», но {e}",
            provider.id
        )
    })?;
    Ok(Some((slots, combo)))
}

/// Слот релея, к которому привязан провайдер (`relay_id`). SSOT привязки.
///
/// Оставлена для точечных вызовов, которым нужен ровно один слот (совместимость
/// и тесты). Маршрутизация идёт через [`routes_with_relay_slots`] /
/// [`resolve_routes`], чтобы комбо релеев работало везде одинаково.
pub fn provider_relay_slot<'a>(
    provider: &ProviderConfig,
    config: &'a GatewayConfig,
) -> Result<&'a RelaySlot, String> {
    match provider_relay_slots(provider, config)? {
        Some((slots, _)) => slots
            .into_iter()
            .next()
            .ok_or_else(|| format!("Провайдер «{}»: цепочка релеев пуста", provider.id)),
        None => Err(format!(
            "Провайдер «{}» не привязан к слоту релея (relay_id не задан)",
            provider.id
        )),
    }
}

/// Токен релея для привязки провайдера: секрет ЕГО слота, пустой — `None`.
///
/// Не `config.relay_token()` (там активный слот): слот провайдера и активный
/// слот могут быть разными, каждый воркер знает свой секрет.
pub fn relay_route_token(
    provider: &ProviderConfig,
    config: &GatewayConfig,
) -> Result<Option<String>, String> {
    Ok(provider_relay_slot(provider, config)?
        .usable_secret()
        .filter(|t| !t.trim().is_empty()))
}

/// База релея, пригодная для склейки маршрута, или причина невозможности.
///
/// Общий источник для `resolve_route` и Kiro-протокола: если сюда добавить
/// новое правило (как проверку схемы после кейса 22.10.2026), оно действует
/// сразу во всех маршрутизаторах, а не в тех копиях, до которых дошли руки.
/// URL релея **должен** быть абсолютным: `my-relay.vercel.app` без схемы
/// «настроен», но `format!("{relay}{path}")` даёт scheme-less URL — reqwest
/// отвечает `Kind::Builder` («builder error»), и пользователь видит
/// бессмысленное «неверный URL запроса» на каждом запросе.
///
/// Если провайдер привязан к релею, но URL слота не задан — падаем **ошибкой**,
/// а не молча идём напрямую. Причина: пользователь привязал релей, потому что
/// прямой доступ заблокирован; молчаливый прямой запрос выглядел бы
/// как «релей сломался» и побудил бы его чинить не то.
pub fn relay_route_base(
    provider: &ProviderConfig,
    config: &GatewayConfig,
) -> Result<String, String> {
    let slot = provider_relay_slot(provider, config)?;
    match slot
        .url
        .as_deref()
        .and_then(cloud_routers_core::config::relay_base_url)
    {
        Some(base) => Ok(base),
        None => {
            let described = slot
                .url
                .as_deref()
                .filter(|s| !cloud_routers_core::config::trim_base_url(s).is_empty())
                .map_or_else(
                    || "не задан".to_string(),
                    |raw| format!("задан без http:// или https:// префикса: «{raw}»"),
                );
            Err(format!(
                "Провайдер «{}» привязан к релею «{}», но URL релея {}",
                provider.id, slot.id, described
            ))
        }
    }
}

/// Сетевой прокси из слота вида proxy — или причина невозможности.
///
/// Жёсткая ошибка при битой спеке: пользователь привязал прокси, потому что
/// прямой доступ не работает; молчаливый прямой запрос выглядел бы как
/// «прокси сломался» (тот же принцип, что у воркер-релея без URL — тест
/// `broken_proxy_slot_is_a_hard_error_not_silent_direct`).
pub fn proxy_spec_from_slot(slot: &RelaySlot) -> Result<ProxySpec, String> {
    let mut missing: Vec<&str> = Vec::new();
    let host = slot
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty());
    if host.is_none() {
        missing.push("хост");
    }
    let port = slot.port.filter(|p| *p != 0);
    if port.is_none() {
        missing.push("порт");
    }
    let kind = slot.proxy_type.as_deref().unwrap_or("");
    if kind != PROXY_TYPE_SOCKS5 && kind != PROXY_TYPE_HTTP {
        missing.push("тип (socks5|http)");
    }
    if !missing.is_empty() {
        return Err(format!(
            "Прокси-релей «{}» настроен не полностью: не задан(ы) {}. Заполните слот на вкладке «Релей».",
            slot.id,
            missing.join(", ")
        ));
    }
    Ok(ProxySpec {
        kind: kind.to_string(),
        host: host.expect("проверено выше").to_string(),
        port: port.expect("проверено выше"),
        user: slot.proxy_user.clone().filter(|u| !u.trim().is_empty()),
        password: slot.proxy_password.clone().filter(|p| !p.trim().is_empty()),
    })
}

/// Маршрут с учётом вида слота, когда прямой URL уже собран (Kiro-протокол).
///
/// Общий источник вида слота для `resolve_route` и Kiro: воркер-релей
/// (`Relay`, склейка `{relay}{RELAY_PATH_PREFIX}{relay_suffix}`) или сетевой
/// прокси (`Proxied`, URL остаётся прямым). Так правило вида слота действует
/// во всех маршрутизаторах сразу, а не в копиях, до которых дошли руки.
pub fn route_with_relay_slot(
    provider: &ProviderConfig,
    config: &GatewayConfig,
    direct_url: String,
    relay_suffix: &str,
) -> Result<Route, String> {
    Ok(routes_with_relay_slots(provider, config, direct_url, relay_suffix)?
        .into_iter()
        .next()
        .expect("routes_with_relay_slots непуст")
        .route)
}

/// Проверить пригодность слота без сборки URL/маршрута.
///
/// Общий SSOT для `route_for_slot`/`routes_with_relay_slots` и отбора слотов
/// в `route_provider`: битый слот комбо релеев должен пропускаться с причиной,
/// а не ронять всю цепочку.
pub fn validate_relay_slot(slot: &RelaySlot) -> Result<(), String> {
    if slot.kind == RELAY_KIND_PROXY {
        proxy_spec_from_slot(slot).map(|_| ())
    } else {
        relay_slot_base_url(slot).map(|_| ())
    }
}

fn relay_slot_base_url(slot: &RelaySlot) -> Result<String, String> {
    match slot
        .url
        .as_deref()
        .and_then(cloud_routers_core::config::relay_base_url)
    {
        Some(base) => Ok(base),
        None => {
            let described = slot
                .url
                .as_deref()
                .filter(|s| !cloud_routers_core::config::trim_base_url(s).is_empty())
                .map_or_else(
                    || "не задан".to_string(),
                    |raw| format!("задан без http:// или https:// префикса: «{raw}»"),
                );
            Err(format!(
                "Релей «{}»: URL релея {}",
                slot.id, described
            ))
        }
    }
}

/// Маршрут для одного слота (с проверкой его URL/прокси-спеки).
pub fn route_for_slot(
    slot: &RelaySlot,
    combo_name: Option<String>,
    direct_url: String,
    relay_suffix: &str,
) -> Result<ResolvedRoute, String> {
    let slot_id = Some(slot.id.clone());
    if slot.kind == RELAY_KIND_PROXY {
        return Ok(ResolvedRoute {
            slot_id,
            combo_name,
            route: Route::Proxied {
                url: direct_url,
                proxy: proxy_spec_from_slot(slot)?,
            },
        });
    }
    let relay = relay_slot_base_url(slot)?;
    Ok(ResolvedRoute {
        slot_id,
        combo_name,
        route: Route::Relay {
            url: format!("{relay}{RELAY_PATH_PREFIX}{relay_suffix}"),
            target_url: direct_url,
            token: slot.usable_secret().filter(|t| !t.trim().is_empty()),
        },
    })
}


/// Все кандидаты маршрута провайдера: Direct или цепочка слотов (комбо/слот).
///
/// Одиночный слот с битой спекой — жёсткая ошибка. В комбо битый слот
/// пропускается с `warn`; если годных нет — ошибка со всеми причинами.
pub fn routes_with_relay_slots(
    provider: &ProviderConfig,
    config: &GatewayConfig,
    direct_url: String,
    relay_suffix: &str,
) -> Result<Vec<ResolvedRoute>, String> {
    let Some((slots, combo)) = provider_relay_slots(provider, config)? else {
        return Ok(vec![ResolvedRoute::direct(direct_url)]);
    };
    if slots.len() == 1 && combo.is_none() {
        return Ok(vec![route_for_slot(
            slots[0],
            combo,
            direct_url,
            relay_suffix,
        )?]);
    }
    let mut valid = Vec::new();
    let mut errors = Vec::new();
    for slot in slots {
        match route_for_slot(slot, combo.clone(), direct_url.clone(), relay_suffix) {
            Ok(r) => valid.push(r),
            Err(e) => {
                log::warn!("cloud-routers: слот релея пропущен: {e}");
                errors.push(e);
            }
        }
    }
    if valid.is_empty() {
        return Err(format!(
            "Провайдер «{}»: ни один слот цепочки релеев не годен: {}",
            provider.id,
            errors.join("; ")
        ));
    }
    Ok(valid)
}

/// Собрать маршрут для апстрим-пути — ресурс **относительно** `base_url`.
///
/// `base_url` включает версионный сегмент (конвенция модуля), путь ресурса —
/// без версии: `MODELS_PATH`, `CHAT_COMPLETIONS_PATH`. Релей получает
/// `{relay}{RELAY_PATH_PREFIX}{path}`, а цель — абсолютным URL в
/// `x-target-url`; сетевой прокси оставляет URL прямым (спека — в
/// `Route::Proxied`).
pub fn resolve_route(
    provider: &ProviderConfig,
    config: &GatewayConfig,
    upstream_path: &str,
) -> Result<Route, String> {
    Ok(resolve_routes(provider, config, upstream_path)?
        .into_iter()
        .next()
        .expect("resolve_routes непуст")
        .route)
}

/// Все кандидаты маршрута для апстрим-пути (ресурс относительно `base_url`).
pub fn resolve_routes(
    provider: &ProviderConfig,
    config: &GatewayConfig,
    upstream_path: &str,
) -> Result<Vec<ResolvedRoute>, String> {
    let direct = format!(
        "{}{}",
        cloud_routers_core::config::trim_base_url(&provider.base_url),
        upstream_path
    );
    routes_with_relay_slots(provider, config, direct, upstream_path)
}

/// Отобрать заголовки клиента для пересылки апстриму.
///
/// Возвращает **новую** карту: входные `HeaderMap` не мутируются, иначе один
/// запрос мог бы повлиять на другой через переиспользованные структуры.
pub fn forward_headers(src: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in src.iter() {
        if !is_forwardable(name.as_str()) {
            continue;
        }
        if let Ok(v) = HeaderValue::from_bytes(value.as_bytes()) {
            out.insert(name.clone(), v);
        }
        // Значение, не пережившее HeaderValue, молча пропускается: заголовок —
        // необязательная часть запроса, и ронять из-за него пересылку нельзя.
    }
    out
}

/// Разрешён ли заголовок к пересылке.
pub fn is_forwardable(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    // Явные запреты. `authorization` и `x-api-key` — локальные секреты IDE,
    // их нельзя передавать провайдеру ни при каких условиях.
    if matches!(
        lower.as_str(),
        "authorization" | "x-api-key" | "cookie" | "host" | "content-length"
    ) {
        return false;
    }
    if FORWARD_EXACT.contains(&lower.as_str()) {
        return true;
    }
    FORWARD_PREFIXES.iter().any(|p| lower.starts_with(p))
}

/// Подставить реальный id модели в тело запроса.
///
/// Возвращает готовые байты. Ошибки (нет `model`, не объект) превращаются в
/// понятный текст: клиент увидит `400` с объяснением, а не `500`.
pub fn rewrite_body(body: &mut serde_json::Value, upstream_model: &str) -> Result<Vec<u8>, String> {
    if !body.is_object() {
        return Err("Тело запроса должно быть JSON-объектом".to_string());
    }
    let obj = body.as_object_mut().expect("проверено is_object выше");
    obj.insert(
        "model".to_string(),
        serde_json::Value::String(upstream_model.to_string()),
    );
    serde_json::to_vec(body).map_err(|e| format!("Не удалось сериализовать тело запроса: {}", e))
}

/// Заголовок `Authorization` для апстрима.
pub fn auth_header(api_key: &str) -> HeaderValue {
    // Значение формируется нами из ключа, который сам пришёл из JSON-конфига.
    // Единственный «плохой» случай — ключ с не-ASCII, тогда reqwest вернёт
    // ошибку при сборке запроса, и мы её увидим как ошибку отправки.
    HeaderValue::from_str(&format!("Bearer {}", api_key.trim()))
        .unwrap_or_else(|_| HeaderValue::from_static("Bearer invalid"))
}

/// Добавить служебные заголовки маршрута (релей или `User-Agent`).
pub fn apply_route_headers(route: &Route, headers: &mut HeaderMap) {
    match route {
        Route::Direct { .. } | Route::Proxied { .. } => {}
        Route::Relay {
            target_url, token, ..
        } => {
            if let Ok(v) = HeaderValue::from_str(target_url) {
                headers.insert(HeaderName::from_static(HDR_TARGET_URL), v);
            }
            if let Some(t) = token {
                if let Ok(v) = HeaderValue::from_str(t) {
                    headers.insert(HeaderName::from_static(HDR_RELAY_TOKEN), v);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cloud_routers_core::config::AccountKey;

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.insert(
                HeaderName::try_from(*k).expect("name"),
                HeaderValue::from_str(v).expect("value"),
            );
        }
        m
    }

    fn provider(base: &str, relay_id: Option<&str>) -> ProviderConfig {
        ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: base.into(),
            relay_id: relay_id.map(|s| s.to_string()),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk-1".into(),
                is_active: true,
                name: None,
            }],
            ..Default::default()
        }
    }

    fn slot(id: &str, url: Option<&str>, token: Option<&str>) -> RelaySlot {
        RelaySlot {
            id: id.into(),
            kind: cloud_routers_core::config::RELAY_KIND_VERCEL.into(),
            url: url.map(|s| s.to_string()),
            relay_secret: token.map(|s| s.to_string()),
            ..Default::default()
        }
    }

    fn config_with_slots(slots: &[RelaySlot]) -> GatewayConfig {
        GatewayConfig {
            relays: slots.to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn direct_route_appends_path_without_double_slash() {
        let p = provider("https://api.groq.com/openai/v1/", None);
        let r = resolve_route(&p, &config_with_slots(&[]), CHAT_COMPLETIONS_PATH).expect("route");
        assert_eq!(
            r,
            Route::Direct {
                url: "https://api.groq.com/openai/v1/chat/completions".into()
            }
        );
        assert!(!r.is_relay());
    }

    #[test]
    fn relay_route_targets_absolute_upstream_url() {
        // Регрессия против схемы «x-target-host + pathname»: склейка host+path
        // без конвенции версионных баз снова дала бы двойной /v1; target_url —
        // полный URL, собранный здесь, а не в воркере.
        let p = provider("https://api.groq.com/openai/v1", Some("vercel"));
        let cfg = config_with_slots(&[slot(
            "vercel",
            Some("https://relay.vercel.app/"),
            Some("secret"),
        )]);
        let r = resolve_route(&p, &cfg, CHAT_COMPLETIONS_PATH).expect("route");
        match &r {
            Route::Relay {
                url,
                target_url,
                token,
            } => {
                assert_eq!(url, "https://relay.vercel.app/api/gateway/chat/completions");
                assert_eq!(
                    target_url,
                    "https://api.groq.com/openai/v1/chat/completions"
                );
                assert_eq!(token.as_deref(), Some("secret"));
            }
            other => panic!("ожидался Relay, получен {:?}", other),
        }
        assert!(r.is_relay());
    }

    #[test]
    fn relay_without_url_is_a_hard_error_not_silent_direct() {
        // Пользователь привязал релей из-за блокировки. Молчаливый прямой запрос
        // выглядел бы как «релей сломался».
        let p = provider("https://api.groq.com/openai/v1", Some("vercel"));
        let err = resolve_route(
            &p,
            &config_with_slots(&[slot("vercel", None, None)]),
            CHAT_COMPLETIONS_PATH,
        )
        .expect_err("must fail");
        assert!(err.contains("URL релея не задан"), "{err}");
    }

    #[test]
    fn relay_blank_url_counts_as_missing() {
        let p = provider("https://api.groq.com/openai/v1", Some("vercel"));
        assert!(resolve_route(
            &p,
            &config_with_slots(&[slot("vercel", Some("   "), None)]),
            CHAT_COMPLETIONS_PATH
        )
        .is_err());
    }

    #[test]
    fn relay_url_without_scheme_is_named_not_builder_error() {
        // Кейс 22.10.2026: конфиг содержал релей без схемы, и каждый запрос
        // падал reqwest'ом «builder error». Причина обязана называть поле.
        let p = provider("https://api.groq.com/openai/v1", Some("vercel"));
        let err = resolve_route(
            &p,
            &config_with_slots(&[slot("vercel", Some("my-relay.vercel.app"), Some("tok"))]),
            CHAT_COMPLETIONS_PATH,
        )
        .expect_err("must fail");
        assert!(err.contains("my-relay.vercel.app"), "{err}");
        assert!(err.contains("http:// или https://"), "{err}");
        assert!(!err.contains("builder"), "{err}");
    }

    #[test]
    fn relay_slot_missing_is_a_hard_error_not_silent_direct() {
        // 27.10.2026: привязка провайдера к удалённому слоту — конфигурационная
        // ошибка с именем слота, а не тихий прямой запрос.
        let p = provider("https://api.groq.com/openai/v1", Some("ghost"));
        let err = resolve_route(&p, &config_with_slots(&[]), CHAT_COMPLETIONS_PATH)
            .expect_err("must fail");
        assert!(err.contains("ghost"), "{err}");
    }

    #[test]
    fn proxy_slot_routes_direct_url_with_spec() {
        // Прокси-слот не переписывает URL (у воркера — своя склейка путей):
        // запрос идёт на прямую цель, проксируются только соединения.
        let p = provider("https://api.groq.com/openai/v1", Some("px"));
        let mut s = slot("px", None, None);
        s.kind = RELAY_KIND_PROXY.into();
        s.proxy_type = Some(PROXY_TYPE_SOCKS5.into());
        s.host = Some("127.0.0.1".into());
        s.port = Some(1080);
        let r = resolve_route(&p, &config_with_slots(&[s]), CHAT_COMPLETIONS_PATH).expect("route");
        match &r {
            Route::Proxied { url, proxy } => {
                assert_eq!(url, "https://api.groq.com/openai/v1/chat/completions");
                assert_eq!(proxy.kind, PROXY_TYPE_SOCKS5);
                assert_eq!(proxy.port, 1080);
            }
            other => panic!("ожидался Proxied, получен {:?}", other),
        }
        assert!(!r.is_relay());
        assert!(r.proxy().is_some());
    }

    #[test]
    fn default_relay_id_resolves_to_active_slot_and_follows_it() {
        // Заявка 10.12.2026: «по умолчанию (‹имя›)» в селекте провайдера.
        // Привязка — не копия id активного слота, а ссылка на дефолт: смена
        // активного релея меняет маршрут провайдера без перепривязки.
        let p = provider(
            "https://api.groq.com/openai/v1",
            Some(cloud_routers_core::config::RELAY_ID_DEFAULT),
        );
        let mut cfg = config_with_slots(&[
            slot("vercel", Some("https://relay.vercel.app"), Some("t1")),
            slot(
                "cf-main",
                Some("https://cf.example.workers.dev"),
                Some("t2"),
            ),
        ]);
        cfg.active_relay = Some("cf-main".into());
        let r = resolve_route(&p, &cfg, CHAT_COMPLETIONS_PATH).expect("route");
        match &r {
            Route::Relay { url, token, .. } => {
                assert_eq!(
                    url,
                    "https://cf.example.workers.dev/api/gateway/chat/completions"
                );
                assert_eq!(token.as_deref(), Some("t2"));
            }
            other => panic!("ожидался Relay активного слота, получен {:?}", other),
        }
        // Дефолт переключили — провайдер пошёл новым, привязку не трогая.
        cfg.active_relay = Some("vercel".into());
        let r = resolve_route(&p, &cfg, CHAT_COMPLETIONS_PATH).expect("route");
        assert!(
            matches!(&r, Route::Relay { url, .. } if url.starts_with("https://relay.vercel.app")),
            "'{r:?}'"
        );
    }

    #[test]
    fn default_relay_id_without_active_slot_is_a_hard_error() {
        // Молчаливый прямой запрос здесь недопустим по тому же принципу, что
        // у слота без URL: провайдер явно выбрал «через релей».
        let p = provider(
            "https://api.groq.com/openai/v1",
            Some(cloud_routers_core::config::RELAY_ID_DEFAULT),
        );
        let err = resolve_route(
            &p,
            &config_with_slots(&[slot("vercel", Some("https://relay.vercel.app"), None)]),
            CHAT_COMPLETIONS_PATH,
        )
        .expect_err("must fail");
        assert!(err.contains("активного релея нет"), "{err}");
    }

    #[test]
    fn broken_proxy_slot_is_a_hard_error_not_silent_direct() {
        // Пользователь привязал прокси, потому что прямой доступ не работает:
        // битая спека обязана ронять запрос с именем недостающего поля.
        let p = provider("https://api.groq.com/openai/v1", Some("px"));
        let mut s = slot("px", None, None);
        s.kind = RELAY_KIND_PROXY.into();
        let err = resolve_route(&p, &config_with_slots(&[s]), CHAT_COMPLETIONS_PATH)
            .expect_err("must fail");
        assert!(err.contains("настроен не полностью"), "{err}");
        assert!(err.contains("хост"), "{err}");
    }

    #[test]
    fn proxied_route_adds_no_relay_headers() {
        let p = provider("https://api.groq.com/openai/v1", Some("px"));
        let mut s = slot("px", None, None);
        s.kind = RELAY_KIND_PROXY.into();
        s.proxy_type = Some(PROXY_TYPE_HTTP.into());
        s.host = Some("proxy.local".into());
        s.port = Some(3128);
        let route =
            resolve_route(&p, &config_with_slots(&[s]), CHAT_COMPLETIONS_PATH).expect("route");
        let mut h = HeaderMap::new();
        apply_route_headers(&route, &mut h);
        assert!(h.get(HDR_TARGET_URL).is_none());
        assert!(h.get(HDR_RELAY_TOKEN).is_none());
    }

    #[test]
    fn kiro_route_helper_supports_proxy_slot() {
        // route_with_relay_slot — общий источник вида слота для Kiro: прокси
        // обязан резолвиться так же, как в resolve_route.
        let p = provider("https://kiro.api", Some("px"));
        let mut s = slot("px", None, None);
        s.kind = RELAY_KIND_PROXY.into();
        s.proxy_type = Some(PROXY_TYPE_HTTP.into());
        s.host = Some("proxy.local".into());
        s.port = Some(3128);
        let r = route_with_relay_slot(
            &p,
            &config_with_slots(&[s]),
            "https://kiro.api/models".into(),
            "ListAvailableModels",
        )
        .expect("route");
        match &r {
            Route::Proxied { url, .. } => assert_eq!(url, "https://kiro.api/models"),
            other => panic!("ожидался Proxied, получен {:?}", other),
        }
    }

    #[test]
    fn relay_token_comes_from_the_bound_slot() {
        // Два слота с разными секретами: провайдер обязан получить секрет
        // СВОЕГО слота, а не активного или первого.
        let cfg = config_with_slots(&[
            slot("vercel", Some("https://a.vercel.app"), Some("tok-a")),
            slot("cf-main", Some("https://b.workers.dev"), Some("tok-b")),
        ]);
        let p = provider("https://api.groq.com/openai/v1", Some("cf-main"));
        let r = resolve_route(&p, &cfg, CHAT_COMPLETIONS_PATH).expect("route");
        match &r {
            Route::Relay { token, .. } => assert_eq!(token.as_deref(), Some("tok-b")),
            other => panic!("ожидался Relay, получен {:?}", other),
        }
    }

    #[test]
    fn relay_route_headers_carry_target_and_token() {
        let p = provider("https://api.groq.com/openai/v1", Some("vercel"));
        let cfg = config_with_slots(&[slot(
            "vercel",
            Some("https://relay.vercel.app"),
            Some("s3cret"),
        )]);
        let route = resolve_route(&p, &cfg, CHAT_COMPLETIONS_PATH).expect("route");
        let mut h = HeaderMap::new();
        apply_route_headers(&route, &mut h);
        assert_eq!(
            h.get(HDR_TARGET_URL)
                .expect("target")
                .to_str()
                .expect("str"),
            "https://api.groq.com/openai/v1/chat/completions"
        );
        assert_eq!(
            h.get(HDR_RELAY_TOKEN)
                .expect("token")
                .to_str()
                .expect("str"),
            "s3cret"
        );
    }

    #[test]
    fn direct_route_adds_no_relay_headers() {
        let p = provider("https://api.groq.com/openai/v1", None);
        let route =
            resolve_route(&p, &config_with_slots(&[]), CHAT_COMPLETIONS_PATH).expect("route");
        let mut h = HeaderMap::new();
        apply_route_headers(&route, &mut h);
        assert!(h.get(HDR_TARGET_URL).is_none());
        assert!(h.get(HDR_RELAY_TOKEN).is_none());
    }

    #[test]
    fn headers_whitelist_forwards_expected_and_drops_secrets() {
        let src = hm(&[
            ("content-type", "application/json"),
            ("accept", "text/event-stream"),
            ("accept-language", "ru"),
            ("openai-organization", "org-1"),
            ("x-stainless-lang", "js"),
            ("anthropic-version", "2023-06-01"),
        ]);
        let out = forward_headers(&src);
        for want in [
            "content-type",
            "accept",
            "accept-language",
            "openai-organization",
            "x-stainless-lang",
            "anthropic-version",
        ] {
            assert!(out.contains_key(want), "не переслан {}", want);
        }
    }

    #[test]
    fn headers_never_forward_client_secrets() {
        // Локальный токен IDE и cookie браузера не должны уйти третьей стороне.
        let src = hm(&[
            ("authorization", "Bearer ide-local-token"),
            ("x-api-key", "ide-secret"),
            ("cookie", "session=abc"),
            ("host", "127.0.0.1:20131"),
            ("content-length", "123"),
        ]);
        let out = forward_headers(&src);
        for forbidden in [
            "authorization",
            "x-api-key",
            "cookie",
            "host",
            "content-length",
        ] {
            assert!(!out.contains_key(forbidden), "{} утек в апстрим", forbidden);
        }
        assert!(out.is_empty());
    }

    #[test]
    fn headers_drop_unknown_and_hop_by_hop() {
        let src = hm(&[
            ("connection", "keep-alive"),
            ("transfer-encoding", "chunked"),
            ("upgrade", "websocket"),
            ("x-forwarded-for", "10.0.0.1"),
            ("user-agent", "curl/8"),
        ]);
        assert!(forward_headers(&src).is_empty());
    }

    #[test]
    fn is_forwardable_is_case_insensitive() {
        assert!(is_forwardable("Content-Type"));
        assert!(is_forwardable("OPENAI-BETA"));
        assert!(!is_forwardable("Authorization"));
    }

    #[test]
    fn rewrite_body_swaps_only_model() {
        let mut body: serde_json::Value = serde_json::from_str(
            r#"{"model":"groq/llama-3.3-70b","messages":[{"role":"user","content":"hi"}],
                "stream":true,"temperature":0.4,"tools":[{"type":"function"}],
                "some_future_field":{"a":1}}"#,
        )
        .expect("json");
        let bytes = rewrite_body(&mut body, "llama-3.3-70b-versatile").expect("rewrite");
        let back: serde_json::Value = serde_json::from_slice(&bytes).expect("json back");
        assert_eq!(back["model"], "llama-3.3-70b-versatile");
        // Всё остальное — без изменений, включая поля, которых шлюз не знает.
        assert_eq!(back["messages"][0]["content"], "hi");
        assert_eq!(back["stream"], true);
        assert_eq!(back["temperature"], 0.4);
        assert_eq!(back["tools"][0]["type"], "function");
        assert_eq!(back["some_future_field"]["a"], 1);
    }

    #[test]
    fn rewrite_body_accepts_missing_stream_flag() {
        let mut body: serde_json::Value =
            serde_json::from_str(r#"{"model":"groq/m1"}"#).expect("json");
        rewrite_body(&mut body, "m1").expect("rewrite");
        assert_eq!(body["model"], "m1");
    }

    #[test]
    fn rewrite_body_rejects_non_object() {
        let mut arr = serde_json::json!([1, 2, 3]);
        assert!(rewrite_body(&mut arr, "m1").is_err());
        let mut s = serde_json::json!("hello");
        assert!(rewrite_body(&mut s, "m1").is_err());
    }

    #[test]
    fn auth_header_uses_bearer_scheme_and_trims() {
        assert_eq!(
            auth_header("  gsk-1  ").to_str().expect("str"),
            "Bearer gsk-1"
        );
    }

    #[test]
    fn auth_header_survives_non_ascii_key_without_panicking() {
        // Ключ с не-ASCII нельзя положить в HeaderValue. Падать нельзя — вернём
        // маркер; ошибка всплывёт как ошибка отправки, а не как паника.
        let v = auth_header("ключ-не-латиница");
        assert!(!v.is_sensitive());
    }

    // ── Route::describe: маршрут в журнале (запрос владельца 24.11.2026) ──

    #[test]
    fn describe_direct_says_directly() {
        let r = Route::Direct {
            url: "https://api.groq.com/openai/v1/chat/completions".into(),
        };
        assert_eq!(r.describe(None), "напрямую");
    }

    #[test]
    fn describe_relay_names_slot_and_host() {
        // По журналу должно быть видно, через какой релей шёл запрос:
        // слот (id привязки) + хост деплоя.
        let r = Route::Relay {
            url: "https://relay-abc123.vercel.app/api/gateway/chat/completions".into(),
            target_url: "https://api.groq.com/openai/v1/chat/completions".into(),
            token: Some("secret".into()),
        };
        assert_eq!(
            r.describe(Some("vercel")),
            "через релей «vercel» (relay-abc123.vercel.app)"
        );
        // Без привязки (релей не указан) — «?», но хост всё равно виден.
        assert_eq!(
            r.describe(None),
            "через релей «?» (relay-abc123.vercel.app)"
        );
    }

    #[test]
    fn combo_routes_resolve_slots_default_and_mixed_chain() {
        let base = "https://api.groq.com/openai/v1";
        let cfg = || {
            let mut c = GatewayConfig::default();
            c.relays = vec![
                slot("s1", Some("https://relay1.example"), Some("tok1")),
                slot("s2", Some("https://relay2.example"), Some("tok2")),
                {
                    let mut px = slot("px", None, None);
                    px.kind = RELAY_KIND_PROXY.into();
                    px.proxy_type = Some(PROXY_TYPE_HTTP.into());
                    px.host = Some("127.0.0.1".into());
                    px.port = Some(3128);
                    px
                },
            ];
            c.relay_combos.push(RelayComboConfig {
                name: "chain".into(),
                members: vec!["s1".into(), "px".into(), "s2".into()],
            });
            c
        };

        // Direct.
        let p = provider(base, None);
        let routes = resolve_routes(&p, &cfg(), CHAT_COMPLETIONS_PATH).expect("direct");
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].slot_id, None);
        assert_eq!(routes[0].combo_name, None);
        assert_eq!(routes[0].route_key(), "direct");
        assert_eq!(routes[0].describe(None), "напрямую");

        // Один слот.
        let p = provider(base, Some("s1"));
        let routes = resolve_routes(&p, &cfg(), CHAT_COMPLETIONS_PATH).expect("slot");
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].slot_id.as_deref(), Some("s1"));
        assert_eq!(routes[0].combo_name, None);
        assert_eq!(routes[0].route_key(), "relay:s1");
        assert!(routes[0].describe(None).contains("через релей «s1»"));

        // __default__ → слот.
        let mut c = cfg();
        c.active_relay = Some("s2".into());
        let p = provider(base, Some(RELAY_ID_DEFAULT));
        let routes = resolve_routes(&p, &c, CHAT_COMPLETIONS_PATH).expect("default slot");
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].slot_id.as_deref(), Some("s2"));
        assert_eq!(routes[0].combo_name, None);

        // Комбо: worker → proxy → worker, фактический slot_id у каждого.
        let p = provider(base, Some("chain"));
        let routes = resolve_routes(&p, &cfg(), CHAT_COMPLETIONS_PATH).expect("combo");
        assert_eq!(routes.len(), 3);
        assert_eq!(routes[0].slot_id.as_deref(), Some("s1"));
        assert_eq!(routes[0].combo_name.as_deref(), Some("chain"));
        assert_eq!(routes[0].route_key(), "relay:s1");
        assert!(routes[0].describe(None).contains("через релей «s1»"));
        assert!(routes[0].describe(None).contains("комбо «chain»"));

        assert_eq!(routes[1].slot_id.as_deref(), Some("px"));
        assert_eq!(routes[1].combo_name.as_deref(), Some("chain"));
        assert!(matches!(&routes[1].route, Route::Proxied { .. }));
        assert_eq!(routes[1].route_key(), "proxy:http://127.0.0.1:3128");
        assert!(routes[1].describe(None).contains("через прокси «px»"));
        assert!(routes[1].describe(None).contains("комбо «chain»"));

        assert_eq!(routes[2].slot_id.as_deref(), Some("s2"));
        assert_eq!(routes[2].route_key(), "relay:s2");

        // __default__ → комбо.
        let mut c = cfg();
        c.active_relay = Some("chain".into());
        let p = provider(base, Some(RELAY_ID_DEFAULT));
        let routes = resolve_routes(&p, &c, CHAT_COMPLETIONS_PATH).expect("default combo");
        assert_eq!(routes.len(), 3);
        assert!(routes
            .iter()
            .all(|r| r.combo_name.as_deref() == Some("chain")));
        assert_eq!(routes[0].slot_id.as_deref(), Some("s1"));
    }

    #[test]
    fn describe_uses_actual_relay_combo_name_for_logs() {
        let route = ResolvedRoute {
            slot_id: Some("s1".into()),
            combo_name: None,
            route: Route::Relay {
                url: "https://relay-abc123.vercel.app/api/gateway/chat/completions".into(),
                target_url: "https://api.groq.com/openai/v1/chat/completions".into(),
                token: Some("secret".into()),
            },
        };
        let described = route.describe(Some("combo-relays"));
        assert!(
            described.contains("через релей «s1» (relay-abc123.vercel.app) [комбо «combo-relays»]"),
            "{described}"
        );
        assert!(
            !described.contains("[комбо «s1»]"),
            "имя слота не должно подменять имя комбо: {described}"
        );
        assert!(!route.describe(None).contains("[комбо"));

        let direct = ResolvedRoute::direct("https://example.com/chat".into());
        assert_eq!(direct.describe(Some("combo-relays")), "напрямую [комбо «combo-relays»]");
        assert_eq!(direct.describe(None), "напрямую");
    }

    #[test]
    fn combo_routes_skip_broken_member_and_fail_when_all_broken() {
        let base = "https://api.groq.com/openai/v1";
        let mut c = GatewayConfig::default();
        c.relays = vec![
            slot("bad", None, None),
            slot("good", Some("https://good.example"), Some("tok")),
        ];
        c.relay_combos.push(RelayComboConfig {
            name: "mixed".into(),
            members: vec!["bad".into(), "good".into()],
        });
        c.relay_combos.push(RelayComboConfig {
            name: "dead".into(),
            members: vec!["bad".into()],
        });

        // Одиночный битый слот — жёсткая ошибка.
        let p = provider(base, Some("bad"));
        let err = resolve_routes(&p, &c, CHAT_COMPLETIONS_PATH).expect_err("single broken");
        assert!(err.contains("URL релея не задан"), "{err}");

        // Комбо: битый пропущен с warn, живой остался.
        let p = provider(base, Some("mixed"));
        let routes = resolve_routes(&p, &c, CHAT_COMPLETIONS_PATH).expect("one live");
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].slot_id.as_deref(), Some("good"));
        assert_eq!(routes[0].combo_name.as_deref(), Some("mixed"));

        // Комбо, где все слоты битые — жёсткая ошибка со всеми причинами.
        let p = provider(base, Some("dead"));
        let err = resolve_routes(&p, &c, CHAT_COMPLETIONS_PATH).expect_err("all broken");
        assert!(err.contains("ни один слот цепочки релеев не годен"), "{err}");
        assert!(err.contains("bad"), "{err}");
    }

    #[test]
    fn describe_proxied_names_proxy_spec() {
        let r = Route::Proxied {
            url: "https://api.groq.com/openai/v1/chat/completions".into(),
            proxy: ProxySpec {
                kind: PROXY_TYPE_SOCKS5.into(),
                host: "127.0.0.1".into(),
                port: 1080,
                user: None,
                password: None,
            },
        };
        assert_eq!(
            r.describe(Some("px")),
            "через прокси socks5://127.0.0.1:1080"
        );
    }
}
