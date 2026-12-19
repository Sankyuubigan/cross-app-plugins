//! Карантин участника комбо-связки: «этот провайдер + эта модель сейчас не работают».
//!
//! Зачем это отдельно от кулдаунов ключей ([`crate::keys`]): отказы, которые не
//! относят к ключу, ключевой памяти не оставляют вовсе. `404` «модель недоступна»
//! и `400` у участника означают, что виноват не ключ, и без этого типа участник
//! получал бы ровно один запрос к апстриму на **каждый** запрос клиента — вечно.
//!
//! Правила — как у кулдауна ключа и как в отраслевых шлюзах (LiteLLM
//! `allowed_fails`/`cooldown_time`, Envoy outlier detection):
//!
//! * участник выводится из перебора на TTL по классу отказа;
//! * повторные отказы удлиняют TTL по множителю до потолка класса;
//! * успешный ответ участника снимает карантин и обнуляет серию;
//! * состояние живёт только в памяти процесса: `Instant` не сериализуется, и
//!   переживать перезапуск карантину не нужно — ровно как кулдаунам ключей;
//! * порядок участников в связке **не** меняется: карантин лишь временно
//!   пропускает участника, приоритет остаётся за владельцем конфига.
//!
//! Дневной памяти («сегодня сработал третий — весь день он первый») здесь нет
//! сознательно: провайдер обычно восстанавливается за минуты, а суточный запрет
//! заставлял бы ехать на запасном участнике, не проверяя верхний.
//!
//! ## Серия отказов и «окно забывания»
//!
//! Эскалация имеет смысл только если серия переживает сам карантин: проба после
//! истечения TTL — это уже следующий отказ. Поэтому запись **не** удаляется в
//! момент истечения карантина: она остаётся в карте, пока отказы идут чаще, чем
//! потолок класса ([`MemberFailure::cap`]). Как только участник молчал дольше
//! этого окна или ответил успешно — серия считается вылеченной и начинается с
//! единицы. Так «мертва модель» превращается в TTL 60 с → 5 мин → 15 мин, а не
//! в вечный запрет и не в «каждый раз с нуля».

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Класс сбоя участника связки.
///
/// Класс — единственный вход карантина: длительность и множитель эскалации
/// берутся из класса, а не из HTTP-кода на месте. Так правило «404 модели
/// лечится не так, как 400» живёт в одном месте.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberFailure {
    /// Модель недоступна у этого провайдера (`404 model is unavailable`):
    /// ключ жив, запрос валиден — ответа от участника не будет.
    ModelUnavailable,
    /// Апстрим отверг форму запроса (`400`). В связке это не приговор запросу:
    /// другой провайдер ту же форму может принять (см. вердикт Q3 в `proxy.rs`).
    /// Карантин короткий и **без эскалации**: следующий запрос может быть другой
    /// формы, а серия одинаковых 400 не делает участника «хуже» для всех.
    BadRequest,
    /// Провайдер временно недоступен: 5xx/«занято» либо все его ключи спят.
    ProviderTransient,
    /// Канал участника занят своими же одновременными запросами
    /// (`model_concurrency`, очередь допуска). Ключ не виноват, ждать долго
    /// нечего: карантин короткий и **без эскалации**, связка идёт дальше.
    ChannelBusy,
    /// Ключи участника исчерпаны или мертвы — идти сюда бессмысленно.
    KeysExhausted,
    /// Транспортный отказ ДО HTTP (connect/TLS/DNS/SOCKS-handshake): маршрут
    /// к апстриму не установился вовсе. Это не деградация участника — тот же
    /// прокси/релей может умереть для всех участников сразу, и эскалация до
    /// минутных карантинов по одному транспорту душила бы живую связку после
    /// восстановления канала. Поэтому потолок короткий (45 с), а живёт класс
    /// только пока маршрут не выздоровел: любой HTTP-ответ снимает его
    /// ([`MemberHealth::clear_transport_for`]).
    Transport,
}

impl MemberFailure {
    /// Базовая длительность карантина (первый отказ подряд).
    pub fn base(self) -> Duration {
        match self {
            MemberFailure::ModelUnavailable => Duration::from_secs(60),
            // Ошибка формы запроса чаще всего про сам запрос: длинный карантин
            // тут вреден, поэтому база короткая и потолок ниже.
            MemberFailure::BadRequest => Duration::from_secs(20),
            MemberFailure::ProviderTransient => Duration::from_secs(15),
            // Занятость канала отпускает за секунды: длинный карантин сузил бы
            // выбор участников и увёл связку на слабый резерв надолго.
            MemberFailure::ChannelBusy => Duration::from_secs(10),
            // Ключевой карантин живёт часами (см. `keys::EXHAUSTED_COOLDOWN`),
            // поэтому участок «ключи исчерпаны» проверяем реже базового.
            MemberFailure::KeysExhausted => Duration::from_secs(300),
            // Транспорт: короткая пауза участника, не приговор. Маршрутный
            // контур (RouteHealth) решает, болен ли канал целиком; участник
            // ждёт лишь, пока канал не оживёт или не истечёт этот срок.
            MemberFailure::Transport => Duration::from_secs(15),
        }
    }

