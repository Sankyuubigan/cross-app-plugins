//! Состояние шлюза: конфигурация, ротация ключей, HTTP-клиент, журнал событий.
//!
//! ## Почему `AppState` оборачивает всё в `Arc`
//!
//! axum требует `S: Clone + Send + Sync` для типа состояния — он клонирует его
//! в каждый воркер. Клонировать сами поля (`RwLock`, `Mutex`, `reqwest::Client`)
//! нельзя, поэтому `AppState` тонкая обёртка над `Arc<Inner>`. Альтернатива —
//! передавать `Arc<AppState>` в роутер, но тогда во всех 20+ обработчиках
//! пришлось бы писать `State<Arc<AppState>>` и размазывать по коду знание о
//! разделяемости. Обёртка дешевле и оставляет подпись обработчиков
//! независимой от того, как состояние хранится.
//!
//! ## Конфигурация: память + write-through на диск
//!
//! В памяти лежит **копия**, которая обслуживает прокси (чтобы не читать файл на
//! каждый запрос), на диске — источник правды. Запись всегда идёт в двух шагах:
//! сначала валидация и атомарная запись файла, и только потом обновление памяти.
//! Обратный порядок приводил бы к расхождению: неудачный `rename` оставил бы
//! прокси работать с конфигом, которого на диске нет, и пользователь увидел бы
//! «изменения не сохранились», а следующий перезапуск всё стёр бы.
//!
//! Все изменения проходят через один [`AppState::update_config`], который же
//! держит блокировку записи. Отдельная ручная блокировка не нужна и была бы
//! второй точкой правды.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use cloud_routers_core::config::GatewayConfig;
use cloud_routers_core::dangling::{self, appeared};
use cloud_routers_core::keys::KeyRotation;
use cloud_routers_core::member_health::MemberHealth;
use cloud_routers_core::store as core_store;

use crate::logbuf::EventLog;

/// Таймаут установки TCP-соединения с апстримом.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Таймаут установки соединения через сетевой прокси (P0, спец B37/R73).
///
/// Мёртвый SOCKS обязан отказывать быстро (2–4 с по ТЗ спеца), не съедая
/// бюджет попытки, и классифицироваться как безопасный отказ того же ключа
/// (`SafeSameKey`): таймаут фазы соединения — `is_timeout() && is_connect()`,
/// тело запроса наружу не уходило, повтор дубля не создаёт.
pub const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Таймаут **между** чтениями ответа апстрима.
///
/// Именно «между», а не на весь запрос: ответ стримится минутами, и общий
/// таймаут убил бы поток на первой же длинной генерации. Значение означает
/// «если апстрим замолчал дольше 180 секунд — считаем его мёртвым».
pub const READ_TIMEOUT: Duration = Duration::from_secs(180);

/// Режим работы шлюза (G2, PRP Android-gateway).
///
/// Режим — часть состояния, а не флаг в аргументах: от него зависит право
/// обработчиков завершать процесс. `Standalone` — отдельный бинарь (desktop),
/// `Embedded` — сервер внутри процесса хоста (Android), где `process::exit`
/// убил бы всё приложение.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessMode {
    /// Отдельный процесс: `/api/restart` и `/api/shutdown` вправе его завершить.
    Standalone,
    /// Внутри процесса хоста: завершение процесса запрещено конструктивно.
    Embedded,
}

impl ProcessMode {
    /// Вправе ли обработчик завершить процесс.
    pub fn may_exit_process(self) -> bool {
        matches!(self, ProcessMode::Standalone)
    }
}

