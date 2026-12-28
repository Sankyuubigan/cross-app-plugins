//! Конфигурация шлюза: провайдеры, ключи, обнаруженные модели, релей.
//!
//! Всё в этом модуле — **сериализуемое и персистентное**. Временного состояния
//! (кулдауны, счётчик ротации) здесь нет намеренно: оно живёт в памяти, см. [`crate::keys`].
//!
//! Причина принципиальная. В исходном ТЗ ключ содержал
//! `#[serde(skip)] cooldown_until: Option<Instant>`. Это смешивало два разных
//! жизненных цикла в одну структуру: `Instant` не сериализуется, не сравнивается
//! между процессами и обнуляется при рестарте — поле молча терялось бы при любой
//! перезаписи конфига, а правка конфига из дашборда обнуляла бы кулдауны у
//! живого провайдера. Разделение делает такое невозможным конструктивно.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Порт шлюза по умолчанию.
///
/// Продолжает семейство портов плагина (`9router` 20128, `gateway` 20131),
/// чтобы все шлюзы плагина были видны в диспетчере задач и
/// `netstat` рядом. Значение 28888 из исходного ТЗ не использовано: оно ничего
/// не кодирует и для пользователя выглядит как случайное число.
pub const DEFAULT_PORT: u16 = 20131;

/// Адрес по умолчанию. Только loopback: шлюз держит API-ключи провайдеров и
/// не должен быть доступен из сети.
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// Вид релея: Vercel Edge Function.
pub const RELAY_KIND_VERCEL: &str = "vercel";
/// Вид релея: Cloudflare Workers.
pub const RELAY_KIND_CLOUDFLARE: &str = "cloudflare";
/// Вид релея: сетевой прокси (socks5/http) — трафик к провайдерам идёт через него напрямую.
pub const RELAY_KIND_PROXY: &str = "proxy";
/// Тип сетевого прокси: SOCKS5.
pub const PROXY_TYPE_SOCKS5: &str = "socks5";
/// Тип сетевого прокси: HTTP CONNECT.
pub const PROXY_TYPE_HTTP: &str = "http";
/// Привязка провайдера «по умолчанию» (`ProviderConfig::relay_id`): резолвится
/// в активный слот (`GatewayConfig::active_slot`) на каждый запрос. Значение
/// зарезервировано: слот с таким id создать нельзя (да и slug-валлидация
/// подчёркиваний в начале не пропускает) — иначе «по умолчанию» молча
/// превратилось бы в обычный слот с этим именем.
pub const RELAY_ID_DEFAULT: &str = "__default__";

/// Подключённый релей («слот»).
///
/// После миграции — единственный источник правды про URL и секрет релея;
/// `vercel_relay_url`/`vercel_relay_token` остаются только как место чтения
/// старых конфигов и очищаются при первом сохранении (SSOT - документация
/// миграции см. `GatewayConfig::migrate_relay_slots`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RelaySlot {
    /// Slug-идентификатор ("vercel", "cf-main"). На него ссылается
    /// `active_relay`; `/` в id запрещён тем же запретом, что у провайдеров.
    pub id: String,
    /// Вид - [`RELAY_KIND_VERCEL`], [`RELAY_KIND_CLOUDFLARE`] или [`RELAY_KIND_PROXY`].
    pub kind: String,
    /// Публичный base релея; при `None` запрос со слотами хранит настройки
    /// деплоя, но сам релей может быть ещё не развёрнут.
    pub url: Option<String>,
    /// Общий секрет воркера: `x-relay-token` одновременно с клиентской
    /// стороны и `RELAY_TOKEN` в окружении воркера.
    pub relay_secret: Option<String>,
    /// Для cloudflare: Account ID деплоя.
    pub cf_account_id: Option<String>,
    /// Для cloudflare: имя Worker-скрипта (из него собирается workers.dev URL).
    pub cf_script_name: Option<String>,
    /// Для вида [`RELAY_KIND_PROXY`]: тип прокси ([`PROXY_TYPE_SOCKS5`] или [`PROXY_TYPE_HTTP`]).
    pub proxy_type: Option<String>,
    /// Для вида [`RELAY_KIND_PROXY`]: хост прокси-сервера (имя или IP).
    pub host: Option<String>,
    /// Для вида [`RELAY_KIND_PROXY`]: порт прокси-сервера (1..=65535).
    pub port: Option<u16>,
    /// Для вида [`RELAY_KIND_PROXY`]: логин прокси (не задан/пуст — без авторизации).
    pub proxy_user: Option<String>,
    /// Для вида [`RELAY_KIND_PROXY`]: пароль прокси (опционален).
    pub proxy_password: Option<String>,
}

impl Default for RelaySlot {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: RELAY_KIND_VERCEL.to_string(),
            url: None,
            relay_secret: None,
            cf_account_id: None,
            cf_script_name: None,
            proxy_type: None,
            host: None,
            port: None,
            proxy_user: None,
            proxy_password: None,
        }
    }
}

impl RelaySlot {
    /// Секрет в_reader для проверки «настроен» или нет (trim пустоты).
    pub fn usable_secret(&self) -> Option<String> {
        self.relay_secret.clone().filter(|t| !t.trim().is_empty())
    }
}

/// Именованная упорядоченная цепочка слотов релея с failover.
///
/// Вложенность комбо в комбо запрещена: `members` ссылается только на
/// [`GatewayConfig::relays`]. Пространство имён общее со слотами и
/// `__default__` — см. [`GatewayConfig::resolve_relay_ref`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RelayComboConfig {
    pub name: String,
    pub members: Vec<String>,
}

impl RelayComboConfig {
    /// Проверка состава комбо (без проверки коллизий имён — их ловит
    /// [`GatewayConfig::validate`]).
    pub fn validate(&self, relays: &[RelaySlot]) -> Vec<String> {
        let mut problems = Vec::new();
        if let Some(p) = validate_relay_id(&self.name, "имя комбо релеев") {
            problems.push(p);
        }
        if self.members.is_empty() {
            problems.push(format!(
                "комбо релеев «{}»: должен быть хотя бы один слот",
                self.name
            ));
        }
        let mut seen: Vec<&str> = Vec::new();
        for member in &self.members {
            if member.trim().is_empty() {
                problems.push(format!(
                    "комбо релеев «{}»: пустой id слота в списке участников",
                    self.name
                ));
                continue;
            }
            if seen.contains(&member.as_str()) {
                problems.push(format!(
                    "комбо релеев «{}»: слот «{member}» указан несколько раз",
                    self.name
                ));
            }
            seen.push(member.as_str());
            if !relays.iter().any(|s| s.id == *member) {
                problems.push(format!(
                    "комбо релеев «{}» ссылается на слот «{member}», которого нет среди релеев",
                    self.name
                ));
            }
        }
        problems
    }
}

/// Единая проверка имени/id в пространстве имён релеев
/// (`relays ∪ relay_combos ∪ {"__default__"}`).
pub fn validate_relay_id(id: &str, what: &str) -> Option<String> {
    if id.trim().is_empty() {
        return Some(format!("{what}: пустое имя"));
    }
    if id != id.trim() {
        return Some(format!(
            "{what} «{id}»: ведущие/хвостовые пробелы недопустимы"
        ));
    }
    if id.contains('/') {
        return Some(format!("{what} «{id}»: символ «/» запрещён"));
    }
    if id == RELAY_ID_DEFAULT {
        return Some(format!(
            "{what}: «{RELAY_ID_DEFAULT}» зарезервировано за привязкой по умолчанию"
        ));
    }
    None
}

/// Резолвнутая ссылка на релей: конкретный слот или комбо (слоты внутри).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ResolvedRelayRef<'a> {
    Slot(&'a RelaySlot),
    Combo(&'a RelayComboConfig),
}

/// Политика временных повторов (`retry` в `gateway.json`).
///
/// Значения — намеренно «терпеливые»: бесплатные/ноунейм-провайдеры часто
/// отдают `429 upstream_busy`/`503` на минуты. Владелец готов ждать, пока
/// запрос сам не пройдёт, вместо ручного нажатия «повторить».
///
/// `max_total_secs = 0` — бюджета фазы failover НЕТ. Потолок задаётся
/// `max_attempts` и `max_delay_ms`; в худшем случае (зависший апстрим + все
/// ключи спят) серия может идти часами — это осознанно.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetryConfig {
    /// Сколько ВСЕГО обращений к апстриму разрешено на один запрос клиента.
    /// Попытки по разным ключам и повторные после сна считаются вместе.
    pub max_attempts: u32,
    /// База экспоненциального backoff, мс.
    pub base_delay_ms: u64,
    /// Потолок одной паузы, мс.
    pub max_delay_ms: u64,
    /// Бюджет **фазы failover** одного запроса клиента, секунды: сколько
    /// времени запрос может потратить на перебор участников связки, пока у
    /// него есть куда перейти.
    ///
    /// Считается от входа в запрос и общий для всей связки, **включая последнего
    /// участника**: привилегии «переходить некуда — жду сколько угодно» нет.
    /// Дедлайн ограничивает не только паузы между попытками, но и фазу
    /// ожидания ответа до коммита клиенту: заголовки, тело ошибки, нестримовое
    /// тело `2xx` и пробу первого кадра SSE. Уже начатый стрим не обрывается —
    /// его ограничивает только `READ_TIMEOUT` между чтениями. Если бюджет
    /// исчерпан до последнего участника, он не вызывается — клиент получает
    /// последнюю ошибку. Без дедлайна остаётся только единственный путь
    /// (запрос не к связке): там нет фазы failover, и обрыв по таймеру —
    /// гарантированный отказ, хотя апстрим мог ответить чуть позже (поздний
    /// `upstream_busy` в 200-SSE). `0` — без лимита.
    pub max_total_secs: u64,
    /// Потолок **фазы до первого содержательного байта** одиночного пути, се.
    ///
    /// У единственного пути нет failover, поэтому `max_total_secs` его не
    /// ограничивает: там обрыв по таймеру — гарантированный отказ, хотя апстрим
    /// мог ответить чуть позже. Но и бесконечное ожидание недопустимо — клиент
    /// в IDE видит «вечное ожидание». Этот лимит режет ТОЛЬКО ожидание ответа
    /// (сон между попытками, ожидание первого кадра): как только пришёл
    /// содержательный байт, генерация не ограничивается. `0` — без лимита.
    /// Рекомендуется 360–600 с: живые замеры думающих моделей — до 289 с.
    pub sole_max_total_secs: u64,
    /// Jitter ±процент к backoff и +процент к `Retry-After`.
    pub jitter_percent: u8,
    /// Максимум одновременных запросов на один ключ; `0` — без ограничения.
    ///
    /// Пропуск держится до конца тела ответа, то есть всё время стрима. При
    /// значении `1` параллельные чаты к провайдеру с одним ключом выстраиваются
    /// в очередь за целой генерацией — это не антибан, а скрытая задержка.
    /// `1–2` имеет смысл только для ключа, про который известно, что
    /// параллельные запросы приводят к блокировке аккаунта.
    pub max_inflight_per_key: u32,
    /// Потолок ожидания первого содержательного кадра SSE, секунды.
    /// Не-thinking моделям не нужно висеть 180 с перед failover.
    pub probe_hard_cap_secs: u64,
    /// Переопределения `probe_hard_cap_secs` по провайдеру или паре
    /// `provider/model` (ключ — id провайдера либо `id/модель`).
    /// Вердикт эксперта (г): думающей модели нужен больший потолок, обычной —
    /// меньший, и это свойство модели/провайдера, а не всего шлюза.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub probe_hard_cap_by_provider: BTreeMap<String, u64>,
    /// Пользовательские фразы «квота/баланс кончились» (без пересборки).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quota_error_markers: Vec<String>,
    /// Порог «тяжёлого» тела запроса, байт (P0, спец B23 WP4): на одиночном
    /// пути (`RouteBudget::Sole`) тело `>=` порога при неоднозначной доставке
    /// не повторяется (риск двойной оплаты/прогона). `0` — порог выключен.
    /// Единый SSOT вместо хардкода в `proxy.rs`; у связки своё переопределение
    /// `ComboRetryOverrides::ambiguous_no_retry_above_bytes`.
    #[serde(default)]
    pub ambiguous_no_retry_above_bytes: usize,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 20,
            // 16 с несовместимы с бюджетом 120 с: три паузы (16+32+42) уже
            // съедают окно, и быстрый глюк апстрима превращается в полминуты
            // ожидания. 3.5 с даёт цепочку 3.5 → 7 → 14 → 28 → 56 и оставляет
            // в 120 с пять-шесть реальных попыток (вердикт эксперта Q1).
            base_delay_ms: 3_500,
            max_delay_ms: 120_000,
            max_total_secs: 120,
            // Одиночный путь: 600 с ожидания ответа — верхняя граница
            // рекомендованного диапазона (360–600). Ниже 360 режем живые
            // думающие модели, у которых первый кадр приходил на 289-й секунде.
            sole_max_total_secs: 600,
            jitter_percent: 20,
            max_inflight_per_key: 0,
            probe_hard_cap_secs: 180,
            probe_hard_cap_by_provider: BTreeMap::new(),
            quota_error_markers: Vec::new(),
            ambiguous_no_retry_above_bytes: 200_000,
        }
    }
}