    /// Во сколько раз удлиняется карантин с каждым следующим отказом подряд.
    pub fn factor(self) -> u32 {
        match self {
            MemberFailure::ModelUnavailable => 5,
            // 1 — без эскалации: 400 говорит о конкретном запросе, а не о
            // накопленной деградации участника.
            MemberFailure::BadRequest => 1,
            // 15 → 45 → 135 → 300 с: «занято» лечится ретраями, и минутный
            // карантин модели после нескольких 429 душил живого провайдера.
            // Потолок 5 мин — чтобы вернувшийся апстрим не ждал 15.
            MemberFailure::ProviderTransient => 3,
            // 1 — без эскалации: занятость канала не деградация участника.
            MemberFailure::ChannelBusy => 1,
            MemberFailure::KeysExhausted => 2,
            // 15 → 30 → 45 с: транспорт либо оживает за секунды, либо мёртв
            // целиком (тогда маршрут уходит в Degraded). До 300 с, как раньше
            // через ProviderTransient, доводить нельзя — связка не должна
            // ждать минут после того, как канал уже жив.
            MemberFailure::Transport => 2,
        }
    }

    /// Потолок длительности: дальше множитель не действует.
    ///
    /// Это аналог `max_ejection_time` в Envoy: без потолка серия отказов
    /// вывела бы участника из перебора навсегда, а это уже не карантин.
    pub fn cap(self) -> Duration {
        match self {
            MemberFailure::ModelUnavailable => Duration::from_secs(15 * 60),
            MemberFailure::BadRequest => Duration::from_secs(20),
            // Transient — самый короткий потолок: перегруз проходит сам,
            // а связка должна быстро вернуть участника в перебор.
            MemberFailure::ProviderTransient => Duration::from_secs(5 * 60),
            MemberFailure::ChannelBusy => Duration::from_secs(15),
            MemberFailure::KeysExhausted => Duration::from_secs(30 * 60),
            // Потолок — жёсткий: транспорт никогда не должен превращаться в
            // минутный карантин участника (инцидент SOCKS-eof, 14.12.2026).
            MemberFailure::Transport => Duration::from_secs(45),
        }
    }

    /// Человекочитаемая причина: журнал шлюза и подсказка в дашборде.
    pub fn label(self) -> &'static str {
        match self {
            MemberFailure::ModelUnavailable => "модель недоступна",
            MemberFailure::BadRequest => "апстрим отверг форму запроса",
            MemberFailure::ProviderTransient => "провайдер временно недоступен",
            MemberFailure::ChannelBusy => "канал занят",
            MemberFailure::KeysExhausted => "ключи исчерпаны",
            MemberFailure::Transport => "ошибка соединения с апстримом",
        }
    }

    /// Машинный ключ класса для `/api/metrics` и дашборда (snake_case, стабилен).
    ///
    /// `label()` — для человека (журнал, подсказка), `key()` — для кода: CSS
    /// и JS не должны матчиться на русский текст.
    pub fn key(self) -> &'static str {
        match self {
            MemberFailure::ModelUnavailable => "model_unavailable",
            MemberFailure::BadRequest => "bad_request",
            MemberFailure::ProviderTransient => "provider_transient",
            MemberFailure::ChannelBusy => "channel_busy",
            MemberFailure::KeysExhausted => "keys_exhausted",
            MemberFailure::Transport => "transport",
        }
    }
}

/// Активный карантин участника — то, что видят шлюз и дашборд.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cooling {
    pub provider_id: String,
    pub model_id: String,
    /// Класс отказа, который держит участника в карантине.
    pub class: MemberFailure,
    /// Сколько ещё продлится карантин. Нулём не бывает: истёкшие не отдаются.
    pub remaining: Duration,
    /// Сколько отказов подряд привело к этому карантину (1 — первый).
    pub streak: u32,
    /// Сколько раз участника пропустили, пока он спал (только наблюдение).
    pub skips: u64,
}

/// Ключ участника: пара «провайдер + модель».
///
/// Именно пара, а не модель: «модель снята с тарифа» — факт про провайдера, у
/// другого участника связки та же модель может работать.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MemberKey {
    provider_id: String,
    model_id: String,
}

/// Память об отказах участника.
#[derive(Debug, Clone)]
struct Record {
    /// До какого момента участник в карантине.
    until: Instant,
    class: MemberFailure,
    /// Отказов подряд (переживает истечение TTL, пока не сработало окно забывания).
    streak: u32,
    /// Момент последнего отказа — по нему считается окно забывания.
    last_failure: Instant,
    /// Пропуски, пока участник спал.
    skips: u64,
}

/// Сколько держится память о несовместимости формы запроса (`413`, картинки,
/// схема tools).
///
/// Полчаса: коротко относительно жизни процесса, но заведомо дольше одной
/// сессии чата. Сброс — при смене релея/ключей (там лимит мог измениться).
const REJECTED_ABOVE_TTL: Duration = Duration::from_secs(30 * 60);

/// Сколько отвергнутых схем tools помнить на пару «провайдер + модель».
///
/// Схема tools у клиента одна-две; 16 — с запасом на смену набора инструментов
/// в течение получаса. Вытесняется самая старая запись, память не растёт.
const MAX_REJECTED_TOOL_HASHES: usize = 16;