/// Внутреннее состояние. `AppState` — клоновая обёртка над `Arc` на него.
struct Inner {
    data_dir: PathBuf,
    mode: ProcessMode,
    config: RwLock<GatewayConfig>,
    /// Сериализует read-modify-write конфигурации.
    write_lock: Mutex<()>,
    rotation: KeyRotation,
    /// Кулдаун **участника** связки — пары «провайдер + модель».
    ///
    /// Кулдауны ключей покрывают `429`/`402`/`5xx`, но отказы «не про ключ»
    /// (`404` модели, `400` формы запроса, «все ключи спят») в `KeyRotation`
    /// памяти не оставляют вовсе — без этого поля нездоровый участник сверху
    /// списка получал бы ровно один запрос к апстриму на **каждый** запрос
    /// клиента, вечно.
    ///
    /// RAM-only, как кулдауны ключей: TTL по классу отказа (60 с … 30 мин),
    /// перезапуск шлюза карантин переживать не должен.
    member_health: MemberHealth,
    /// Семафоры «не больше N одновременных запросов на один ключ».
    ///
    /// Анти-бан мера: бесплатные ключи провайдеров банятся за очередь
    /// параллельных запросов. Ключ карты — `provider\u{1f}key`; пропуск
    /// выдаётся на одну попытку и держится до конца ответа (включая поток),
    /// см. `proxy::attach_permits`.
    inflight: Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>,
    /// Семафоры «не больше N одновременных запросов к паре провайдер + модель»
    /// (`ProviderConfig::max_concurrency`).
    ///
    /// Ключ карты — `provider\u{1f}model\u{1f}limit`: смена настройки даёт новый
    /// семафор, а живые запросы доживают на старом. Отличие от
    /// [`Self::inflight`] — единица ограничения: там ключ, здесь канал модели,
    /// который провайдер сам считает занятым при `model_concurrency`.
    model_inflight: Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>,
    http: reqwest::Client,
    /// Кеш выделенных прокси-клиентов (слоты вида proxy). Ключ — полная спека
    /// «тип|хост|порт|логин|пароль»: пул соединений живёт между запросами.
    proxy_clients: Mutex<std::collections::BTreeMap<String, reqwest::Client>>,
    /// Пейсинг allowance-проверок TokenHarbor (только срок 429). RAM-only:
    /// этот диагностический таймер не расширяет схему файла конфигурации.
    tokenharbor_pacer: std::sync::Arc<crate::tokenharbor_check::TokenHarborPacer>,
    /// Владение сериями проверки квот TokenHarbor (одна серия на провайдера,
    /// attach подписчиков). RAM-only.
    quota_checks: std::sync::Arc<crate::tokenharbor_check::QuotaCheckCoordinator>,
    /// Здоровье маршрутов (транспорт до апстрима): Degraded-паузы и half-open
    /// пробы. RAM-only, как карантины участников.
    route_health: std::sync::Arc<crate::route_health::RouteHealth>,
    events: EventLog,
    oauth: crate::kiro_oauth::OAuthState,
    /// Файловый дамп сырых тел запрос/ответ (`logs/dump_YYYY-MM-DD.jsonl`).
    dump: std::sync::Arc<crate::bodydump::Dumper>,
    /// Скорость/стабильность провайдеров для дашборда.
    ///
    /// RAM-only, как [`EventLog`]: окно честно подписано «с запуска шлюза».
    /// Метрики read-only — на выбор ключа и ретраи они не влияют.
    ///
    /// `Arc`, потому что наблюдатель уезжает в тело ответа и переживает
    /// хендлер (та же причина, что у [`Self::dump`]).
    metrics: std::sync::Arc<crate::metrics::Metrics>,
    /// Учёт токенов по ключам за UTC-сутки (`token_usage.json`).
    ///
    /// В отличие от [`Self::metrics`] это не окно в памяти, а персистентная
    /// книга: она нужна, чтобы видеть, сколько ключ съел за день и когда
    /// упёрся в лимит. Переживает перезапуск шлюза.
    usage: std::sync::Arc<crate::usage_store::UsageStore>,
    /// Живая память исполнения связок: кто сейчас обрабатывает запрос и
    /// кто последним отдал ответ (дашборд, вкладка «Комбо»). Read-only для
    /// маршрутизации — отсюда ничего не читается при выборе участника.
    /// `Arc`, потому что гард попытки уезжает в тело ответа.
    combo_activity: std::sync::Arc<crate::comboactivity::ComboActivity>,
    /// Живая память исполнения комбо релеев: какой шаг цепочки обслуживает
    /// запрос прямо сейчас и какой последним отдал ответ. Тот же трекер, что
    /// у комбо моделей (SSOT), отдельный экземпляр — своё пространство имён.
    relay_activity: std::sync::Arc<crate::comboactivity::RelayActivity>,
    /// Единая воронка наблюдения попытки: метрики + учёт одним вызовом.
    ///
    /// Один `record`, а не два независимых, чтобы ветка прокси физически не
    /// могла записать исход в статистику, но забыть бухгалтерию.
    observe_sink: std::sync::Arc<crate::observe::ObserveSink>,
    /// Кэш неподдерживаемых параметров пары (провайдер, модель) — P11
    /// (спец B37, D2). RAM-only с TTL: выученное из живых
    /// `400 Unsupported parameter(s)` срезается ДО отправки следующего
    /// запроса. Перезапуск не переживает — первый запрос снова спросит
    /// у апстрима, это цена RAM-only без миграций схемы конфига.
    param_cache: std::sync::Arc<crate::param_cache::ParamCapabilityCache>,
    /// Сколько прокси-запросов сейчас активно (включая чтение тела ответа).
    ///
    /// Нужен graceful-обновлению: шлюз обязан дождаться текущих вызовов, а не
    /// обрывать их при остановке процесса. Счётчик держится за тело ответа
    /// (`proxy::attach_inflight`), поэтому стрим считается активным до
    /// последнего байта, а не до отдачи заголовков.
    ///
    /// **Draining и счётчик живут в одном атомике**: старшие биты — drain-флаг,
    /// младшие — число активных. Раздельные `AtomicBool` + `AtomicUsize` давали
    /// гонку «проверил draining → начал запрос уже после drain»; `fetch_update`
    /// ниже разрешает это одной атомарной операцией (вердикт эксперта Q7).
    proxy_inflight: AtomicUsize,
    started_at: Instant,
}

/// Бит «идёт обновление» в [`Inner::proxy_inflight`]. Младшие биты — счётчик.
const DRAIN_BIT: usize = 1 << (usize::BITS - 1);
/// Маска счётчика активных запросов.
const INFLIGHT_MASK: usize = DRAIN_BIT - 1;

/// RAII-счётчик активного прокси-запроса.
///
/// Уезжает в тело ответа: пока клиент не дочитал поток, запрос считается
/// активным, и graceful-остановка его ждёт. Обрыв клиента тоже снимает
/// счётчик — тело дропается.
pub struct ProxyInflightGuard {
    inner: Arc<Inner>,
}

impl Drop for ProxyInflightGuard {
    fn drop(&mut self) {
        self.inner.proxy_inflight.fetch_sub(1, Ordering::SeqCst);
    }
}
/// Состояние приложения, разделяемое всеми обработчиками.
#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

impl AppState {
    /// Создать состояние для отдельного процесса (desktop-бинарь).
    pub fn new(data_dir: &Path) -> Result<Self, String> {
        Self::with_mode(data_dir, ProcessMode::Standalone)
    }