/// Конфигурация шлюза целиком (`<data_dir>/gateway.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GatewayConfig {
    /// Порт HTTP-сервера.
    pub port: u16,
    /// Интерфейс bind. По умолчанию только loopback.
    pub host: String,
    /// Ленивый автозапуск: поднимать шлюз по требованию.
    pub auto_start: bool,
    /// URL Vercel-релея, если оно развёрнуто.
    pub vercel_relay_url: Option<String>,
    /// Секрет релея. Заголовок `x-relay-token`.
    ///
    /// Генерируется автоматически при первом развёртывании релея, чтобы
    /// пользователю не пришлось ничего вводить. Без него развёрнутый Edge-воркер
    /// был бы публичным прокси «в никуда» для всех, кто узнает URL.
    pub vercel_relay_token: Option<String>,
    /// Провайдеры (облачные LLM-сервисы).
    pub providers: Vec<ProviderConfig>,
    /// Сетевые источники каталога пресетов провайдеров, по убыванию приоритета.
    ///
    /// Пусто → [`crate::presets::sources::DEFAULT_SOURCES`]. Поле — список, а не
    /// один URL: один URL — одна точка отказа (переезд файла = мёртвый каталог,
    /// доказано 2026-10). Сломанный/перенесённый источник чинится правкой
    /// конфига, а не выпуском новой версии.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presets_sources: Vec<String>,
    /// Подключённые релеи. После [`GatewayConfig::migrate_relay_slots`] —
    /// единственный источник правды; до него пусто, а смысл живёт в
    /// legacy-полях `vercel_relay_*`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relays: Vec<RelaySlot>,
    /// Слот релея по умолчанию: новые провайдеры наследуют его привязкой
    /// (`add_provider`), а legacy-миграция флага `use_relay` привязывает к нему
    /// старых провайдеров. Каждому провайдеру назначается свой слот — это не
    /// глобальный маршрут.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_relay: Option<String>,
    /// Именованные цепочки слотов релея с failover. Порядок `members` —
    /// приоритет. Ссылки — только на `relays` (вложенность запрещена).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relay_combos: Vec<RelayComboConfig>,
    /// Пользовательские комбо-связки: именованные цепочки участников с
    /// fallback. Порядок в списке = порядок в `/v1/models` и `/api/combos`.
    /// Пусто у всех старых конфигов — поле читается как пустой список.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub combos: Vec<ComboConfig>,
    /// Клиентские ключи источников запросов (ZCode, King Orch, сторонние тулы).
    ///
    /// Только атрибуция статистики, НЕ авторизация: шлюз не отвечает 401 на
    /// незнакомый ключ — запрос без подписи попадает в «Без подписи»
    /// ([`crate::usage::UNKNOWN_CLIENT_UID`]). Пусто у всех старых конфигов.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clients: Vec<ClientConfig>,
    /// Политика повторов при transient-ошибках апстрима.
    ///
    /// Один цикл на весь шлюз (SSOT): клиенты (King Orch, кодинг-харнесс,
    /// сторонние тулы) не должны настраивать ретраи у себя. См. `proxy.rs`.
    pub retry: RetryConfig,
    /// Поля, которых эта версия крейта не знает.
    ///
    /// Сохраняются и переписываются при следующем сохранении. Это не
    /// косметика: **шлюз переживает перезапуск приложения**, поэтому во время
    /// обновления старый и новый экземпляр пишут в один и тот же файл. Без
    /// этого поля старая версия молча вытирала бы настройки новой — и потеря
    /// была бы необратимой (пользователь увидит «пустой список провайдеров»).
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            host: DEFAULT_HOST.to_string(),
            auto_start: true,
            vercel_relay_url: None,
            vercel_relay_token: None,
            providers: Vec::new(),
            presets_sources: Vec::new(),
            relays: Vec::new(),
            active_relay: None,
            relay_combos: Vec::new(),
            combos: Vec::new(),
            clients: Vec::new(),
            retry: RetryConfig::default(),
            extra: BTreeMap::new(),
        }
    }
}

/// Как провайдер распределяет запросы между несколькими ключами.
///
/// `FillFirst` — старый режим: все запросы идут в один активный ключ, пока он
/// не откажет. Хорош для лимита токенов/квоты, где важен один прогретый
/// prompt-cache.
///
/// `EqualDistribution` — для провайдеров с лимитом **запросов** (RPM): сессия
/// (стабильный hash `X-Session-Id` или первых сообщений) прибивается к самому
/// свободному здоровому ключу и держит его, поэтому параллельные чаты не
/// толпятся на одном ключе, а каждый чат сохраняет свой prompt-cache.
///
/// В конфиге значение называется `equal_distribution`; старое имя
/// `session_balance` принимается как алиас — файлы, сохранённые до
/// переименования (02.12.2026), продолжают читаться.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KeyMode {
    FillFirst,
    /// Дефолт: новая сессия закрепляется за самым свободным ключом, а не все
    /// чаты бьют в один первый (решение владельца 08.12.2026).
    #[default]
    #[serde(alias = "session_balance")]
    EqualDistribution,
    /// Приоритет по ближайшему сбросу квоты: каждый запрос берёт допустимый
    /// ключ с наименьшим временем до конца текущего окна (см. `keys.rs`).
    /// Используется для TokenHarbor, где остаток окна не переносится.
    NearestReset,
}

/// Один облачный провайдер с набором ключей и списком обнаруженных моделей.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    /// Идентификатор провайдера. Только `[a-z0-9_-]`, **без `/`** —
    /// это разделитель в id комбо, см. [`crate::models`].
    pub id: String,
    /// Человекочитаемое имя для UI.
    pub name: String,
    /// Базовый URL OpenAI-совместимого API, без завершающего `/`.
    ///
    /// Для не-OpenAI протоколов (`protocol != openai`) поле — подсказка/запасной
    /// адрес, а не истина: реальные endpoints строит адаптер протокола.
    pub base_url: String,
    /// Протокол апстрима. Дефолт — OpenAI (нулевая миграция старых конфигов).
    pub protocol: crate::protocol::VendorProtocol,
    /// Способ авторизации: ключи (`ApiKeys`, текущее поведение) или OAuth-сессия.
    pub auth: crate::protocol::ProviderAuth,
    /// Участвует ли провайдер в маршрутизации.
    pub is_enabled: bool,
    /// LEGACY (27.10.2026): булев флаг «через релей» из старых конфигов.
    ///
    /// Мигрируется в [`Self::relay_id`] при загрузке
    /// ([`GatewayConfig::migrate_provider_relay_ids`]) и после миграции
    /// нигде не читается. Поле оставлено, чтобы миграция могла прочитать
    /// флаг из старого `gateway.json` (serde молча выбросил бы его при удалении
    /// из структуры — и провайдеры потеряли бы привязку без предупреждения).
    pub use_relay: bool,
    /// Слот релея, через который ходит этот провайдер: `None` — напрямую,
    /// `Some(id)` — слот с таким id в [`GatewayConfig::relays`],
    /// `Some(RELAY_ID_DEFAULT)` — слот по умолчанию (`active_relay`,
    /// резолвится на каждый запрос: смена дефолта на вкладке «Релей»
    /// меняет маршрут провайдера без перепривязки; заявка 10.12.2026).
    ///
    /// Релеи не универсальны (воркеры на разных платформах под разными
    /// провайдерами), поэтому привязка — свойство провайдера, а не один
    /// глобальный активный слот.
    pub relay_id: Option<String>,
    /// API-ключи с ротацией.
    pub keys: Vec<AccountKey>,
    /// Режим распределения запросов по ключам (см. [`KeyMode`]).
    /// Дефолт `equal_distribution`: сессии расходятся по ключам. Явно
    /// сохранённый `fill_first` продолжает работать как раньше.
    #[serde(default)]
    pub key_mode: KeyMode,
    /// Модели, обнаруженные реальным `GET /models` (не захардкожены).
    pub models: Vec<DiscoveredModel>,
    /// SSOT видимости моделей в чате — allowlist «что показывать» в списках
    /// моделей (`/v1/models`, `/api/combos`): id моделей апстрима, отмеченных
    /// юзером в дашборде (вкладка «Модели»). ПУСТО = НЕ ПОКАЗЫВАТЬ НИЧЕГО —
    /// единое правило без веток (провайдер без пройденного discovery тоже
    /// корректно даёт пустой каталог). Кураторство СПИСКА, не маршрутизации:
    /// `resolve_combo` этот список не читает, и запрос с прямым id
    /// неотмеченной модели по-прежнему проходит (старые сессии не ломаются
    /// ложным 404). Вернувшаяся модель (исчезла у апстрима и вернулась)
    /// восстанавливает видимость сама: её id остался в списке.
    ///
    /// Инвариант «refresh не раздаёт видимость» (баг 13→24) держится МОДЕЛЬЮ
    /// ДАННЫХ: видимый набор — пересечение `visible_models ∩ models`, и ни
    /// одна кодовая ветка не может его расширить; новый id апстрима
    /// структурно неотмечен. `refresh_models` при первом обновлении засеивает
    /// список миграцией legacy-скрытий (см. [`Self::migrate_hidden_to_visible`]).
    ///
    /// Отдельное поле, а не флаг на [`DiscoveredModel`]: `refresh_models`
    /// заменяет `models` целиком, и флаги стирались бы при каждом обновлении.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visible_models: Vec<String>,
    /// LEGACY (11.11.2026): blocklist «что скрыть» из старых конфигов.
    ///
    /// Мигрируется в [`Self::visible_models`] ([`Self::migrate_hidden_to_visible`];
    /// deferred-случай OAuth-wipe дозасеивается в `refresh_models`) и после
    /// миграции нигде не читается. Поле оставлено, чтобы миграция могла
    /// прочитать скрытия из старого `gateway.json` (serde молча выбросил бы
    /// его при удалении из структуры — и выбор юзера пропал бы безмолвно).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_models: Vec<String>,
    /// Коды ошибок, которые этот провайдер использует для «занято/перегрузка».
    ///
    /// Дополняет встроенную таблицу [`crate::keys::BUSY_PROVIDER_CODES`], не
    /// заменяя её: апстримы называют одну и ту же ошибку по-разному, и новый
    /// вариант не должен требовать пересборки шлюза. Код сравнивается без
    /// учёта регистра, пустые строки игнорируются.
    ///
    /// Пусто (обычный случай и все старые конфиги) — работает только встроенный
    /// список. См. [`crate::keys::busy_kind_for_code`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub busy_error_codes: Vec<String>,
    /// Адрес health-каталога провайдера (статусы моделей, uptime, latency).
    ///
    /// `None` — конвенция `<origin base_url>/api/models`: шлюз пробует её у
    /// любого OpenAI-совместимого провайдера и сам решает по форме ответа,
    /// есть ли там health (см. `gateway::provider_health`). Поле нужно только
    /// для нестандартного адреса. Диагностика, не маршрутизация: на выбор
    /// ключа и ретраи не влияет.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_url: Option<String>,
    /// Потолок одновременных запросов к паре «провайдер + модель».
    ///
    /// `None` (обычный случай и все старые конфиги) — без ограничения.
    /// `Some(1)` — самый частый выбор владельца: у провайдера жёсткий лимит
    /// одновременных запросов канала (`model_concurrency`), и второму запросу
    /// дешевле уйти на следующего участника связки, чем стоять в очереди.
    /// В связке занятый участник пропускается без ожидания; на одиночном пути
    /// запрос ждёт освобождения слота (обрывается вместе с клиентом).
    /// `Some(0)` трактуется как «без ограничения».
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<u32>,
    /// Статический список top-level полей запроса, которые этот провайдер не
    /// принимает (`400 Unsupported parameter(s): …`) — P11 (спец B37, D2).
    ///
    /// Срезаются ДО отправки запроса (вместе с выученным RAM-кэшем пар
    /// «провайдер+модель»). Пусто — обычный случай и старые конфиги: поля
    /// узнаются из живых `400`. Имена — как в JSON тела (`reasoning`,
    /// `enable_thinking`, ...); фильтр безопасности (whitelist) общий.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported_params: Vec<String>,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            base_url: String::new(),
            protocol: crate::protocol::VendorProtocol::default(),
            auth: crate::protocol::ProviderAuth::default(),
            is_enabled: true,
            use_relay: false,
            relay_id: None,
            keys: Vec::new(),
            key_mode: KeyMode::EqualDistribution,
            models: Vec::new(),
            visible_models: Vec::new(),
            hidden_models: Vec::new(),
            busy_error_codes: Vec::new(),
            health_url: None,
            max_concurrency: None,
            unsupported_params: Vec::new(),
        }
    }
}

impl ProviderConfig {
    /// Одноразовая миграция legacy-скрытий в allowlist видимости (v5,
    /// 11.11.2026): `hidden_models` («что скрыть») → `visible_models`
    /// («что показывать»). Паттерн `migrate_relay_slots`: в памяти,
    /// идемпотентно, файл переписывается в новом формате при следующем
    /// сохранении.
    ///
    /// - каталог жив (`models` не пуст): visible = models − hidden, hidden
    ///   очищается (источник исчерпан — SSOT теперь один);
    /// - каталог пуст, а hidden жив (OAuth-wipe до первого обновления
    ///   плагина): отложенный случай — hidden СОХРАНЯЕТСЯ, дозасеивание
    ///   сделает `refresh_models` при первом же «Обновить модели» (иначе
    ///   миграция превратила бы весь выбор юзера в «показывать ничего»);
    /// - visible уже не пуст (мигрировано / свежий провайдер) — ничего.
    ///
    /// Возвращает true, если конфиг изменился.
    pub fn migrate_hidden_to_visible(&mut self) -> bool {
        if !self.visible_models.is_empty()
            || self.models.is_empty()
            || self.hidden_models.is_empty()
        {
            return false;
        }
        self.visible_models = self
            .models
            .iter()
            .map(|m| m.id.trim().to_string())
            .filter(|id| !self.hidden_models.iter().any(|h| h.trim() == *id))
            .collect();
        self.hidden_models.clear();
        true
    }