/// Память совместимости участника с ФОРМОЙ запроса.
///
/// Три **ортогональных** признака, а не один общий хэш (ТЗ спеца 18.12.2026):
/// добавление картинки не должно протухать память про tools и наоборот —
/// иначе запрос с картинкой «забывал» бы, что эта схема tools уже отвергнута.
#[derive(Debug, Clone, Default)]
struct MemberCompatibility {
    /// `413`: запрос больше `bytes` участник уже отвергал (порог + срок).
    rejected_above_bytes: Option<(u64, Instant)>,
    /// `404/400 image input`: участник не принимает изображения.
    rejects_images_until: Option<Instant>,
    /// `400 guided_decoding/structural_tag`: отвергнутые схемы tools (хэш → срок).
    rejected_tools_hashes: HashMap<u64, Instant>,
}

impl MemberCompatibility {
    /// Вычистить просроченное; `true` — помнить больше нечего.
    fn prune(&mut self, now: Instant) -> bool {
        if self
            .rejected_above_bytes
            .is_some_and(|(_, until)| now >= until)
        {
            self.rejected_above_bytes = None;
        }
        if self.rejects_images_until.is_some_and(|until| now >= until) {
            self.rejects_images_until = None;
        }
        self.rejected_tools_hashes.retain(|_, until| now < *until);
        self.rejected_above_bytes.is_none()
            && self.rejects_images_until.is_none()
            && self.rejected_tools_hashes.is_empty()
    }
}

/// Форма запроса, которую участник может не принять.
///
/// Считается ОДИН раз на запрос клиента (в `proxy.rs`) и проверяется у каждого
/// участника: размер тела, наличие картинок, хэш схемы tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestShape {
    /// Размер тела запроса в байтах (сырое тело, без повторной сериализации).
    pub body_bytes: u64,
    /// В сообщениях есть изображения (`image_url`/`input_image`/`image`).
    pub has_images: bool,
    /// Детерминированный хэш `(tools, tool_choice)`; `None` — tools нет.
    pub tools_hash: Option<u64>,
}

/// Причина, по которой участник пропускается без обращения к апстриму.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShapeRejection {
    /// Запрос больше порога, который участник уже отвергал (`413`).
    PayloadTooLarge { limit_bytes: u64 },
    /// Участник не принимает изображения (`404/400 image input`).
    ImagesUnsupported,
    /// Участник отверг именно эту схему tools (`400 guided_decoding`).
    ToolsRejected,
}

impl ShapeRejection {
    /// Человекочитаемая причина для журнала и подсказки в дашборде.
    pub fn label(self) -> String {
        match self {
            ShapeRejection::PayloadTooLarge { limit_bytes } => {
                format!("запрос больше {limit_bytes} Б, которые участник уже отвергал")
            }
            ShapeRejection::ImagesUnsupported => "участник не принимает изображения".to_string(),
            ShapeRejection::ToolsRejected => {
                "участник отверг эту схему tools (guided decoding)".to_string()
            }
        }
    }
}

/// Карантин участников связок: карта «(провайдер, модель) → карантин».
///
/// Хранилище намеренно маленькое и без таймеров: истёкшие карантины отсеиваются
/// при каждом обращении, потому что обращений (запросов клиента) заведомо больше,
/// чем участников. Фоновый уборщик здесь был бы лишней сущностью.
#[derive(Debug)]
pub struct MemberHealth {
    records: Mutex<HashMap<MemberKey, Record>>,
    /// Память совместимости с формой запроса (размер, картинки, схема tools).
    /// Отдельно от карантина: участник здоров, просто не принимает такую форму.
    compat: Mutex<HashMap<MemberKey, MemberCompatibility>>,
    /// Множитель всех длительностей (`f64::to_bits`). Прод = 1.0; тесты ставят
    /// крошечный, чтобы ждать миллисекунды, а не минуты, не трогая константы
    /// классов. Атомик, а не поле под мьютексом: масштаб читается в каждом
    /// обращении и меняется только тестом, при живом шлюзе.
    time_scale: AtomicU64,
}

impl Default for MemberHealth {
    fn default() -> Self {
        Self::new()
    }
}

impl MemberHealth {
    /// Боевое хранилище: длительности классов как есть.
    pub fn new() -> Self {
        Self::with_time_scale(1.0)
    }

    /// Хранилище с масштабом времени (только для тестов).
    ///
    /// `scale = 0.001` превращает базовые 60 с в 60 мс: эскалация, истечение TTL
    /// и окно забывания проверяются одним и тем же кодом, что в прод.
    pub fn with_time_scale(time_scale: f64) -> Self {
        assert!(
            time_scale > 0.0 && time_scale.is_finite(),
            "масштаб времени должен быть положительным числом"
        );
        Self {
            records: Mutex::new(HashMap::new()),
            compat: Mutex::new(HashMap::new()),
            time_scale: AtomicU64::new(time_scale.to_bits()),
        }
    }