    /// Создать состояние с явным режимом (G2, PRP Android-gateway).
    pub fn with_mode(data_dir: &Path, mode: ProcessMode) -> Result<Self, String> {
        std::fs::create_dir_all(data_dir).map_err(|e| {
            format!(
                "Не удалось создать каталог данных {}: {}",
                data_dir.display(),
                e
            )
        })?;
        let (config, migrated) = core_store::load_migrated(data_dir);
        if migrated {
            // Шлюз — владелец файла: миграции формата обязаны попасть на диск.
            // Иначе следующая загрузка выполнит их заново, и выданные uid
            // ключей будут другими (живой случай 20.12.2026: новый uid на
            // каждой загрузке, десятки раз за сессию). Ошибка записи не валит
            // старт: работаем на памяти, как и раньше, но говорим прямо.
            match core_store::save(data_dir, &config) {
                Ok(()) => log::info!(
                    "cloud-routers-gateway: миграции конфига записаны на диск ({})",
                    core_store::config_path(data_dir).display()
                ),
                Err(e) => log::warn!(
                    "cloud-routers-gateway: миграции конфига не записаны ({}), работаем на памяти",
                    e
                ),
            }
        }
        let problems = config.validate();
        if !problems.is_empty() {
            // Не падаем: пользователь должен иметь chance починить конфиг в UI.
            // Но говорим прямо, что часть маршрутизации может не работать.
            log::warn!(
                "cloud-routers-gateway: {} содержит проблемы: {}",
                core_store::config_path(data_dir).display(),
                problems.join("; ")
            );
        }
        let http = build_http_client()?;
        // Метрики и учёт строятся вместе: воронка [`ObserveSink`] держит оба,
        // и состояние обязано отдавать ровно те же `Arc`. История метрик
        // поднимается с диска: окно «7 суток» обязано переживать перезапуск.
        let metrics = crate::metrics::Metrics::load(data_dir);
        let usage = crate::usage_store::UsageStore::load(data_dir);
        let observe_sink = std::sync::Arc::new(crate::observe::ObserveSink::new(
            std::sync::Arc::clone(&metrics),
            std::sync::Arc::clone(&usage),
        ));
        let state = Self {
            inner: Arc::new(Inner {
                data_dir: data_dir.to_path_buf(),
                mode,
                config: RwLock::new(config),
                write_lock: Mutex::new(()),
                rotation: KeyRotation::new(),
                member_health: MemberHealth::new(),
                inflight: Mutex::new(std::collections::HashMap::new()),
                model_inflight: Mutex::new(std::collections::HashMap::new()),
                http,
                proxy_clients: Mutex::new(std::collections::BTreeMap::new()),
                tokenharbor_pacer: std::sync::Arc::new(
                    crate::tokenharbor_check::TokenHarborPacer::default(),
                ),
                quota_checks: std::sync::Arc::new(
                    crate::tokenharbor_check::QuotaCheckCoordinator::default(),
                ),
                route_health: crate::route_health::RouteHealth::new(),
                events: EventLog::new(),
                oauth: crate::kiro_oauth::OAuthState::new(),
                dump: std::sync::Arc::new(crate::bodydump::Dumper::new(data_dir)),
                metrics,
                usage,
                observe_sink,
                param_cache: std::sync::Arc::new(crate::param_cache::ParamCapabilityCache::new()),
                combo_activity: std::sync::Arc::new(crate::comboactivity::ComboActivity::new()),
                relay_activity: std::sync::Arc::new(crate::comboactivity::RelayActivity::new()),
                proxy_inflight: AtomicUsize::new(0),
                started_at: Instant::now(),
            }),
        };
        // Warm-start снимков квот TokenHarbor (фаза B): отдельный runtime-файл,
        // не `gateway.json`. Битый/отсутствующий файл не валит старт — только warn.
        crate::tokenharbor_check::load_quota_snapshots(&state);
        // Участники связок, потерявшие цель (модель исчезла, провайдер или ключ
        // удалён), — состояние, а не проблема конфига, поэтому в предупреждение
        // о проблемах выше не попадают. Молчать о них при старте нельзя:
        // пользователь узнал бы о пропускаемых участниках только из ошибки в чате.
        let gone = state.config().dangling_members();
        if !gone.is_empty() {
            state.events().host_warn(dangling::summary(&gone));
        }
        Ok(state)
    }

    /// Режим работы шлюза.
    pub fn mode(&self) -> ProcessMode {
        self.inner.mode
    }

    pub fn data_dir(&self) -> &Path {
        &self.inner.data_dir
    }

    pub fn uptime(&self) -> Duration {
        self.inner.started_at.elapsed()
    }