    /// Проверить одного провайдера. Возвращает список проблем; пустой список —
    /// провайдер корректен.
    ///
    /// Вынесено из `GatewayConfig::validate`, чтобы правило жило рядом с
    /// данными, а не размазывалось по вызывающему: иначе добавление поля
    /// (как `protocol`) требовало бы синхронных правок в двух местах.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.id.trim().is_empty() {
            problems.push("провайдер с пустым id".to_string());
            return problems;
        }
        if self.id.contains('/') {
            problems.push(format!(
                "id провайдера «{}» содержит «/» — это разделитель в id комбо",
                self.id
            ));
        }
        // Для не-OpenAI протоколов base_url — подсказка, а не истина:
        // endpoints строит адаптер. Пустой допустим, мусорная схема — нет.
        let needs_base = self.protocol == crate::protocol::VendorProtocol::Openai;
        if self.base_url.trim().is_empty() {
            if needs_base {
                problems.push(format!("у провайдера «{}» пустой base_url", self.id));
            }
        } else if !(self.base_url.starts_with("http://") || self.base_url.starts_with("https://")) {
            problems.push(format!(
                "base_url провайдера «{}» должен начинаться с http:// или https://",
                self.id
            ));
        }
        if let crate::protocol::ProviderAuth::OAuth { session_id } = &self.auth {
            if session_id.trim().is_empty() {
                problems.push(format!("у провайдера «{}» OAuth без session_id", self.id));
            }
        }
        // Идентичность ключей: `uid` — то, по чему ключ адресуют API и журнал,
        // `id` — человекочитаемая метка. Дубль любого из них снова включает
        // класс бага «два k4»: удаление/включение попадает не в тот ключ.
        let mut seen_uids: Vec<&str> = Vec::new();
        let mut seen_ids: Vec<&str> = Vec::new();
        for k in &self.keys {
            if k.uid.trim().is_empty() {
                problems.push(format!(
                    "у провайдера «{}» ключ «{}» без uid — идентичность не задана",
                    self.id, k.id
                ));
            } else if seen_uids.contains(&k.uid.as_str()) {
                problems.push(format!(
                    "у провайдера «{}» дубликат uid ключа «{}»",
                    self.id, k.uid
                ));
            }
            seen_uids.push(&k.uid);
            if k.id.trim().is_empty() {
                problems.push(format!("у провайдера «{}» ключ с пустым id", self.id));
            } else if seen_ids.contains(&k.id.as_str()) {
                problems.push(format!(
                    "у провайдера «{}» дубликат id ключа «{}»",
                    self.id, k.id
                ));
            }
            seen_ids.push(&k.id);
        }
        problems
    }

    /// Миграция идентичности ключей: выдать `uid` ключам старых конфигов и
    /// сделать `id` уникальными внутри провайдера.
    ///
    /// Идемпотентно, в памяти; файл переписывает **владелец** (шлюз) при старте
    /// (`store::load_migrated` → `save`). Без этой записи uid выдавался бы
    /// заново на каждой загрузке — идентичность ключей была бы нестабильной
    /// (живой случай 20.12.2026). Дубли `id` переименовываются детерминированно:
    /// первый остаётся как есть, второй получает следующий свободный номер
    /// (`k4` → `k5`), в журнал — `warn` с обоими id и uid. Без этого старый
    /// конфиг с двумя `k4` продолжал бы сливать ключи после загрузки.
    pub fn migrate_key_identities(&mut self) -> bool {
        let mut changed = false;
        for k in &mut self.keys {
            if k.uid.trim().is_empty() {
                k.uid = new_key_uid();
                changed = true;
                log::warn!(
                    "cloud-routers: провайдер «{}»: ключу «{}» выдан uid {} (конфиг без uid)",
                    self.id,
                    k.id,
                    k.uid
                );
            }
        }
        let mut taken: Vec<String> = self.keys.iter().map(|k| k.id.clone()).collect();
        let mut seen: Vec<String> = Vec::new();
        for i in 0..self.keys.len() {
            let id = self.keys[i].id.clone();
            if !id.trim().is_empty() && !seen.contains(&id) {
                seen.push(id);
                continue;
            }
            let new_id = next_key_id_from_ids(&taken);
            taken.push(new_id.clone());
            log::warn!(
                "cloud-routers: провайдер «{}»: ключ с id «{}» (uid {}) переименован в «{}» — id ключей должны быть уникальны",
                self.id,
                id,
                self.keys[i].uid,
                new_id
            );
            self.keys[i].id = new_id;
            changed = true;
        }
        changed
    }

    /// Ключи, готовые к использованию (включённые). Кулдаун учитывается
    /// вызывающим кодом через [`crate::keys::KeyRotation`].
    pub fn active_keys(&self) -> impl Iterator<Item = &AccountKey> {
        self.keys
            .iter()
            .filter(|k| k.is_active && !k.key.trim().is_empty())
    }

    /// `true`, если провайдер можно использовать прямо сейчас: включён, есть
    /// живой ключ и хотя бы одна обнаруженная модель.
    ///
    /// Для OAuth-провайдеров наличие сессии проверяет шлюз (у него файл сессий),
    /// а не конфиг: `core` не знает, существует ли сессия на диске. Поэтому
    /// здесь OAuth считается «авторизация возможна», а точную проверку делает
    /// прокси перед запросом. Ложного «не маршрутизируется» для настроенного
    /// OAuth быть не должно — иначе пользователь видит мёртвого провайдера.
    ///
    /// `ProviderAuth::None` — публичный API: ключей не требует, авторизация
    /// всегда «есть» (её просто не нужно отправлять).
    pub fn is_routable(&self) -> bool {
        let has_auth = match &self.auth {
            crate::protocol::ProviderAuth::ApiKeys => self.active_keys().next().is_some(),
            crate::protocol::ProviderAuth::OAuth { .. } | crate::protocol::ProviderAuth::None => {
                true
            }
        };
        self.is_enabled && has_auth && !self.models.is_empty()
    }
}

/// API-ключ провайдера.
///
/// `is_active = false` — это персистентная деактивация «мёртвого» ключа
/// (провайдер ответил 401/403). Она переживает перезапуск, в отличие от
/// кулдауна: ключ с неверным токеном не станет валидным сам по себе.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountKey {
    /// Неизменяемая идентичность ключа внутри провайдера.
    ///
    /// Генерируется один раз при добавлении и больше не меняется. `id` —
    /// человекочитаемая метка (её можно переименовать), а `uid` — то, по чему
    /// ключ адресуют API, журнал и метрики. Без отдельной идентичности два
    /// ключа с одинаковым `id` (живой кейс: два `k4` у sandbase) сливались в
    /// один: удаление через `retain(|k| k.id != …)` сносило оба, а включение
    /// через `.find()` попадало только в первый.
    ///
    /// `#[serde(default)]` на структуре: у конфигов, записанных до появления
    /// поля, `uid` пуст — его выдаёт [`GatewayConfig::migrate_key_identities`]
    /// при загрузке.
    pub uid: String,
    /// Идентификатор ключа внутри провайдера. Генерируется при добавлении.
    pub id: String,
    /// Секрет (`gsk_...`, `sk-...`).
    pub key: String,
    /// Ручное/автоматическое отключение.
    pub is_active: bool,
    /// Понятное имя ключа, заданное пользователем при добавлении
    /// (`mihael2`, `work-main`). Опционально: у ключей из старых конфигов и
    /// из пресетов имени нет — читать их без `None` нельзя.
    pub name: Option<String>,
}

impl Default for AccountKey {
    fn default() -> Self {
        Self {
            uid: String::new(),
            id: String::new(),
            key: String::new(),
            is_active: true,
            name: None,
        }
    }
}

/// Конструктор нового ключа с нормализацией полей: секрет без краевых
/// пробелов, пустое/пробельное имя схлопывается в `None`.
///
/// SSOT для всех потоков добавления ключей (модалка провайдера, «Добавить
/// ключи» в дашборде): раньше каждый поток собирал `AccountKey` руками и
/// расползался бы при следующем новом поле.
pub fn account_key(id: String, secret: String, name: Option<String>) -> AccountKey {
    let trimmed_name = name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    AccountKey {
        uid: new_key_uid(),
        id,
        key: secret.trim().to_string(),
        is_active: true,
        name: trimmed_name,
    }
}

/// Сколько байт энтропии в [`AccountKey::uid`].
const KEY_UID_BYTES: usize = 12;

/// Запасной счётчик uid на случай недоступного CSPRNG.
static KEY_UID_FALLBACK: AtomicU64 = AtomicU64::new(0);

/// Сгенерировать неизменяемую идентичность ключа ([`AccountKey::uid`]).
///
/// 12 байт CSPRNG → 24 hex-символа: коллизия внутри одного провайдера
/// невозможна на практике. `uid` не показывается пользователю как метка (для
/// этого есть `id`), поэтому его длина ни на что не влияет.
///
/// Сбой энтропии не глотается: пишется `error!`, а uid собирается из
/// монотонного счётчика и времени — ключ всё равно получит идентичность, но
/// поломка CSPRNG будет видна в журнале.
pub fn new_key_uid() -> String {
    let mut bytes = [0u8; KEY_UID_BYTES];
    match getrandom::fill(&mut bytes) {
        Ok(()) => {
            let mut out = String::with_capacity(KEY_UID_BYTES * 2);
            for b in bytes {
                // Форматирование не может упасть: write! в String с
                // зарезервированной ёмкостью (тот же приём, что в
                // `relay_token::generate_relay_token`).
                let _ = write!(out, "{b:02x}");
            }
            out
        }
        Err(e) => {
            let seq = KEY_UID_FALLBACK.fetch_add(1, Ordering::Relaxed);
            let nanos = match SystemTime::now().duration_since(UNIX_EPOCH) {
                Ok(d) => d.as_nanos(),
                Err(e) => {
                    log::warn!(
                        "cloud-routers: системные часы раньше UNIX_EPOCH ({}), uid ключа собран только из счётчика",
                        e
                    );
                    0
                }
            };
            log::error!(
                "cloud-routers: CSPRNG недоступен ({}), uid ключа сгенерирован из счётчика",
                e
            );
            format!("u-{nanos:x}-{seq:x}")
        }
    }
}

/// Клиент шлюза — именованный источник входящих запросов.
///
/// Аналог [`AccountKey`] для входящей стороны: у ZCode/King Orch/сторонних
/// тулов свой ключ, по которому статистика на вкладке «Статистика» делится по
/// источникам. Авторизации нет (см. [`GatewayConfig::clients`]): ключ нужен,
/// чтобы подписать график, а не пустить/не пустить запрос.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ClientConfig {
    /// Неизменяемая идентичность клиента (для статистики; переименование
    /// имени историю не обнуляет). Генерируется [`new_client_uid`].
    pub uid: String,
    /// Человекочитаемая подпись («ZCode», «King Orch», «Мой парсер»).
    pub name: String,
    /// Секрет клиента (`crk_…`), шлётся в `Authorization: Bearer …`,
    /// `x-api-key` или `x-goog-api-key`. Генерируется [`new_client_key`].
    pub key: String,
    /// Unix-время создания (секунды) — только для показа в UI.
    pub created_at_unix: u64,
}

/// Сколько байт энтропии в uid/ключе клиента.
const CLIENT_UID_BYTES: usize = 8;
const CLIENT_KEY_BYTES: usize = 16;

/// Запасной счётчик на случай недоступного CSPRNG (как [`KEY_UID_FALLBACK`]).
static CLIENT_FALLBACK: AtomicU64 = AtomicU64::new(0);

/// Hex-строка из CSPRNG; при сбое энтропии — из счётчика и времени
/// (ключ всё равно уникален, поломка CSPRNG видна в журнале, процесс не падает).
fn random_hex(prefix: &str, bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    match getrandom::fill(&mut buf) {
        Ok(()) => {
            let mut out = String::with_capacity(prefix.len() + bytes * 2);
            out.push_str(prefix);
            for b in buf {
                let _ = write!(out, "{b:02x}");
            }
            out
        }
        Err(e) => {
            let seq = CLIENT_FALLBACK.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            log::error!(
                "cloud-routers: CSPRNG недоступен ({}), значение «{}» сгенерировано из счётчика",
                e,
                prefix
            );
            format!("{prefix}{nanos:x}-{seq:x}")
        }
    }
}

/// Новый uid клиента: `cli_` + 16 hex-символов.
pub fn new_client_uid() -> String {
    random_hex("cli_", CLIENT_UID_BYTES)
}

/// Новый ключ клиента: `crk_` + 32 hex-символа (сопоставимо с ключами провайдеров).
pub fn new_client_key() -> String {
    random_hex("crk_", CLIENT_KEY_BYTES)
}

/// Замаскировать секрет для показа в UI и журнале.
///
/// Показывается начало и длина — этого достаточно, чтобы человек узнал свой
/// ключ в списке, но недостаточно, чтобы использовать его. Токены короче 12
/// символов показываются целиком-звёздочками: частичное раскрытие короткой
/// строки опаснее её отсутствия.
pub fn mask_secret(secret: &str) -> String {
    let s = secret.trim();
    if s.len() < 12 {
        return "*".repeat(s.len());
    }
    let head: String = s.chars().take(6).collect();
    format!("{head}{}{}", "*".repeat(8), s.len())
}

/// Числовой суффикс id ключа: `k4` → 4, `key12` → 12, `mihael` → `None`.
fn key_id_suffix(id: &str) -> Option<u64> {
    let digits: String = id
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if digits.is_empty() {
        return None;
    }
    match digits.parse::<u64>() {
        Ok(n) => Some(n),
        Err(e) => {
            log::warn!(
                "cloud-routers: числовой суффикс id ключа «{}» не разобран ({}), в нумерации не участвует",
                id,
                e
            );
            None
        }
    }
}

/// Следующий свободный id ключа: максимум числового суффикса существующих + 1.
///
/// Раньше нумерация шла от `keys.len()` — после удаления `k3` из `k1..k4` длина
/// становилась 3, и новый ключ снова получал `k4` (живой баг: два `k4` у
/// sandbase). Максимум суффикса + 1 такой коллизии не даёт, а цикл проверки
/// уникальности закрывает дыры в нумерации (`k1`, `k5` → `k6`).
pub fn next_key_id(keys: &[AccountKey]) -> String {
    let ids: Vec<String> = keys.iter().map(|k| k.id.clone()).collect();
    next_key_id_from_ids(&ids)
}

