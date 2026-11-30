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
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use cloud_routers_core::config::GatewayConfig;
use cloud_routers_core::keys::KeyRotation;
use cloud_routers_core::store as core_store;

use crate::logbuf::EventLog;

/// Таймаут установки TCP-соединения с апстримом.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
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
    http: reqwest::Client,
    /// Кеш выделенных прокси-клиентов (слоты вида proxy). Ключ — полная спека
    /// «тип|хост|порт|логин|пароль»: пул соединений живёт между запросами.
    proxy_clients: Mutex<std::collections::BTreeMap<String, reqwest::Client>>,
    events: EventLog,
    oauth: crate::kiro_oauth::OAuthState,
    /// Файловый дамп сырых тел запрос/ответ (`logs/dump_YYYY-MM-DD.jsonl`).
    dump: std::sync::Arc<crate::bodydump::Dumper>,
    started_at: Instant,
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
        std::fs::create_dir_all(data_dir)
            .map_err(|e| format!("Не удалось создать каталог данных {}: {}", data_dir.display(), e))?;
        let config = core_store::load(data_dir);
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
        Ok(Self {
            inner: Arc::new(Inner {
                data_dir: data_dir.to_path_buf(),
                mode,
                config: RwLock::new(config),
                write_lock: Mutex::new(()),
                rotation: KeyRotation::new(),
                http,
                proxy_clients: Mutex::new(std::collections::BTreeMap::new()),
                events: EventLog::new(),
                oauth: crate::kiro_oauth::OAuthState::new(),
                dump: std::sync::Arc::new(crate::bodydump::Dumper::new(data_dir)),
                started_at: Instant::now(),
            }),
        })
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

    pub fn rotation(&self) -> &KeyRotation {
        &self.inner.rotation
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

    pub fn events(&self) -> &EventLog {
        &self.inner.events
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
        let result = mutate(&mut draft)?;
        core_store::save(&self.inner.data_dir, &draft)?;
        *self.inner.config.write().unwrap_or_else(|p| p.into_inner()) = draft;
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
        let fresh = core_store::load(&self.inner.data_dir);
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
        .user_agent(format!("cloud-routers-gateway/{}", cloud_routers_core::VERSION))
        .build()
        .map_err(|e| format!("Не удалось создать HTTP-клиент: {}", crate::neterr::chain_text(&e)))
}

/// Клиент, весь трафик которого идёт через указанный сетевой прокси.
///
/// Явный прокси из конфига: reqwest при наличии явного `.proxy()` не читает
/// env/системный прокси (документированное поведение), значит «прокси в
/// прокси» конструктивно невозможен. SOCKS5 передаёт имена хостов прокси-
/// серверу (`socks5h`): цель фичи — обход локальных блокировок, на которых
/// локальный DNS может резолвить целевой домен в заглушку.
pub(crate) fn build_proxy_client(spec: &crate::upstream::ProxySpec) -> Result<reqwest::Client, String> {
    use cloud_routers_core::config::{PROXY_TYPE_HTTP, PROXY_TYPE_SOCKS5};
    let scheme = match spec.kind.as_str() {
        PROXY_TYPE_SOCKS5 => "socks5h",
        PROXY_TYPE_HTTP => "http",
        other => {
            return Err(format!("Неизвестный тип прокси «{other}» (ожидали socks5 или http)"));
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
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(30))
        .user_agent(format!("cloud-routers-gateway/{}", cloud_routers_core::VERSION))
        .build()
        .map_err(|e| {
            format!(
                "Не удалось создать прокси-клиент {}: {}",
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
            keys: vec![AccountKey { id: "k1".into(), key: "gsk-1".into(), is_active: true, name: None }],
            models: vec![DiscoveredModel { id: "m1".into(), ..Default::default() }],
            ..Default::default()
        });
        std::fs::create_dir_all(&d).expect("mkdir");
        core_store::save(&d, &cfg).expect("save");
        let st = AppState::new(&d).expect("state");
        (st, d)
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
        let ok_http = crate::upstream::ProxySpec { kind: "http".into(), ..ok.clone() };
        build_proxy_client(&ok_http).expect("http клиент собирается без сети");
        let bad = crate::upstream::ProxySpec { kind: "gre".into(), ..ok };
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
        let spec_b = crate::upstream::ProxySpec { port: 1081, ..spec_a.clone() };
        st.http_for(Some(&spec_b)).expect("другая спека");
        let cache = st.inner.proxy_clients.lock().unwrap();
        assert_eq!(cache.len(), 2, "спеки A и B — две записи; дубликат A не добавляет");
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
        cloned.update_config(|c| {
            c.port = 20999;
            Ok(())
        })
        .expect("update");
        assert_eq!(st.config().port, 20999, "клоны обязаны делить одну конфигурацию");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn new_creates_data_dir_and_loads_config() {
        let d = tmp_dir("new");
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
        assert_eq!(core_store::load(&d).port, 20999, "изменение должно попасть на диск");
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
        assert_eq!(core_store::load(&d), before, "диск не должен меняться при ошибке");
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
            cloud_routers_core::keys::FailureKind::RateLimit,
            Some(Duration::from_secs(120)),
        );
        assert!(!st.rotation().is_available("groq", "k1"));
        st.reload().expect("reload");
        assert!(!st.rotation().is_available("groq", "k1"), "reload не должен оживлять ключи");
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
}