    /// Попробовать начать прокси-запрос: `None` — идёт drain, запрос отклонён.
    ///
    /// Проверка флага и инкремент счётчика — одна атомарная операция. Раньше
    /// `is_draining()` и `fetch_add` были раздельными: между ними drain успевал
    /// стартовать, и запрос, которому уже отдали 503, продолжал считаться
    /// активным, а новый — проскакивал в обход гейта.
    pub fn try_begin_proxy_request(&self) -> Option<ProxyInflightGuard> {
        self.inner
            .proxy_inflight
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |state| {
                if state & DRAIN_BIT != 0 {
                    None
                } else {
                    Some(state + 1)
                }
            })
            .ok()?;
        Some(ProxyInflightGuard {
            inner: self.inner.clone(),
        })
    }

    /// Начать прокси-запрос без проверки drain-флага.
    ///
    /// Только для тестов и мест, где запрос уже прошёл гейт; боевой путь обязан
    /// использовать [`Self::try_begin_proxy_request`].
    pub fn begin_proxy_request(&self) -> ProxyInflightGuard {
        self.inner.proxy_inflight.fetch_add(1, Ordering::SeqCst);
        ProxyInflightGuard {
            inner: self.inner.clone(),
        }
    }

    /// Сколько прокси-запросов сейчас активно.
    pub fn proxy_inflight(&self) -> usize {
        self.inner.proxy_inflight.load(Ordering::SeqCst) & INFLIGHT_MASK
    }

    /// Идёт ли graceful-обновление (новые прокси-запросы получают 503).
    pub fn is_draining(&self) -> bool {
        self.inner.proxy_inflight.load(Ordering::SeqCst) & DRAIN_BIT != 0
    }

    /// Начать drain одной атомарной операцией с учётом уже начатых запросов:
    /// новые получают `503 gateway_updating`, начатые дорабатывают.
    /// Возвращает число активных на момент включения.
    pub fn start_drain(&self) -> usize {
        let previous = self
            .inner
            .proxy_inflight
            .fetch_or(DRAIN_BIT, Ordering::SeqCst);
        previous & INFLIGHT_MASK
    }

    /// Отменить drain (обновление не удалось/отложено): шлюз снова принимает
    /// все запросы. Идемпотентно.
    pub fn cancel_drain(&self) {
        self.inner
            .proxy_inflight
            .fetch_and(!DRAIN_BIT, Ordering::SeqCst);
    }

    /// Пропуск на одновременный запрос к ключу (`RetryConfig::max_inflight_per_key`).
    ///
    /// `0` — без ограничения: пропуска нет, запрос не ждёт. Пропуск держится до
    /// конца тела ответа (см. `proxy::attach_permits`), поэтому значение `1`
    /// сериализует параллельные чаты на всё время генерации — это скрытая
    /// задержка, а не антибан. Ёмкость фиксируется при первом обращении к ключу;
    /// смена настройки на лету применяется к новым ключам (перезапуск шлюза
    /// применяет всем — менять ёмкость живого семафора без потери прогретых
    /// запросов нельзя).
    pub async fn key_permit(
        &self,
        provider_id: &str,
        key_id: &str,
        max: u32,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        if max == 0 {
            return None;
        }
        let capacity = max as usize;
        let sem = {
            let mut map = self
                .inner
                .inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.entry(format!("{provider_id}\u{1f}{key_id}"))
                .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(capacity)))
                .clone()
        };
        sem.acquire_owned().await.ok()
    }

    pub fn rotation(&self) -> &KeyRotation {
        &self.inner.rotation
    }

    /// Пропуск на одновременный запрос к каналу модели, если слот свободен.
    ///
    /// Занято — `None`: связка уходит к следующему участнику без ожидания
    /// (ровно то поведение, которого ждёт решение владельца §3.4). Пропуск
    /// держится до конца тела ответа (`proxy::attach_permits`).
    pub fn try_model_permit(
        &self,
        provider_id: &str,
        model_id: &str,
        max: u32,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.model_semaphore(provider_id, model_id, max)?
            .try_acquire_owned()
            .ok()
    }

    /// Пропуск на канал модели с ожиданием слота (одиночный путь: ждать
    /// дешевле, чем получить отказ из-за собственного же параллельного чата).
    pub async fn model_permit(
        &self,
        provider_id: &str,
        model_id: &str,
        max: u32,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.model_semaphore(provider_id, model_id, max)?
            .acquire_owned()
            .await
            .ok()
    }

    fn model_semaphore(
        &self,
        provider_id: &str,
        model_id: &str,
        max: u32,
    ) -> Option<Arc<tokio::sync::Semaphore>> {
        if max == 0 {
            return None;
        }
        let mut map = self
            .inner
            .model_inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Some(
            map.entry(format!("{provider_id}\u{1f}{model_id}\u{1f}{max}"))
                .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(max as usize)))
                .clone(),
        )
    }

    /// Карантин участников связок: «этот провайдер + эта модель сейчас не работают».
    pub fn member_health(&self) -> &MemberHealth {
        &self.inner.member_health
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.inner.http
    }

    /// Клиент для маршрута: общий (без прокси) или выделенный прокси-клиент.
    ///
    /// Прокси-клиенты кешируются по полной спеке (включая логин/пароль —
    /// смена креденшелов обязана менять клиент): `reqwest::Client` — дешёвый
    /// клон поверх Arc, пул соединений живёт между запросами.
    pub fn http_for(
        &self,
        proxy: Option<&crate::upstream::ProxySpec>,
    ) -> Result<reqwest::Client, String> {
        let Some(spec) = proxy else {
            return Ok(self.inner.http.clone());
        };
        let key = format!(
            "{}|{}|{}|{}|{}",
            spec.kind,
            spec.host,
            spec.port,
            spec.user.as_deref().unwrap_or(""),
            spec.password.as_deref().unwrap_or("")
        );
        let mut cache = self
            .inner
            .proxy_clients
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(client) = cache.get(&key) {
            return Ok(client.clone());
        }
        let client = build_proxy_client(spec)?;
        cache.insert(key, client.clone());
        Ok(client)
    }

    /// Общий RAM-only пейсер TokenHarbor для всех обработчиков этого процесса.
    pub fn tokenharbor_pacer(&self) -> std::sync::Arc<crate::tokenharbor_check::TokenHarborPacer> {
        std::sync::Arc::clone(&self.inner.tokenharbor_pacer)
    }

    /// Координатор серий проверки квот TokenHarbor (SSOT владения сериями).
    pub fn quota_checks(&self) -> std::sync::Arc<crate::tokenharbor_check::QuotaCheckCoordinator> {
        std::sync::Arc::clone(&self.inner.quota_checks)
    }

    /// Здоровье маршрутов (транспорт): Degraded-паузы и half-open пробы.
    pub fn route_health(&self) -> std::sync::Arc<crate::route_health::RouteHealth> {
        std::sync::Arc::clone(&self.inner.route_health)
    }

    /// HTTP-ответ получен на маршруте: маршрут жив. Если маршрут только что
    /// ожил из Degraded — host_info и снять ТОЛЬКО Transport-карантины
    /// затронутых провайдеров (карантины других классов не трогаем). Единая
    /// точка для proxy, key_check и проб: логика «ожил → полечиться» не
    /// разъезжается по вызывающим.
    pub fn note_route_success(
        &self,
        route: &str,
        recovered: Option<crate::route_health::RouteRecovered>,
    ) {
        if let Some(rec) = recovered {
            if rec.was_degraded {
                let cleared = self.member_health().clear_transport_for(
                    &rec.affected_providers
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>(),
                );
                self.events().host_info(format!(
                    "маршрут «{route}» ожил: HTTP-ответ получен, снято транспортных карантинов: {cleared}"
                ));
            }
        }
    }

    /// Транспортный отказ до HTTP на маршруте: в RouteHealth (≥2 разных
    /// провайдера за окно → Degraded). Возвращает `true`, если маршрут этим
    /// отказом деградировал/уже деградирован — участнику тогда не ставят
    /// эскалацию MemberHealth (пауза маршрута и так есть).
    pub fn note_route_transport_error(&self, route: &str, provider_id: &str, reason: &str) -> bool {
        self.route_health()
            .note_transport_error(route, provider_id, reason)
    }

    pub fn events(&self) -> &EventLog {
        &self.inner.events
    }

    /// Метрики скорости/стабильности (RAM-only, читаются дашбордом).
    ///
    /// `Arc`, потому что наблюдатель живёт в теле ответа дольше хендлера.
    pub fn metrics(&self) -> std::sync::Arc<crate::metrics::Metrics> {
        std::sync::Arc::clone(&self.inner.metrics)
    }

    /// Книга учёта токенов по ключам (нужна admin-API `/api/usage`).
    pub fn usage(&self) -> std::sync::Arc<crate::usage_store::UsageStore> {
        std::sync::Arc::clone(&self.inner.usage)
    }

    /// Воронка наблюдения попытки: ровно те же метрики и учёт, что в [`Inner`].
    pub fn observe_sink(&self) -> std::sync::Arc<crate::observe::ObserveSink> {
        std::sync::Arc::clone(&self.inner.observe_sink)
    }

    /// Кэш неподдерживаемых параметров (P11, спец B37): прокси срезает
    /// известные поля до отправки и учит новые из `400 Unsupported parameter(s)`.
    pub fn param_cache(&self) -> std::sync::Arc<crate::param_cache::ParamCapabilityCache> {
        std::sync::Arc::clone(&self.inner.param_cache)
    }

    /// Живая память исполнения связок (дашборд: «кто сейчас работает»).
    pub fn combo_activity(&self) -> std::sync::Arc<crate::comboactivity::ComboActivity> {
        std::sync::Arc::clone(&self.inner.combo_activity)
    }

    /// Живая память исполнения комбо релеев (дашборд: «какой шаг работает»).
    pub fn relay_activity(&self) -> std::sync::Arc<crate::comboactivity::RelayActivity> {
        std::sync::Arc::clone(&self.inner.relay_activity)
    }

    /// Unix-время старта шлюза: подпись «с запуска ЧЧ:ММ» в дашборде.
    ///
    /// Считается от `uptime`, а не хранится отдельным полем: два источника
    /// времени разошлись бы при любом изменении момента `started_at`.
    pub fn started_unix(&self) -> u64 {
        crate::metrics::unix_now_minus(self.uptime())
    }

    pub fn oauth_state(&self) -> &crate::kiro_oauth::OAuthState {
        &self.inner.oauth
    }

    /// Дампер сырых тел запрос/ответ: `Arc`, потому что уезжает в tee-стрим
    /// ответа и переживает ответ хендлера.
    pub fn dump(&self) -> std::sync::Arc<crate::bodydump::Dumper> {
        std::sync::Arc::clone(&self.inner.dump)
    }

    /// Снимок конфигурации.
    pub fn config(&self) -> GatewayConfig {
        self.inner
            .config
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Изменить конфигурацию: записать на диск, затем обновить память.
    ///
    /// `mutate` получает копию. Ошибка валидации или записи оставляет и файл, и
    /// память в прежнем состоянии.
    ///
    /// Если изменение оборвало ссылку участника связки (модель исчезла,
    /// провайдер или ключ удалён), сохранение проходит, а в журнал хоста уходит
    /// одно предупреждение — только о новых повисших ссылках. Неудачная запись
    /// не предупреждает: конфиг не изменился.
    ///
    /// Блокировки здесь стандартные (не асинхронные), хотя вызывается из
    /// async-кода: критическая секция — это чтение/запись файла в несколько
    /// килобайт. Держать `std::sync::Mutex` через `.await` нельзя, но мы и не
    /// держим — внутри `mutate` и `save` точек ожидания нет.
    pub fn update_config<T>(
        &self,
        mutate: impl FnOnce(&mut GatewayConfig) -> Result<T, String>,
    ) -> Result<T, String> {
        let _guard = self
            .inner
            .write_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut draft = self.config();
        let gone_before = draft.dangling_members();
        let result = mutate(&mut draft)?;
        core_store::save(&self.inner.data_dir, &draft)?;
        let gone_now = draft.dangling_members();
        *self.inner.config.write().unwrap_or_else(|p| p.into_inner()) = draft;
        // Участники, потерявшие цель этим изменением, остаются в конфиге и
        // пропускаются маршрутизацией. Молчать нельзя — повторять об уже
        // известных не нужно: одно событие, только о новых.
        let newly_gone = appeared(&gone_before, &gone_now);
        if !newly_gone.is_empty() {
            self.inner.events.host_warn(dangling::summary(&newly_gone));
        }
        Ok(result)
    }

    /// Перечитать конфигурацию с диска (после ручной правки файла).
    ///
    /// Кулдауны ключей при этом **не** сбрасываются: перечитывание файла — это
    /// не перезапуск, и молча «оживлять» ключи значило бы стереть состояние,
    /// которого пользователь не просил.
    pub fn reload(&self) -> Result<(), String> {
        let _guard = self
            .inner
            .write_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (fresh, migrated) = core_store::load_migrated(&self.inner.data_dir);
        if migrated {
            // Ручная правка могла вернуть старый формат: миграции снова
            // обязаны попасть на диск, иначе uid ключей нестабилен.
            if let Err(e) = core_store::save(&self.inner.data_dir, &fresh) {
                log::warn!(
                    "cloud-routers-gateway: миграции конфига не записаны ({}), работаем на памяти",
                    e
                );
            }
        }
        *self.inner.config.write().unwrap_or_else(|p| p.into_inner()) = fresh;
        Ok(())
    }
}