    /// Переключить масштаб времени на живом хранилище.
    ///
    /// Нужен интеграционным тестам шлюза: там состояние создаётся обычным
    /// конструктором (`AppState::with_mode`), а карантин должен истекать за
    /// миллисекунды. В бою масштаб не меняется никогда.
    pub fn set_time_scale(&self, time_scale: f64) {
        assert!(
            time_scale > 0.0 && time_scale.is_finite(),
            "масштаб времени должен быть положительным числом"
        );
        self.time_scale
            .store(time_scale.to_bits(), Ordering::Relaxed);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<MemberKey, Record>> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Масштабировать длительность класса. Ноль не допускаем: карантин нулевой
    /// длины не отличить от его отсутствия.
    fn scale(&self, d: Duration) -> Duration {
        let time_scale = f64::from_bits(self.time_scale.load(Ordering::Relaxed));
        Duration::from_secs_f64((d.as_secs_f64() * time_scale).max(0.001))
    }

    /// Сколько продлится карантин за `streak` отказов подряд.
    ///
    /// Публично, потому что этой же формулой пользуются журнал и дашборд:
    /// «сколько ещё» и «сколько будет, если откажет снова» должны сходиться.
    pub fn quarantine_len(&self, class: MemberFailure, streak: u32) -> Duration {
        let cap = self.scale(class.cap());
        let mut len = self.scale(class.base());
        for _ in 1..streak.max(1) {
            if len >= cap {
                break;
            }
            len = (len * class.factor()).min(cap);
        }
        len
    }

    /// Сколько серия отказов помнится после последнего отказа.
    fn forget_after(&self, class: MemberFailure) -> Duration {
        self.scale(class.cap())
    }

    /// Убрать записи, по которым истёк и карантин, и окно забывания серии.
    fn prune(&self, records: &mut HashMap<MemberKey, Record>, now: Instant) {
        records.retain(|_, r| {
            now < r.until
                || now.saturating_duration_since(r.last_failure) <= self.forget_after(r.class)
        });
    }

    /// Отметить отказ участника: вернуть длительность карантина.
    ///
    /// Серия растёт, если предыдущий отказ ещё в памяти (`forget_after`), иначе
    /// начинается заново: участник, который молчал полчаса, считается не
    /// серийным, а разово упавшим.
    pub fn mark_failure(
        &self,
        provider_id: &str,
        model_id: &str,
        class: MemberFailure,
    ) -> Duration {
        self.mark_failure_with_retry_after(provider_id, model_id, class, None)
    }

    /// То же, но с учётом срока, который назвал апстрим (`Retry-After`).
    ///
    /// `Retry-After` — **нижняя граница**, а не потолок (правило
    /// `docs/README.md`): апстрим просит не бить раньше срока, поэтому карантин
    /// не может быть короче него. Потолок — `max(потолок класса, 15 мин)`, чтобы
    /// один злой заголовок не вывел участника на часы.
    pub fn mark_failure_with_retry_after(
        &self,
        provider_id: &str,
        model_id: &str,
        class: MemberFailure,
        retry_after: Option<Duration>,
    ) -> Duration {
        let now = Instant::now();
        let mut records = self.lock();
        self.prune(&mut records, now);
        let key = MemberKey {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
        };
        let streak = records
            .get(&key)
            .map(|r| r.streak.saturating_add(1))
            .unwrap_or(1);
        let mut len = self.quarantine_len(class, streak);
        if let Some(ra) = retry_after.filter(|ra| *ra > Duration::ZERO) {
            let ceiling = self.scale(class.cap().max(Duration::from_secs(15 * 60)));
            let floor = self.scale(ra).min(ceiling);
            len = len.max(floor);
        }
        let skips = records.get(&key).map(|r| r.skips).unwrap_or(0);
        records.insert(
            key,
            Record {
                until: now + len,
                class,
                streak,
                last_failure: now,
                skips,
            },
        );
        len
    }

    /// Участник отдал ответ: карантин снят, серия обнулена.
    ///
    /// Возвращает `true`, если память об отказах была — это повод написать в
    /// журнал «участник вернулся», а не молча стереть запись.
    pub fn note_success(&self, provider_id: &str, model_id: &str) -> bool {
        let now = Instant::now();
        let mut records = self.lock();
        self.prune(&mut records, now);
        records
            .remove(&MemberKey {
                provider_id: provider_id.to_string(),
                model_id: model_id.to_string(),
            })
            .is_some()
    }

    /// Участника пропустили из-за карантина (наблюдение для дашборда).
    pub fn note_skip(&self, provider_id: &str, model_id: &str) {
        let now = Instant::now();
        let mut records = self.lock();
        self.prune(&mut records, now);
        if let Some(r) = records.get_mut(&MemberKey {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
        }) {
            r.skips = r.skips.saturating_add(1);
        }
    }

    /// Участник в карантине прямо сейчас — и насколько ещё.
    pub fn cooling(&self, provider_id: &str, model_id: &str) -> Option<Cooling> {
        let now = Instant::now();
        let mut records = self.lock();
        self.prune(&mut records, now);
        let r = records.get(&MemberKey {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
        })?;
        if now >= r.until {
            return None;
        }
        Some(Cooling {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            class: r.class,
            remaining: r.until.saturating_duration_since(now),
            streak: r.streak,
            skips: r.skips,
        })
    }

    /// Все активные карантины, сначала самые долгие — для `/api/metrics`.
    pub fn snapshot(&self) -> Vec<Cooling> {
        let now = Instant::now();
        let mut records = self.lock();
        self.prune(&mut records, now);
        let mut out: Vec<Cooling> = records
            .iter()
            .filter(|(_, r)| now < r.until)
            .map(|(k, r)| Cooling {
                provider_id: k.provider_id.clone(),
                model_id: k.model_id.clone(),
                class: r.class,
                remaining: r.until.saturating_duration_since(now),
                streak: r.streak,
                skips: r.skips,
            })
            .collect();
        out.sort_by(|a, b| {
            b.remaining
                .cmp(&a.remaining)
                .then_with(|| a.provider_id.cmp(&b.provider_id))
                .then_with(|| a.model_id.cmp(&b.model_id))
        });
        out
    }

    /// Снять карантины одного провайдера (например, владелец сбросил ключ) —
    /// вернуть число снятых.
    pub fn clear_provider(&self, provider_id: &str) -> usize {
        self.compat
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, _| k.provider_id != provider_id);
        let mut records = self.lock();
        let before = records.len();
        records.retain(|k, _| k.provider_id != provider_id);
        before - records.len()
    }