/// То же по голому списку id — для миграции, где новый `AccountKey` ещё не
/// собран.
pub fn next_key_id_from_ids(ids: &[String]) -> String {
    let mut max = 0u64;
    for id in ids {
        if let Some(n) = key_id_suffix(id) {
            max = max.max(n);
        }
    }
    let mut candidate = match max.checked_add(1) {
        Some(n) => n,
        None => {
            log::warn!("cloud-routers: числовой суффикс id ключа переполнен, id собран из uid");
            return format!("k-{}", new_key_uid());
        }
    };
    loop {
        let id = format!("k{candidate}");
        if !ids.iter().any(|existing| *existing == id) {
            return id;
        }
        candidate = match candidate.checked_add(1) {
            Some(n) => n,
            None => {
                log::warn!(
                    "cloud-routers: свободный id ключа не найден перебором, id собран из uid"
                );
                return format!("k-{}", new_key_uid());
            }
        };
    }
}

/// Модель, обнаруженная реальным запросом `GET {base_url}/models`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoveredModel {
    /// Идентификатор модели так, как его знает апстрим.
    pub id: String,
    /// Тип объекта из ответа провайдера (обычно `"model"`).
    pub object: Option<String>,
    /// Unix-время создания, если провайдер его отдаёт.
    pub created: Option<u64>,
    /// Принимает ли модель картинки: по `input_modalities` из ответа
    /// `GET /models` (OpenRouter: `input_modalities` / `architecture.input_modalities`).
    /// Каталог — лишь подсказка: `None` (поля нет/битое) = модальность неизвестна,
    /// истина остаётся за реальным ответом апстрима (404 image input → память).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
}

impl Default for DiscoveredModel {
    fn default() -> Self {
        Self {
            id: String::new(),
            object: None,
            created: None,
            supports_images: None,
        }
    }
}

/// Политика повторов после **неоднозначной доставки** (P0, спец B37/R73):
/// тело запроса могло дойти до апстрима, но ответа нет.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AmbiguousRetryPolicy {
    /// Прежнее поведение: при наличии другого пригодного ключа повторить.
    AllowOtherKey,
    /// Не повторять вовсе: клиент получает структурированный 504.
    FailFast,
}

impl Default for AmbiguousRetryPolicy {
    fn default() -> Self {
        Self::AllowOtherKey
    }
}

/// Per-combo переопределения бюджета повторов (P0, спец B37/R73).
///
/// Все поля опциональны: `None` — взять значение из глобального `retry.*`.
/// Глобальный `retry.max_total_secs` сам по себе не меняется.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ComboRetryOverrides {
    /// Бюджет фазы failover связки, секунды (`0` — без лимита).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_secs: Option<u64>,
    /// Потолок одной попытки связки, секунды (по умолчанию 60 с).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_hard_cap_secs: Option<u64>,
    /// Явный потолок пробы первого кадра SSE для связки, секунды.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_hard_cap_secs: Option<u64>,
    /// Политика повтора после неоднозначной доставки.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ambiguous_retry: Option<AmbiguousRetryPolicy>,
    /// Тяжёлое тело запроса, байт: при неоднозначности `>=` порога повтор
    /// запрещается всегда (`0` — порог выключен).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ambiguous_no_retry_above_bytes: Option<usize>,
}

/// Пользовательская комбо-связка: именованная цепочка участников с fallback.
///
/// Имя — идентификатор, по которому клиент выбирает связку (`model=<имя>`).
/// Имя без `/` — обязательный инвариант: разделитель `/` занят форматом
/// per-provider комбо `{provider_id}/{model_id}` (см. [`crate::models::split_combo`]),
/// и коллизия сделала бы оба формата неразличимыми.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ComboConfig {
    /// Имя комбо = id модели для клиентов API. Не пустое, без `/`, уникальное.
    pub name: String,
    /// Участники цепочки в порядке приоритета: запрос идёт первому, при его
    /// отказе — второму и так далее.
    pub members: Vec<ComboMember>,
    /// Per-combo переопределения бюджета повторов (P0, R73).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<ComboRetryOverrides>,
}

impl Default for ComboConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            members: Vec::new(),
            retry: None,
        }
    }
}

/// Участник комбо-связки: конкретная модель конкретного провайдера.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ComboMember {
    /// id провайдера из [`GatewayConfig::providers`].
    pub provider_id: String,
    /// id модели из обнаруженных у этого провайдера.
    pub model_id: String,
    /// Подмножество ключей провайдера для этого участника.
    ///
    /// `None` — использовать все активные ключи провайдера (обычная ротация).
    /// `Some(ids)` — только перечисленные ключи, порядок списка = порядок
    /// попыток. Неактивные ключи из списка при запросе пропускаются:
    /// деактивация (`is_active = false`) сильнее явного перечисления — ключ,
    /// выключенный апстримом (401), не оживёт от упоминания в комбо.
    pub key_ids: Option<Vec<String>>,
}

impl Default for ComboMember {
    fn default() -> Self {
        Self {
            provider_id: String::new(),
            model_id: String::new(),
            key_ids: None,
        }
    }
}

impl ComboConfig {
    /// Проверить, что связка **составлена** правильно. Возвращает список
    /// проблем; пустой список — сохранять можно.
    ///
    /// Это барьер сохранения, поэтому здесь ровно то, что не может починиться
    /// само: пустое имя, «/» в имени (занят форматом «провайдер/модель»),
    /// связка без участников, пустой список `key_ids` или с повторами.
    ///
    /// Ссылка участника на исчезнувшую модель, удалённого провайдера или
    /// ключ барьером **не** является: список моделей провайдера меняется без
    /// ведома связки, и запрещать из-за этого сохранение значит запретить
    /// «Обновить модели». Такой участник попадает в отчёт
    /// [`ComboConfig::dangling`], а вводить новые повисшие ссылки запрещает
    /// дверь пользователя (`PUT /api/combos/config/:name`).
    ///
    /// Правило живёт рядом с данными (как [`ProviderConfig::validate`]): и
    /// загрузка конфига, и CRUD-эндпоинт дашборда проверяют связку одним и
    /// тем же кодом, иначе две правды о «валидной связке» разъезжаются.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.name.trim().is_empty() {
            problems.push("комбо-связка с пустым именем".to_string());
        }
        if self.name.contains('/') {
            problems.push(format!(
                "имя комбо «{}» содержит «/» — это разделитель в id комбо формата «провайдер/модель»",
                self.name
            ));
        }
        if self.members.is_empty() {
            problems.push(format!(
                "комбо «{}» без участников — связка обязана иметь хотя бы одного",
                self.name
            ));
        }
        for member in &self.members {
            if let Some(ids) = &member.key_ids {
                if ids.is_empty() {
                    problems.push(format!(
                        "комбо «{}»: у участника «{}/{}» пустой список key_ids — либо все активные ключи (None), либо непустой список",
                        self.name, member.provider_id, member.model_id
                    ));
                }
                let mut seen: Vec<&str> = Vec::new();
                for id in ids {
                    if seen.contains(&id.as_str()) {
                        problems.push(format!(
                            "комбо «{}»: у участника «{}/{}» дубликат ключа «{}»",
                            self.name, member.provider_id, member.model_id, id
                        ));
                    }
                    seen.push(id);
                }
            }
        }
        problems
    }
}

/// Убрать завершающие `/`, чтобы `"{base}/chat/completions"` не давал `//`.
pub fn trim_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// База релея, пригодная для склейки URL запроса.
///
/// Возвращает `Some(trimmed)`, если значение настроено и начинается с
/// `http://`/`https://` (после обрезки завершающих `/`), иначе `None`.
///
/// Почему проверка схемы здесь и единственная в кодовой базе — реальный кейс
/// 22.10.2026: в конфиге оказался `vercel_relay_url` **без** схемы
/// (`my-relay.vercel.app`). Значение считалось «настроенным», релей
/// подключался, и склейка `{base}{path}` давала scheme-less URL — reqwest
/// отвечал `Kind::Builder` («builder error») на **каждый** запрос через релей:
/// sync каталога, модели, Kiro. Пользователь видел бессмысленное «неверный URL
/// запроса». Единое место превращает негодную базу в `None`, а потребители
/// обязаны дать понятную причину вместо мёртвого «builder error».
pub fn relay_base_url(raw: &str) -> Option<String> {
    let base = trim_base_url(raw);
    if base.is_empty() {
        return None;
    }
    if base.starts_with("http://") || base.starts_with("https://") {
        Some(base)
    } else {
        None
    }
}

impl GatewayConfig {
    /// Клиент по секрету ключа (точное совпадение после trim; пустой — `None`).
    ///
    /// Точка входа для атрибуции входящих запросов (`gateway::client_id`):
    /// незнакомый ключ и его отсутствие дают одинаковый итог — «Без подписи».
    pub fn client_by_key(&self, key: &str) -> Option<&ClientConfig> {
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        self.clients.iter().find(|c| c.key.trim() == key)
    }

    /// Источники каталога с учётом пользовательского списка.
    ///
    /// Пустой `presets_sources` → дефолты из [`crate::presets::sources::DEFAULT_SOURCES`].
    /// Непустой → пользовательский список целиком (пользователь взял управление
    /// на себя; дефолты НЕ подмешиваются — иначе «убрать источник» было бы
    /// невозможно).
    pub fn effective_presets_sources(&self) -> Vec<String> {
        if self.presets_sources.is_empty() {
            crate::presets::sources::DEFAULT_SOURCES
                .iter()
                .map(|s| s.to_string())
                .collect()
        } else {
            self.presets_sources.clone()
        }
    }

    /// Найти провайдера по id.
    pub fn provider(&self, id: &str) -> Option<&ProviderConfig> {
        self.providers.iter().find(|p| p.id == id)
    }

    /// Найти провайдера по id (для мутации).
    pub fn provider_mut(&mut self, id: &str) -> Option<&mut ProviderConfig> {
        self.providers.iter_mut().find(|p| p.id == id)
    }

    /// Провайдеры, участвующие в маршрутизации.
    pub fn routable_providers(&self) -> impl Iterator<Item = &ProviderConfig> {
        self.providers.iter().filter(|p| p.is_routable())
    }

    /// Слот релея по умолчанию (его наследуют новые провайдеры и legacy-флаг).
    ///
    /// `None`, если активного релея нет или активен комбо релеев: комбо — это
    /// цепочка, а не один слот; единый резолв — [`Self::active_relay_ref`].
    pub fn active_slot(&self) -> Option<&RelaySlot> {
        let id = self.active_relay.as_deref()?;
        self.relays.iter().find(|s| s.id == id)
    }

    /// Комбо релеев по имени.
    pub fn relay_combo(&self, name: &str) -> Option<&RelayComboConfig> {
        self.relay_combos.iter().find(|c| c.name == name)
    }