/// HTTP-клиент к апстримам.
///
/// **Здесь нет общего таймаута запроса.** Это не упущение: `Client::timeout`
/// ограничивает суммарную длительность запроса, включая чтение тела, и
/// гарантированно обрывает SSE-поток на первой длинной генерации. Вместо него —
/// таймаут соединения и таймаут между чтениями. Инвариант проверяется
/// поведением в интеграционных тестах (`long_stream_survives_without_total_timeout`).
fn build_http_client() -> Result<reqwest::Client, String> {
    // `.no_proxy()` — не косметика, а защита от класса отказа «builder error».
    //
    // Без него reqwest при `.build()` читает системный/env-прокси, и при
    // невалидном значении клиент вообще не собирается: КАЖДЫЙ запрос —
    // включая sync каталога — падает одновременно («builder error» на всех
    // четырёх источниках, живой кейс 22.10.2026, ошибка reqwest(kind=Builder) —
    // до сети дело не доходит). Прокси окружения в этом клиенте не контракт:
    // каталог/модели — глобальный доступ, и неподходящее системное прокси-
    // поле не должно переламывать sync. Явная прокси-настройка (если
    // понадобится) — отдельное поле конфига, а не молчаливый env.
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30))
        .user_agent(format!(
            "cloud-routers-gateway/{}",
            cloud_routers_core::VERSION
        ))
        .build()
        .map_err(|e| {
            format!(
                "Не удалось создать HTTP-клиент: {}",
                crate::neterr::chain_text(&e)
            )
        })
}