    /// Снять ТОЛЬКО транспортные карантины перечисленных провайдеров —
    /// вернуть число снятых.
    ///
    /// Вызывается маршрутным контуром при любом HTTP-ответе на маршруте:
    /// канал жив, значит транспортные записи участников на нём — ложный след
    /// уже пережитого сбоя. Прочие классы (модель недоступна, ключи
    /// исчерпаны и т.д.) не трогаем: они про участника, а не про маршрут.
    pub fn clear_transport_for(&self, provider_ids: &[&str]) -> usize {
        let mut records = self.lock();
        let before = records.len();
        records.retain(|k, r| {
            !(r.class == MemberFailure::Transport && provider_ids.contains(&k.provider_id.as_str()))
        });
        before - records.len()
    }

    /// Снять все карантины — вернуть число снятых.
    pub fn clear_all(&self) -> usize {
        self.compat
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut records = self.lock();
        let n = records.len();
        records.clear();
        n
    }

    /// Запись совместимости участника: создать по требованию, просроченное
    /// вычистить на лету (фонового уборщика здесь нет — как и у карантинов).
    fn compat_with<R>(
        &self,
        provider_id: &str,
        model_id: &str,
        f: impl FnOnce(&mut MemberCompatibility) -> R,
    ) -> R {
        let now = Instant::now();
        let mut compat = self.compat.lock().unwrap_or_else(|e| e.into_inner());
        compat.retain(|_, c| !c.prune(now));
        let entry = compat
            .entry(MemberKey {
                provider_id: provider_id.to_string(),
                model_id: model_id.to_string(),
            })
            .or_default();
        f(entry)
    }

    /// Запомнить, что участник отверг запрос такого размера (`413`).
    ///
    /// Это не отказ участника: он честно сказал «слишком много». Знание живёт
    /// отдельно от карантина и дольше него — полчаса: провайдер мог поднять
    /// лимит, но за минуту он точно не изменился.
    pub fn note_rejected_above(&self, provider_id: &str, model_id: &str, bytes: u64) {
        let until = Instant::now() + self.scale(REJECTED_ABOVE_TTL);
        self.compat_with(provider_id, model_id, |c| {
            c.rejected_above_bytes = Some((bytes, until));
        });
    }

    /// Порог размера, выше которого участник уже отказывал, если он ещё помнится.
    pub fn rejected_above(&self, provider_id: &str, model_id: &str) -> Option<u64> {
        let now = Instant::now();
        let mut compat = self.compat.lock().unwrap_or_else(|e| e.into_inner());
        compat.retain(|_, c| !c.prune(now));
        compat
            .get(&MemberKey {
                provider_id: provider_id.to_string(),
                model_id: model_id.to_string(),
            })
            .and_then(|c| c.rejected_above_bytes)
            .map(|(bytes, _)| bytes)
    }

    /// Запомнить, что участник не принимает изображения (`404/400 image input`).
    pub fn note_images_unsupported(&self, provider_id: &str, model_id: &str) {
        let until = Instant::now() + self.scale(REJECTED_ABOVE_TTL);
        self.compat_with(provider_id, model_id, |c| {
            c.rejects_images_until = Some(until);
        });
    }

    /// Запомнить, что участник отверг именно эту схему tools
    /// (`400 guided_decoding` / `structural_tag`).
    pub fn note_tools_rejected(&self, provider_id: &str, model_id: &str, tools_hash: u64) {
        let until = Instant::now() + self.scale(REJECTED_ABOVE_TTL);
        self.compat_with(provider_id, model_id, |c| {
            if c.rejected_tools_hashes.len() >= MAX_REJECTED_TOOL_HASHES
                && !c.rejected_tools_hashes.contains_key(&tools_hash)
            {
                // Вытесняем самую раннюю по сроку запись: набор tools у клиента
                // меняется редко, но память не должна расти без предела.
                if let Some(oldest) = c
                    .rejected_tools_hashes
                    .iter()
                    .min_by_key(|(_, until)| **until)
                    .map(|(h, _)| *h)
                {
                    c.rejected_tools_hashes.remove(&oldest);
                }
            }
            c.rejected_tools_hashes.insert(tools_hash, until);
        });
    }