    /// Единый резолв ссылки `relay_id`/`active_relay`: слот или комбо.
    pub fn resolve_relay_ref(&self, id: &str) -> Option<ResolvedRelayRef<'_>> {
        if let Some(slot) = self.relays.iter().find(|s| s.id == id) {
            return Some(ResolvedRelayRef::Slot(slot));
        }
        self.relay_combo(id).map(ResolvedRelayRef::Combo)
    }

    /// Активный релей по умолчанию: слот или комбо.
    pub fn active_relay_ref(&self) -> Option<ResolvedRelayRef<'_>> {
        self.active_relay
            .as_deref()
            .and_then(|id| self.resolve_relay_ref(id))
    }

    /// Занято ли имя в общем пространстве имён релеев (слот, комбо или
    /// зарезервированное `__default__`).
    pub fn is_relay_name_taken(&self, name: &str) -> bool {
        name == RELAY_ID_DEFAULT || self.resolve_relay_ref(name).is_some()
    }

    /// Провайдеры, чей маршрут зависит от переданного имени (прямая привязка
    /// либо `__default__`, если это активный релей).
    pub fn providers_affected_by_relay<'a>(&'a self, name: &str) -> Vec<&'a str> {
        let is_default = self.active_relay.as_deref() == Some(name);
        self.providers
            .iter()
            .filter(|p| {
                p.relay_id.as_deref() == Some(name)
                    || (is_default && p.relay_id.as_deref() == Some(RELAY_ID_DEFAULT))
            })
            .map(|p| p.id.as_str())
            .collect()
    }

    /// Vercel-слот (тот, что знает конфиг-совместимая запись через панель).
    pub fn vercel_slot(&self) -> Option<&RelaySlot> {
        self.relays.iter().find(|s| s.kind == RELAY_KIND_VERCEL)
    }

    pub fn vercel_slot_mut(&mut self) -> Option<&mut RelaySlot> {
        self.relays.iter_mut().find(|s| s.kind == RELAY_KIND_VERCEL)
    }

    /// URL релея для legacy-чтения: активный слот; в конфигах без активного
    /// релея — legacy-поле. Активный комбо релеев не даёт одного URL (`None`):
    /// у него несколько слотов, маршрутизация идёт через [`Self::resolve_relay_ref`].
    pub fn relay_url(&self) -> Option<String> {
        match self.active_relay_ref() {
            Some(ResolvedRelayRef::Slot(s)) => s.url.clone(),
            Some(ResolvedRelayRef::Combo(_)) => None,
            None => self.vercel_relay_url.clone(),
        }
    }

    /// Секрет релея для заголовка `x-relay-token`: активный слот, затем legacy.
    /// Активный комбо релеев — `None` (у шагов свои секреты).
    pub fn relay_token(&self) -> Option<String> {
        match self.active_relay_ref() {
            Some(ResolvedRelayRef::Slot(s)) => s.usable_secret(),
            Some(ResolvedRelayRef::Combo(_)) => None,
            None => self.vercel_relay_token.clone(),
        }
    }

    /// Миграция legacy-полей релея в слоты. Идемпотентно, в памяти (файл
    /// перепишется при следующем сохранении — как миграция `presets_sync_url`).
    ///
    /// Инвариант: если в конфиге есть legacy-URL/секрет, то после миграции
    /// существует и Vercel-слот. Регресс 27.10.2026: условие было «список
    /// слотов пуст», поэтому после удаления единственного Vercel-слота
    /// (остались слоты других видов) legacy-деплой оставался невидим в списке
    /// слотов и не мог быть привязан к провайдерам. Теперь слот ищется по
    /// `kind`, а не по пустоте списка.
    pub fn migrate_relay_slots(&mut self) -> bool {
        if self.vercel_slot().is_some() {
            return false;
        }
        if self.vercel_relay_url.is_none() && self.vercel_relay_token.is_none() {
            return false;
        }
        self.relays.push(RelaySlot {
            id: "vercel".to_string(),
            kind: RELAY_KIND_VERCEL.to_string(),
            url: self.vercel_relay_url.clone(),
            relay_secret: self.vercel_relay_token.clone(),
            cf_account_id: None,
            cf_script_name: None,
            ..Default::default()
        });
        self.active_relay = Some("vercel".to_string());
        self.vercel_relay_url = None;
        self.vercel_relay_token = None;
        true
    }

    /// Миграция legacy-флага `use_relay` провайдеров в их привязку `relay_id`.
    ///
    /// 27.10.2026: релей назначается каждому провайдеру отдельно, а не одному
    /// активному на всех. Провайдер с флагом получает активный слот как свою
    /// привязку — это и был прежний смысл флага. Если активного слота нет,
    /// назначать нечем: флаг снимается, привязка остаётся `None` (провайдер
    /// пойдёт напрямую), а в журнал пишется `warn` — смена поведения видима,
    /// не молчалива. Идемпотентно, в памяти (файл перепишется при следующем
    /// сохранении — как миграция `migrate_relay_slots`).
    pub fn migrate_provider_relay_ids(&mut self) -> bool {
        let active = self.active_relay.clone();
        let mut changed = false;
        for p in &mut self.providers {
            if !p.use_relay {
                continue;
            }
            changed = true;
            p.relay_id = p.relay_id.clone().or_else(|| active.clone());
            p.use_relay = false;
            if p.relay_id.is_none() {
                log::warn!(
                    "cloud-routers: провайдер «{}» был настроен «через релей», но активного релея нет — назначена работа напрямую",
                    p.id
                );
            }
        }
        changed
    }

    /// Миграция идентичности ключей всех провайдеров — см.
    /// [`ProviderConfig::migrate_key_identities`].
    ///
    /// Вызывается при загрузке конфига (`store::load_migrated`), поэтому старый
    /// `gateway.json` с дублем `k4` приходит в память уже с `k4` + `k5` и
    /// выданными uid; владелец файла записывает результат при старте.
    pub fn migrate_key_identities(&mut self) -> bool {
        let mut changed = false;
        for p in &mut self.providers {
            if p.migrate_key_identities() {
                changed = true;
            }
        }
        changed
    }

    /// Базовый URL шлюза для подключения IDE.
    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }

    /// Проверить конфигурацию перед сохранением. Возвращает список проблем;
    /// пустой список — конфигурация корректна.
    ///
    /// Проверяется ровно то, что ломает маршрутизацию: дубликаты id, `/`
    /// внутри id (ломает разбор комбо), пустые `base_url` без схемы,
    /// привязка провайдера к несуществующему слоту релея.
    /// Наличие ключей и моделей **не** проверяется — это нормальное состояние
    /// только что созданного провайдера, а не ошибка конфигурации. То же для
    /// участников комбо-связок: ссылка на исчезнувшую модель, удалённого
    /// провайдера или ключ — состояние ([`GatewayConfig::dangling_members`]),
    /// а не поломка; сохранение блокирует только неправильный состав связки
    /// ([`ComboConfig::validate`]).
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.host.trim().is_empty() {
            problems.push("host не может быть пустым".to_string());
        }
        if self.port == 0 {
            problems.push("port должен быть больше нуля".to_string());
        }
        let mut seen: Vec<&str> = Vec::new();
        for p in &self.providers {
            if seen.contains(&p.id.as_str()) {
                problems.push(format!("дубликат id провайдера «{}»", p.id));
            }
            seen.push(&p.id);
            problems.extend(p.validate());
        }
        if let Some(raw) = self
            .vercel_relay_url
            .as_deref()
            .filter(|s| !trim_base_url(s).is_empty())
        {
            if relay_base_url(raw).is_none() {
                problems.push(format!(
                    "vercel_relay_url «{raw}» не начинается с http:// или https:// — релей обязан быть абсолютным URL"
                ));
            }
        }
        for slot in &self.relays {
            if let Some(p) = validate_relay_id(&slot.id, "релей: id слота") {
                problems.push(p);
            }
            if !slot.id.trim().is_empty()
                && self.relays.iter().filter(|s| s.id == slot.id).count() > 1
                && !problems.iter().any(|p| p.contains(&format!("дубликат id слота «{}»", slot.id)))
            {
                problems.push(format!("дубликат id слота релея «{}»", slot.id));
            }
            if slot.kind != RELAY_KIND_VERCEL
                && slot.kind != RELAY_KIND_CLOUDFLARE
                && slot.kind != RELAY_KIND_PROXY
            {
                problems.push(format!(
                    "релей «{}»: неизвестный вид «{}» (ожидали vercel, cloudflare или proxy)",
                    slot.id, slot.kind
                ));
            }
            if let Some(raw) = slot.url.as_deref().filter(|s| !trim_base_url(s).is_empty()) {
                if relay_base_url(raw).is_none() {
                    problems.push(format!(
                        "релей «{}»: URL «{raw}» не начинается с http:// или https://",
                        slot.id
                    ));
                }
            }
            // Прокси-слот маршрутизируется по host/port, URL не используется.
            if slot.kind == RELAY_KIND_PROXY {
                if slot.host.as_deref().map_or(true, |h| h.trim().is_empty()) {
                    problems.push(format!("релей «{}»: хост прокси обязателен", slot.id));
                }
                if slot.port.unwrap_or(0) == 0 {
                    problems.push(format!(
                        "релей «{}»: порт прокси обязателен (1–65535)",
                        slot.id
                    ));
                }
                let ptype = slot.proxy_type.as_deref().unwrap_or("");
                if ptype != PROXY_TYPE_SOCKS5 && ptype != PROXY_TYPE_HTTP {
                    problems.push(format!(
                        "релей «{}»: тип прокси должен быть socks5 или http (сейчас {})",
                        slot.id,
                        if ptype.is_empty() {
                            "не задан".to_string()
                        } else {
                            format!("«{ptype}»")
                        }
                    ));
                }
            }
        }
        if let Some(id) = self.active_relay.as_deref() {
            if self.resolve_relay_ref(id).is_none() {
                problems.push(format!(
                    "активный релей «{id}» не найден ни среди слотов, ни среди комбо релеев"
                ));
            }
        }
        let mut seen_relay_combos: Vec<&str> = Vec::new();
        for c in &self.relay_combos {
            if seen_relay_combos.contains(&c.name.as_str()) {
                problems.push(format!("дубликат имени комбо релеев «{}»", c.name));
            }
            seen_relay_combos.push(&c.name);
            if !c.name.trim().is_empty() && self.relays.iter().any(|s| s.id == c.name) {
                problems.push(format!(
                    "имя комбо релеев «{}» совпадает с id слота релея",
                    c.name
                ));
            }
            problems.extend(c.validate(&self.relays));
        }
        for p in &self.providers {
            if let Some(rid) = p.relay_id.as_deref() {
                // «По умолчанию» — не слот: dangling здесь не ошибка, а честный
                // статус «дефолта нет» — маршрут упадёт понятной ошибкой в
                // `resolve_relay_ref`, а не молчаливым прямым запросом.
                if rid == RELAY_ID_DEFAULT {
                    continue;
                }
                if self.resolve_relay_ref(rid).is_none() {
                    problems.push(format!(
                        "провайдер «{}» привязан к релею «{rid}», которого нет ни среди слотов, ни среди комбо релеев",
                        p.id
                    ));
                }
            }
        }
        let mut seen_combos: Vec<&str> = Vec::new();
        for c in &self.combos {
            if !c.name.trim().is_empty() && seen_combos.contains(&c.name.as_str()) {
                problems.push(format!("дубликат имени комбо-связки «{}»", c.name));
            }
            seen_combos.push(&c.name);
            problems.extend(c.validate());
        }
        let mut seen_client_keys: Vec<&str> = Vec::new();
        for c in &self.clients {
            if c.uid.trim().is_empty() {
                problems.push(format!(
                    "клиент «{}»: пустой uid (конфиг повреждён)",
                    if c.name.trim().is_empty() {
                        "без имени"
                    } else {
                        &c.name
                    }
                ));
            }
            if c.name.trim().is_empty() {
                problems.push("клиент с пустым именем: подпись источника обязательна".to_string());
            }
            let key = c.key.trim();
            if key.is_empty() {
                problems.push(format!("клиент «{}»: пустой ключ", c.name));
            } else if key.len() < 4 {
                problems.push(format!(
                    "клиент «{}»: ключ короче 4 символов — его нельзя надёжно отличить от чужого",
                    c.name
                ));
            }
            if seen_client_keys.contains(&key) && !key.is_empty() {
                problems.push(format!("дубликат ключа клиента «{}»", c.name));
            }
            seen_client_keys.push(key);
        }
        problems
    }
}

/// Проверить, ведёт ли ссылка релея к указанному слоту (сам слот или комбо
/// с ним в составе).
fn relay_ref_contains_slot(cfg: &GatewayConfig, id: &str, slot_id: &str) -> bool {
    match cfg.resolve_relay_ref(id) {
        Some(ResolvedRelayRef::Slot(s)) => s.id == slot_id,
        Some(ResolvedRelayRef::Combo(c)) => c.members.iter().any(|m| m == slot_id),
        None => false,
    }
}