/// Клиент, весь трафик которого идёт через указанный сетевой прокси.
///
/// Явный прокси из конфига: reqwest при наличии явного `.proxy()` не читает
/// env/системный прокси (документированное поведение), значит «прокси в
/// прокси» конструктивно невозможен. SOCKS5 передаёт имена хостов прокси-
/// серверу (`socks5h`): цель фичи — обход локальных блокировок, на которых
/// локальный DNS может резолвить целевой домен в заглушку.
pub(crate) fn build_proxy_client(
    spec: &crate::upstream::ProxySpec,
) -> Result<reqwest::Client, String> {
    use cloud_routers_core::config::{PROXY_TYPE_HTTP, PROXY_TYPE_SOCKS5};
    let scheme = match spec.kind.as_str() {
        PROXY_TYPE_SOCKS5 => "socks5h",
        PROXY_TYPE_HTTP => "http",
        other => {
            return Err(format!(
                "Неизвестный тип прокси «{other}» (ожидали socks5 или http)"
            ));
        }
    };
    let mut proxy = reqwest::Proxy::all(format!("{}://{}:{}", scheme, spec.host, spec.port))
        .map_err(|e| {
            format!(
                "Прокси «{}» не собрался: {}",
                spec.describe(),
                crate::neterr::chain_text(&e)
            )
        })?;
    if let Some(user) = spec.user.as_deref().filter(|u| !u.trim().is_empty()) {
        proxy = proxy.basic_auth(user, spec.password.as_deref().unwrap_or(""));
    }
    reqwest::Client::builder()
        .proxy(proxy)
        .connect_timeout(PROXY_CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30))
        .user_agent(format!(
            "cloud-routers-gateway/{}",
            cloud_routers_core::VERSION
        ))
        .build()
        .map_err(|e| {
            format!(
                "Не удалось создать прокси-клиент {}: {}",
                spec.describe(),
                crate::neterr::chain_text(&e)
            )
        })
}