    /// Проверить форму запроса у участника: `Some(причина)` — пропустить без
    /// обращения к апстриму.
    ///
    /// Единая точка проверки в `route_user_combo`: три признака проверяются
    /// независимо, поэтому запрос с картинкой не «забывает» про tools и наоборот.
    pub fn shape_rejection(
        &self,
        provider_id: &str,
        model_id: &str,
        shape: &RequestShape,
    ) -> Option<ShapeRejection> {
        let now = Instant::now();
        let mut compat = self.compat.lock().unwrap_or_else(|e| e.into_inner());
        compat.retain(|_, c| !c.prune(now));
        let c = compat.get(&MemberKey {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
        })?;
        if let Some((bytes, _)) = c.rejected_above_bytes {
            // `>=`, а не `>`: повтор ТОГО ЖЕ запроса тоже должен пропускаться
            // (прежняя проверка в `route_user_combo` была `bytes >= limit`).
            if shape.body_bytes >= bytes {
                return Some(ShapeRejection::PayloadTooLarge { limit_bytes: bytes });
            }
        }
        if shape.has_images && c.rejects_images_until.is_some() {
            return Some(ShapeRejection::ImagesUnsupported);
        }
        if let Some(hash) = shape.tools_hash {
            if c.rejected_tools_hashes.contains_key(&hash) {
                return Some(ShapeRejection::ToolsRejected);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Крошечный масштаб: базовые 60 с → 60 мс, 15 с → 15 мс. Тесты ждут
    /// миллисекунды, а прогоняется тот же код, что в бою.
    fn fast() -> MemberHealth {
        MemberHealth::with_time_scale(0.001)
    }

    #[test]
    fn failure_puts_member_into_quarantine() {
        let h = fast();
        assert!(h.cooling("p", "m").is_none());

        let len = h.mark_failure("p", "m", MemberFailure::ModelUnavailable);
        assert_eq!(len, h.quarantine_len(MemberFailure::ModelUnavailable, 1));

        let c = h.cooling("p", "m").expect("участник в карантине");
        assert_eq!(c.class, MemberFailure::ModelUnavailable);
        assert_eq!(c.streak, 1);
        assert!(c.remaining <= len && c.remaining > Duration::ZERO);
    }

    #[test]
    fn quarantine_is_per_provider_and_model() {
        let h = fast();
        h.mark_failure("p1", "m", MemberFailure::ModelUnavailable);
        assert!(h.cooling("p1", "m").is_some());
        // Другой провайдер с той же моделью — не наказан: это факт про участника.
        assert!(h.cooling("p2", "m").is_none());
        // Тот же провайдер, другая модель — тоже.
        assert!(h.cooling("p1", "m2").is_none());
    }

    #[test]
    fn rejected_above_is_remembered_and_expires() {
        // E3/B11: 413 говорит не «провайдер плох», а «этот размер ему велик».
        // Помним порог, чтобы следующие большие запросы не тратили на него
        // попытку, а короткие шли как обычно.
        let h = MemberHealth::with_time_scale(0.0001);
        assert_eq!(h.rejected_above("p", "m"), None);
        h.note_rejected_above("p", "m", 120_000);
        assert_eq!(
            h.rejected_above("p", "m"),
            Some(120_000),
            "порог помнится по паре «провайдер + модель»"
        );
        assert_eq!(
            h.rejected_above("p", "m2"),
            None,
            "другая модель того же провайдера — свой порог"
        );
        // TTL — полчаса боевого времени (здесь 180 мс): провайдер мог поднять лимит.
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(
            h.rejected_above("p", "m"),
            None,
            "истёкший порог не применяется"
        );
    }

    #[test]
    fn clear_provider_forgets_rejected_above() {
        let h = fast();
        h.note_rejected_above("p", "m", 1000);
        h.note_rejected_above("q", "m", 2000);
        assert_eq!(h.clear_provider("p"), 0, "карантинов не было");
        assert_eq!(h.rejected_above("p", "m"), None, "порог p забыт");
        assert_eq!(
            h.rejected_above("q", "m"),
            Some(2000),
            "чужой провайдер не затронут"
        );
        h.clear_all();
        assert_eq!(h.rejected_above("q", "m"), None, "clear_all чистит всё");
    }

    #[test]
    fn ttl_expiry_frees_member() {
        let h = MemberHealth::with_time_scale(0.0002);
        let len = h.mark_failure("p", "m", MemberFailure::ProviderTransient);
        assert!(h.cooling("p", "m").is_some());
        std::thread::sleep(len + Duration::from_millis(20));
        assert!(
            h.cooling("p", "m").is_none(),
            "TTL истёк — участник свободен"
        );
    }

    #[test]
    fn repeated_failures_escalate_up_to_cap() {
        let h = fast();
        let class = MemberFailure::ModelUnavailable;
        let one = h.mark_failure("p", "m", class);
        let two = h.mark_failure("p", "m", class);
        let three = h.mark_failure("p", "m", class);
        assert_eq!(two, one * class.factor());
        assert_eq!(three, h.quarantine_len(class, 3));
        assert!(three > two);

        // Дальше — потолок класса, сколько бы отказов ни шло.
        let cap = h.quarantine_len(class, u32::MAX);
        for _ in 0..10 {
            assert_eq!(h.mark_failure("p", "m", class), cap);
        }
        assert_eq!(
            cap,
            h.quarantine_len(class, 3),
            "потолок достигнут на третьем отказе"
        );
        assert_eq!(h.cooling("p", "m").unwrap().streak, 13);
    }

    #[test]
    fn success_clears_quarantine_and_streak() {
        let h = fast();
        h.mark_failure("p", "m", MemberFailure::ModelUnavailable);
        h.mark_failure("p", "m", MemberFailure::ModelUnavailable);
        assert!(h.note_success("p", "m"), "память об отказах была");
        assert!(h.cooling("p", "m").is_none());
        assert!(!h.note_success("p", "m"), "снимать больше нечего");

        // Серия обнулена: следующий отказ — снова первая ступень.
        let after = h.mark_failure("p", "m", MemberFailure::ModelUnavailable);
        assert_eq!(after, h.quarantine_len(MemberFailure::ModelUnavailable, 1));
    }

    #[test]
    fn sparse_failures_do_not_escalate() {
        let h = MemberHealth::with_time_scale(0.0001);
        let first = h.mark_failure("p", "m", MemberFailure::ProviderTransient);
        // Ждём дольше окна забывания (потолок класса 15 мин × 0.0001 = 90 мс).
        std::thread::sleep(Duration::from_millis(150));
        let again = h.mark_failure("p", "m", MemberFailure::ProviderTransient);
        assert_eq!(again, first, "разовые отказы не должны удлинять карантин");
        assert_eq!(h.cooling("p", "m").unwrap().streak, 1);
    }

    #[test]
    fn snapshot_returns_only_active_quarantines() {
        let h = MemberHealth::with_time_scale(0.0002);
        h.mark_failure("p1", "m1", MemberFailure::ModelUnavailable);
        h.mark_failure("p2", "m2", MemberFailure::ProviderTransient);
        assert_eq!(h.snapshot().len(), 2);

        let long = h.mark_failure("p1", "m1", MemberFailure::ModelUnavailable);
        std::thread::sleep(Duration::from_millis(30)); // короткий успел истечь
        let snap = h.snapshot();
        assert_eq!(snap.len(), 1, "истёкший карантин в снапшот не попадает");
        assert_eq!(snap[0].provider_id, "p1");
        assert_eq!(snap[0].model_id, "m1");
        assert_eq!(snap[0].streak, 2);
        assert!(snap[0].remaining <= long);
    }

    #[test]
    fn skips_are_counted_while_cooling() {
        let h = fast();
        h.mark_failure("p", "m", MemberFailure::KeysExhausted);
        h.note_skip("p", "m");
        h.note_skip("p", "m");
        assert_eq!(h.cooling("p", "m").unwrap().skips, 2);
    }

    #[test]
    fn clear_provider_and_clear_all() {
        let h = fast();
        for (p, m) in [("p1", "m1"), ("p1", "m2"), ("p2", "m1")] {
            h.mark_failure(p, m, MemberFailure::ModelUnavailable);
        }
        assert_eq!(h.clear_provider("p1"), 2);
        assert_eq!(h.snapshot().len(), 1);
        assert_eq!(h.clear_all(), 1);
        assert!(h.snapshot().is_empty());
    }

    #[test]
    fn bad_request_cooldown_is_short_and_does_not_escalate() {
        // 400 внутри связки — не приговор участнику: та же форма запроса у
        // другого провайдера может пройти, а следующий запрос может быть
        // другим. Поэтому кулдаун короткий и серия его не удлиняет.
        let h = fast();
        let first = h.mark_failure("p", "m", MemberFailure::BadRequest);
        let second = h.mark_failure("p", "m", MemberFailure::BadRequest);
        let third = h.mark_failure("p", "m", MemberFailure::BadRequest);
        assert_eq!(first, second, "серия не удлиняет кулдаун 400");
        assert_eq!(second, third, "серия не удлиняет кулдаун 400");
        assert!(
            first <= Duration::from_secs(30),
            "кулдаун 400 короткий: {first:?}"
        );
    }

    #[test]
    fn channel_busy_quarantine_is_short_and_does_not_escalate() {
        // B9 (09.12.2026): занятость канала — не деградация участника.
        // Серия 429 `model_concurrency` не должна растягивать карантин.
        let health = MemberHealth::new();
        let first = health.mark_failure("dahl", "deepseek", MemberFailure::ChannelBusy);
        let second = health.mark_failure("dahl", "deepseek", MemberFailure::ChannelBusy);
        let third = health.mark_failure("dahl", "deepseek", MemberFailure::ChannelBusy);
        assert_eq!(first, second, "второй отказ не удлиняет карантин");
        assert_eq!(second, third, "третий отказ не удлиняет карантин");
        assert_eq!(first, MemberFailure::ChannelBusy.base());
        assert!(
            first <= Duration::from_secs(15),
            "короткий карантин: {first:?}"
        );
        assert_eq!(
            MemberFailure::ChannelBusy.key(),
            "channel_busy",
            "машинный ключ стабилен для дашборда"
        );
    }

    #[test]
    fn transport_quarantine_is_short_and_cleared_selectively() {
        // Транспорт: потолок 45 с, никогда до минут (инцидент SOCKS-eof).
        assert_eq!(MemberFailure::Transport.base(), Duration::from_secs(15));
        assert_eq!(MemberFailure::Transport.cap(), Duration::from_secs(45));
        assert_eq!(MemberFailure::Transport.factor(), 2);
        let h = MemberHealth::new();
        let mut len = Duration::ZERO;
        for _ in 0..6 {
            len = h.mark_failure("p", "m", MemberFailure::Transport);
        }
        assert_eq!(len, Duration::from_secs(45), "потолок транспорта — 45 с");
        assert_eq!(MemberFailure::Transport.key(), "transport");
        assert!(!MemberFailure::Transport.label().is_empty());

        // clear_transport_for снимает только Transport у перечисленных.
        let h2 = fast();
        h2.mark_failure("p1", "m1", MemberFailure::Transport);
        h2.mark_failure("p1", "m2", MemberFailure::ModelUnavailable);
        h2.mark_failure("p2", "m1", MemberFailure::Transport);
        assert_eq!(h2.clear_transport_for(&["p1"]), 1);
        assert!(h2.cooling("p1", "m1").is_none(), "транспорт p1/m1 снят");
        assert!(h2.cooling("p1", "m2").is_some(), "модель p1/m2 не тронута");
        assert!(
            h2.cooling("p2", "m1").is_some(),
            "чужой провайдер не тронут"
        );
    }

    #[test]
    fn request_shape_features_are_orthogonal() {
        // ТЗ спеца 18.12.2026: три признака независимы. Общий `shape_hash` из
        // (tools + картинки) протухал бы: добавление картинки «забывало» бы
        // отвергнутую схему tools и наоборот.
        let h = fast();
        let tools = RequestShape {
            body_bytes: 100,
            has_images: false,
            tools_hash: Some(42),
        };
        h.note_tools_rejected("p", "m", 42);
        assert_eq!(
            h.shape_rejection("p", "m", &tools),
            Some(ShapeRejection::ToolsRejected)
        );
        // Другая схема tools — не блокируется.
        let other_tools = RequestShape {
            tools_hash: Some(43),
            ..tools
        };
        assert_eq!(h.shape_rejection("p", "m", &other_tools), None);
        // Без tools — не блокируется.
        let no_tools = RequestShape {
            tools_hash: None,
            ..tools
        };
        assert_eq!(h.shape_rejection("p", "m", &no_tools), None);

        // Картинки — отдельный признак: блокируют только запросы с картинками.
        h.note_images_unsupported("p", "m");
        let image_no_tools = RequestShape {
            body_bytes: 100,
            has_images: true,
            tools_hash: None,
        };
        assert_eq!(
            h.shape_rejection("p", "m", &image_no_tools),
            Some(ShapeRejection::ImagesUnsupported)
        );
        assert_eq!(h.shape_rejection("p", "m", &no_tools), None);
        // С картинкой и чужой схемой tools — всё равно картинки.
        let image_other_tools = RequestShape {
            has_images: true,
            ..other_tools
        };
        assert_eq!(
            h.shape_rejection("p", "m", &image_other_tools),
            Some(ShapeRejection::ImagesUnsupported)
        );

        // Размер — третий независимый признак.
        h.note_rejected_above("p", "m", 1000);
        let big = RequestShape {
            body_bytes: 2000,
            has_images: false,
            tools_hash: None,
        };
        assert_eq!(
            h.shape_rejection("p", "m", &big),
            Some(ShapeRejection::PayloadTooLarge { limit_bytes: 1000 })
        );
        let small = RequestShape {
            body_bytes: 500,
            ..big
        };
        assert_eq!(h.shape_rejection("p", "m", &small), None);

        // Сброс провайдера чистит все три признака разом.
        h.clear_provider("p");
        assert_eq!(h.shape_rejection("p", "m", &tools), None);
        assert_eq!(h.shape_rejection("p", "m", &image_no_tools), None);
        assert_eq!(h.shape_rejection("p", "m", &big), None);
    }

    #[test]
    fn request_shape_memory_expires() {
        let h = MemberHealth::with_time_scale(0.0001); // 30 мин → 180 мс
        h.note_images_unsupported("p", "m");
        h.note_tools_rejected("p", "m", 7);
        let shape = RequestShape {
            body_bytes: 10,
            has_images: true,
            tools_hash: Some(7),
        };
        assert!(h.shape_rejection("p", "m", &shape).is_some());
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(
            h.shape_rejection("p", "m", &shape),
            None,
            "истёкшая память не применяется"
        );
    }

    #[test]
    fn retry_after_is_lower_bound_not_ceiling() {
        // Правило docs/README.md: `Retry-After` — нижняя граница. Карантин не
        // может быть короче срока апстрима, но и не режется до него.
        let h = MemberHealth::new();
        // retry-after 5 с при базе 15 с: остаётся 15 с (не 5!).
        assert_eq!(
            h.mark_failure_with_retry_after(
                "p",
                "m",
                MemberFailure::ProviderTransient,
                Some(Duration::from_secs(5))
            ),
            Duration::from_secs(15)
        );
        // retry-after 59 с: карантин не короче 59 с.
        assert_eq!(
            h.mark_failure_with_retry_after(
                "p2",
                "m",
                MemberFailure::ProviderTransient,
                Some(Duration::from_secs(59))
            ),
            Duration::from_secs(59)
        );
        // Абсурдный срок (10 ч) ограничен потолком 15 мин.
        assert_eq!(
            h.mark_failure_with_retry_after(
                "p3",
                "m",
                MemberFailure::ProviderTransient,
                Some(Duration::from_secs(10 * 60 * 60))
            ),
            Duration::from_secs(15 * 60)
        );
        // Без срока — прежнее поведение.
        assert_eq!(
            h.mark_failure("p4", "m", MemberFailure::ProviderTransient),
            Duration::from_secs(15)
        );
    }

    #[test]
    fn class_durations_are_ordered_as_documented() {
        for class in [
            MemberFailure::ModelUnavailable,
            MemberFailure::BadRequest,
            MemberFailure::ProviderTransient,
            MemberFailure::ChannelBusy,
            MemberFailure::KeysExhausted,
        ] {
            assert!(
                class.base() <= class.cap(),
                "{:?}: база не больше потолка",
                class
            );
            assert!(class.factor() >= 1, "{:?}: множитель не меньше 1", class);
            if class.factor() > 1 {
                assert!(class.factor() >= 2, "{:?}: множитель не меньше 2", class);
            }
            assert!(!class.label().is_empty());
        }
    }
}