/// Направить встроенный gateway Android через локальный SOCKS5-слот.
///
/// ТЗ Android §3.3: если ProxyHydra активна — её сессия; иначе собственная
/// proxy-only сессия. Слот обновляется на месте (id сохраняется, чтобы не
/// ломать ссылки комбо), активный релей и провайдеры без явной привязки
/// переводятся на него. Явные привязки к другим релеям не трогаем.
pub fn apply_local_proxy_slot(
    cfg: &mut GatewayConfig,
    slot_id: &str,
    port: u16,
    user: &str,
    password: &str,
) {
    let mut slot = cfg
        .relays
        .iter()
        .find(|s| s.id == slot_id)
        .cloned()
        .unwrap_or_default();
    slot.id = slot_id.to_string();
    slot.kind = RELAY_KIND_PROXY.to_string();
    slot.url = None;
    slot.relay_secret = None;
    slot.cf_account_id = None;
    slot.cf_script_name = None;
    slot.proxy_type = Some(PROXY_TYPE_SOCKS5.to_string());
    slot.host = Some("127.0.0.1".to_string());
    slot.port = Some(port);
    slot.proxy_user = Some(user.to_string());
    slot.proxy_password = Some(password.to_string());
    if let Some(existing) = cfg.relays.iter_mut().find(|s| s.id == slot_id) {
        *existing = slot;
    } else {
        cfg.relays.push(slot);
    }

    // Активный релей годится, только если он сам этот слот или комбо с ним
    // в составе. Иначе провайдеры «по умолчанию» обошли бы локальный прокси.
    let active_routes_local = cfg
        .active_relay
        .as_deref()
        .map(|id| relay_ref_contains_slot(cfg, id, slot_id))
        .unwrap_or(false);
    if !active_routes_local {
        cfg.active_relay = Some(slot_id.to_string());
    }
    for p in &mut cfg.providers {
        match p.relay_id.as_deref() {
            None => p.relay_id = Some(slot_id.to_string()),
            Some(RELAY_ID_DEFAULT) if !active_routes_local => {
                p.relay_id = Some(slot_id.to_string());
            }
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str, base: &str) -> ProviderConfig {
        ProviderConfig {
            id: id.to_string(),
            name: id.to_string(),
            base_url: base.to_string(),
            is_enabled: true,
            use_relay: false,
            relay_id: None,
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "sk-1".into(),
                is_active: true,
                name: None,
            }],
            models: vec![DiscoveredModel {
                id: "m".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn defaults_are_loopback_and_plugin_port_family() {
        let c = GatewayConfig::default();
        assert_eq!(c.port, 20131);
        assert_eq!(c.host, "127.0.0.1");
        assert!(c.auto_start);
        assert_eq!(c.base_url(), "http://127.0.0.1:20131");
    }

    #[test]
    fn sole_max_total_secs_defaults_and_parses() {
        // F1: старый gateway.json без поля получает 600 с (верх рекомендованных
        // 360–600); явный 0 — «без лимита», это не то же самое, что «не задано».
        let rt = RetryConfig::default();
        assert_eq!(rt.sole_max_total_secs, 600);

        let cfg: GatewayConfig =
            serde_json::from_str(r#"{"retry":{"max_total_secs":0}}"#).expect("parse");
        assert_eq!(
            cfg.retry.sole_max_total_secs, 600,
            "поле не задано — дефолт"
        );

        let cfg: GatewayConfig =
            serde_json::from_str(r#"{"retry":{"sole_max_total_secs":0}}"#).expect("parse");
        assert_eq!(cfg.retry.sole_max_total_secs, 0, "явный 0 — без лимита");
    }

    #[test]
    fn config_roundtrip_preserves_unknown_future_fields() {
        // Гарантия совместимости: добавление полей в новой версии шлюза не должно
        // стирать их при сохранении конфига старой версией.
        let raw = r#"{"port":9999,"something_new":{"a":1},"providers":[]}"#;
        let cfg: GatewayConfig = serde_json::from_str(raw).expect("parse");
        assert_eq!(cfg.port, 9999);
        let back = serde_json::to_value(&cfg).expect("serialize");
        assert_eq!(
            back.get("something_new").and_then(|v| v.get("a")),
            Some(&serde_json::json!(1))
        );
    }

    #[test]
    fn trim_base_url_removes_trailing_slashes() {
        assert_eq!(
            trim_base_url("https://api.groq.com/openai/v1/"),
            "https://api.groq.com/openai/v1"
        );
        assert_eq!(trim_base_url("  https://x.dev///  "), "https://x.dev");
    }

    #[test]
    fn relay_base_url_accepts_only_absolute_addresses() {
        // Реальный кейс 22.10.2026: конфиг содержал релей без схемы — и sync
        // каталога падал «builder error» на каждом источнике. Единственная
        // точка проверки схемы: негодная база отдаёт None, а не URL-мусор.
        assert_eq!(
            relay_base_url("https://my-relay.vercel.app"),
            Some("https://my-relay.vercel.app".to_string())
        );
        assert_eq!(
            relay_base_url("http://127.0.0.1:8787///"),
            Some("http://127.0.0.1:8787".to_string())
        );
        assert_eq!(relay_base_url("my-relay.vercel.app"), None);
        assert_eq!(relay_base_url("   "), None);
        assert_eq!(relay_base_url(""), None);
    }

    #[test]
    fn validate_catches_relay_url_without_scheme() {
        let mut c = GatewayConfig::default();
        c.vercel_relay_url = Some("my-relay.vercel.app".into());
        let p = c.validate();
        assert!(
            p.iter()
                .any(|m| m.contains("vercel_relay_url") && m.contains("https://")),
            "{:?}",
            p
        );
        // С корректным релеем проблем от этого поля нет.
        c.vercel_relay_url = Some("https://my-relay.vercel.app".into());
        assert!(c.validate().iter().all(|m| !m.contains("vercel_relay_url")));
    }

    #[test]
    fn validate_catches_slash_in_provider_id() {
        let mut c = GatewayConfig::default();
        c.providers.push(provider("bad/id", "https://x.dev"));
        let p = c.validate();
        assert!(p.iter().any(|m| m.contains("разделитель")), "{:?}", p);
    }

    #[test]
    fn migrate_relay_slots_moves_legacy_into_slot_and_clears_it() {
        // Договор миграции 23.10.2026: слот — единственный источник правды,
        // legacy-поля после переноса пусты, активный слот назначен.
        let mut c = GatewayConfig::default();
        c.vercel_relay_url = Some("https://my-relay.vercel.app".into());
        c.vercel_relay_token = Some("tok".into());
        assert!(c.migrate_relay_slots(), "миграция должна сработать");
        assert_eq!(c.relays.len(), 1);
        let slot = &c.relays[0];
        assert_eq!(slot.id, "vercel");
        assert_eq!(slot.kind, RELAY_KIND_VERCEL);
        assert_eq!(slot.url.as_deref(), Some("https://my-relay.vercel.app"));
        assert_eq!(slot.relay_secret.as_deref(), Some("tok"));
        assert_eq!(c.active_relay.as_deref(), Some("vercel"));
        assert_eq!(c.vercel_relay_url, None);
        assert_eq!(c.vercel_relay_token, None);
        // Идемпотентность: второй вызов ничего не делает.
        assert!(!c.migrate_relay_slots());
        assert_eq!(c.relays.len(), 1);
    }

    #[test]
    fn migrate_relay_slots_is_noop_without_legacy() {
        let mut c = GatewayConfig::default();
        assert!(!c.migrate_relay_slots());
        assert!(c.relays.is_empty());
        assert_eq!(c.active_relay, None);
    }

    // ---- v5 (11.11.2026): allowlist видимости вместо blocklist'а ----

    #[test]
    fn migrate_hidden_to_visible_moves_blocklist_to_allowlist() {
        // Договор миграции: выбор юзера переносится 1:1 (видимое = models − hidden),
        // legacy-список после переноса пуст, идемпотентно.
        let mut p = provider("openrouter", "https://openrouter.ai/api/v1");
        p.models = ["m1", "m2", "m3", "m4"]
            .iter()
            .map(|id| DiscoveredModel {
                id: id.to_string(),
                ..Default::default()
            })
            .collect();
        p.hidden_models = vec!["m2".into(), " m4 ".into()];
        assert!(p.migrate_hidden_to_visible(), "миграция должна сработать");
        assert_eq!(p.visible_models, vec!["m1", "m3"]);
        assert!(p.hidden_models.is_empty(), "источник исчерпан");
        // Идемпотентность: второй вызов ничего не делает.
        assert!(!p.migrate_hidden_to_visible());
        assert_eq!(p.visible_models, vec!["m1", "m3"]);
    }

    #[test]
    fn migrate_hidden_to_visible_is_noop_when_already_migrated() {
        let mut p = provider("openrouter", "https://openrouter.ai/api/v1");
        p.models = vec![DiscoveredModel {
            id: "m1".into(),
            ..Default::default()
        }];
        p.visible_models = vec!["m1".into()];
        p.hidden_models = vec!["m2".into()];
        assert!(
            !p.migrate_hidden_to_visible(),
            "visible не пуст — уже мигрировано/новый провайдер"
        );
        assert_eq!(p.hidden_models, vec!["m2"], "источник не трогается");
    }

    #[test]
    fn migrate_hidden_to_visible_defers_when_catalog_empty() {
        // Отложенный случай (OAuth-wipe до обновления плагина): миграция НЕ имеет
        // права превратить весь выбор юзера в «показывать ничего» — hidden
        // сохраняется, дозасеивание сделает refresh_models при первом «Обновить
        // модели».
        let mut p = provider("openrouter", "https://openrouter.ai/api/v1");
        p.models.clear();
        p.hidden_models = vec!["m1".into(), "m2".into()];
        assert!(!p.migrate_hidden_to_visible(), "каталог пуст — отложить");
        assert_eq!(
            p.hidden_models,
            vec!["m1", "m2"],
            "hidden сохраняется до refresh"
        );
        assert!(p.visible_models.is_empty());
    }

    #[test]
    fn migrate_hidden_to_visible_is_noop_without_legacy() {
        let mut p = provider("openrouter", "https://openrouter.ai/api/v1");
        p.visible_models.clear();
        assert!(
            !p.migrate_hidden_to_visible(),
            "нет legacy-скрытий — ничего не делать"
        );
    }

    /// 27.10.2026 — регресс: слот ищется по `kind`, а не по пустоте списка.
    /// Пользователь удалил Vercel-слот (остались слоты других видов), затем
    /// развёл новый: URL ушёл в legacy-поля, релей «исчезал» из списка слотов
    /// и не привязывался к провайдерам.
    #[test]
    fn migrate_relay_slots_restores_vercel_slot_among_other_slots() {
        let mut c = GatewayConfig::default();
        c.relays.push(RelaySlot {
            id: "cloudflare".into(),
            kind: "cloudflare".into(),
            url: Some("https://cf.workers.dev".into()),
            relay_secret: Some("cf-tok".into()),
            cf_account_id: Some("acc".into()),
            cf_script_name: Some("relay".into()),
            ..Default::default()
        });
        c.vercel_relay_url = Some("https://new-relay.vercel.app".into());
        c.vercel_relay_token = Some("tok".into());

        assert!(
            c.migrate_relay_slots(),
            "миграция обязана восстановить слот"
        );
        assert_eq!(c.relays.len(), 2);
        let slot = c
            .relays
            .iter()
            .find(|s| s.kind == RELAY_KIND_VERCEL)
            .expect("vercel-слот");
        assert_eq!(slot.id, "vercel");
        assert_eq!(slot.url.as_deref(), Some("https://new-relay.vercel.app"));
        assert_eq!(slot.relay_secret.as_deref(), Some("tok"));
        // Соседний слот другого вида не тронут.
        let cf = c
            .relays
            .iter()
            .find(|s| s.id == "cloudflare")
            .expect("cf-слот");
        assert_eq!(cf.url.as_deref(), Some("https://cf.workers.dev"));
        assert_eq!(c.active_relay.as_deref(), Some("vercel"));
        assert_eq!(c.vercel_relay_url, None);
        assert_eq!(c.vercel_relay_token, None);
        // Идемпотентность: второй вызов ничего не делает.
        assert!(!c.migrate_relay_slots());
        assert_eq!(c.relays.len(), 2);
    }

    /// Слот kind=vercel уже есть — миграция ничего не делает, даже если
    /// legacy-поля остались с другого прогона: слот приоритетен (SSOT).
    #[test]
    fn migrate_relay_slots_noop_when_vercel_slot_exists() {
        let mut c = GatewayConfig::default();
        c.relays.push(RelaySlot {
            id: "vercel".into(),
            kind: RELAY_KIND_VERCEL.into(),
            url: Some("https://slot.vercel.app".into()),
            relay_secret: Some("slot-tok".into()),
            cf_account_id: None,
            cf_script_name: None,
            ..Default::default()
        });
        c.vercel_relay_url = Some("https://legacy.vercel.app".into());
        c.vercel_relay_token = Some("legacy-tok".into());
        assert!(!c.migrate_relay_slots());
        let slot = c.vercel_slot().expect("слот");
        assert_eq!(slot.url.as_deref(), Some("https://slot.vercel.app"));
        assert_eq!(slot.relay_secret.as_deref(), Some("slot-tok"));
    }

    // 27.10.2026 — релей назначается на провайдера (`relay_id`), а не одним
    // активным слотом на всех. Legacy-флаг `use_relay` при загрузке превращается
    // в привязку к активному слоту (его прежний смысл) и снимается; после
    // миграции флаг нигде не читается — единственный источник правды `relay_id`.
    #[test]
    fn migrate_provider_relay_ids_moves_flag_to_active_slot() {
        let mut c = GatewayConfig::default();
        c.relays.push(RelaySlot {
            id: "vercel".into(),
            kind: RELAY_KIND_VERCEL.into(),
            url: Some("https://r.vercel.app".into()),
            ..Default::default()
        });
        c.active_relay = Some("vercel".into());
        let mut p = provider("groq", "https://a.dev");
        p.use_relay = true;
        c.providers.push(p);
        assert!(c.migrate_provider_relay_ids(), "миграция должна сработать");
        assert_eq!(c.providers[0].relay_id.as_deref(), Some("vercel"));
        assert!(!c.providers[0].use_relay, "флаг снят");
        // Идемпотентность: второй вызов ничего не делает.
        assert!(!c.migrate_provider_relay_ids());
        assert_eq!(c.providers[0].relay_id.as_deref(), Some("vercel"));
    }

    #[test]
    fn migrate_provider_relay_ids_without_active_relay_clears_flag() {
        // Провайдер был «через релей», но назначить нечего: флаг снимается,
        // привязки нет — провайдер пойдёт напрямую (warn в журнал об этом).
        let mut c = GatewayConfig::default();
        let mut p = provider("groq", "https://a.dev");
        p.use_relay = true;
        c.providers.push(p);
        assert!(c.migrate_provider_relay_ids());
        assert_eq!(c.providers[0].relay_id, None);
        assert!(!c.providers[0].use_relay);
        assert!(!c.migrate_provider_relay_ids());
    }

    #[test]
    fn migrate_provider_relay_ids_preserves_explicit_binding() {
        // Привязка уже задана вручную — миграция не подменяет её активным
        // слотом, только снимает устаревший флаг.
        let mut c = GatewayConfig::default();
        c.active_relay = Some("vercel".into());
        let mut p = provider("groq", "https://a.dev");
        p.use_relay = true;
        p.relay_id = Some("cf-main".into());
        c.providers.push(p);
        assert!(c.migrate_provider_relay_ids());
        assert_eq!(c.providers[0].relay_id.as_deref(), Some("cf-main"));
        assert!(!c.providers[0].use_relay);
    }

    #[test]
    fn validate_catches_dangling_provider_relay_id() {
        // Привязка на удалённый слот — конфигурационная проблема: запросы
        // провайдера упали бы с ошибкой на каждом вызове.
        let mut c = GatewayConfig::default();
        let mut p = provider("groq", "https://a.dev");
        p.relay_id = Some("ghost".into());
        c.providers.push(p);
        let pr = c.validate();
        assert!(pr.iter().any(|m| m.contains("ghost")), "{:?}", pr);
        // Найденный слот снимает проблему.
        c.relays.push(RelaySlot {
            id: "ghost".into(),
            kind: RELAY_KIND_VERCEL.into(),
            url: Some("https://g.vercel.app".into()),
            ..Default::default()
        });
        assert!(c.validate().is_empty(), "{:?}", c.validate());
    }

    #[test]
    fn relay_url_and_token_prefer_active_slot_over_legacy() {
        let mut c = GatewayConfig::default();
        c.vercel_relay_url = Some("https://legacy.vercel.app".into());
        c.vercel_relay_token = Some("legacy-tok".into());
        // До миграции работает legacy.
        assert_eq!(c.relay_url().as_deref(), Some("https://legacy.vercel.app"));
        assert_eq!(c.relay_token().as_deref(), Some("legacy-tok"));
        // После миграции + добавления CF-слота активным становится CF.
        c.migrate_relay_slots();
        c.relays.push(RelaySlot {
            id: "cf-main".into(),
            kind: RELAY_KIND_CLOUDFLARE.into(),
            url: Some("https://cf-relay.workers.dev".into()),
            relay_secret: Some("cf-tok".into()),
            ..Default::default()
        });
        c.active_relay = Some("cf-main".into());
        assert_eq!(
            c.relay_url().as_deref(),
            Some("https://cf-relay.workers.dev")
        );
        assert_eq!(c.relay_token().as_deref(), Some("cf-tok"));
        // После миграции legacy-поле стёрто (SSOT): без активного слота URL нет.
        c.active_relay = None;
        assert_eq!(c.relay_url(), None);
    }

    #[test]
    fn validate_catches_unknown_relay_kind_and_dangling_active() {
        let mut c = GatewayConfig::default();
        c.relays.push(RelaySlot {
            id: "cfx".into(),
            kind: "netlify".into(),
            url: Some("https://r.workers.dev".into()),
            ..Default::default()
        });
        c.active_relay = Some("ghost".into());
        let p = c.validate();
        assert!(p.iter().any(|m| m.contains("неизвестный вид")), "{:?}", p);
        assert!(p.iter().any(|m| m.contains("ghost")), "{:?}", p);
        // Корректный слот не даёт проблем.
        c.relays.clear();
        c.relays.push(RelaySlot {
            id: "cf-main".into(),
            kind: RELAY_KIND_CLOUDFLARE.into(),
            url: Some("https://cf.workers.dev".into()),
            ..Default::default()
        });
        c.active_relay = Some("cf-main".into());
        assert!(
            c.validate().iter().all(|m| !m.contains("релей")),
            "{:?}",
            c.validate()
        );
    }

    #[test]
    fn validate_catches_broken_proxy_slot() {
        // Прокси-слот маршрутизируется по host/port/типу: каждый из трёх битых
        // элементов конфигурации обязан быть назван, а не проглочен.
        let mut c = GatewayConfig::default();
        c.relays.push(RelaySlot {
            id: "p1".into(),
            kind: RELAY_KIND_PROXY.into(),
            proxy_type: Some("gre".into()),
            host: Some("   ".into()),
            port: Some(0),
            ..Default::default()
        });
        let pr = c.validate();
        assert!(pr.iter().any(|m| m.contains("хост прокси")), "{:?}", pr);
        assert!(pr.iter().any(|m| m.contains("порт прокси")), "{:?}", pr);
        assert!(pr.iter().any(|m| m.contains("тип прокси")), "{:?}", pr);
    }

    #[test]
    fn validate_accepts_valid_proxy_slot() {
        let mut c = GatewayConfig::default();
        c.relays.push(RelaySlot {
            id: "p1".into(),
            kind: RELAY_KIND_PROXY.into(),
            proxy_type: Some(PROXY_TYPE_SOCKS5.into()),
            host: Some("127.0.0.1".into()),
            port: Some(1080),
            ..Default::default()
        });
        assert!(
            c.validate().iter().all(|m| !m.contains("релей")),
            "{:?}",
            c.validate()
        );
    }

    #[test]
    fn validate_catches_duplicate_ids() {
        let mut c = GatewayConfig::default();
        c.providers.push(provider("groq", "https://a.dev"));
        c.providers.push(provider("groq", "https://b.dev"));
        let p = c.validate();
        assert!(p.iter().any(|m| m.contains("дубликат")), "{:?}", p);
    }

    #[test]
    fn validate_catches_bad_base_url_scheme() {
        let mut c = GatewayConfig::default();
        c.providers.push(provider("groq", "api.groq.com"));
        let p = c.validate();
        assert!(p.iter().any(|m| m.contains("http://")), "{:?}", p);
    }

    #[test]
    fn validate_allows_fresh_provider_without_keys_or_models() {
        // Провайдер с валидным base_url, но без ключей и моделей — норма, а не
        // ошибка конфигурации: ошибкой это станет только в момент попытки
        // маршрутизации, и там сработает `is_routable()`.
        let mut c = GatewayConfig::default();
        c.providers.push(ProviderConfig {
            id: "groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            ..Default::default()
        });
        assert!(c.validate().is_empty(), "{:?}", c.validate());
    }

    #[test]
    fn validate_rejects_provider_with_empty_base_url() {
        let mut c = GatewayConfig::default();
        c.providers.push(ProviderConfig {
            id: "groq".into(),
            ..Default::default()
        });
        assert!(
            c.validate().iter().any(|m| m.contains("base_url")),
            "{:?}",
            c.validate()
        );
    }

    // ---- Комбо-связки -------------------------------------------------------

    fn member(provider_id: &str, model_id: &str) -> ComboMember {
        ComboMember {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            key_ids: None,
        }
    }

    fn config_with_provider() -> GatewayConfig {
        let mut c = GatewayConfig::default();
        c.providers.push(provider("groq", "https://a.dev"));
        c
    }

    #[test]
    fn validate_rejects_slash_in_combo_name() {
        // Инвариант «/» занят форматом provider/model: без этого запрета
        // resolve_user_combo и resolve_combo спорили бы об одном id.
        let mut c = config_with_provider();
        c.combos.push(ComboConfig {
            name: "fast/llama".into(),
            members: vec![member("groq", "m")],
            retry: None,
        });
        let p = c.validate();
        assert!(p.iter().any(|m| m.contains("разделитель")), "{:?}", p);
    }

    #[test]
    fn validate_rejects_empty_and_duplicate_combo_names() {
        let mut c = config_with_provider();
        c.combos.push(ComboConfig {
            name: "  ".into(),
            members: vec![member("groq", "m")],
            retry: None,
        });
        assert!(
            c.validate().iter().any(|m| m.contains("пустым именем")),
            "{:?}",
            c.validate()
        );

        c.combos.clear();
        c.combos.push(ComboConfig {
            name: "fast".into(),
            members: vec![member("groq", "m")],
            retry: None,
        });
        c.combos.push(ComboConfig {
            name: "fast".into(),
            members: vec![member("groq", "m")],
            retry: None,
        });
        let p = c.validate();
        assert!(
            p.iter().any(|m| m.contains("дубликат имени комбо")),
            "{:?}",
            p
        );
    }

    #[test]
    fn validate_rejects_combo_without_members() {
        // Отказ «связка пуста» структурно невозможен: конфиг без участников
        // отвергается валидацией ещё на сохранении, а не в прокси.
        let mut c = config_with_provider();
        c.combos.push(ComboConfig {
            name: "fast".into(),
            members: Vec::new(),
            retry: None,
        });
        let p = c.validate();
        assert!(p.iter().any(|m| m.contains("без участников")), "{:?}", p);
    }

    #[test]
    fn vanished_member_is_reported_but_does_not_block_saving() {
        // Раньше обе ссылки были барьером сохранения — и «Обновить модели»
        // отклонял собственный результат, как только модель исчезала у провайдера.
        let mut c = config_with_provider();
        c.combos.push(ComboConfig {
            name: "fast".into(),
            members: vec![member("ghost", "m"), member("groq", "m2")],
            retry: None,
        });
        assert!(
            c.validate().is_empty(),
            "повисшая ссылка — не проблема конфига: {:?}",
            c.validate()
        );
        let texts: Vec<String> = c.dangling_members().iter().map(|d| d.message()).collect();
        assert!(
            texts
                .iter()
                .any(|m| m.contains("ghost") && m.contains("нет в конфиге")),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|m| m.contains("m2") && m.contains("не обнаружена")),
            "{texts:?}"
        );
        // Модель вернулась — участник оживает сам, правка конфига не нужна.
        c.providers[0].models.push(DiscoveredModel {
            id: "m2".into(),
            ..Default::default()
        });
        let texts: Vec<String> = c.dangling_members().iter().map(|d| d.message()).collect();
        assert_eq!(texts.len(), 1, "{texts:?}");
    }

    #[test]
    fn validate_rejects_bad_key_ids() {
        let mut c = config_with_provider();
        c.combos.push(ComboConfig {
            name: "fast".into(),
            members: vec![ComboMember {
                provider_id: "groq".into(),
                model_id: "m".into(),
                key_ids: Some(vec!["k1".into(), "k1".into(), "ghost".into()]),
            }],
            retry: None,
        });
        c.combos.push(ComboConfig {
            name: "empty_keys".into(),
            members: vec![ComboMember {
                provider_id: "groq".into(),
                model_id: "m".into(),
                key_ids: Some(Vec::new()),
            }],
            retry: None,
        });
        let p = c.validate();
        assert!(p.iter().any(|m| m.contains("дубликат ключа")), "{:?}", p);
        assert!(
            p.iter()
                .any(|m| m.contains("empty_keys") && m.contains("пустой список key_ids")),
            "{:?}",
            p
        );
        // Ключа «ghost» у провайдера нет — это повисшая ссылка, а не поломка
        // состава: отчёт сообщает, барьер пропускает.
        assert!(!p.iter().any(|m| m.contains("не существует")), "{:?}", p);
        assert!(
            c.dangling_members()
                .iter()
                .any(|d| d.kind == crate::dangling::DanglingKind::KeyMissing("ghost".into())),
            "{:?}",
            c.dangling_members()
        );
    }

    #[test]
    fn valid_combo_passes_validation() {
        let mut c = config_with_provider();
        c.combos.push(ComboConfig {
            name: "fast".into(),
            members: vec![
                member("groq", "m"),
                ComboMember {
                    provider_id: "groq".into(),
                    model_id: "m".into(),
                    key_ids: Some(vec!["k1".into()]),
                },
            ],
            retry: None,
        });
        assert!(c.validate().is_empty(), "{:?}", c.validate());
    }

    #[test]
    fn combos_field_roundtrips_and_old_configs_parse_without_it() {
        // Старый конфиг без поля combos читается с пустым списком — нулевая миграция.
        let raw =
            r#"{"port":20131,"providers":[{"id":"groq","name":"G","base_url":"https://a.dev"}]}"#;
        let cfg: GatewayConfig = serde_json::from_str(raw).expect("parse");
        assert!(cfg.combos.is_empty());

        // Пользовательская связка переживает serialize→deserialize без искажений,
        // включая подмножество ключей.
        let mut cfg2 = config_with_provider();
        cfg2.combos.push(ComboConfig {
            name: "fast".into(),
            members: vec![ComboMember {
                provider_id: "groq".into(),
                model_id: "m".into(),
                key_ids: Some(vec!["k1".into()]),
            }],
            retry: None,
        });
        let back: GatewayConfig =
            serde_json::from_value(serde_json::to_value(&cfg2).expect("serialize"))
                .expect("parse back");
        assert_eq!(back.combos, cfg2.combos, "комбо обязано пережить roundtrip");
    }

    #[test]
    fn active_keys_skips_deactivated_and_blank() {
        let mut p = provider("groq", "https://a.dev");
        p.keys.push(AccountKey {
            uid: "uid-k2".into(),
            id: "k2".into(),
            key: "sk-2".into(),
            is_active: false,
            name: None,
        });
        p.keys.push(AccountKey {
            uid: "uid-k3".into(),
            id: "k3".into(),
            key: "   ".into(),
            is_active: true,
            name: None,
        });
        let ids: Vec<&str> = p.active_keys().map(|k| k.id.as_str()).collect();
        assert_eq!(ids, vec!["k1"]);
    }

    #[test]
    fn is_routable_requires_enabled_key_and_models() {
        let mut p = provider("groq", "https://a.dev");
        assert!(p.is_routable());
        p.is_enabled = false;
        assert!(!p.is_routable());
        p.is_enabled = true;
        p.models.clear();
        assert!(!p.is_routable());
        p.models.push(DiscoveredModel {
            id: "m".into(),
            ..Default::default()
        });
        p.keys[0].is_active = false;
        assert!(!p.is_routable());
    }

    #[test]
    fn oauth_provider_is_routable_without_keys_but_models_required() {
        let mut p = provider("kiro", "https://q.us-east-1.amazonaws.com");
        p.keys.clear();
        p.auth = crate::protocol::ProviderAuth::OAuth {
            session_id: "s1".into(),
        };
        assert!(
            p.is_routable(),
            "настроенный OAuth не должен выглядеть мёртвым"
        );
        p.models.clear();
        assert!(
            !p.is_routable(),
            "без моделей маршрутизировать нечего даже по OAuth"
        );
    }

    #[test]
    fn keyless_provider_is_routable_without_keys() {
        // OVH AI Endpoints: публичный /v1, любой Authorization даёт 403.
        let mut p = provider("ovh", "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1");
        p.keys.clear();
        p.auth = crate::protocol::ProviderAuth::None;
        assert!(
            p.validate().is_empty(),
            "пустой список ключей при auth=none — норма: {:?}",
            p.validate()
        );
        assert!(p.is_routable(), "публичный провайдер не требует ключей");
        p.models.clear();
        assert!(
            !p.is_routable(),
            "без моделей маршрутизировать нечего даже без ключей"
        );
        p.models.push(DiscoveredModel {
            id: "DeepSeek-V4.1-Flash-1017".into(),
            ..Default::default()
        });
        p.is_enabled = false;
        assert!(
            !p.is_routable(),
            "выключенный провайдер не маршрутизируется"
        );
    }

    #[test]
    fn kiro_provider_may_have_empty_base_url() {
        let mut p = provider("kiro", "");
        p.protocol = crate::protocol::VendorProtocol::Kiro;
        p.keys.clear();
        p.auth = crate::protocol::ProviderAuth::OAuth {
            session_id: "s1".into(),
        };
        assert!(p.validate().is_empty(), "{:?}", p.validate());
    }

    #[test]
    fn validate_rejects_oauth_without_session_id() {
        let mut p = provider("kiro", "");
        p.protocol = crate::protocol::VendorProtocol::Kiro;
        p.auth = crate::protocol::ProviderAuth::OAuth {
            session_id: "  ".into(),
        };
        assert!(
            p.validate().iter().any(|m| m.contains("session_id")),
            "{:?}",
            p.validate()
        );
    }

    #[test]
    fn old_configs_without_new_fields_parse_with_defaults() {
        // Нулевая миграция: старые gateway.json без protocol/auth читаются как OpenAI+ApiKeys.
        let raw = r#"{"port":20131,"providers":[{"id":"groq","name":"Groq","base_url":"https://a.dev"}]}"#;
        let cfg: GatewayConfig = serde_json::from_str(raw).expect("parse");
        assert_eq!(
            cfg.providers[0].protocol,
            crate::protocol::VendorProtocol::Openai
        );
        assert_eq!(
            cfg.providers[0].auth,
            crate::protocol::ProviderAuth::ApiKeys
        );
    }

    // 23.10.26 — поле name у ключа: имена задаются при добавлении, но ждать их
    // от старых конфигов нельзя. Поэтому конструктор нормализует пустые имена
    // в None (структурно исключая «имя из пробелов» как отдельное состояние),
    // а старые JSON читаются как name: None — отсутствие имени не ошибка.
    #[test]
    fn account_keys_without_name_parse_and_roundtrip_names_survive() {
        // Старый JSON: у ключа нет name — читается как None.
        let raw = r#"{"port":20131,"providers":[{"id":"g","name":"G","base_url":"https://a.dev","keys":[{"id":"k1","key":"sk-1","is_active":true}]}]}"#;
        let cfg: GatewayConfig = serde_json::from_str(raw).expect("parse");
        assert_eq!(
            cfg.providers[0].keys[0].name, None,
            "у старых ключей имени нет"
        );

        // Конструктор обрезает края: пробелы вокруг секрета и имени не живут.
        let named = account_key("k1".into(), "  sk-2  ".into(), Some(" mihael2 ".into()));
        assert_eq!(named.key, "sk-2");
        assert_eq!(named.name.as_deref(), Some("mihael2"));
        let blank = account_key("k2".into(), "sk-3".into(), Some("   ".into()));
        assert_eq!(
            blank.name, None,
            "имя из одних пробелов не сохраняется как Some(\"   \")"
        );

        // Имя и секрет переживают serialize→deserialize без искажений.
        let mut p = provider("g", "https://a.dev");
        p.keys.clear();
        p.keys.push(named);
        let values = serde_json::to_value(&p).expect("serialize");
        let back: ProviderConfig = serde_json::from_value(values).expect("parse back");
        assert_eq!(
            back.keys[0].name.as_deref(),
            Some("mihael2"),
            "имя ключа обязано пережить roundtrip"
        );
        assert_eq!(back.keys[0].key, "sk-2");
    }

    #[test]
    fn key_mode_uses_equal_distribution_and_accepts_legacy_alias() {
        assert_eq!(
            serde_json::to_string(&KeyMode::EqualDistribution).expect("serialize"),
            "\"equal_distribution\""
        );
        let fresh: KeyMode =
            serde_json::from_str("\"equal_distribution\"").expect("новое имя читается");
        assert_eq!(fresh, KeyMode::EqualDistribution);
        let legacy: KeyMode =
            serde_json::from_str("\"session_balance\"").expect("старый алиас читается");
        assert_eq!(legacy, KeyMode::EqualDistribution);

        // Дефолт — «равномерно по сессиям» (решение владельца 08.12.2026):
        // конфиг без `key_mode` обязан получить именно его.
        assert_eq!(KeyMode::default(), KeyMode::EqualDistribution);
        let missing: ProviderConfig =
            serde_json::from_str(r#"{"id":"p","base_url":"https://example.com"}"#)
                .expect("провайдер без key_mode читается");
        assert_eq!(missing.key_mode, KeyMode::EqualDistribution);
        // Явно сохранённый fill_first не перетирается сменой дефолта.
        let explicit: ProviderConfig = serde_json::from_str(
            r#"{"id":"p","base_url":"https://example.com","key_mode":"fill_first"}"#,
        )
        .expect("явный fill_first читается");
        assert_eq!(explicit.key_mode, KeyMode::FillFirst);
    }

    #[test]
    fn relay_combo_roundtrip_and_old_config_empty() {
        let raw = r#"{"port":20131,"providers":[]}"#;
        let old: GatewayConfig = serde_json::from_str(raw).expect("parse old");
        assert!(old.relay_combos.is_empty());

        let mut c = GatewayConfig::default();
        c.relays.push(relay_slot("s1"));
        c.relay_combos.push(RelayComboConfig {
            name: "chain".into(),
            members: vec!["s1".into()],
        });
        let back: GatewayConfig =
            serde_json::from_value(serde_json::to_value(&c).expect("serialize"))
                .expect("parse back");
        assert_eq!(back.relay_combos, c.relay_combos);
        assert_eq!(
            back.relay_combos[0],
            RelayComboConfig {
                name: "chain".into(),
                members: vec!["s1".into()],
            }
        );
    }

    fn relay_slot(id: &str) -> RelaySlot {
        RelaySlot {
            id: id.into(),
            kind: RELAY_KIND_VERCEL.into(),
            url: Some(format!("https://{id}.example")),
            relay_secret: Some("tok".into()),
            ..Default::default()
        }
    }

    #[test]
    fn relay_combo_validate_rejects_bad_names_and_members() {
        let slots = vec![relay_slot("s1"), relay_slot("s2")];
        let check = |combo: RelayComboConfig, needle: &str| {
            let problems = combo.validate(&slots);
            assert!(
                problems.iter().any(|p| p.contains(needle)),
                "ожидали «{needle}» в {:?}",
                problems
            );
        };
        check(
            RelayComboConfig {
                name: "".into(),
                members: vec!["s1".into()],
            },
            "пустое имя",
        );
        check(
            RelayComboConfig {
                name: " chain ".into(),
                members: vec!["s1".into()],
            },
            "пробелы",
        );
        check(
            RelayComboConfig {
                name: "a/b".into(),
                members: vec!["s1".into()],
            },
            "символ «/»",
        );
        check(
            RelayComboConfig {
                name: RELAY_ID_DEFAULT.into(),
                members: vec!["s1".into()],
            },
            "зарезервировано",
        );
        check(
            RelayComboConfig {
                name: "chain".into(),
                members: vec![],
            },
            "хотя бы один слот",
        );
        check(
            RelayComboConfig {
                name: "chain".into(),
                members: vec!["s1".into(), "s1".into()],
            },
            "несколько раз",
        );
        check(
            RelayComboConfig {
                name: "chain".into(),
                members: vec!["missing".into()],
            },
            "которого нет среди релеев",
        );
        // Вложенность: участник — имя другого комбо, не слот.
        check(
            RelayComboConfig {
                name: "outer".into(),
                members: vec!["inner".into()],
            },
            "которого нет среди релеев",
        );
        assert!(RelayComboConfig {
            name: "chain".into(),
            members: vec!["s1".into(), "s2".into()],
        }
        .validate(&slots)
        .is_empty());
    }

    #[test]
    fn gateway_validate_relay_combo_rules_and_refs() {
        let mut c = GatewayConfig::default();
        c.relays.push(relay_slot("s1"));
        c.relay_combos.push(RelayComboConfig {
            name: "chain".into(),
            members: vec!["s1".into()],
        });
        assert!(c.validate().is_empty(), "{:?}", c.validate());
        assert!(matches!(
            c.resolve_relay_ref("s1"),
            Some(ResolvedRelayRef::Slot(_))
        ));
        assert!(matches!(
            c.resolve_relay_ref("chain"),
            Some(ResolvedRelayRef::Combo(_))
        ));
        assert!(c.resolve_relay_ref("nope").is_none());
        assert!(c.is_relay_name_taken(RELAY_ID_DEFAULT));
        assert!(c.is_relay_name_taken("s1"));
        assert!(c.is_relay_name_taken("chain"));
        assert!(!c.is_relay_name_taken("free"));

        // active_relay и provider.relay_id могут ссылаться на комбо.
        c.active_relay = Some("chain".into());
        let mut p = provider("p", "https://a.dev");
        p.relay_id = Some("chain".into());
        c.providers.push(p);
        assert!(c.validate().is_empty(), "{:?}", c.validate());

        // Коллизия имени комбо с id слота.
        c.relay_combos.push(RelayComboConfig {
            name: "s1".into(),
            members: vec!["s1".into()],
        });
        assert!(c.validate().iter().any(|m| m.contains("совпадает с id слота")));

        // Дубликат имени комбо.
        let mut dup = c.clone();
        dup.relay_combos = vec![
            RelayComboConfig {
                name: "chain".into(),
                members: vec!["s1".into()],
            },
            RelayComboConfig {
                name: "chain".into(),
                members: vec!["s1".into()],
            },
        ];
        assert!(dup
            .validate()
            .iter()
            .any(|m| m.contains("дубликат имени комбо релеев")));

        // Дубликат slot.id, / и __default__ в slot.id.
        let mut dup_slot = c.clone();
        dup_slot.relays.push(relay_slot("s1"));
        assert!(dup_slot
            .validate()
            .iter()
            .any(|m| m.contains("дубликат id слота")));
        let mut slash = c.clone();
        slash.relays.push(relay_slot("bad/id"));
        assert!(slash.validate().iter().any(|m| m.contains("символ «/»")));
        let mut reserved = c.clone();
        reserved.relays.push(relay_slot(RELAY_ID_DEFAULT));
        assert!(reserved.validate().iter().any(|m| m.contains("зарезервировано")));

        // Dangling ссылки active_relay и провайдера.
        let mut dangling = c.clone();
        dangling.active_relay = Some("ghost".into());
        dangling.providers[0].relay_id = Some("ghost".into());
        let problems = dangling.validate();
        assert!(problems
            .iter()
            .any(|m| m.contains("активный релей «ghost» не найден")));
        assert!(problems
            .iter()
            .any(|m| m.contains("привязан к релею «ghost»")));
    }

    #[test]
    fn providers_affected_by_relay_tracks_direct_and_default_refs() {
        let mut c = GatewayConfig::default();
        c.relays.push(relay_slot("s1"));
        c.relays.push(relay_slot("s2"));
        c.active_relay = Some("chain".into());
        c.relay_combos.push(RelayComboConfig {
            name: "chain".into(),
            members: vec!["s1".into(), "s2".into()],
        });
        let mut direct = provider("direct", "https://a.dev");
        direct.relay_id = Some("chain".into());
        let mut default = provider("default", "https://b.dev");
        default.relay_id = Some(RELAY_ID_DEFAULT.into());
        let mut slot = provider("slot", "https://c.dev");
        slot.relay_id = Some("s1".into());
        let mut none = provider("none", "https://d.dev");
        none.relay_id = None;
        c.providers = vec![direct, default, slot, none];
        assert_eq!(
            c.providers_affected_by_relay("chain"),
            vec!["direct", "default"]
        );
        assert_eq!(c.providers_affected_by_relay("s1"), vec!["slot"]);
        assert!(c.providers_affected_by_relay("s2").is_empty());

        // Активен слот: дефолтная привязка следует за ним.
        c.active_relay = Some("s1".into());
        assert_eq!(
            c.providers_affected_by_relay("s1"),
            vec!["default", "slot"]
        );
        assert_eq!(c.providers_affected_by_relay("chain"), vec!["direct"]);
    }

    #[test]
    fn key_mode_nearest_reset_round_trips_and_keeps_default() {
        assert_eq!(
            serde_json::to_string(&KeyMode::NearestReset).expect("serialize"),
            "\"nearest_reset\""
        );
        let parsed: KeyMode =
            serde_json::from_str("\"nearest_reset\"").expect("nearest_reset читается");
        assert_eq!(parsed, KeyMode::NearestReset);
        assert_eq!(
            KeyMode::default(),
            KeyMode::EqualDistribution,
            "дефолт не меняется при добавлении режима"
        );
    }

    #[test]
    fn apply_local_proxy_slot_upserts_slot_and_binds_direct_providers() {
        let mut c = GatewayConfig::default();
        let mut p_default = provider("def", "https://a.dev");
        p_default.relay_id = Some(RELAY_ID_DEFAULT.into());
        let p_direct = provider("direct", "https://b.dev");
        let mut p_explicit = provider("explicit", "https://c.dev");
        p_explicit.relay_id = Some("vercel".into());
        c.providers = vec![p_default, p_direct, p_explicit];
        c.relays.push(relay_slot("vercel"));

        apply_local_proxy_slot(&mut c, "hydra-combo", 41234, "u1", "p1");

        let px = c
            .relays
            .iter()
            .find(|s| s.id == "hydra-combo")
            .expect("слот создан");
        assert_eq!(px.kind, RELAY_KIND_PROXY);
        assert_eq!(px.proxy_type.as_deref(), Some(PROXY_TYPE_SOCKS5));
        assert_eq!(px.host.as_deref(), Some("127.0.0.1"));
        assert_eq!(px.port, Some(41234));
        assert_eq!(px.proxy_user.as_deref(), Some("u1"));
        assert_eq!(px.proxy_password.as_deref(), Some("p1"));
        assert_eq!(c.active_relay.as_deref(), Some("hydra-combo"));
        assert_eq!(c.providers[0].relay_id.as_deref(), Some("hydra-combo"));
        assert_eq!(c.providers[1].relay_id.as_deref(), Some("hydra-combo"));
        assert_eq!(
            c.providers[2].relay_id.as_deref(),
            Some("vercel"),
            "явная привязка провайдера не перетирается"
        );
        assert!(c.validate().is_empty(), "{:?}", c.validate());
    }

    #[test]
    fn apply_local_proxy_slot_keeps_combo_that_already_contains_local_slot() {
        let mut c = GatewayConfig::default();
        c.relays.push(RelaySlot {
            id: "hydra-combo".into(),
            kind: RELAY_KIND_PROXY.into(),
            proxy_type: Some(PROXY_TYPE_SOCKS5.into()),
            host: Some("127.0.0.1".into()),
            port: Some(40000),
            ..Default::default()
        });
        c.relays.push(relay_slot("vercel"));
        c.relay_combos.push(RelayComboConfig {
            name: "combo-relays".into(),
            members: vec!["hydra-combo".into(), "vercel".into()],
        });
        c.active_relay = Some("combo-relays".into());
        let mut p = provider("def", "https://a.dev");
        p.relay_id = Some(RELAY_ID_DEFAULT.into());
        c.providers = vec![p];

        apply_local_proxy_slot(&mut c, "hydra-combo", 50000, "u2", "p2");

        assert_eq!(c.active_relay.as_deref(), Some("combo-relays"));
        assert_eq!(c.providers[0].relay_id.as_deref(), Some(RELAY_ID_DEFAULT));
        let px = c.relays.iter().find(|s| s.id == "hydra-combo").unwrap();
        assert_eq!(px.kind, RELAY_KIND_PROXY);
        assert_eq!(px.port, Some(50000));
        assert!(c.validate().is_empty(), "{:?}", c.validate());
    }

    #[test]
    fn apply_local_proxy_slot_overrides_active_relay_that_bypasses_proxy() {
        let mut c = GatewayConfig::default();
        c.relays.push(relay_slot("vercel"));
        c.active_relay = Some("vercel".into());
        let mut p = provider("def", "https://a.dev");
        p.relay_id = Some(RELAY_ID_DEFAULT.into());
        c.providers = vec![p];

        apply_local_proxy_slot(&mut c, "hydra-combo", 41235, "u3", "p3");

        assert_eq!(c.active_relay.as_deref(), Some("hydra-combo"));
        assert_eq!(c.providers[0].relay_id.as_deref(), Some("hydra-combo"));
        assert!(c.validate().is_empty(), "{:?}", c.validate());
    }
}