/// Short-timeout прокси-клиент для квотных проверок: connect 5с и общий 12с —
/// мёртвый SOCKS5-слот (handshake виснет) не должен растягивать серию.
pub(crate) fn build_check_proxy_client(
    spec: &crate::upstream::ProxySpec,
) -> Result<reqwest::Client, String> {
    use cloud_routers_core::config::{PROXY_TYPE_HTTP, PROXY_TYPE_SOCKS5};
    let scheme = match spec.kind.as_str() {
        PROXY_TYPE_SOCKS5 => "socks5h",
        PROXY_TYPE_HTTP => "http",
        other => {
            return Err(format!(
                "Неизвестный тип прокси «{other}» (ожидали socks5 или http)"
            ));
        }
    };
    let mut proxy = reqwest::Proxy::all(format!("{}://{}:{}", scheme, spec.host, spec.port))
        .map_err(|e| {
            format!(
                "Прокси «{}» не собрался: {}",
                spec.describe(),
                crate::neterr::chain_text(&e)
            )
        })?;
    if let Some(user) = spec.user.as_deref().filter(|u| !u.trim().is_empty()) {
        proxy = proxy.basic_auth(user, spec.password.as_deref().unwrap_or(""));
    }
    reqwest::Client::builder()
        .proxy(proxy)
        .connect_timeout(crate::tokenharbor_check::QUOTA_CHECK_CONNECT_TIMEOUT)
        .timeout(crate::tokenharbor_check::QUOTA_CHECK_TOTAL_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(30))
        .user_agent(format!(
            "cloud-routers-gateway/{}",
            cloud_routers_core::VERSION
        ))
        .build()
        .map_err(|e| {
            format!(
                "Не удалось создать прокси-клиент проверки {}: {}",
                spec.describe(),
                crate::neterr::chain_text(&e)
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cloud_routers_core::config::{AccountKey, DiscoveredModel, ProviderConfig};

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cr_gw_app_{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn state_with_provider(tag: &str) -> (AppState, PathBuf) {
        let d = tmp_dir(tag);
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            name: "Groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            keys: vec![AccountKey {
                uid: "uid-k1".into(),
                id: "k1".into(),
                key: "gsk-1".into(),
                is_active: true,
                name: None,
            }],
            models: vec![DiscoveredModel {
                id: "m1".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        std::fs::create_dir_all(&d).expect("mkdir");
        core_store::save(&d, &cfg).expect("save");
        let st = AppState::new(&d).expect("state");
        (st, d)
    }

    #[tokio::test]
    async fn key_permit_zero_means_no_queueing() {
        // Документированный контракт `max_inflight_per_key`: 0 — без ограничения.
        // До фикса выражение `max.max(1)` превращало 0 в 1, и параллельные чаты
        // сериализовались на всё время генерации — скрытая медленность.
        let (st, d) = state_with_provider("permit0");
        assert!(
            st.key_permit("groq", "k1", 0).await.is_none(),
            "0 — пропуска нет, ждать нечего"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn key_permit_one_serializes_until_permit_dropped() {
        // Антибан-режим остаётся доступен явным выбором: 1 держит пропуск до
        // конца тела (генерации), и второй параллельный запрос честно ждёт.
        let (st, d) = state_with_provider("permit1");
        let held = st.key_permit("groq", "k1", 1).await;
        assert!(held.is_some(), "первый запрос получает пропуск");
        let blocked =
            tokio::time::timeout(Duration::from_millis(100), st.key_permit("groq", "k1", 1)).await;
        assert!(
            blocked.is_err(),
            "при лимите 1 второй запрос обязан ждать освобождения"
        );
        drop(held);
        let got =
            tokio::time::timeout(Duration::from_millis(500), st.key_permit("groq", "k1", 1)).await;
        assert!(got.is_ok(), "после освобождения пропуск выдаётся");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn model_permit_skips_only_the_busy_pair() {
        // Контракт `max_concurrency` (решение владельца §3.4): занятый канал
        // пары «провайдер + модель» в связке пропускается без ожидания, а
        // другая модель того же провайдера работает параллельно.
        let (st, d) = state_with_provider("model_permit");
        assert!(
            st.try_model_permit("groq", "m1", 0).is_none(),
            "0 — без ограничения, пропуска нет"
        );
        let held = st
            .try_model_permit("groq", "m1", 1)
            .expect("свободный слот выдаётся");
        assert!(
            st.try_model_permit("groq", "m1", 1).is_none(),
            "тот же канал занят — связка уйдёт к следующему участнику"
        );
        assert!(
            st.try_model_permit("groq", "m2", 1).is_some(),
            "другая модель того же провайдера не блокируется"
        );
        assert!(
            st.try_model_permit("other", "m1", 1).is_some(),
            "другой провайдер не блокируется"
        );
        // Одиночный путь ждёт слот, а не отказывает.
        let blocked =
            tokio::time::timeout(Duration::from_millis(100), st.model_permit("groq", "m1", 1))
                .await;
        assert!(
            blocked.is_err(),
            "пока канал занят, ожидание слота не завершается"
        );
        drop(held);
        let got =
            tokio::time::timeout(Duration::from_millis(500), st.model_permit("groq", "m1", 1))
                .await;
        assert!(got.is_ok(), "освобождённый слот выдаётся ожидающему");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn drain_bit_and_inflight_are_one_atomic() {
        // Вердикт эксперта Q7: флаг drain и счётчик — один атомик. Проверяем
        // контракт: начатый запрос учитывается, после drain новые отклоняются,
        // завершение запроса не снимает drain, отмена снова пускает.
        let (st, d) = state_with_provider("drain_atomic");
        assert!(!st.is_draining());
        let first = st.try_begin_proxy_request().expect("до drain принимаем");
        assert_eq!(st.proxy_inflight(), 1);
        assert_eq!(st.start_drain(), 1, "drain видит уже начатый запрос");
        assert!(st.is_draining());
        assert!(
            st.try_begin_proxy_request().is_none(),
            "во время drain новые запросы получают 503"
        );
        drop(first);
        assert_eq!(st.proxy_inflight(), 0, "счётчик вернулся к нулю");
        assert!(
            st.is_draining(),
            "завершение запросов не снимает drain-флаг"
        );
        st.cancel_drain();
        assert!(!st.is_draining());
        assert!(
            st.try_begin_proxy_request().is_some(),
            "после отмены drain приём возобновляется"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// «builder error» невозможен: клиент собирается **без системного/env-
    /// прокси**. История 22.10.2026: reqwest при `build()` читает системный/
    /// env-прокси, и невалидное значение (реестровая строка Windows или
    /// дурацкая `HTTP_PROXY`) роняет всю сборку клиента — тогда sync каталога
    /// отдаёт «builder error» по всем источникам, до сети дело не доходит.
    /// Зафиксировано двумя тестами:
    /// (1) клиент собирается в текущем окружении;
    /// (2) source-контракт: в builder'е есть `.no_proxy()` — без него reqwest
    ///     опять начнёт примерять системный прокси, тест не даст регрессию.
    #[test]
    fn build_http_client_succeeds_in_any_environment_proxy_env() {
        build_http_client().expect("HTTP-клиент обязан собираться без сетевых условий");
    }

    #[test]
    fn http_client_source_includes_no_proxy_guard() {
        let src = include_str!("app.rs");
        assert!(
            src.contains(".no_proxy()"),
            "build_http_client потерял `no_proxy()` — reqwest снова начнёт читать системный/env-прокси при сборке, и невалидный прокси окружения даст «builder error» на каждом запросе"
        );
    }

    #[test]
    fn proxy_client_is_built_for_valid_specs_and_named_on_bad_type() {
        let ok = crate::upstream::ProxySpec {
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: 1080,
            user: None,
            password: None,
        };
        build_proxy_client(&ok).expect("socks5 клиент собирается без сети");
        let ok_http = crate::upstream::ProxySpec {
            kind: "http".into(),
            ..ok.clone()
        };
        build_proxy_client(&ok_http).expect("http клиент собирается без сети");
        let bad = crate::upstream::ProxySpec {
            kind: "gre".into(),
            ..ok
        };
        let err = build_proxy_client(&bad).expect_err("неизвестный тип обязан падать");
        assert!(err.contains("Неизвестный тип прокси"), "{err}");
    }

    #[test]
    fn proxy_client_cache_reuses_entries_per_spec() {
        // Две разные спеки — две записи кеша; повторный вызов по той же спеке
        // новых записей не добавляет (пул соединений переиспользуется).
        let d = tmp_dir("proxycache");
        let st = AppState::new(&d).expect("state");
        let spec_a = crate::upstream::ProxySpec {
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: 1080,
            user: None,
            password: None,
        };
        st.http_for(Some(&spec_a)).expect("первый вызов");
        st.http_for(Some(&spec_a)).expect("второй вызов");
        let spec_b = crate::upstream::ProxySpec {
            port: 1081,
            ..spec_a.clone()
        };
        st.http_for(Some(&spec_b)).expect("другая спека");
        let cache = st.inner.proxy_clients.lock().unwrap();
        assert_eq!(
            cache.len(),
            2,
            "спеки A и B — две записи; дубликат A не добавляет"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn http_for_without_proxy_returns_shared_client_and_skips_cache() {
        let d = tmp_dir("noproxy");
        let st = AppState::new(&d).expect("state");
        assert!(st.http_for(None).is_ok());
        assert!(st.inner.proxy_clients.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn state_is_clone_because_axum_requires_it() {
        // axum клонирует состояние в каждый воркер: без Clone роутер не
        // собирается. Тест фиксирует это требование явно.
        let d = tmp_dir("clone");
        let st = AppState::new(&d).expect("state");
        let cloned = st.clone();
        assert_eq!(cloned.config().port, st.config().port);
        // Клоны разделяют состояние: запись через один видна через другой.
        cloned
            .update_config(|c| {
                c.port = 20999;
                Ok(())
            })
            .expect("update");
        assert_eq!(
            st.config().port,
            20999,
            "клоны обязаны делить одну конфигурацию"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn new_persists_migrations_so_key_uid_is_stable() {
        // Живой случай 20.12.2026: конфиг без uid мигрировался в памяти на
        // каждой загрузке, uid менялся десятки раз за сессию. Шлюз — владелец
        // файла: старт обязан записать миграцию, иначе идентичность ключей
        // нестабильна.
        let d = tmp_dir("migrate_uid");
        std::fs::create_dir_all(&d).expect("mkdir");
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(ProviderConfig {
            id: "groq".into(),
            base_url: "https://api.groq.com/openai/v1".into(),
            keys: vec![AccountKey {
                uid: String::new(),
                id: "k1".into(),
                key: "gsk-1".into(),
                is_active: true,
                name: None,
            }],
            ..Default::default()
        });
        std::fs::write(
            core_store::config_path(&d),
            serde_json::to_string_pretty(&cfg).expect("json"),
        )
        .expect("write");

        let st = AppState::new(&d).expect("state");
        let uid = st.config().providers[0].keys[0].uid.clone();
        assert!(!uid.is_empty(), "uid обязан быть выдан при загрузке");
        let (fresh, changed) = core_store::load_migrated(&d);
        assert!(!changed, "миграции обязаны быть записаны на диск при старте");
        assert_eq!(fresh.providers[0].keys[0].uid, uid);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn new_creates_data_dir_and_loads_config() {        let d = tmp_dir("new");
        assert!(!d.exists());
        let st = AppState::new(&d).expect("state");
        assert!(d.exists(), "каталог данных должен быть создан");
        assert_eq!(st.config().port, cloud_routers_core::config::DEFAULT_PORT);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn config_reflects_file_on_start() {
        let (st, d) = state_with_provider("load");
        assert_eq!(st.config().providers.len(), 1);
        assert_eq!(st.config().providers[0].keys[0].key, "gsk-1");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn update_config_persists_and_updates_memory() {
        let (st, d) = state_with_provider("update");
        st.update_config(|c| {
            c.port = 20999;
            Ok(())
        })
        .expect("update");
        assert_eq!(st.config().port, 20999);
        assert_eq!(
            core_store::load(&d).port,
            20999,
            "изменение должно попасть на диск"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn failed_update_leaves_memory_and_disk_untouched() {
        let (st, d) = state_with_provider("fail");
        let before = st.config();
        let err = st
            .update_config(|c| {
                c.providers.push(ProviderConfig {
                    id: "bad/id".into(),
                    base_url: "https://x.dev".into(),
                    ..Default::default()
                });
                Ok(())
            })
            .expect_err("must reject");
        assert!(err.contains("разделитель"), "{err}");
        assert_eq!(st.config(), before, "память не должна меняться при ошибке");
        assert_eq!(
            core_store::load(&d),
            before,
            "диск не должен меняться при ошибке"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn update_error_propagates_without_persisting() {
        let (st, d) = state_with_provider("err");
        let err = st
            .update_config(|_c| Err::<(), String>("сбой бизнес-логики".into()))
            .expect_err("must propagate");
        assert!(err.contains("бизнес-логики"), "{err}");
        assert_eq!(core_store::load(&d).providers.len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reload_picks_up_manual_file_edits() {
        let (st, d) = state_with_provider("reload");
        let mut on_disk = core_store::load(&d);
        on_disk.port = 20555;
        core_store::save(&d, &on_disk).expect("save");
        assert_eq!(st.config().port, 20131, "до reload память не меняется");
        st.reload().expect("reload");
        assert_eq!(st.config().port, 20555);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reload_keeps_key_cooldowns() {
        // Перечитывание файла — не перезапуск. Сбрасывать кулдауны молча
        // значило бы стирать состояние, которого пользователь не просил.
        let (st, _d) = state_with_provider("reloadcooldown");
        st.rotation().mark_failure(
            "groq",
            "k1",
            cloud_routers_core::keys::FailureKind::KeyRateLimit,
            Some(Duration::from_secs(120)),
        );
        assert!(!st.rotation().is_available("groq", "k1"));
        st.reload().expect("reload");
        assert!(
            !st.rotation().is_available("groq", "k1"),
            "reload не должен оживлять ключи"
        );
    }

    #[test]
    fn timeout_constants_have_sane_ratio() {
        // Таймаут соединения меньше таймаута чтения: иначе «долго отвечает» и
        // «недоступен» обрабатывались бы одинаково и неразличимо в журнале.
        assert!(CONNECT_TIMEOUT < READ_TIMEOUT);
        // Общего таймаута нет by design (см. build_http_client), поэтому любой
        // таймаут должен быть достаточно большим для потоков.
        assert!(READ_TIMEOUT >= Duration::from_secs(60));
    }

    #[test]
    fn proxy_connect_timeout_is_within_specialist_bounds() {
        // ТЗ спеца B37/R73 (P0): таймаут соединения прокси — 2–4 с, чтобы
        // мёртвый SOCKS отказывал быстро и не съедал бюджет попытки.
        assert!(
            PROXY_CONNECT_TIMEOUT >= Duration::from_secs(2)
                && PROXY_CONNECT_TIMEOUT <= Duration::from_secs(4),
            "connect-таймаут прокси обязан быть в границах 2–4 с"
        );
        assert!(PROXY_CONNECT_TIMEOUT < READ_TIMEOUT);
    }
}
