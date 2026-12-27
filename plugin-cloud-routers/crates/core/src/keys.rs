//! Классификация отказов апстрима, кулдауны ключей и выбор активного ключа.
//!
//! ## Что здесь и почему
//!
//! Состояние ротации и кулдаунов — **рантайм**, а не конфигурация: см. комментарий
//! в [`crate::config`]. Оно не сериализуется и не выживает перезапуск шлюза.
//! Для пользователя это правильное поведение: перезапустил шлюз — получил свежие
//! ключи, а не «до истечения кулдауна ничего не работает» из вчерашнего состояния.
//!
//! ## Политика отказов (5 корзин)
//!
//! Решение принимается по паре **HTTP-статус + тело ответа**, а не по одному
//! статусу: ноунейм-провайдеры (One-API/New-API) отвечают `403` при нулевом
//! балансе и `429` при дневной квоте, официальные API смешивают временный лимит
//! и `insufficient_quota` в одном `429`.
//!
//! | Корзина | Признаки | Ключ | Что делает шлюз |
//! |---|---|---|---|
//! | [`FailureKind::BadRequest`] | `400/404/413/422/431`, `403` + `content_filter` | здоров | сразу клиенту, без повторов |
//! | [`FailureKind::KeyDead`] | `401`, `403` без content-маркеров | выключается на диске | сразу другой ключ |
//! | [`FailureKind::KeyExhausted`] | `402` (payment required), квота/баланс/дневной лимит (`insufficient_quota`, `spending_limit_exceeded`, `用户额度不足`, `PerDay`, `RPD`…) | длинный карантин | сразу другой ключ; все такие — сразу ошибка |
//! | [`FailureKind::ModelQuotaExhausted`] | `free_tier_limit_reached` («free allowance»): бесплатный тариф одной модели | здоров для остальных моделей | карантин пары «ключ + модель»; сразу другой ключ |
//! | [`FailureKind::KeyRateLimit`] | `429` RPM/TPM без маркеров квоты | кулдаун `max(Retry-After, 60с)` | другой ключ, иначе сон |
//! | [`FailureKind::ProviderTransient`] | `5xx/408/520–524/529`, `upstream_busy`, transport, пустой `200` | короткий кулдаун | failover/backoff |
//! | [`FailureKind::Unknown`] | всё остальное, включая непонятный `429` | эскалация 60с→5м→30м→2ч | другой ключ, затем backoff |
//!
//! ## Fill-first / Primary-sticky
//!
//! Один активный ключ на провайдера. Все запросы идут в него, пока он жив;
//! при отказе активным становится следующий здоровый, и шлюз **не возвращается**
//! на старый после истечения кулдауна — иначе прогретый prompt-cache терялся бы
//! на каждом ходе. Кулдауны при «все спят» **не сбрасываются**: вызывающий код
//! спит по backoff и будит ключ сам (см. `proxy.rs`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::config::{KeyMode, RetryConfig};

/// Тип отказа апстрима и выведенная из него длительность кулдауна.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// Ошибка самого запроса: повтор другим ключом даст тот же ответ.
    BadRequest,
    /// Ключ мёртв: `401`, `403` без content-маркеров, бан/отзыв.
    ///
    /// `402` здесь намеренно нет: payment required означает исчерпанный
    /// баланс/спендинг-лимит, а не отозванный секрет. Такой ключ оживёт
    /// после пополнения или сброса лимита — это [`FailureKind::KeyExhausted`].
    KeyDead,
    /// Кончилась квота/баланс/дневной лимит. Ключ жив, но не заработает сам.
    KeyExhausted,
    /// Голый `429 quota_exceeded` без биллинг/дневных маркеров и без срока от
    /// провайдера (живой случай Intern, 10.12.2026): такой ответ одинаково
    /// означает и исчерпание, и секундный перегруз апстрима/окна TPM. Слепые
    /// 6 ч на первом отказе здесь вредны, поэтому кулдаун эскалируется серией
    /// (60 с → 5 мин → 30 мин → 2 ч → 6 ч, сброс при первом успехе), а
    /// терминальным ключ считается только с третьей ступени. Доказанная
    /// квота (402, биллинг-слова, явный срок) сюда не попадает — она
    /// [`FailureKind::KeyExhausted`].
    QuotaExceededUnhinted,
    /// Квота исчерпана только для конкретной модели (бесплатный тариф `:free`
    /// у tokenharbor: «remove ':free' from the model name … to run on your
    /// plan or balance»). Ключ здоров для других моделей, поэтому карантин —
    /// на пару «ключ + модель», а не на ключ целиком.
    ModelQuotaExhausted,
    /// Временный лимит RPM/TPM. Ключ оживёт после `Retry-After`.
    KeyRateLimit,
    /// Канал/пара «провайдер + модель» занята своими же запросами
    /// (`model_concurrency`, `admission_queue_timeout`, «channel rate limit
    /// reached for model»).
    ///
    /// Это не лимит ключа и не поломка провайдера: лимит на ОДНОВРЕМЕННЫЕ
    /// запросы к модели. Ключ не кулдаунится (иначе все ключи пула упирались
    /// бы в ту же занятость по кругу), карантин участника короткий и без
    /// эскалации, а связка уходит к следующему участнику без ожидания.
    ChannelBusy,
    /// Нестабильность самого провайдера: 5xx/408/529, busy, transport.
    ProviderTransient,
    /// Сама платформа релея отказала до запуска воркера (Vercel
    /// `DEPLOYMENT_DISABLED`: 402 plain-text `Payment required\n\n…`).
    ///
    /// Провайдер не вызывался, ключ не проверялся — виноват релей, не ключ
    /// и не провайдер. Живой случай 10.12.2026: мёртвый Vercel-релей при
    ///писывался ключам как `insufficient_quota` (6 ч карантина, перебор
    /// пула, «виснущее» комбо), владелец сам искал причину. Ключ не
    /// наказывается (в `proxy.rs` ветка классификации пропускает
    /// `mark_failure_for`), пул в запросе не перебирается, в связке — класс
    /// `ProviderTransient` участника (прецедент `CdnBlocked`).
    RelayDown,
    /// Канал заблокирован CDN-защитой (Cloudflare «Attention Required!»,
    /// challenge, `error code: 1010`): 401/403 с HTML-страницей до API.
    ///
    /// Ключ не проверялся и не виноват — виноват транспорт (релей/прокси/IP).
    /// Живой случай 08.12.2026 (foglare): через релей vercel и напрямую — CF
    /// 403 HTML, шлюз считал ключ мёртвым и выключал его навсегда; через
    /// socks5-прокси тот же ключ отвечал 200.
    CdnBlocked,
    /// Модель недоступна у ЭТОГО провайдера (`404 model is unavailable`).
    ///
    /// Не `BadRequest`: запрос валиден, ответ даст только ДРУГОЙ участник
    /// связки. Ключ при этом жив — кулдаун не нужен, выключать нечего.
    ModelUnavailable,
    /// Непонятная ошибка ноунейма. Кулдаун эскалируется по числу провалов.
    Unknown,
}

/// Кулдаун для `401/403`. Ключ дополнительно выключается на диске.
pub const AUTH_COOLDOWN: Duration = Duration::from_secs(3600);
/// Карантин для исчерпанной квоты/баланса. Дольше часа, но не «навсегда»:
/// дневная квота отпускает на следующий день, баланс может пополнить владелец.
pub const EXHAUSTED_COOLDOWN: Duration = Duration::from_secs(6 * 3600);
/// Кулдаун для `5xx`, `408`, транспорта и пустого `200`.
pub const TRANSIENT_COOLDOWN: Duration = Duration::from_secs(15);
/// Кулдаун для CDN-блока (401/403 с HTML-страницей Cloudflare). Дольше
/// transient: блок по отпечатку/IP сам не рассосётся за 15 с, но и не вечен
/// (смена IP/релея, отпускание защиты).
pub const CDN_BLOCK_COOLDOWN: Duration = Duration::from_secs(120);
/// Кулдаун для отказа самой платформы релея (`RelayDown`): деплой мёртв,
/// пока владелец не передеплоит/не сменит релей, но и не вечен — смена
/// релея или оживление проекта отпускают автоматически.
pub const RELAY_DOWN_COOLDOWN: Duration = Duration::from_secs(120);
/// Кулдаун для `429` RPM/TPM без `Retry-After`.
pub const DEFAULT_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(60);
/// Нижняя граница кулдауна RPM/TPM, когда провайдер сам назвал `Retry-After`:
/// короткий срок — сигнал «лимит на секунды», а не повод держать ключ минуту.
/// Без заголовка остаётся [`DEFAULT_RATE_LIMIT_COOLDOWN`].
pub const MIN_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(5);
/// Ступени эскалации неподсказанной квоты (`QuotaExceededUnhinted`) по числу
/// подряд идущих отказов ключа: 1→60 с, 2→5 мин, 3→30 мин, 4→2 ч, 5+→6 ч.
/// Последняя ступень совпадает с жёстким `EXHAUSTED_COOLDOWN`: серия, дошедшая
/// сюда без единого успеха, честно считается исчерпанием. Сброс — первый `200`.
pub const SOFT_QUOTA_COOLDOWN_STEPS: [Duration; 5] = [
    Duration::from_secs(60),
    Duration::from_secs(300),
    Duration::from_secs(1800),
    Duration::from_secs(7200),
    EXHAUSTED_COOLDOWN,
];
/// Ступень серии, начиная с которой мягкая квота считается терминальной:
/// ключ перестаёт маскироваться под «просто занят» для ротации и связки.
pub const SOFT_QUOTA_TERMINAL_STREAK: u32 = 3;
/// Нижняя граница карантина исчерпанной квоты: за минуту квота не вернётся,
/// даже если провайдер прислал абсурдно короткий `Retry-After`.
pub const MIN_QUOTA_COOLDOWN: Duration = Duration::from_secs(60);
/// Потолок карантина квоты: дневная квота не может длиться больше суток.
/// Защита от `retryAfterSeconds` вида «через год» и кривых часов апстрима.
pub const MAX_QUOTA_COOLDOWN: Duration = Duration::from_secs(24 * 3600);
/// Совместимость: «занято» теперь входит в [`FailureKind::ProviderTransient`].
pub const BUSY_COOLDOWN: Duration = Duration::from_secs(5);

/// Коды ошибок в теле ответа, означающие «апстрим занят».
///
/// ## Зачем таблица, а не `if` на провайдера
///
/// Один и тот же смысл («попробуй позже») разные апстримы называют по-разному,
/// и набор меняется без нашего участия. Список — **данные**: новое имя
/// добавляется одной строкой здесь, без правок в `proxy.rs`. Ни один код не
/// привязан к конкретному провайдеру: механизм одинаков для всех.
pub const BUSY_PROVIDER_CODES: &[&str] = &[
    "upstream_busy",
    "service_busy",
    "upstream_overloaded",
    "overloaded_error",
    "engine_overloaded_error",
    "upstream_stream_error",
    "upstream_error",
];

/// Числовые HTTP-коды внутри тела ошибки — тот же смысл «апстрим недоступен».
///
/// Google/Gemini кладёт в кадр ошибки **число**, а не строку:
/// `{"error":{"code":503,"message":"This model is currently experiencing high
/// demand…","status":"UNAVAILABLE"}}`. Пока таблица знала только строковые
/// имена, такой кадр проходил и как «не ошибка по коду», и как «не busy»:
/// живой случай 01.12.2026 — шлюз отдал его клиенту вместо failover.
///
/// Набор — ровно те статусы, которые [`classify_failure`] относит к
/// [`FailureKind::ProviderTransient`]: `408`, `5xx` и облачные `520–524`.
/// `429` здесь нет намеренно: у лимита ключа своя корзина, и «занято» не
/// должно её подменять.
pub const TRANSIENT_STATUS_CODES: &[&str] = &[
    "408", "500", "502", "503", "504", "520", "521", "522", "523", "524", "529",
];

/// gRPC-имена статусов, которыми Google помечает ту же недоступность.
///
/// Второе поле того же кадра: `"status": "UNAVAILABLE"`. Нужно как запасной
/// код, когда `code` отсутствует или нечитаем. Только однозначно временные:
/// `RESOURCE_EXHAUSTED` сюда не входит — он одинаково означает и временный
/// лимит, и исчерпанную квоту (у квоты своя корзина `KeyExhausted`).
pub const TRANSIENT_STATUS_NAMES: &[&str] =
    &["unavailable", "deadline_exceeded", "internal", "aborted"];

/// Маркеры «ключ мёртв / квота исчерпана» в теле ответа.
///
/// Список покрывает живые случаи: New-API (`insufficient_user_quota`,
/// `用户额度不足`), OpenAI (`insufficient_quota`, `credit_balance`),
/// Gemini (`PerDay`, `free_tier_requests`), Anthropic (`credit balance`).
pub const QUOTA_MARKERS: &[&str] = &[
    "insufficient_quota",
    "insufficient_user_quota",
    "credit_balance",
    "credit balance",
    "billing_hard_limit",
    "spend_limit",
    "spending_limit",
    "spending limit",
    // `"quota_exceeded"` здесь намеренно НЕТ (ТЗ спеца 10.12.2026): голый
    // `429 quota_exceeded` без срока и биллинг-слов — не доказанное исчерпание,
    // а кандидат в мягкую эскалацию `QuotaExceededUnhinted`. Он разбирается
    // отдельно (`UNHINTED_QUOTA_CODES`) после проверки биллинг/дневных маркеров.
    "requests_per_day",
    "tokens_per_day",
    "free_tier_requests",
    "perday",
    "per day",
    "daily limit",
    "用户额度不足",
    "余额不足",
];

/// Коды ошибок в теле ответа, означающие «исчерпан бесплатный/дневной лимит
/// именно этой модели». Ключ остаётся рабочим для других моделей, поэтому
/// класс — модельный ([`FailureKind::ModelQuotaExhausted`]).
pub const MODEL_QUOTA_CODES: &[&str] = &[
    "free_tier_limit_reached",
    // LLMTR (07.12.2026): `429 {"type":"rate_limit_error","details":{"reason":
    // "free_quota_exhausted","resetAt":"2026-12-08T15:56:07Z",
    // "retryAfterSeconds":76353}}`. `reason` лежит глубже `type`, а `type`
    // (`rate_limit_error`) защищает от квотных маркеров — без явного кода
    // дневная квота жила как минутный лимит ключа.
    "free_quota_exhausted",
    // OpenRouter (09.12.2026): `metadata.limit_source`. Дневная квота :free-
    // моделей аккаунта — модельная, а не «ключ исчерпан»: платные и
    // освобождённые эндпоинты того же ключа продолжают работать.
    "openrouter_free_tier_daily",
];

/// Текстовые маркеры той же корзины — запасной путь, когда кода в теле нет.
pub const MODEL_QUOTA_MARKERS: &[&str] = &[
    "free allowance",
    "free_tier_limit_reached",
    // sandbase (07.12.2026): «Free model daily limit reached: … allows 200
    // requests per day (UTC)». Кода в теле нет — только текст; маркер уже, чем
    // общий `daily limit`, чтобы квоту всего аккаунта по-прежнему ловила
    // корзина `KeyExhausted`.
    "free model daily limit",
    "free_quota_exhausted",
    // Google/Gemini (08.12.2026): 429 «Quota exceeded … free_tier_input_token_count»
    // / `generate_content_free_tier…` — дневная квота бесплатного тарифа
    // модели, а не минутный RPM. Без маркера ключ ротировался каждые 60 с,
    // хотя квота не вернётся до сброса.
    "free_tier_input_token_count",
    "generate_content_free_tier",
    // OpenRouter (09.12.2026): живой 429 «Rate limit exceeded:
    // free-models-per-day-high-balance … requests per day». В самой фразе
    // дефис (`per-day`), поэтому общего маркера `per day` мало — без явной
    // строки квота `:free`-модели читалась как исчерпанный КЛЮЧ (карантин
    // гасил и платные модели того же аккаунта до полуночи UTC).
    "free-models-per-day",
    // infron (09.12.2026, разбор спеца B10): 403 «This model requires team
    // balance». Это нехватка денег на аккаунте под конкретную модель, ключ жив
    // — `KeyDead` выключал бы рабочий ключ на диске.
    "requires team balance",
    // infron (10.12.2026, ТЗ спеца): 429 «Free model requires account balance
    // greater than $4.999999» — free-модели недоступны при балансе < $5; ключ
    // жив, квота именно :free. Без маркера уводило в `KeyExhausted` (6 ч без
    // проверки) вместо модельной квоты до 00:00 UTC.
    "requires account balance",
    // llmtr (09.12.2026, B10): 403 «anti-bot check failed» — защита провайдера
    // отдаёт отказ на уровне канала, ключ не виноват.
    "anti-bot check",
];

/// Коды «голой» квоты без доказательств биллинга: `429` с таким кодом и без
/// срока/маркеров — мягкая эскалация (`QuotaExceededUnhinted`), а не слепые 6 ч.
/// Intern (10.12.2026): 201-байтный `quota_exceeded` отпускает за 8–11 с —
/// это перегруз канала/окна, а не смерть аккаунта.
pub const UNHINTED_QUOTA_CODES: &[&str] = &["quota_exceeded"];

/// Коды ошибок в теле ответа, означающие «исчерпана квота/баланс ключа».
pub const KEY_QUOTA_CODES: &[&str] = &[
    "insufficient_quota",
    "insufficient_user_quota",
    "free_tier_requests",
    // LLMTR: `402 {"code":"spending_limit_exceeded","message":"This API key's
    // spending limit has been reached"}`. Без этого кода 402 базово попадал
    // в KeyDead и ключ выключался навсегда, хотя он жив и ждёт сброса лимита.
    "spending_limit_exceeded",
];

/// Коды «лимит исчерпан не нашим ключом, а общим пулом провайдера».
///
/// OpenRouter (18.12.2026, ТЗ спеца): `429` с
/// `metadata.limit_source = "upstream_provider_shared_pool"` — перегружен
/// бесплатный пул апстрима (Decart). Ключ жив, другие модели того же ключа
/// работают: это [`FailureKind::ProviderTransient`], а не лимит ключа.
pub const SHARED_POOL_CODES: &[&str] = &["upstream_provider_shared_pool"];

/// Коды временного лимита RPM/TPM — точное совпадение, без текста.
pub const RATE_LIMIT_CODES: &[&str] = &[
    "rate_limit_exceeded",
    "rate_limit_error",
    "rate_limit",
    "too_many_requests",
    // dahl: `parallel_key_limit` — лимит одновременных запросов НА КЛЮЧ.
    // Лечится сменой ключа, а не ожиданием занятости модели.
    "parallel_key_limit",
    // OpenRouter (09.12.2026): `metadata.limit_source` минутного лимита
    // :free-моделей. Это RPM аккаунта — лечится ротацией ключа/повтором.
    "openrouter_free_tier_per_minute",
    // infron (10.12.2026, ТЗ спеца): всплеск TPM аккаунта — минутный лимит
    // скорости, а не исчерпание квоты; лечится паузой/ротацией ключа.
    "tpm_rate_limit_exceeded",
];

/// Коды «занята сама модель / очередь к ней», а не лимит ключа.
///
/// dahl: `model_concurrency`; openrouter: `admission_queue_timeout`. Такой
/// `429` лечится повтором, а не ротацией: все ключи упрутся в ту же занятость
/// модели, а каждый кулдаун ключа лишь расширяет простой.
pub const MODEL_BUSY_CODES: &[&str] = &["model_concurrency", "admission_queue_timeout"];

/// Маркеры «временный лимит скорости» для `429`.
pub const RATE_LIMIT_MARKERS: &[&str] = &[
    "rate_limit",
    "rate limit",
    "too_many_requests",
    "too many requests",
    "requests per min",
    "tokens per min",
    "slow_down",
    "resource_exhausted",
    // infron (10.12.2026, ТЗ спеца): «Request rate increased too quickly» —
    // per-account rate limit из официальной доки. Без маркера падал в
    // `Unknown`/`ProviderTransient` вместо минутной паузы ключа.
    "request rate increased",
    // OpenRouter (18.12.2026, ТЗ спеца): «z-ai/glm-5.3:free is temporarily
    // rate-limited upstream» — дефис, поэтому `rate limit` не совпадал и
    // 429 без слова `overloaded` падал в `Unknown` (бан всего ключа 60 с–2 ч).
    "rate-limited",
];

/// Маркеры «занят/перегружен» для `429`.
pub const BUSY_MARKERS: &[&str] = &[
    "upstream_busy",
    "service is busy",
    "overloaded",
    "try again",
    "service_unavailable",
];

/// Маркеры занятости **модели или очереди к ней** — повтор лечит, ротация нет.
///
/// intern: `Channel rate limit reached for model …`; dahl: `model_concurrency`
/// (иногда только текстом, без кода). Список узкий намеренно: общий
/// `rate limit` остаётся лимитом ключа и лечится его сменой.
pub const MODEL_BUSY_MARKERS: &[&str] = &[
    "channel rate limit reached for model",
    "model_concurrency",
    "model concurrency",
    "admission_queue_timeout",
    "concurrency capacity",
];

/// Маркеры «отказ из-за контента»: `403` с таким телом — ошибка запроса
/// (ключ здоров), а не мёртвый ключ.
pub const CONTENT_FILTER_MARKERS: &[&str] =
    &["content_filter", "content_blocked", "safety", "policy"];

/// Маркеры HTML-страницы CDN-защиты (Cloudflare и подобных): интерстишиал
/// «до API», а не ответ LLM-сервиса. Регистр не важен (тело сравнивается
/// в lower-case).
pub const CDN_BLOCK_MARKERS: &[&str] = &[
    "cloudflare",
    "attention required",
    "just a moment",
    "challenge-platform",
    "cf-error-details",
    // Точные коды Cloudflare. Короткий `error code: 10` ловил и 1000-серию
    // целиком, и посторонний текст с «10» (ложные CdnBlocked).
    "error code: 1010",
    "error code: 1020",
    "/cdn-cgi/",
    "cf-ray",
];

/// Сколько байт тела смотреть в [`is_cdn_block_page`]: интерстишиал CDN —
/// короткая HTML-страница, а тело в сотни килобайт (стрим ошибки, дамп)
/// незачем переводить в lower-case целиком.
const CDN_BLOCK_BODY_LIMIT: usize = 32 * 1024;

/// Коды «модель снята/не существует» — точное совпадение, без текста.
///
/// infron (18.12.2026, ТЗ спеца): `404 {"code":"model_deprecated", …}` не
/// попадал в маркеры (`model has been deprecated` — другая фраза), уходил в
/// `BadRequest` и в связке считался `Neutral`: 335 холостых запросов на
/// мёртвую модель. Код однозначен — модель недоступна у провайдера.
pub const MODEL_UNAVAILABLE_CODES: &[&str] = &[
    "model_deprecated",
    "model_unavailable",
    "model_not_found",
    "model_not_supported",
    "decommissioned",
];

/// Маркеры «модель недоступна у ЭТОГО провайдера» (404/400 с телом).
///
/// Это не ошибка запроса: клиент прислал валидное имя модели из связки, а
/// провайдер её больше не обслуживает — снял с бесплатного тарифа, переименовал,
/// выкатил не ту ревизию. Для клиента такой ответ фатален (`retryable:false`),
/// хотя для связки это ровно тот случай, ради которого связка существует:
/// следующий участник работает с другой моделью того же качества.
///
/// Поэтому класс `FailureKind::ModelUnavailable` отдельный, а не `BadRequest`:
/// `BadRequest` означает «повтор где угодно даст тот же ответ», а здесь
/// повтор у ДРУГОГО участника даёт ответ.
pub const MODEL_UNAVAILABLE_MARKERS: &[&str] = &[
    "model is unavailable",
    "model unavailable",
    "model not found",
    "model_not_found",
    "no such model",
    "unknown model",
    "model does not exist",
    "model_not_supported",
    "model is not supported",
    "invalid model",
    "decommissioned",
    "model has been deprecated",
    // infron (18.12.2026): `404 Model deprecated … (sunset 2026-12-15)` —
    // без дефиса и без `has been`, поэтому прежний маркер не срабатывал.
    "model deprecated",
    "model_deprecated",
    "модель недоступна",
    "модель не найдена",
];

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

fn contains_extra(haystack: &str, extra: &[String]) -> bool {
    extra.iter().any(|n| {
        let n = n.trim();
        !n.is_empty() && haystack.contains(n)
    })
}

/// Корень JSON-ответа с ошибкой: разворачивает массив верхнего уровня
/// вида `[{"error": {...}}]` (Google/Gemini), иначе возвращает сам `value`.
pub fn error_root_ref(value: &serde_json::Value) -> &serde_json::Value {
    value
        .as_array()
        .and_then(|arr| arr.first())
        .unwrap_or(value)
}

/// Коды ошибок из тела ответа: `error.code`, `error.type`, затем top-level
/// `code`/`type`. Нижний регистр, без краевых пробелов, без повторов.
/// Не-JSON и тела >64 КБ не парсим: остаётся текстовый fallback.
fn body_error_codes(body: &str) -> Vec<String> {
    if body.len() > 64 * 1024 {
        return Vec::new();
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let mut codes = Vec::new();
    let root = error_root_ref(&value);
    let error = root.get("error");
    for source in [error, Some(root)] {
        let Some(obj) = source.and_then(|s| s.as_object()) else {
            continue;
        };
        for field in ["code", "type", "reason"] {
            if let Some(code) = obj.get(field).and_then(|v| v.as_str()) {
                let code = code.trim().to_ascii_lowercase();
                if !code.is_empty() && !codes.contains(&code) {
                    codes.push(code);
                }
            }
        }
        // LLMTR кладёт причину глубже: `error.details.reason`. Без этого
        // `type:"rate_limit_error"` выигрывал у дневной квоты, и ключ получал
        // часовой кулдаун вместо модельного карантина.
        if let Some(code) = obj
            .get("details")
            .and_then(|d| d.as_object())
            .and_then(|d| d.get("reason"))
            .and_then(|v| v.as_str())
        {
            let code = code.trim().to_ascii_lowercase();
            if !code.is_empty() && !codes.contains(&code) {
                codes.push(code);
            }
        }
        // OpenRouter: настоящая причина отказа провайдера лежит в
        // `error.metadata.provider_error_code`, а `error.code` — общий 429.
        // Без этого код `model_concurrency`/`admission_queue_timeout` не
        // доходил до классификатора.
        if let Some(code) = obj
            .get("metadata")
            .and_then(|m| m.as_object())
            .and_then(|m| m.get("provider_error_code"))
            .and_then(|v| v.as_str())
        {
            let code = code.trim().to_ascii_lowercase();
            if !code.is_empty() && !codes.contains(&code) {
                codes.push(code);
            }
        }
        // OpenRouter: `metadata.limit_source` называет, ЧЕЙ лимит исчерпан
        // (`openrouter_free_tier_daily` / `…_per_minute`). Без него оба кода
        // не доходили до классификатора и дневная квота `:free`-модели
        // гасила ключ целиком (09.12.2026).
        if let Some(code) = obj
            .get("metadata")
            .and_then(|m| m.as_object())
            .and_then(|m| m.get("limit_source"))
            .and_then(|v| v.as_str())
        {
            let code = code.trim().to_ascii_lowercase();
            if !code.is_empty() && !codes.contains(&code) {
                codes.push(code);
            }
        }
    }
    codes
}

/// Метаданные отказа из тела: чей лимит исчерпан и какой код назвал
/// провайдер. SSOT для диагностики — `proxy.rs` не парсит тело второй раз
/// (18.12.2026, ТЗ спеца: `log_4xx_diagnostic` не видел `limit_source`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorBodyMeta {
    /// `error.metadata.provider_error_code` — настоящая причина отказа
    /// апстрима (например, `overloaded` у OpenRouter/Decart).
    pub provider_error_code: Option<String>,
    /// `error.metadata.limit_source` — чей лимит исчерпан
    /// (`upstream_provider_shared_pool`, `openrouter_free_tier_daily`, …).
    pub limit_source: Option<String>,
    /// `QuotaFailure.violations[0].quotaId` — идентификатор квоты Google
    /// (`GenerateContentInputTokensPerModelPerMinute-FreeTier` и т.п.) для
    /// честной диагностики 4xx без повторного разбора тела.
    pub quota_id: Option<String>,
}

/// Вытащить [`ErrorBodyMeta`] из тела ответа. Тела >64 КБ и не-JSON не
/// парсим — те же границы, что у [`body_error_codes`].
pub fn extract_error_meta(body: &str) -> ErrorBodyMeta {
    if body.len() > 64 * 1024 {
        return ErrorBodyMeta::default();
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return ErrorBodyMeta::default();
    };
    let mut meta = ErrorBodyMeta::default();
    let root = error_root_ref(&value);
    for source in [root.get("error"), Some(root)] {
        let Some(obj) = source.and_then(|s| s.as_object()) else {
            continue;
        };
        let Some(metadata) = obj.get("metadata").and_then(|m| m.as_object()) else {
            continue;
        };
        let field = |name: &str| {
            metadata
                .get(name)
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
        };
        if meta.provider_error_code.is_none() {
            meta.provider_error_code = field("provider_error_code");
        }
        if meta.limit_source.is_none() {
            meta.limit_source = field("limit_source");
        }
    }
    if meta.quota_id.is_none() {
        if let Some(details) = root.pointer("/error/details").and_then(|d| d.as_array()) {
            'outer: for detail in details {
                let is_quota = detail
                    .get("@type")
                    .and_then(|v| v.as_str())
                    .is_some_and(|t| t.ends_with("google.rpc.QuotaFailure"));
                if !is_quota {
                    continue;
                }
                if let Some(violations) = detail.get("violations").and_then(|v| v.as_array()) {
                    for violation in violations {
                        if let Some(quota_id) = violation.get("quotaId").and_then(|v| v.as_str()) {
                            let quota_id = quota_id.trim();
                            if !quota_id.is_empty() {
                                meta.quota_id = Some(quota_id.to_string());
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
    }
    meta
}

/// Классифицировать Google `google.rpc.QuotaFailure`: минутный лимит
/// (`PerMinute`) — временный `KeyRateLimit`, дневная квота (`PerDay`) —
/// `ModelQuotaExhausted`. Если нарушений несколько, побеждает самое жёсткое
/// (любое дневное). Тела >64 КБ и не-JSON не парсим.
fn google_quota_failure_kind(body: &str) -> Option<FailureKind> {
    if body.len() > 64 * 1024 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let root = error_root_ref(&value);
    let details = root.pointer("/error/details")?.as_array()?;
    let mut saw_violation = false;
    let mut any_daily = false;
    let mut all_minute = true;
    for detail in details {
        let is_quota = detail
            .get("@type")
            .and_then(|v| v.as_str())
            .is_some_and(|t| t.ends_with("google.rpc.QuotaFailure"));
        if !is_quota {
            continue;
        }
        let Some(violations) = detail.get("violations").and_then(|v| v.as_array()) else {
            continue;
        };
        for violation in violations {
            saw_violation = true;
            let mut text = String::new();
            for field in ["quotaId", "quotaMetric"] {
                if let Some(s) = violation.get(field).and_then(|v| v.as_str()) {
                    text.push(' ');
                    text.push_str(&s.to_ascii_lowercase());
                }
            }
            let is_daily = contains_any(&text, &["perday", "per_day", "per day", "daily"]);
            let is_minute = contains_any(
                &text,
                &["perminute", "per_minute", "per minute", "tpm", "rpm"],
            );
            any_daily |= is_daily;
            all_minute &= is_minute;
        }
    }
    if !saw_violation {
        return None;
    }
    if any_daily {
        Some(FailureKind::ModelQuotaExhausted)
    } else if all_minute {
        Some(FailureKind::KeyRateLimit)
    } else {
        None
    }
}

/// Классифицировать HTTP-статус ответа апстрима.
///
/// `529` — «апстрим перегружен» (Anthropic и совместимые). Ошибка «занято»
/// чаще приходит внутри SSE при `200` — см. [`busy_kind_for_code`].
///
/// `None` — ответ успешный (2xx) или 3xx: классифицировать нечего.
pub fn classify_failure(status: u16) -> Option<FailureKind> {
    match status {
        200..=399 => None,
        401 => Some(FailureKind::KeyDead),
        // 402 Payment Required — это кончился баланс/спендинг-лимит, а не
        // отозванный секрет. Ключ оживёт после пополнения/сброса лимита,
        // поэтому корзина — KeyExhausted (карантин), без выключения на диске.
        402 => Some(FailureKind::KeyExhausted),
        403 => Some(FailureKind::KeyDead),
        408 => Some(FailureKind::ProviderTransient),
        429 => Some(FailureKind::KeyRateLimit),
        // Прочие 4xx (400/404/413/422/431 и остальные) — ошибка запроса:
        // повтор у того же участника даст тот же ответ. Точные коды
        // (`404 model_deprecated` и т.п.) уточняет `classify_with_retry_after`.
        400..=499 => Some(FailureKind::BadRequest),
        // 5xx, включая 529 «апстрим перегружен» (Anthropic и совместимые).
        500..=599 => Some(FailureKind::ProviderTransient),
        _ => Some(FailureKind::Unknown),
    }
}

/// Классифицировать отказ по статусу **и телу** (5 корзин).
///
/// `busy_extra` — коды «занято» из конфига провайдера
/// ([`crate::config::ProviderConfig::busy_error_codes`]), `quota_extra` —
/// пользовательские фразы «квота кончилась» из [`RetryConfig`].
pub fn classify_failure_with_body(
    status: u16,
    body: &str,
    busy_extra: &[String],
    quota_extra: &[String],
) -> Option<FailureKind> {
    classify_with_retry_after(status, body, busy_extra, quota_extra, None)
}

/// Классификация отказа с учётом срока, который уже назвал апстрим (заголовок).
///
/// Срок обязателен классификатору: голый `429 quota_exceeded` со сроком
/// (`Retry-After`/`X-RateLimit-Reset`) — доказанная квота, без срока и без
/// биллинг/дневных маркеров — мягкая эскалация (ТЗ спеца 10.12.2026). Без
/// этого знания вызывающий (`proxy.rs`) не мог отличить «провайдер назвал
/// срок» от «шлюз взял дефолт», и оба пути вели к слепым 6 ч.
pub fn classify_with_retry_after(
    status: u16,
    body: &str,
    busy_extra: &[String],
    quota_extra: &[String],
    retry_after: Option<Duration>,
) -> Option<FailureKind> {
    classify_with_retry_after_via_relay(
        status,
        body,
        busy_extra,
        quota_extra,
        retry_after,
        false,
    )
}

/// То же, что [`classify_with_retry_after`], но с знанием, шёл ли запрос через
/// релей. Маркеры самого воркера релея (`missing or invalid x-relay-token`,
/// `relay is not configured`) считаются отказом релея ТОЛЬКО на relay-маршруте:
/// тот же текст от прямого провайдера — настоящий отказ ключа/провайдера.
pub fn classify_with_retry_after_via_relay(
    status: u16,
    body: &str,
    busy_extra: &[String],
    quota_extra: &[String],
    retry_after: Option<Duration>,
    via_relay: bool,
) -> Option<FailureKind> {
    let base = classify_failure(status)?;
    let lower = body.to_lowercase();

    // CDN-интерстишиал раньше кодов квоты: 401/403 с HTML-страницей Cloudflare
    // означает блокировку канала ДО API — ключ не проверялся, и никакие
    // маркеры из HTML извлекать нельзя (foglare, 08.12.2026).
    if is_cdn_block_page(status, body) {
        return Some(FailureKind::CdnBlocked);
    }

    // Отказ самой платформы релея раньше кодов квоты: Vercel отвечает
    // plain-text `Payment required\n\nDEPLOYMENT_DISABLED…` (402) ДО запуска
    // воркера — провайдер не вызывался, и базовый класс 402 → KeyExhausted
    // вешал на ключ чужую вину (10.12.2026, живой дамп: 44 случая по всем
    // провайдерам разом).
    if is_relay_platform_failure_via_relay(status, body, via_relay) {
        return Some(FailureKind::RelayDown);
    }

    let _ = &lower;

    // Точные коды — раньше текста: провайдер может упомянуть «quota» в
    // сообщении о временном лимите (и наоборот), а код однозначен. Квотные
    // коды имеют приоритет при любом статусе — как и текстовые квотные маркеры
    // ниже (`429 insufficient_quota`, `400 credit balance`).
    let codes = body_error_codes(body);
    // Общий пул провайдера (OpenRouter/Decart, 18.12.2026): лимит исчерпан не
    // нашим ключом, а бесплатным пулом апстрима. Ключ жив, другие модели того
    // же ключа работают — это transient, а не лимит ключа.
    if matches!(
        base,
        FailureKind::KeyRateLimit | FailureKind::ProviderTransient
    ) && codes
        .iter()
        .any(|c| SHARED_POOL_CODES.contains(&c.as_str()))
    {
        return Some(FailureKind::ProviderTransient);
    }
    if codes
        .iter()
        .any(|c| MODEL_QUOTA_CODES.contains(&c.as_str()))
    {
        return Some(FailureKind::ModelQuotaExhausted);
    }
    if codes.iter().any(|c| KEY_QUOTA_CODES.contains(&c.as_str())) {
        return Some(FailureKind::KeyExhausted);
    }
    // Google QuotaFailure различает окна явно: `PerMinute` — временный лимит
    // ключа (ротация/короткий кулдаун), `PerDay` — дневная квота модели.
    // Структура важнее текста: `generate_content_free_tier*` встречается в
    // обоих окнах и без этого давал ложный 6-часовой карантин минутному TPM.
    if base == FailureKind::KeyRateLimit {
        if let Some(kind) = google_quota_failure_kind(body) {
            return Some(kind);
        }
    }
    // Занятость модели/очереди — transient, даже если в тексте есть
    // `rate limit` (dahl добавляет его к `model_concurrency`). Проверяется до
    // текстового fallback и `rate_code`: иначе явный код занятости проигрывал
    // бы общему `rate_limit_error` и превращался в ротацию ключей.
    let model_busy = base == FailureKind::KeyRateLimit
        && (codes.iter().any(|c| MODEL_BUSY_CODES.contains(&c.as_str()))
            || contains_any(&lower, MODEL_BUSY_MARKERS));
    if model_busy {
        return Some(FailureKind::ChannelBusy);
    }
    // Текстовый fallback Google TPM, если структурированных details нет:
    // явный минутный лимит без дневных маркеров — `KeyRateLimit`.
    if base == FailureKind::KeyRateLimit
        && contains_any(
            &lower,
            &["per minute", "tokens per min", "requests per min"],
        )
        && !contains_any(&lower, &["perday", "per day", "per-day", "daily"])
    {
        return Some(FailureKind::KeyRateLimit);
    }
    // Голый `quota_exceeded` — только после доказанной квоты выше: явный срок
    // от апстрима или пользовательский квотный маркер превращают его в жёсткую
    // квоту; без них это мягкая эскалация, а не слепые 6 ч (Intern, 10.12.2026).
    if codes
        .iter()
        .any(|c| UNHINTED_QUOTA_CODES.contains(&c.as_str()))
        && (retry_after.is_some()
            || retry_after_from_body(body).is_some()
            || contains_extra(&lower, quota_extra))
    {
        return Some(FailureKind::KeyExhausted);
    }
    // Известный rate-код защищает от общих квотных слов в тексте: базовый
    // класс 429 уже `KeyRateLimit`, и «daily quota» в сообщении не должен его
    // подменять. Но конкретная квота МОДЕЛИ (`free_tier_input_token_count`,
    // «free model daily limit») важнее общего rate-кода: Google присылает её
    // вместе с `rate_limit_exceeded`, и это дневная квота, а не минутный RPM.
    // `generate_content_free_tier*` остаётся запасным маркером для обоих окон
    // (структурированный QuotaFailure и явный «per minute» проверены выше).
    if contains_any(&lower, MODEL_QUOTA_MARKERS) {
        return Some(FailureKind::ModelQuotaExhausted);
    }
    let rate_code = base == FailureKind::KeyRateLimit
        && codes.iter().any(|c| RATE_LIMIT_CODES.contains(&c.as_str()));
    if !rate_code && (contains_any(&lower, QUOTA_MARKERS) || contains_extra(&lower, quota_extra)) {
        return Some(FailureKind::KeyExhausted);
    }
    // Текстовый `quota_exceeded` без биллинга/маркеров/срока — в ту же мягкую
    // корзину, что и кодовый (текст может прийти без поля `code`).
    if base == FailureKind::KeyRateLimit
        && !rate_code
        && retry_after.is_none()
        && retry_after_from_body(body).is_none()
        && contains_any(&lower, UNHINTED_QUOTA_CODES)
    {
        return Some(FailureKind::QuotaExceededUnhinted);
    }
    if rate_code {
        return Some(FailureKind::KeyRateLimit);
    }

    // 403 с content-фильтром — ошибка запроса, а не мёртвый ключ: апстрим
    // отказался обрабатывать контент, ключ при этом здоров. Проверяется
    // ДО match: для 403 базовый класс — KeyDead, и без этой ветки маркеры
    // тела до content-фильтра не доходили.
    if status == 403 && contains_any(&lower, CONTENT_FILTER_MARKERS) {
        return Some(FailureKind::BadRequest);
    }

    // Модель недоступна у этого провайдера (`404 model is unavailable`):
    // запрос валиден, ключ жив — ответ даст только другой участник связки.
    // Условие — базовый класс `BadRequest`: тот же текст в 5xx означает
    // «сервис временно без модели» (лечится ожиданием), а в 429 — лимит.
    // Точные коды (`model_deprecated` и т.п.) проверяются раньше текста:
    // провайдер может назвать код без человеческой фразы.
    if base == FailureKind::BadRequest
        && (codes
            .iter()
            .any(|c| MODEL_UNAVAILABLE_CODES.contains(&c.as_str()))
            || contains_any(&lower, MODEL_UNAVAILABLE_MARKERS))
    {
        return Some(FailureKind::ModelUnavailable);
    }

    match base {
        FailureKind::BadRequest => Some(FailureKind::BadRequest),
        FailureKind::KeyDead => {
            // 401 — мёртвая учётка; 403 без content-маркеров — доступ запрещён
            // (ключ мёртв либо заблокирован провайдером). 402 сюда не попадает:
            // базовый класс для него — KeyExhausted (см. `classify_failure`).
            Some(FailureKind::KeyDead)
        }
        FailureKind::KeyRateLimit => {
            if contains_any(&lower, BUSY_MARKERS) || contains_extra(&lower, busy_extra) {
                Some(FailureKind::ProviderTransient)
            } else if contains_any(&lower, RATE_LIMIT_MARKERS) {
                Some(FailureKind::KeyRateLimit)
            } else if body.trim().is_empty() {
                // Пустой 429: ноунейм не объяснил причину — корзина Unknown,
                // чтобы эскалация кулдауна остановила долбёжку мёртвого ключа.
                Some(FailureKind::Unknown)
            } else {
                Some(FailureKind::Unknown)
            }
        }
        FailureKind::ProviderTransient => Some(FailureKind::ProviderTransient),
        FailureKind::Unknown => Some(FailureKind::Unknown),
        other => Some(other),
    }
}

/// Тело — отказ CDN-защиты (Cloudflare и подобных)?
///
/// Признаки: статус 401/403 и либо HTML-интерстишиал с маркером защиты, либо
/// точная JSON-форма отказа Cloudflare `Access denied by security policy`.
/// Оба ответа приходят ДО API — ключ не проверялся, и «мёртвым» его считать
/// нельзя. Одного слова `policy` в произвольном JSON недостаточно: это может
/// быть настоящий content-filter провайдера.
pub fn is_cdn_block_page(status: u16, body: &str) -> bool {
    if !matches!(status, 401 | 403) {
        return false;
    }
    let trimmed = body.trim_start();
    let cloudflare_access_denied = trimmed.starts_with('{')
        && serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .is_some_and(|value| {
                value["success"].as_bool() == Some(false)
                    && value["error"].as_str().is_some_and(|error| {
                        error
                            .trim()
                            .eq_ignore_ascii_case("Access denied by security policy.")
                    })
            });
    if !trimmed.starts_with('<') && !cloudflare_access_denied {
        return false;
    }
    if cloudflare_access_denied {
        return true;
    }
    // Смотрим только начало тела: маркеры интерстишиала живут в <head>/первом
    // экране, а `to_lowercase()` на мегабайтном HTML — лишняя аллокация на
    // каждом 401/403. Границу UTF-8 не разрываем.
    let mut cap = body.len().min(CDN_BLOCK_BODY_LIMIT);
    while cap > 0 && !body.is_char_boundary(cap) {
        cap -= 1;
    }
    let lower = body[..cap].to_lowercase();
    contains_any(&lower, CDN_BLOCK_MARKERS)
}

/// Маркеры отказа самой платформы релея до запуска воркера.
///
/// Vercel на отключённый деплой отвечает не-JSON plain-text:
/// `Payment required\n\nDEPLOYMENT_DISABLED\n\narn1::…` (402). Провайдеры
/// отвечают JSON — поэтому не-JSON + этот маркер однозначно означает
/// «воркер релея не стартовал», а не квоту/баланс ключа.
pub const RELAY_DOWN_MARKERS: &[&str] = &["deployment_disabled"];

/// Маркеры отказа САМОГО ВОРКЕРА релея (наши `relay-worker.js`): секрет не
/// совпал (401) или в окружении воркера нет `RELAY_TOKEN` (503). Это отказ
/// канала, а не ключа провайдера — ключ не проверялся и не должен выключаться.
pub const RELAY_WORKER_DOWN_MARKERS: &[&str] = &[
    "missing or invalid x-relay-token",
    "relay is not configured",
];

/// Request id края Vercel: `fra1::1797746848-…`, `arn1::wvftb-…` — регион
/// (3 строчные латинские буквы + цифры) и `::`. Такой id ставит только край
/// Vercel; ни OpenRouter, ни другие провайдеры его не выдают.
fn is_vercel_edge_id(id: &str) -> bool {
    let Some((region, rest)) = id.split_once("::") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let bytes = region.as_bytes();
    let letters = bytes.iter().take_while(|b| b.is_ascii_lowercase()).count();
    letters == 3 && bytes.len() > 3 && bytes[3..].iter().all(|b| b.is_ascii_digit())
}

/// JSON-отказ края Vercel: `{"error":{"code":"403","message":"Forbidden",
/// "id":"fra1::…"}}`. Живой случай 20.12.2026: deployment protection
/// отвечает так ДО запуска воркера — провайдер не вызывался, ключ не
/// проверялся, а классификатор 403 → KeyDead выключал живой ключ навсегда.
fn is_vercel_edge_json_failure(trimmed: &str, status: u16) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return false;
    };
    let Some(error) = value.get("error") else {
        return false;
    };
    let edge_id = error
        .get("id")
        .and_then(|id| id.as_str())
        .is_some_and(is_vercel_edge_id);
    if !edge_id {
        return false;
    }
    // Одного id мало: провайдер мог вернуть собственное поле id, похожее на
    // Vercel. Требуем, чтобы `error.code` совпадал со статусом ответа либо был
    // известным кодом края Vercel (20.12.2026: `{"code":"403",...}`).
    let code = error.get("code");
    let matches_status = code
        .and_then(|c| c.as_str())
        .is_some_and(|c| c.trim() == status.to_string())
        || code
            .and_then(|c| c.as_u64())
            .is_some_and(|c| c == u64::from(status));
    let vercel_code = code
        .and_then(|c| c.as_str())
        .map(|c| c.trim().to_ascii_lowercase())
        .is_some_and(|c| {
            matches!(
                c.as_str(),
                "deployment_disabled"
                    | "deployment_not_found"
                    | "forbidden"
                    | "payment_required"
            )
        });
    matches_status || vercel_code
}

/// Тело — отказ самой платформы релея (Vercel `DEPLOYMENT_DISABLED` или
/// JSON-403 края)?
///
/// Признаки: статус ошибки (4xx/5xx) и одно из двух:
/// - plain-text с маркером отключённого деплоя (`DEPLOYMENT_DISABLED`);
/// - JSON с `error.id` вида `fra1::…` — request id края Vercel.
///
/// Оба означают, что запрос не дошёл до провайдера — ключ не проверялся,
/// и наказывать его нельзя.
///
/// Узкий детект намеренно: настоящий `402` с балансом у провайдера —
/// JSON с кодом и без Vercel-id, и он сюда не попадает (проверено тестом).
/// [`is_relay_platform_failure_via_relay`] для legacy-вызовов, где маршрут
/// заранее известен как relay (прямые вызовы классифицируют через
/// [`classify_with_retry_after_via_relay`] и `via_relay = false`).
pub fn is_relay_platform_failure(status: u16, body: &str) -> bool {
    is_relay_platform_failure_via_relay(status, body, true)
}

/// [`is_relay_platform_failure`] с признаком relay-маршрута: признаки
/// платформы релея (Vercel plain-text/JSON края и маркеры воркера
/// [`RELAY_WORKER_DOWN_MARKERS`]) учитываются только когда запрос реально шёл
/// через релей. На прямом запросе тот же текст — отказ провайдера/ключа.
pub fn is_relay_platform_failure_via_relay(status: u16, body: &str, via_relay: bool) -> bool {
    if !via_relay || !(400..600).contains(&status) {
        return false;
    }
    let trimmed = body.trim_start();
    if trimmed.starts_with('{') {
        // JSON провайдера — только если это формат края Vercel.
        if is_vercel_edge_json_failure(trimmed, status) {
            return true;
        }
        // Ответ воркера релея (401/503 с его текстом).
        let lower = body.to_lowercase();
        return contains_any(&lower, RELAY_WORKER_DOWN_MARKERS);
    }
    if trimmed.starts_with('<') {
        // HTML (CDN) — не plain-text платформы релея.
        return false;
    }
    // Смотрим только начало тела, как в `is_cdn_block_page`: маркер стоит
    // в первых строках, а `to_lowercase()` на мегабайтах — лишняя работа.
    let mut cap = body.len().min(CDN_BLOCK_BODY_LIMIT);
    while cap > 0 && !body.is_char_boundary(cap) {
        cap -= 1;
    }
    let lower = body[..cap].to_lowercase();
    contains_any(&lower, RELAY_DOWN_MARKERS)
        || contains_any(&lower, RELAY_WORKER_DOWN_MARKERS)
}

/// Классифицировать код ошибки из тела ответа как «апстрим занят».
///
/// Сравнение без учёта регистра и краевых пробелов. `None` — код не про
/// занятость (или кода нет), вызывающий решает сам.
pub fn busy_kind_for_code(code: &str, extra: &[String]) -> Option<FailureKind> {
    let code = code.trim();
    if code.is_empty() {
        return None;
    }
    let known = BUSY_PROVIDER_CODES
        .iter()
        .any(|c| c.eq_ignore_ascii_case(code))
        || TRANSIENT_STATUS_CODES
            .iter()
            .any(|c| c.eq_ignore_ascii_case(code))
        || TRANSIENT_STATUS_NAMES
            .iter()
            .any(|c| c.eq_ignore_ascii_case(code))
        || extra.iter().any(|c| c.trim().eq_ignore_ascii_case(code));
    known.then_some(FailureKind::ProviderTransient)
}

/// Класс отказа по паре кодов кадра ошибки — `code` и запасному `status`.
///
/// Один кадр несёт до двух обозначений одного отказа: у Google это число
/// `503` и имя `"UNAVAILABLE"`. Смотреть только на `code` нельзя — он бывает
/// и числом, и отсутствовать; смотреть только на `status` — терять строковые
/// коды прочих вендоров. Поэтому классификация — здесь одна, а не в каждом
/// потребителе.
pub fn busy_kind_for_codes(
    code: Option<&str>,
    status: Option<&str>,
    extra: &[String],
) -> Option<FailureKind> {
    code.and_then(|c| busy_kind_for_code(c, extra))
        .or_else(|| status.and_then(|s| busy_kind_for_code(s, extra)))
}

impl FailureKind {
    /// Машинная метка класса — для журналов и метрик (`/api/metrics`).
    pub fn label(self) -> &'static str {
        match self {
            FailureKind::BadRequest => "bad_request",
            FailureKind::KeyDead => "key_dead",
            FailureKind::KeyExhausted => "key_exhausted",
            FailureKind::QuotaExceededUnhinted => "quota_exceeded_unhinted",
            FailureKind::ModelQuotaExhausted => "model_quota_exhausted",
            FailureKind::KeyRateLimit => "key_rate_limit",
            FailureKind::ChannelBusy => "channel_busy",
            FailureKind::ProviderTransient => "provider_transient",
            FailureKind::RelayDown => "relay_down",
            FailureKind::CdnBlocked => "cdn_blocked",
            FailureKind::ModelUnavailable => "model_unavailable",
            FailureKind::Unknown => "unknown",
        }
    }

    /// Длительность кулдауна ключа.
    ///
    /// `Retry-After` — **нижняя граница** для `429`/`5xx`, а не потолок.
    pub fn cooldown(self, retry_after: Option<Duration>) -> Duration {
        match self {
            FailureKind::BadRequest => Duration::ZERO,
            // Модель недоступна — свойство провайдера/тарифа, а не ключа:
            // кулдаун ключа ничего не изменит, а «спящий» ключ лишь сузил бы
            // следующий выбор. Связка уходит к другому участнику.
            FailureKind::ModelUnavailable => Duration::ZERO,
            FailureKind::KeyDead => AUTH_COOLDOWN,
            // Квота: срок провайдера (заголовок или тело) уважаем в диапазоне
            // [1 мин, 24 ч]. Без подсказки — прежние 6 ч. Раньше заголовок
            // игнорировался вовсе, и sandbase с «resets at 00:00 UTC» спал
            // фиксированные 6 ч, просыпаясь задолго до сброса (или после).
            FailureKind::KeyExhausted | FailureKind::ModelQuotaExhausted => match retry_after {
                Some(ra) => ra.clamp(MIN_QUOTA_COOLDOWN, MAX_QUOTA_COOLDOWN),
                None => EXHAUSTED_COOLDOWN,
            },
            // Первый шаг мягкой эскалации; дальше — `cooldown_with_streak`.
            // Со сроком сюда не попадают (классификатор уводит в KeyExhausted),
            // но если срок всё же пришёл — уважаем его как у жёсткой квоты.
            FailureKind::QuotaExceededUnhinted => match retry_after {
                Some(ra) => ra.clamp(MIN_QUOTA_COOLDOWN, MAX_QUOTA_COOLDOWN),
                None => SOFT_QUOTA_COOLDOWN_STEPS[0],
            },
            // RPM/TPM: короткий Retry-After — законный сигнал (5 с … 1 ч);
            // без заголовка — прежняя минута.
            FailureKind::KeyRateLimit => match retry_after {
                Some(ra) => ra.clamp(MIN_RATE_LIMIT_COOLDOWN, Duration::from_secs(3600)),
                None => DEFAULT_RATE_LIMIT_COOLDOWN,
            },
            FailureKind::ProviderTransient => {
                let ra = retry_after.unwrap_or(TRANSIENT_COOLDOWN);
                std::cmp::max(ra, TRANSIENT_COOLDOWN).min(Duration::from_secs(120))
            }
            FailureKind::CdnBlocked => {
                let ra = retry_after.unwrap_or(CDN_BLOCK_COOLDOWN);
                std::cmp::max(ra, CDN_BLOCK_COOLDOWN).min(Duration::from_secs(600))
            }
            FailureKind::RelayDown => {
                let ra = retry_after.unwrap_or(RELAY_DOWN_COOLDOWN);
                std::cmp::max(ra, RELAY_DOWN_COOLDOWN).min(Duration::from_secs(600))
            }
            // Канал занят своими же запросами: ключ не виноват, смена ключа
            // не поможет — кулдаун ключа только расширил бы простой.
            FailureKind::ChannelBusy => Duration::ZERO,
            FailureKind::Unknown => DEFAULT_RATE_LIMIT_COOLDOWN,
        }
    }

    /// Кулдаун с учётом числа подряд идущих провалов ключа.
    ///
    /// Эскалация — только для [`FailureKind::Unknown`]: это поведенческий
    /// предохранитель против «дичи» ноунеймов, которую нельзя распознать по
    /// тексту. Штатные корзины уже несут правильную длительность.
    pub fn cooldown_with_streak(self, retry_after: Option<Duration>, streak: u32) -> Duration {
        match self {
            FailureKind::Unknown => match streak {
                0 | 1 => Duration::from_secs(60),
                2 => Duration::from_secs(300),
                3 => Duration::from_secs(1800),
                _ => Duration::from_secs(7200),
            },
            // Неподсказанный `quota_exceeded` без срока эскалирует серией;
            // со сроком (shouldn't happen — классификатор уводит в жёсткую
            // квоту) уважаем срок как у `KeyExhausted`.
            FailureKind::QuotaExceededUnhinted if retry_after.is_none() => {
                let idx = streak.saturating_sub(1).min(4) as usize;
                SOFT_QUOTA_COOLDOWN_STEPS[idx]
            }
            other => other.cooldown(retry_after),
        }
    }

    /// Нужно ли персистентно выключить ключ на диске.
    pub fn deactivates_key(self) -> bool {
        matches!(self, FailureKind::KeyDead)
    }

    /// Срок ожидания, который назвал сам апстрим: заголовок `Retry-After`
    /// или подсказка в теле (`retryAfterSeconds`, «resets at HH:MM UTC»).
    ///
    /// Единая точка для кулдауна ключа, карантина участника и `Retry-After`
    /// клиенту: разбирать тело в `proxy.rs` или дашборде нельзя — иначе сроки
    /// разъедутся. Заголовок авторитетнее тела.
    pub fn retry_after_with_body(self, header: Option<Duration>, body: &str) -> Option<Duration> {
        if header.is_some() {
            return header;
        }
        match self {
            FailureKind::KeyExhausted
            | FailureKind::ModelQuotaExhausted
            | FailureKind::KeyRateLimit
            | FailureKind::ChannelBusy
            | FailureKind::ProviderTransient => retry_after_from_body(body),
            _ => None,
        }
    }

    /// Стоит ли повторять запрос (на этом или другом ключе).
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            FailureKind::KeyRateLimit
                | FailureKind::ChannelBusy
                | FailureKind::ProviderTransient
                | FailureKind::CdnBlocked
                | FailureKind::RelayDown
                | FailureKind::Unknown
                // Неподсказанная квота — временное окно: повтор другим ключом
                // или после кулдауна лечит (в отличие от жёсткой квоты).
                | FailureKind::QuotaExceededUnhinted
        )
    }
}

/// Разобрать заголовок `Retry-After`. Поддерживаются обе формы RFC 9110:
/// целые секунды и HTTP-дата. Неразобранное значение игнорируется (`None`).
pub fn parse_retry_after(raw: Option<&str>) -> Option<Duration> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<u64>() {
        // Значение провайдера не режем: потолки живут в `FailureKind::cooldown`
        // (KeyRateLimit 1 ч, ProviderTransient 2 мин), а клиенту нужен честный
        // `Retry-After` — срок, который назвал сам апстрим.
        return Some(Duration::from_secs(secs));
    }
    // HTTP-дата: "Wed, 21 Oct 2015 07:28:00 GMT". Разбираем вручную, чтобы не
    // тащить http::date ради одной строки.
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() < 5 {
        return None;
    }
    let day: u32 = parts[1].parse().ok()?;
    let month = crate_month_index(parts[2])?;
    let year: i32 = parts[3].parse().ok()?;
    let hms: Vec<&str> = parts[4].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: u64 = hms[0].parse().ok()?;
    let minute: u64 = hms[1].parse().ok()?;
    let second: u64 = hms[2].parse().ok()?;
    let target = utc_seconds(year, month, day, hour, minute, second)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    if target <= now {
        return Some(Duration::from_secs(0));
    }
    Some(Duration::from_secs((target - now) as u64))
}

fn crate_month_index(name: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    MONTHS
        .iter()
        .position(|m| m.eq_ignore_ascii_case(name))
        .map(|i| i as u32 + 1)
}

/// Секунды с Unix-эпохи для UTC-даты. Алгоритм дней от Гонконга (Howard Hinnant).
fn utc_seconds(
    year: i32,
    month: u32,
    day: u32,
    hour: u64,
    minute: u64,
    second: u64,
) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year } as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = ((month + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour as i64 * 3600 + minute as i64 * 60 + second as i64;
    Some(secs)
}

/// Разобрать заголовок `X-RateLimit-Reset` (E5, 09.12.2026).
///
/// Провайдеры пишут в него разное, и все смыслы встречаются живьём:
/// - **длительность** — OpenAI: `x-ratelimit-reset-requests: 6m0s`,
///   `x-ratelimit-reset-tokens: 20ms`, Groq: `2.5s`;
/// - **момент времени в секундах** — unix-секунды (число ≥ 1e9);
/// - **момент времени в миллисекундах** — OpenRouter: `1796860800000`
///   (число ≥ 1e12; открытый баг 09.12.2026 — мс читались как секунды);
/// - голое число секунд.
///
/// `None` — пусто/неразборчиво: лучше не спать вовсе, чем спать «сколько-то».
pub fn parse_rate_limit_reset(raw: Option<&str>) -> Option<Duration> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(dur) = parse_duration_token(raw) {
        return Some(dur);
    }
    let secs: u64 = raw.parse().ok()?;
    Some(duration_from_reset_number(secs))
}

/// Срок до сброса из «голого» числа заголовка/поля сброса.
///
/// Порог `1e12` однозначен и пересечений не имеет: `1e12` секунд — это 33 658
/// год, `1e12` миллисекунд — 2001 год, а unix-секунды живут в `1e9..1e12`.
/// Без разделения OpenRouter-овы миллисекунды (`1796860800000`) превращались в
/// ~1.79e12 секунд и зажимались потолком карантина в **24 ч** вместо реальных
/// `00:00 UTC` (живой инцидент 09.12.2026: ключ простаивал лишние сутки).
fn duration_from_reset_number(value: u64) -> Duration {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if value >= 1_000_000_000_000 {
        // Миллисекунды: срок = сколько мс осталось до момента сброса.
        return Duration::from_millis(value.saturating_sub(now_ms));
    }
    if value >= 1_000_000_000 {
        // Unix-секунды: сколько ещё ждать. Часы апстрима впереди наших — срок 0.
        return Duration::from_secs(value.saturating_sub(now_ms / 1000));
    }
    // Малые числа — уже длительность в секундах (`retry-after: 42`).
    Duration::from_secs(value)
}

/// Длительность в записи провайдера: `20ms`, `2.5s`, `6m0s`, `1h2m3s`, `1d`.
fn parse_duration_token(raw: &str) -> Option<Duration> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let mut total = 0f64;
    let mut num = String::new();
    let mut unit = String::new();
    let mut saw_number = false;
    for ch in lower.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            if !unit.is_empty() {
                total += duration_unit(&num, &unit)?;
                saw_number = true;
                num.clear();
                unit.clear();
            } else if saw_number && !num.is_empty() {
                // Число без единицы после уже разобранной части — мусор.
                return None;
            }
            num.push(ch);
        } else if ch.is_ascii_alphabetic() {
            unit.push(ch);
        } else {
            // Пробелы между частями («1 h 2 m») допустимы, прочее — мусор.
            if !ch.is_whitespace() {
                return None;
            }
        }
    }
    if !num.is_empty() {
        if unit.is_empty() {
            return None;
        }
        total += duration_unit(&num, &unit)?;
        saw_number = true;
    }
    if !saw_number {
        return None;
    }
    Some(Duration::from_secs_f64(total))
}

fn duration_unit(num: &str, unit: &str) -> Option<f64> {
    let value: f64 = num.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let mult = match unit {
        "ms" => 0.001,
        "s" | "" => 1.0,
        "m" => 60.0,
        "h" => 3600.0,
        "d" => 86_400.0,
        _ => return None,
    };
    Some(value * mult)
}

/// Срок из `error.metadata.headers` (OpenRouter и совместимые): провайдер
/// кладёт в тело те же заголовки, что и в HTTP-ответ. Ищем только известные
/// имена — никаких текстовых регулярок по всему телу.
/// Выбор срока из нескольких бакетов `reset`: минимум среди сроков ≥ 1 с,
/// и только если их нет — минимум среди всех (субсекундных).
///
/// Наивный `.min()` проигрывает: `20ms` от нетронутого токен-бакета побеждал
/// `6m0s` исчерпанного запрашиваемого, и кулдаун зажимался до секунд (баг №3
/// ТЗ спеца 10.12.2026).
pub fn prefer_second_level_bucket(values: impl Iterator<Item = Duration>) -> Option<Duration> {
    let mut second_level: Option<Duration> = None;
    let mut subsecond: Option<Duration> = None;
    for v in values {
        if v >= Duration::from_secs(1) {
            second_level = Some(second_level.map_or(v, |b| b.min(v)));
        } else {
            subsecond = Some(subsecond.map_or(v, |b| b.min(v)));
        }
    }
    second_level.or(subsecond)
}

pub fn rate_limit_reset_from_body(body: &str) -> Option<Duration> {
    if body.len() > 64 * 1024 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let root = error_root_ref(&value);
    let headers = root.pointer("/error/metadata/headers")?.as_object()?;
    let mut values: Vec<Duration> = Vec::new();
    for (name, raw) in headers {
        let name = name.to_ascii_lowercase();
        if !matches!(
            name.as_str(),
            "x-ratelimit-reset"
                | "x-ratelimit-reset-requests"
                | "x-ratelimit-reset-tokens"
                | "retry-after"
        ) {
            continue;
        }
        if let Some(secs) = raw.as_str().and_then(|s| parse_rate_limit_reset(Some(s))) {
            values.push(secs);
        } else if let Some(n) = raw.as_u64() {
            // Число в metadata — тот же язык, что и строка: эпоха-мс у
            // OpenRouter, эпоха-с у прочих, иначе голые секунды. Слепой
            // `from_secs(1.79e12)` давал 24-часовой карантин (баг 09.12.2026).
            values.push(duration_from_reset_number(n));
        }
    }
    prefer_second_level_bucket(values.into_iter())
}

/// Округлить длительность вверх до целой секунды: окно Google сбрасывается
/// в `:00`, и просыпаться на долю секунды раньше нельзя.
fn ceil_duration_secs(d: Duration) -> Duration {
    if d.subsec_nanos() == 0 {
        d
    } else {
        Duration::from_secs(d.as_secs().saturating_add(1))
    }
}

/// `google.rpc.RetryInfo.retryDelay` из `error.details[]` (Google/Gemini).
fn google_retry_info_delay(body: &str) -> Option<Duration> {
    if body.len() > 64 * 1024 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let root = error_root_ref(&value);
    let details = root.pointer("/error/details")?.as_array()?;
    let mut result: Option<Duration> = None;
    for detail in details {
        let is_retry_info = detail
            .get("@type")
            .and_then(|v| v.as_str())
            .is_some_and(|t| t.ends_with("google.rpc.RetryInfo"));
        if !is_retry_info {
            continue;
        }
        let Some(raw) = detail.get("retryDelay").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(d) = parse_duration_token(raw.trim()) else {
            continue;
        };
        let d = ceil_duration_secs(d);
        result = Some(result.map_or(d, |cur| cur.max(d)));
    }
    result
}

/// Подсказка в тексте ошибки: «try again in 10 s», «Please retry in
/// 10.910317686s.», «retry in 2 min». Поддерживает пробельную и слитную
/// формы; число без единицы времени не принимаем.
fn retry_in_duration_from_text(body: &str) -> Option<Duration> {
    if body.len() > 64 * 1024 {
        return None;
    }
    let lower = body.to_ascii_lowercase();
    for marker in ["try again in ", "retry in "] {
        let Some(pos) = lower.find(marker) else {
            continue;
        };
        let rest = lower[pos + marker.len()..].trim_start();
        // Берём только символы длительности/единицы: в JSON за числом сразу
        // идёт `","status":…` без пробела, и `split_whitespace` склеил бы всё.
        let end = rest
            .char_indices()
            .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '.'))
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        let first = rest[..end].trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ')'));
        // Слитная protobuf-форма: `10.910317686s.`, `45s`, `1m30s`.
        if first.chars().any(|c| c.is_ascii_alphabetic()) {
            if let Some(d) = parse_duration_token(first) {
                return Some(ceil_duration_secs(d));
            }
        }
        // Форма с пробелом: `10 s`, `4 seconds`, `2 min`, `1.5 s`.
        let Ok(number) = first.parse::<f64>() else {
            continue;
        };
        if !number.is_finite() || number < 0.0 {
            continue;
        }
        let after = rest[end..].trim_start();
        let unit_end = after
            .char_indices()
            .find(|(_, c)| !c.is_ascii_alphabetic())
            .map(|(i, _)| i)
            .unwrap_or(after.len());
        let unit = &after[..unit_end];
        let mult = match unit {
            "ms" => 0.001,
            "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
            _ => continue,
        };
        let d = Duration::from_secs_f64(number * mult);
        return Some(ceil_duration_secs(d));
    }
    None
}

/// Срок ожидания из тела ответа: `retryAfterSeconds` (JSON), затем
/// `RetryInfo.retryDelay` / текст «try again in …» / «retry in …» (из двух —
/// больший), затем `error.metadata.headers`, затем «resets at HH:MM UTC».
///
/// Заголовок `Retry-After` сюда не попадает: он разбирается отдельно и
/// авторитетнее тела.
fn retry_after_from_body(body: &str) -> Option<Duration> {
    if let Some(secs) = json_retry_after_seconds(body) {
        return Some(Duration::from_secs(secs));
    }
    let retry_info = google_retry_info_delay(body);
    let retry_text = retry_in_duration_from_text(body);
    match (retry_info, retry_text) {
        (Some(a), Some(b)) => return Some(a.max(b)),
        (Some(a), None) => return Some(a),
        (None, Some(b)) => return Some(b),
        (None, None) => {}
    }
    // Те же заголовки, но внутри тела (`error.metadata.headers`) — точнее
    // любого текста, поэтому раньше `clock_reset_in_text`.
    if let Some(wait) = rate_limit_reset_from_body(body) {
        return Some(wait);
    }
    let (hour, minute) = clock_reset_in_text(body)?;
    seconds_until_utc_clock(hour, minute).map(Duration::from_secs)
}

/// `retryAfterSeconds` в известных местах JSON-тела. Значение может быть
/// числом (в т.ч. дробным) или строкой из цифр. Массив Google разворачивается
/// через [`error_root_ref`].
fn json_retry_after_seconds(body: &str) -> Option<u64> {
    if body.len() > 64 * 1024 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let root = error_root_ref(&value);
    for pointer in [
        "/retryAfterSeconds",
        "/error/retryAfterSeconds",
        "/error/details/retryAfterSeconds",
    ] {
        let Some(node) = root.pointer(pointer) else {
            continue;
        };
        if let Some(secs) = node.as_u64() {
            return Some(secs);
        }
        if let Some(secs) = node.as_f64() {
            if secs.is_finite() && secs >= 0.0 {
                return Some(secs as u64);
            }
        }
        if let Some(secs) = node.as_str().and_then(|s| s.trim().parse::<u64>().ok()) {
            return Some(secs);
        }
    }
    None
}

/// Найти в тексте ближайшее «resets at …» и время `HH:MM` после него.
///
/// Окно в 48 символов: за ним начинается уже другой текст, и случайное
/// `12:34` из промпта нельзя принимать за срок сброса.
fn clock_reset_in_text(body: &str) -> Option<(u64, u64)> {
    let lower = body.to_lowercase();
    for marker in ["resets at ", "reset at ", "resets on "] {
        let Some(pos) = lower.find(marker) else {
            continue;
        };
        let rest = &lower[pos + marker.len()..];
        let window: String = rest.chars().take(48).collect();
        if let Some(hm) = find_clock_hhmm(&window) {
            return Some(hm);
        }
    }
    None
}

/// Первое `H:MM`/`HH:MM` в строке. Отсекает даты (`2026-12-08`) и секунды
/// (`15:56:07` берёт только `15:56`).
fn find_clock_hhmm(text: &str) -> Option<(u64, u64)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        let two_digit_hour = j - i <= 2;
        let colon_minutes = j < bytes.len()
            && bytes[j] == b':'
            && j + 2 < bytes.len()
            && bytes[j + 1].is_ascii_digit()
            && bytes[j + 2].is_ascii_digit()
            && (j + 3 == bytes.len() || !bytes[j + 3].is_ascii_digit());
        if two_digit_hour && colon_minutes {
            let hour = text[i..j].parse::<u64>().ok()?;
            let minute = text[j + 1..j + 3].parse::<u64>().ok()?;
            if hour <= 23 && minute <= 59 {
                return Some((hour, minute));
            }
        }
        i = j.max(i + 1);
    }
    None
}

/// Секунды до следующего наступления `HH:MM` по UTC.
///
/// Часы апстрима могут опережать наши на несколько секунд: если срок только
/// что прошёл, не отправляем ключ спать на сутки — отдаём 0, нижнюю границу
/// карантина решит `cooldown`.
fn seconds_until_utc_clock(hour: u64, minute: u64) -> Option<u64> {
    if hour > 23 || minute > 59 {
        return None;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let secs_of_day = now % 86_400;
    let target = hour * 3600 + minute * 60;
    let delta = target as i64 - secs_of_day as i64;
    let delta = if delta > 0 {
        delta
    } else if delta > -300 {
        0
    } else {
        delta + 86_400
    };
    Some(delta as u64)
}

/// splitmix64: детерминированный шум для jitter без зависимости от `rand`.
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Backoff: `base * 2^(attempt-1)`, потолок `max_delay_ms`, jitter ±`jitter_percent`.
///
/// `seed` нужен для тестов и для рассинхронизации параллельных сессий: если все
/// они проснутся в одну миллисекунду, jitter всё равно их разведёт.
pub fn backoff_delay_seeded(attempt: u32, retry: &RetryConfig, seed: u64) -> Duration {
    let exp = attempt.saturating_sub(1).min(20);
    let base = retry.base_delay_ms.max(1);
    let max_delay = retry.max_delay_ms.max(base);
    let capped = base.saturating_mul(1u64 << exp).min(max_delay);
    let percent = u64::from(retry.jitter_percent.min(100));
    if percent == 0 {
        return Duration::from_millis(capped);
    }
    let delta = capped.saturating_mul(percent) / 100;
    let span = delta.saturating_mul(2).saturating_add(1);
    let offset = mix(seed ^ u64::from(attempt)) % span;
    let jittered = capped.saturating_sub(delta).saturating_add(offset);
    Duration::from_millis(jittered.min(max_delay))
}

/// Backoff с системным seed.
pub fn backoff_delay(attempt: u32, retry: &RetryConfig) -> Duration {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x1234_5678);
    backoff_delay_seeded(attempt, retry, seed)
}

/// Положительный jitter поверх `Retry-After`: `d + 0..percent%`.
///
/// Именно положительный: `Retry-After` — нижняя граница, уменьшать её нельзя.
pub fn positive_jitter(duration: Duration, percent: u8, seed: u64) -> Duration {
    let percent = u64::from(percent.min(100));
    if percent == 0 {
        return duration;
    }
    let millis = duration.as_millis() as u64;
    let delta = millis.saturating_mul(percent) / 100;
    if delta == 0 {
        return duration;
    }
    let offset = mix(seed ^ millis) % (delta + 1);
    Duration::from_millis(millis.saturating_add(offset))
}

/// Ключ кулдауна: пара «провайдер + ключ».
type CooldownKey = (String, String);
/// Кулдаун конкретной модели на ключе: `(провайдер, ключ, модель)`.
///
/// 502/503/529 часто означают «эта модель сейчас лежит», а не «ключ мёртв».
/// Модельный кулдаун не прячет остальные модели того же ключа: связка
/// `foglare-combo` может сразу уйти с упавшей `deepseek` на живую `glm` на
/// том же `k1`.
type ModelCooldownKey = (String, String, String);

/// Привязка сессии к ключу в режиме [`KeyMode::EqualDistribution`].
#[derive(Debug, Clone)]
struct SessionBinding {
    key_id: String,
    last_used: Instant,
}

/// Сколько живёт привязка сессии без запросов. 45 минут — компромисс: чат
/// успевает сохранить prompt-cache между ходами, а забытые вкладки не
/// накапливаются в памяти.
const SESSION_BINDING_TTL: Duration = Duration::from_secs(45 * 60);
/// Верхняя граница числа привязок: защита от утечки при потоке уникальных сессий.
const SESSION_BINDINGS_MAX: usize = 512;

/// Снимок состояния квоты ключа (внешние метаданные, не отказы апстрима).
///
/// Ядро не зависит от `chrono`: время хранится как [`SystemTime`]. Снимок
/// используется режимом [`KeyMode::NearestReset`] для приоритета ключей по
/// времени до сброса окна.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyQuotaSnapshot {
    /// Конец текущего окна; `None` — окно ещё не начато или неизвестно.
    pub reset_at: Option<SystemTime>,
    /// Бесплатная квота исчерпана по данным платформы.
    pub exhausted: bool,
    /// Включены ли `:free`-модели для аккаунта.
    pub models_enabled: bool,
    /// Использовано процентов (для диагностики/UI, в сортировке не участвует).
    pub used_pct: Option<u8>,
    /// Когда снимок был получен.
    pub observed_at: SystemTime,
}

#[derive(Debug, Default)]
struct RotationState {
    /// Активный ключ провайдера (fill-first): пока жив — все запросы идут в него.
    active: HashMap<String, String>,
    /// Кулдаун ключа целиком (auth/quota/RPM/unknown). Модельные transient-отказы
    /// сюда не попадают — у них отдельная карта.
    cooldown: HashMap<CooldownKey, Instant>,
    /// Кулдаун пары «ключ + модель» для [`FailureKind::ProviderTransient`]
    /// и [`FailureKind::ModelQuotaExhausted`].
    model_cooldown: HashMap<ModelCooldownKey, Instant>,
    /// Последний класс отказа пары «ключ + модель» — отличает квотный карантин
    /// модели (ждать бессмысленно) от transient-сна той же модели (секунды).
    model_last_kind: HashMap<ModelCooldownKey, FailureKind>,
    /// Подряд идущие провалы ключа без единого успеха — для эскалации Unknown.
    failures: HashMap<CooldownKey, u32>,
    /// Последний класс отказа ключа — нужен, чтобы отличить «все мёртвые»
    /// (сразу ошибка) от «все спят по временной причине» (можно ждать).
    last_kind: HashMap<CooldownKey, FailureKind>,
    /// Режим `equal_distribution`: `(провайдер, сессия) -> ключ`.
    sessions: HashMap<(String, String), SessionBinding>,
    /// Снимки квот по `(provider_id, key.uid)` — неизменяемая идентичность,
    /// а не человекочитаемый `key.id` (у которого бывают дубли).
    quota: HashMap<(String, String), KeyQuotaSnapshot>,
}

/// Готовность ключей провайдера к запросу по конкретной модели.
///
/// Read-only снимок [`KeyRotation`]: pre-flight в `proxy.rs` решает по нему,
/// идти ли в апстрим вообще, и `/api/metrics` синтезирует из него
/// `keys_exhausted` с точным остатком.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberKeysStatus {
    /// Есть ключ, готовый принять запрос прямо сейчас.
    Ready,
    /// У провайдера нет ни одного активного ключа (или ни один не разрешён).
    NoEligibleKeys,
    /// Все подходящие ключи спят. `remaining` — ближайшее пробуждение,
    /// `terminal` — ждать бессмысленно (ключ мёртв/квота), `kind` — класс
    /// отказа ключа, который держит сон дольше всех.
    AllCooling {
        remaining: Duration,
        terminal: bool,
        kind: Option<FailureKind>,
    },
}

/// Рантайм-состояние ротации ключей.
#[derive(Debug)]
pub struct KeyRotation {
    state: Mutex<RotationState>,
    seq: AtomicU64,
}

impl Default for KeyRotation {
    fn default() -> Self {
        Self::new()
    }
}

fn key_cooling(state: &RotationState, provider_id: &str, key_id: &str, now: Instant) -> bool {
    state
        .cooldown
        .get(&(provider_id.to_string(), key_id.to_string()))
        .map(|until| now < *until)
        .unwrap_or(false)
}

fn model_cooling(
    state: &RotationState,
    provider_id: &str,
    key_id: &str,
    model: &str,
    now: Instant,
) -> bool {
    state
        .model_cooldown
        .get(&(
            provider_id.to_string(),
            key_id.to_string(),
            model.to_string(),
        ))
        .map(|until| now < *until)
        .unwrap_or(false)
}

/// Ключ доступен для конкретной модели: не спит целиком и не спит именно
/// на этой модели. `model=None` — проверка только ключевого кулдауна
/// (совместимость с admin-вызовами).
fn available_for(
    state: &RotationState,
    provider_id: &str,
    key_id: &str,
    model: Option<&str>,
    now: Instant,
) -> bool {
    if key_cooling(state, provider_id, key_id, now) {
        return false;
    }
    match model {
        Some(m) => !model_cooling(state, provider_id, key_id, m, now),
        None => true,
    }
}

/// Состояние одного ключа для конкретной модели: остаток сна, терминален ли
/// сон и по какой причине.
///
/// Единая точка правды для [`KeyRotation::all_keys_terminal_for`],
/// [`KeyRotation::min_cooldown_remaining_for`] и
/// [`KeyRotation::probe_member_keys`]: ключевой и модельный кулдауны
/// складываются в «более длинное ограничение», а терминальность считается
/// только для того ограничения, которое реально держит ключ.
fn key_status(
    state: &RotationState,
    provider_id: &str,
    key_id: &str,
    model: Option<&str>,
    now: Instant,
) -> (Duration, bool, Option<FailureKind>) {
    let ck = (provider_id.to_string(), key_id.to_string());
    let key_rem = state
        .cooldown
        .get(&ck)
        .map(|until| until.saturating_duration_since(now))
        .unwrap_or(Duration::ZERO);
    let key_kind = state.last_kind.get(&ck).copied();
    let key_terminal = matches!(
        key_kind,
        Some(FailureKind::KeyDead | FailureKind::KeyExhausted)
    ) || (matches!(key_kind, Some(FailureKind::QuotaExceededUnhinted))
        && state.failures.get(&ck).copied().unwrap_or(0) >= SOFT_QUOTA_TERMINAL_STREAK);
    let (model_rem, model_kind) = match model {
        Some(m) => {
            let mk = (provider_id.to_string(), key_id.to_string(), m.to_string());
            (
                state
                    .model_cooldown
                    .get(&mk)
                    .map(|until| until.saturating_duration_since(now))
                    .unwrap_or(Duration::ZERO),
                state.model_last_kind.get(&mk).copied(),
            )
        }
        None => (Duration::ZERO, None),
    };
    let model_terminal =
        !model_rem.is_zero() && matches!(model_kind, Some(FailureKind::ModelQuotaExhausted));
    let (remaining, kind) = if model_rem > key_rem {
        (model_rem, model_kind)
    } else {
        (key_rem, key_kind)
    };
    (
        remaining,
        (!key_rem.is_zero() && key_terminal) || model_terminal,
        kind,
    )
}

fn prune_sessions(state: &mut RotationState, now: Instant) {
    state
        .sessions
        .retain(|_, b| now.saturating_duration_since(b.last_used) < SESSION_BINDING_TTL);
    if state.sessions.len() > SESSION_BINDINGS_MAX {
        // Держим самые свежие привязки: старые сессии всё равно уже не активны.
        let mut items: Vec<_> = state
            .sessions
            .iter()
            .map(|(k, b)| (k.clone(), b.last_used))
            .collect();
        items.sort_by_key(|(_, used)| *used);
        let drop_count = state.sessions.len().saturating_sub(SESSION_BINDINGS_MAX);
        for ((provider, session), _) in items.into_iter().take(drop_count) {
            state.sessions.remove(&(provider, session));
        }
    }
}

/// Снять привязки сессий, указывающие на отказавший ключ: следующий выбор
/// уведёт сессию на здоровый ключ, а не вернёт её в тот же кулдаун.
fn rebind_away(state: &mut RotationState, provider_id: &str, key_id: &str) {
    state
        .sessions
        .retain(|(p, _), b| !(p == provider_id && b.key_id == key_id));
}

/// Вытеснить истёкшие модельные кулдауны. Обе карты чистятся вместе: запись
/// о классе пары не переживает запись о её кулдауне.
fn prune_model_cooldowns(state: &mut RotationState, now: Instant) {
    if state.model_cooldown.len() <= 256 {
        return;
    }
    state.model_cooldown.retain(|_, until| *until > now);
    let live: Vec<_> = state.model_cooldown.keys().cloned().collect();
    state.model_last_kind.retain(|mk, _| live.contains(mk));
}

impl KeyRotation {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(RotationState::default()),
            seq: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RotationState> {
        // Отравленный мьютекс = паника в другом потоке. Внутри нет инвариантов,
        // которые могли бы быть нарушены, поэтому восстанавливаемся.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Момент, до которого ключ спит.
    pub fn cooldown_until(&self, provider_id: &str, key_id: &str) -> Option<Instant> {
        let state = self.lock();
        state
            .cooldown
            .get(&(provider_id.to_string(), key_id.to_string()))
            .copied()
    }

    /// Сколько осталось ждать (ноль, если ключ готов).
    pub fn cooldown_remaining(&self, provider_id: &str, key_id: &str) -> Option<Duration> {
        let until = self.cooldown_until(provider_id, key_id)?;
        Some(until.saturating_duration_since(Instant::now()))
    }

    /// Ключ готов к использованию прямо сейчас (без учёта модели).
    pub fn is_available(&self, provider_id: &str, key_id: &str) -> bool {
        let state = self.lock();
        available_for(&state, provider_id, key_id, None, Instant::now())
    }

    /// Ключ готов для конкретной модели: ключевой кулдаун И модельный.
    pub fn is_available_for(&self, provider_id: &str, key_id: &str, model: &str) -> bool {
        let state = self.lock();
        available_for(&state, provider_id, key_id, Some(model), Instant::now())
    }

    /// Текущий активный ключ провайдера (для журнала).
    pub fn active_key(&self, provider_id: &str) -> Option<String> {
        self.lock().active.get(provider_id).cloned()
    }

    /// Отметить отказ без привязки к модели (совместимость/admin).
    pub fn mark_failure(
        &self,
        provider_id: &str,
        key_id: &str,
        kind: FailureKind,
        retry_after: Option<Duration>,
    ) {
        self.mark_failure_for(provider_id, key_id, kind, retry_after, None);
    }

    /// Отметить отказ с привязкой к модели.
    ///
    /// `ProviderTransient` и `ModelQuotaExhausted` при известной модели —
    /// **модельный** кулдаун `(provider, key, model)`: одна сломанная или
    /// исчерпанная модель не должна прятать остальные модели того же ключа
    /// (вердикт эксперта Q4). Остальные классы (auth/квота ключа/RPM/unknown) —
    /// свойство ключа целиком.
    pub fn mark_failure_for(
        &self,
        provider_id: &str,
        key_id: &str,
        kind: FailureKind,
        retry_after: Option<Duration>,
        model: Option<&str>,
    ) {
        if kind == FailureKind::BadRequest {
            return;
        }
        // Модель недоступна — не про ключ: другой ключ того же провайдера
        // получит тот же 404. Серия провалов ключа тоже не должна расти.
        if kind == FailureKind::ModelUnavailable {
            return;
        }
        // Модель неизвестна (админ-проверка без модели): консервативно считаем
        // квоту ключевой — лучше подождать, чем долбить исчерпанный ключ.
        let kind = if kind == FailureKind::ModelQuotaExhausted && model.is_none() {
            FailureKind::KeyExhausted
        } else {
            kind
        };
        let ck = (provider_id.to_string(), key_id.to_string());
        let now = Instant::now();
        let mut state = self.lock();
        if kind == FailureKind::ProviderTransient {
            if let Some(model) = model {
                let mk = (
                    provider_id.to_string(),
                    key_id.to_string(),
                    model.to_string(),
                );
                state
                    .model_cooldown
                    .insert(mk.clone(), now + kind.cooldown(retry_after));
                // Класс пары перезаписывается вместе с её кулдауном: иначе
                // устаревший «квотный» класс сделал бы терминалом этот сон.
                state.model_last_kind.insert(mk, kind);
                // Сессия, прибитая к упавшей модели на этом ключе, должна
                // получить другой ключ, а не ждать кулдаун.
                rebind_away(&mut state, provider_id, key_id);
                prune_model_cooldowns(&mut state, now);
                return;
            }
        }
        // Квота модели — свойство пары «ключ + модель», а не ключа целиком:
        // бесплатный тариф `:free` исчерпывается отдельно от платных моделей
        // того же ключа. Серия провалов ключа при этом не растёт.
        if let (FailureKind::ModelQuotaExhausted, Some(model)) = (kind, model) {
            let mk = (
                provider_id.to_string(),
                key_id.to_string(),
                model.to_string(),
            );
            state
                .model_cooldown
                .insert(mk.clone(), now + kind.cooldown(retry_after));
            state.model_last_kind.insert(mk, kind);
            // Сессия, прибитая к исчерпанной паре «ключ + модель», уходит на
            // другой ключ, а не ждёт карантин.
            rebind_away(&mut state, provider_id, key_id);
            prune_model_cooldowns(&mut state, now);
            return;
        }
        let streak = state.failures.entry(ck.clone()).or_insert(0);
        *streak = streak.saturating_add(1);
        let cooldown = kind.cooldown_with_streak(retry_after, *streak);
        state.cooldown.insert(ck.clone(), now + cooldown);
        state.last_kind.insert(ck, kind);
        rebind_away(&mut state, provider_id, key_id);
        // Кулдауны не растут бесконечно: чистим всё, что уже истекло.
        if state.cooldown.len() > 64 {
            state.cooldown.retain(|_, until| *until > now);
        }
    }

    /// Записать снимок квоты ключа.
    ///
    /// Кулдауны не трогаются: реактивный `429` авторитетнее 15-секундного
    /// кэша платформы, поэтому уже выставленный кулдаун живёт до своего срока.
    pub fn record_key_quota(&self, provider_id: &str, key_uid: &str, snapshot: KeyQuotaSnapshot) {
        let mut state = self.lock();
        state
            .quota
            .insert((provider_id.to_string(), key_uid.to_string()), snapshot);
    }

    /// Последний снимок квоты ключа (read-only).
    pub fn quota_snapshot(&self, provider_id: &str, key_uid: &str) -> Option<KeyQuotaSnapshot> {
        self.lock()
            .quota
            .get(&(provider_id.to_string(), key_uid.to_string()))
            .cloned()
    }

    /// Все снимки квот одного провайдера (`key.uid → снимок`) под коротким
    /// lock: API отдаёт их дашборду прямо в ответе провайдеров (SSOT ядра).
    pub fn provider_quota_snapshots(
        &self,
        provider_id: &str,
    ) -> HashMap<String, KeyQuotaSnapshot> {
        self.lock()
            .quota
            .iter()
            .filter(|((pid, _), _)| pid == provider_id)
            .map(|((_, uid), snapshot)| (uid.clone(), snapshot.clone()))
            .collect()
    }

    /// Восстановить снимки квот из персистентного runtime-файла (warm-start
    /// после рестарта шлюза). Принимает только записи непустых провайдера и
    /// ключа; остальные отбрасывает.
    pub fn restore_quota_snapshots(
        &self,
        entries: impl IntoIterator<Item = (String, String, KeyQuotaSnapshot)>,
    ) {
        let mut state = self.lock();
        for (provider_id, key_uid, snapshot) in entries {
            if provider_id.trim().is_empty() || key_uid.trim().is_empty() {
                continue;
            }
            state
                .quota
                .insert((provider_id, key_uid), snapshot);
        }
    }

    /// Успех ключа: сбрасывает серию провалов и подтверждает активность.
    pub fn mark_success(&self, provider_id: &str, key_id: &str) {
        self.mark_success_for(provider_id, key_id, None);
    }

    /// Успех на конкретной модели: снимает её модельный кулдаун, не трогая
    /// кулдауны других моделей того же ключа.
    pub fn mark_success_for(&self, provider_id: &str, key_id: &str, model: Option<&str>) {
        let ck = (provider_id.to_string(), key_id.to_string());
        let mut state = self.lock();
        state.cooldown.remove(&ck);
        state.failures.remove(&ck);
        state.last_kind.remove(&ck);
        match model {
            Some(model) => {
                let mk = (
                    provider_id.to_string(),
                    key_id.to_string(),
                    model.to_string(),
                );
                state.model_cooldown.remove(&mk);
                state.model_last_kind.remove(&mk);
            }
            None => {
                state
                    .model_cooldown
                    .retain(|(p, k, _), _| !(p == provider_id && k == key_id));
                state
                    .model_last_kind
                    .retain(|(p, k, _), _| !(p == provider_id && k == key_id));
            }
        }
        state
            .active
            .insert(provider_id.to_string(), key_id.to_string());
    }

    /// Снять кулдаун с ключа (например, после ручного «попробовать снова»).
    pub fn clear_cooldown(&self, provider_id: &str, key_id: &str) {
        let ck = (provider_id.to_string(), key_id.to_string());
        let mut state = self.lock();
        state.cooldown.remove(&ck);
        state.failures.remove(&ck);
        state.last_kind.remove(&ck);
        state
            .model_cooldown
            .retain(|(p, k, _), _| !(p == provider_id && k == key_id));
        state
            .model_last_kind
            .retain(|(p, k, _), _| !(p == provider_id && k == key_id));
    }

    /// Снять кулдауны класса [`FailureKind::CdnBlocked`] у всех ключей провайдера —
    /// вернуть число снятых.
    ///
    /// CDN-блок — свойство канала (релея/выходного IP), а не ключа: после смены
    /// релея или добавления свежего ключа он ничего не доказывает. Кулдауны
    /// других классов (лимит, квота) остаются: это факты о провайдере.
    pub fn clear_cdn_blocked(&self, provider_id: &str) -> usize {
        let mut state = self.lock();
        let before = state.cooldown.len();
        let blocked: Vec<(String, String)> = state
            .cooldown
            .keys()
            .filter(|(p, k)| {
                p == provider_id
                    && state.last_kind.get(&(p.clone(), k.clone()))
                        == Some(&FailureKind::CdnBlocked)
            })
            .cloned()
            .collect();
        for (p, k) in &blocked {
            state.cooldown.remove(&(p.clone(), k.clone()));
            state.failures.remove(&(p.clone(), k.clone()));
            state.last_kind.remove(&(p.clone(), k.clone()));
        }
        let model_blocked: Vec<(String, String, String)> = state
            .model_cooldown
            .keys()
            .filter(|(p, k, m)| {
                p == provider_id
                    && state
                        .model_last_kind
                        .get(&(p.clone(), k.clone(), m.clone()))
                        == Some(&FailureKind::CdnBlocked)
            })
            .cloned()
            .collect();
        for key in model_blocked {
            state.model_cooldown.remove(&key);
            state.model_last_kind.remove(&key);
        }
        state
            .model_last_kind
            .retain(|(p, _, _), kind| !(p == provider_id && *kind == FailureKind::CdnBlocked));
        before - state.cooldown.len()
    }

    /// Сбросить всё состояние (ручной перезапуск шлюза из UI).
    pub fn clear_all(&self) {
        *self.lock() = RotationState::default();
        self.seq.store(0, Ordering::Relaxed);
    }

    fn eligible<'a>(
        &self,
        keys: &'a [crate::AccountKey],
        allowed: Option<&[String]>,
    ) -> Vec<&'a crate::AccountKey> {
        keys.iter()
            .filter(|k| k.is_active && !k.key.trim().is_empty())
            .filter(|k| match allowed {
                Some(ids) => ids.iter().any(|id| id == &k.id),
                None => true,
            })
            .collect()
    }

    /// Выбрать ключ по Fill-first (совместимость: модель неизвестна).
    pub fn pick_key(
        &self,
        provider_id: &str,
        keys: &[crate::AccountKey],
        allowed: Option<&[String]>,
    ) -> Option<String> {
        self.pick_key_for(provider_id, keys, allowed, None, KeyMode::FillFirst, None)
    }

    /// Выбрать ключ с учётом модели, режима и сессии.
    ///
    /// - [`KeyMode::FillFirst`] — прежняя семантика: один активный ключ, пока
    ///   он жив и не спит; при отказе активным становится следующий здоровый.
    /// - [`KeyMode::EqualDistribution`] — сессия прибита к ключу, пока тот жив:
    ///   prompt-cache сохраняется между ходами. При сбое ключа привязка
    ///   снимается, сессия уходит на наименее нагруженный здоровый ключ.
    ///
    /// `model` участвует в проверке доступности: transient-кулдаун одной
    /// модели не прячет остальные модели того же ключа (вердикт эксперта Q4).
    ///
    /// `None` — все подходящие ключи спят. **Кулдауны не сбрасываются**:
    /// вызывающий код обязан подождать (`proxy.rs`), а не долбить апстрим.
    pub fn pick_key_for(
        &self,
        provider_id: &str,
        keys: &[crate::AccountKey],
        allowed: Option<&[String]>,
        model: Option<&str>,
        mode: KeyMode,
        session: Option<&str>,
    ) -> Option<String> {
        let eligible = self.eligible(keys, allowed);
        if eligible.is_empty() {
            return None;
        }
        let now = Instant::now();
        let mut state = self.lock();

        // Приоритет по ближайшему сбросу окна (TokenHarbor): stateless-режим.
        // `session`, `state.active` и `state.sessions` здесь не читаются и не
        // пишутся — выбор определяется только снимками квот и доступностью.
        if mode == KeyMode::NearestReset {
            let is_free = model.is_some_and(|m| m.ends_with(":free"));
            let wall_now = SystemTime::now();
            let chosen = eligible
                .iter()
                .enumerate()
                .filter(|(_, k)| available_for(&state, provider_id, &k.id, model, now))
                .min_by_key(|(idx, k)| {
                    let snapshot = state.quota.get(&(provider_id.to_string(), k.uid.clone()));
                    let Some(snap) = snapshot else {
                        // Без снимка — последний уровень, в порядке конфига.
                        return (false, 2u8, Duration::MAX, *idx);
                    };
                    let reset_future = snap
                        .reset_at
                        .and_then(|r| r.duration_since(wall_now).ok())
                        .filter(|d| !d.is_zero());
                    // `reset_at` в прошлом — окно уже сброшено, а не «исчерпано».
                    let exhausted_now =
                        snap.exhausted && snap.reset_at.map_or(true, |r| r > wall_now);
                    // Штраф free-tier только для бесплатных моделей: на платной
                    // модели `exhausted`/`models_enabled=false` не относятся к делу.
                    let blocked = is_free && (exhausted_now || !snap.models_enabled);
                    match reset_future {
                        Some(rem) => (blocked, 0u8, rem, *idx),
                        None => (blocked, 1u8, Duration::MAX, *idx),
                    }
                })
                .map(|(_, k)| k.id.clone());
            return chosen;
        }

        // Без идентификатора сессии распределять нечего: ведём себя как
        // fill-first, чтобы выбор оставался предсказуемым.
        if mode == KeyMode::EqualDistribution {
            if let Some(session) = session {
                let sk = (provider_id.to_string(), session.to_string());
                let bound = state.sessions.get(&sk).map(|b| b.key_id.clone());
                if let Some(bound_id) = bound {
                    if let Some(k) = eligible.iter().find(|k| k.id == bound_id) {
                        if available_for(&state, provider_id, &k.id, model, now) {
                            let key_id = k.id.clone();
                            if let Some(b) = state.sessions.get_mut(&sk) {
                                b.last_used = now;
                            }
                            return Some(key_id);
                        }
                    }
                    // Привязка на спящий/исчезнувший ключ бесполезна:
                    // снимаем и выбираем заново (не ждём TTL).
                    state.sessions.remove(&sk);
                }
                let chosen = eligible
                    .iter()
                    .filter(|k| available_for(&state, provider_id, &k.id, model, now))
                    .min_by_key(|k| {
                        // Только сессии ЭТОГО провайдера: id ключей нумеруются
                        // внутри провайдера (`k1, k2…`), и чужие сессии с теми
                        // же id не должны сдвигать выбор.
                        state
                            .sessions
                            .iter()
                            .filter(|((p, _), b)| p == provider_id && b.key_id == k.id)
                            .count()
                    })?;
                let key_id = chosen.id.clone();
                prune_sessions(&mut state, now);
                state.sessions.insert(
                    sk,
                    SessionBinding {
                        key_id: key_id.clone(),
                        last_used: now,
                    },
                );
                return Some(key_id);
            }
        }

        if let Some(active) = state.active.get(provider_id) {
            if let Some(k) = eligible.iter().find(|k| &k.id == active) {
                if available_for(&state, provider_id, &k.id, model, now) {
                    return Some(k.id.clone());
                }
            }
        }
        let chosen = eligible
            .iter()
            .find(|k| available_for(&state, provider_id, &k.id, model, now))?;
        state
            .active
            .insert(provider_id.to_string(), chosen.id.clone());
        Some(chosen.id.clone())
    }

    /// Все подходящие ключи в кулдауне, и причина — мёртвый ключ/квота.
    ///
    /// В этом состоянии ждать бессмысленно: 20 попыток по 2 часа не вернут
    /// баланс. `proxy.rs` сразу отдаёт ошибку клиенту.
    pub fn all_keys_terminal(
        &self,
        provider_id: &str,
        keys: &[crate::AccountKey],
        allowed: Option<&[String]>,
    ) -> bool {
        self.all_keys_terminal_for(provider_id, keys, allowed, None)
    }

    /// То же с учётом модели: квотный карантин модели на ключе считается
    /// терминальным только для этой модели, не для остальных моделей ключа.
    pub fn all_keys_terminal_for(
        &self,
        provider_id: &str,
        keys: &[crate::AccountKey],
        allowed: Option<&[String]>,
        model: Option<&str>,
    ) -> bool {
        let eligible = self.eligible(keys, allowed);
        if eligible.is_empty() {
            return true;
        }
        let now = Instant::now();
        let state = self.lock();
        eligible
            .iter()
            .all(|k| key_status(&state, provider_id, &k.id, model, now).1)
    }

    /// Минимальный остаток кулдауна среди подходящих ключей (без модели).
    ///
    /// `None` — хотя бы один ключ готов (ждать не нужно) или ключей нет.
    pub fn min_cooldown_remaining(
        &self,
        provider_id: &str,
        keys: &[crate::AccountKey],
        allowed: Option<&[String]>,
    ) -> Option<Duration> {
        self.min_cooldown_remaining_for(provider_id, keys, allowed, None)
    }

    /// Минимальный остаток сна среди подходящих ключей с учётом модели.
    ///
    /// Для каждого ключа действует более длинное из двух ограничений:
    /// ключевой кулдаун и кулдаун этой модели. Если хотя бы один ключ может
    /// принять запрос прямо сейчас — ждать не нужно (`None`).
    pub fn min_cooldown_remaining_for(
        &self,
        provider_id: &str,
        keys: &[crate::AccountKey],
        allowed: Option<&[String]>,
        model: Option<&str>,
    ) -> Option<Duration> {
        let eligible = self.eligible(keys, allowed);
        if eligible.is_empty() {
            return None;
        }
        let now = Instant::now();
        let state = self.lock();
        let mut min: Option<Duration> = None;
        for k in &eligible {
            let (remaining, _, _) = key_status(&state, provider_id, &k.id, model, now);
            if remaining.is_zero() {
                return None;
            }
            min = Some(match min {
                Some(current) => current.min(remaining),
                None => remaining,
            });
        }
        min
    }

    /// Read-only снимок готовности ключей провайдера по модели.
    ///
    /// Нужен pre-flight'у в `proxy.rs` (не идти в апстрим, если идти некуда)
    /// и `/api/metrics` (точный `keys_exhausted` без опоры на таймер
    /// [`MemberFailure::KeysExhausted`]).
    pub fn probe_member_keys(
        &self,
        provider_id: &str,
        keys: &[crate::AccountKey],
        allowed: Option<&[String]>,
        model: Option<&str>,
    ) -> MemberKeysStatus {
        let eligible = self.eligible(keys, allowed);
        if eligible.is_empty() {
            return MemberKeysStatus::NoEligibleKeys;
        }
        let now = Instant::now();
        let state = self.lock();
        let mut nearest: Option<(Duration, bool, Option<FailureKind>)> = None;
        let mut all_terminal = true;
        for k in &eligible {
            let (remaining, terminal, kind) = key_status(&state, provider_id, &k.id, model, now);
            if remaining.is_zero() {
                return MemberKeysStatus::Ready;
            }
            all_terminal &= terminal;
            if nearest.map(|(best, _, _)| remaining < best).unwrap_or(true) {
                nearest = Some((remaining, terminal, kind));
            }
        }
        match nearest {
            Some((remaining, _, kind)) => MemberKeysStatus::AllCooling {
                remaining,
                terminal: all_terminal,
                kind,
            },
            // Недостижимо: eligible не пуст, и каждый ключ дал remaining > 0.
            None => MemberKeysStatus::NoEligibleKeys,
        }
    }

    /// Уникальный seed для jitter (не даёт параллельным сессиям проснуться
    /// в одну миллисекунду).
    pub fn next_seed(&self) -> u64 {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        mix(now ^ seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AccountKey;

    fn key(id: &str, active: bool) -> AccountKey {
        AccountKey {
            uid: format!("uid-{id}"),
            id: id.to_string(),
            key: format!("sk-{id}"),
            is_active: active,
            name: None,
        }
    }

    fn retry_cfg() -> RetryConfig {
        RetryConfig::default()
    }

    #[test]
    fn status_classification_covers_five_buckets() {
        assert_eq!(classify_failure(400), Some(FailureKind::BadRequest));
        assert_eq!(classify_failure(404), Some(FailureKind::BadRequest));
        assert_eq!(classify_failure(413), Some(FailureKind::BadRequest));
        assert_eq!(classify_failure(422), Some(FailureKind::BadRequest));
        assert_eq!(classify_failure(401), Some(FailureKind::KeyDead));
        // 402 — payment required: кончился баланс/спендинг, ключ жив.
        assert_eq!(classify_failure(402), Some(FailureKind::KeyExhausted));
        assert_eq!(classify_failure(403), Some(FailureKind::KeyDead));
        assert_eq!(classify_failure(408), Some(FailureKind::ProviderTransient));
        assert_eq!(classify_failure(429), Some(FailureKind::KeyRateLimit));
        assert_eq!(classify_failure(500), Some(FailureKind::ProviderTransient));
        assert_eq!(classify_failure(503), Some(FailureKind::ProviderTransient));
        assert_eq!(classify_failure(524), Some(FailureKind::ProviderTransient));
        assert_eq!(classify_failure(529), Some(FailureKind::ProviderTransient));
        assert_eq!(classify_failure(200), None);
    }

    #[test]
    fn cdn_html_403_is_channel_block_not_dead_key() {
        // Живой случай 08.12.2026 (foglare): 403 с HTML-страницей Cloudflare
        // до API — ключ не проверялся, выключать его нельзя.
        let cf = "<!DOCTYPE html><html><head><title>Attention Required! \
                  | Cloudflare</title></head><body>error code: 1010</body></html>";
        assert_eq!(
            classify_failure_with_body(403, cf, &[], &[]),
            Some(FailureKind::CdnBlocked)
        );
        assert_eq!(
            classify_failure_with_body(401, cf, &[], &[]),
            Some(FailureKind::CdnBlocked)
        );
        assert!(is_cdn_block_page(403, cf));
        assert!(!is_cdn_block_page(503, cf), "5xx и так transient");
        // JSON 401/403 — по-прежнему мёртвый ключ: поведение не ослабляем.
        assert_eq!(
            classify_failure_with_body(403, r#"{"error":{"code":"invalid_api_key"}}"#, &[], &[]),
            Some(FailureKind::KeyDead)
        );
        assert_eq!(
            classify_failure_with_body(401, r#"{"error":{"message":"invalid api key"}}"#, &[], &[]),
            Some(FailureKind::KeyDead)
        );
        // Граница: HTML без CDN-маркеров — доказательств живости ключа нет,
        // остаёмся в KeyDead (расширяем исключение только на проверенные
        // интерстишиалы).
        assert_eq!(
            classify_failure_with_body(403, "<html><body>forbidden</body></html>", &[], &[]),
            Some(FailureKind::KeyDead)
        );
        // Кулдаун/флаги нового класса: ключ жив, ждёт, повторяется.
        let k = FailureKind::CdnBlocked;
        assert!(!k.deactivates_key());
        assert!(k.is_retryable());
        assert_eq!(k.cooldown(None), CDN_BLOCK_COOLDOWN);
        assert_eq!(
            k.cooldown(Some(Duration::from_secs(3))),
            CDN_BLOCK_COOLDOWN,
            "короткий Retry-After не опускает ниже базового"
        );
        assert!(
            k.cooldown(Some(Duration::from_secs(9999))) <= Duration::from_secs(600),
            "потолок CDN-кулдауна — 600 с"
        );
    }

    #[test]
    fn cloudflare_json_403_is_channel_block_not_bad_request() {
        // Живой OpenRouter через запрещённый прямой канал (10.12.2026):
        // WAF отвечает JSON. Общий CONTENT_FILTER-маркер «policy» раньше
        // объявлял это ошибкой запроса, хотя ключ/API вообще не проверялись.
        let body = r#"{"success":false,"error":"Access denied by security policy."}"#;
        assert_eq!(
            classify_failure_with_body(403, body, &[], &[]),
            Some(FailureKind::CdnBlocked)
        );
        assert!(is_cdn_block_page(403, body));
        assert!(is_cdn_block_page(401, body));
        assert!(!is_cdn_block_page(503, body));

        let kind = FailureKind::CdnBlocked;
        assert!(!kind.deactivates_key());
        assert!(kind.is_retryable());
        assert_eq!(kind.cooldown(None), CDN_BLOCK_COOLDOWN);

        // Узкое исключение не ослабляет ни auth, ни настоящий content-filter:
        // простое слово policy в JSON само по себе не доказывает Cloudflare.
        assert_eq!(
            classify_failure_with_body(403, r#"{"error":{"code":"invalid_api_key"}}"#, &[], &[]),
            Some(FailureKind::KeyDead)
        );
        assert_eq!(
            classify_failure_with_body(
                403,
                r#"{"error":{"message":"Content violates the usage policy"}}"#,
                &[],
                &[],
            ),
            Some(FailureKind::BadRequest)
        );
    }

    #[test]
    fn vercel_deployment_disabled_plain_text_is_relay_down_not_key_quota() {
        // Живой случай 10.12.2026: Vercel отвечает 402 plain-text
        // «Payment required\n\nDEPLOYMENT_DISABLED\n\narn1::…» ДО запуска
        // воркера — провайдер не вызывался, ключ не проверялся. Раньше это
        // уходило в KeyExhausted (6 ч карантина ключа + ложный
        // insufficient_quota клиенту) и перебирало весь пул по мёртвому
        // релею. Корзина RelayDown — прецедент CdnBlocked.
        let body =
            "Payment required\n\nDEPLOYMENT_DISABLED\n\narn1::wvftb-1796865718554-423ff83090b5\n";
        let via_relay = Some(FailureKind::RelayDown);
        assert_eq!(
            classify_with_retry_after_via_relay(402, body, &[], &[], None, true),
            via_relay
        );
        assert_ne!(
            classify_with_retry_after_via_relay(402, body, &[], &[], None, false),
            via_relay,
            "прямой запрос не может быть RelayDown по тексту Vercel"
        );
        assert!(is_relay_platform_failure(402, body));
        // Настоящий 402 с балансом (JSON провайдера) поведение не меняет:
        let json402 = r#"{"error":{"code":"insufficient_quota","message":"balance exhausted"}}"#;
        assert_eq!(
            classify_failure_with_body(402, json402, &[], &[]),
            Some(FailureKind::KeyExhausted)
        );
        assert!(!is_relay_platform_failure(402, json402));
        // Маркеры квоты внутри plain-text Vercel всё равно RelayDown:
        // воркер не стартовал, провайдер эти слова не говорил.
        let with_quota_word = "Payment required\n\nDEPLOYMENT_DISABLED insufficient_quota\n";
        assert_eq!(
            classify_with_retry_after_via_relay(402, with_quota_word, &[], &[], None, true),
            Some(FailureKind::RelayDown)
        );
        // Флаги класса: ключ жив, повторяется, кулдаун — минуты, не 6 ч.
        let k = FailureKind::RelayDown;
        assert!(!k.deactivates_key());
        assert!(k.is_retryable());
        assert_eq!(k.cooldown(None), RELAY_DOWN_COOLDOWN);
        assert!(
            k.cooldown(Some(Duration::from_secs(9999))) <= Duration::from_secs(600),
            "потолок RelayDown-кулдауна — 600 с"
        );
    }

    #[test]
    fn vercel_edge_json_403_is_relay_down_not_key_dead() {
        // Живой случай 20.12.2026: релей на Vercel (deployment protection)
        // отвечает JSON 403 с request id края `fra1::…` ДО запуска воркера.
        // Раньше это уходило в KeyDead → ключ выключался навсегда
        // (`deactivate_key`), хотя провайдер его не видел.
        let body = r#"{"error":{"code":"403","message":"Forbidden","id":"fra1::1797746848-H6NCurTMUyqusXve8zr02PDuekxPfkja"}}"#;
        assert!(is_relay_platform_failure(403, body));
        assert_eq!(
            classify_with_retry_after_via_relay(403, body, &[], &[], None, true),
            Some(FailureKind::RelayDown)
        );
        assert!(
            is_relay_platform_failure_via_relay(403, body, false) == false,
            "edge JSON не срабатывает на прямом запросе"
        );
        assert_ne!(
            classify_with_retry_after_via_relay(403, body, &[], &[], None, false),
            Some(FailureKind::RelayDown),
            "прямой запрос к провайдеру с тем же телом не RelayDown"
        );
        assert!(!FailureKind::RelayDown.deactivates_key());
        // JSON провайдера с обычным id — по-прежнему KeyDead:
        let provider_403 = r#"{"error":{"code":403,"message":"invalid api key","id":"req-123"}}"#;
        assert!(!is_relay_platform_failure(403, provider_403));
        assert_eq!(
            classify_failure_with_body(403, provider_403, &[], &[]),
            Some(FailureKind::KeyDead)
        );
        // Похожий, но не Vercel id (регион не «3 буквы + цифры») — не релей:
        let lookalike = r#"{"error":{"code":"403","message":"Forbidden","id":"fra::123"}}"#;
        assert!(!is_relay_platform_failure(403, lookalike));
        // 200 с Vercel-id — не отказ вовсе:
        assert!(!is_relay_platform_failure(200, body));
        // error.code обязан соответствовать статусу или известному коду Vercel:
        let wrong_code = r#"{"error":{"code":"500","message":"Forbidden","id":"fra1::1797746848-abc"}}"#;
        assert!(!is_vercel_edge_json_failure(wrong_code, 403));
        assert!(!is_relay_platform_failure(403, wrong_code));
        let named_code = r#"{"error":{"code":"deployment_disabled","message":"x","id":"fra1::1797746848-abc"}}"#;
        assert!(is_vercel_edge_json_failure(named_code, 403));
        let number_code = r#"{"error":{"code":403,"message":"x","id":"fra1::1797746848-abc"}}"#;
        assert!(is_vercel_edge_json_failure(number_code, 403));
        assert!(!is_vercel_edge_json_failure(number_code, 401));
    }

    #[test]
    fn relay_worker_markers_are_relay_down_only_via_relay() {
        let cases = [
            (
                401,
                r#"{"error":"missing or invalid x-relay-token"}"#,
                Some(FailureKind::KeyDead),
            ),
            (
                503,
                r#"{"error":"relay is not configured"}"#,
                Some(FailureKind::ProviderTransient),
            ),
        ];
        for (status, body, direct_kind) in cases {
            assert!(
                is_relay_platform_failure_via_relay(status, body, true),
                "via_relay=true должен давать RelayDown: {status} {body}"
            );
            assert_eq!(
                classify_with_retry_after_via_relay(status, body, &[], &[], None, true),
                Some(FailureKind::RelayDown)
            );
            assert!(
                !is_relay_platform_failure_via_relay(status, body, false),
                "via_relay=false не должен быть RelayDown: {status} {body}"
            );
            assert_ne!(
                classify_with_retry_after_via_relay(status, body, &[], &[], None, false),
                Some(FailureKind::RelayDown)
            );
            if let Some(expected) = direct_kind {
                assert_eq!(
                    classify_with_retry_after_via_relay(status, body, &[], &[], None, false),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn cdn_markers_are_exact_and_body_is_capped() {
        // Короткий `error code: 10` больше не маркер: без «1010/1020» HTML не
        // доказывает блок Cloudflare.
        let short = "<html><body>error code: 10</body></html>";
        assert!(!is_cdn_block_page(403, short));
        for marker in [
            "error code: 1010",
            "error code: 1020",
            "/cdn-cgi/",
            "cf-ray",
        ] {
            let body = format!("<html><body>{marker}</body></html>");
            assert!(is_cdn_block_page(403, &body), "маркер {marker}");
        }

        // Маркер за первым 32 КБ не читается: это уже не интерстишиал.
        let mut far = String::from("<html><body>");
        far.push_str(&"x".repeat(33 * 1024));
        far.push_str("cloudflare</body></html>");
        assert!(!is_cdn_block_page(403, &far));

        // Маркер внутри префикса — ловится даже при огромном хвосте.
        let mut near = String::from("<html><body>cloudflare ");
        near.push_str(&"x".repeat(64 * 1024));
        assert!(is_cdn_block_page(403, &near));

        // Граница среза не рвёт UTF-8 (кириллица занимает 2 байта).
        let mut utf = String::from("<html><body>");
        utf.push_str(&"я".repeat(CDN_BLOCK_BODY_LIMIT));
        assert!(!is_cdn_block_page(403, &utf));
    }

    #[test]
    fn body_markers_split_quota_dead_and_rate_limit() {
        // New-API: 403 при нулевом балансе — мёртвый ключ, не BadRequest.
        assert_eq!(
            classify_failure_with_body(
                403,
                r#"{"error":{"code":"insufficient_user_quota"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::KeyExhausted)
        );
        // 403 content_filter — ошибка запроса, ключ здоров.
        assert_eq!(
            classify_failure_with_body(403, r#"{"error":{"code":"content_filter"}}"#, &[], &[]),
            Some(FailureKind::BadRequest)
        );
        // Anthropic 400 credit balance — квота, а не BadRequest.
        assert_eq!(
            classify_failure_with_body(
                400,
                r#"{"error":{"message":"credit balance too low"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::KeyExhausted)
        );
        // 429 RPM — временный лимит.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"code":"rate_limit_exceeded"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::KeyRateLimit)
        );
        // 429 upstream_busy — нестабильность провайдера.
        assert_eq!(
            classify_failure_with_body(429, r#"{"error":{"code":"upstream_busy"}}"#, &[], &[]),
            Some(FailureKind::ProviderTransient)
        );
        // 429 daily quota — длинный карантин.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"code":"free_tier_requests","message":"PerDay"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::KeyExhausted)
        );
        // tokenharbor: квота только бесплатного тарифа `:free` — модель, не ключ.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"message":"Your free allowance for ':free' models is used up. It comes back on 9 Dec 2026 at 11:14 UTC.","code":"free_tier_limit_reached"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::ModelQuotaExhausted)
        );
        // Смешанный текст: точный rate-код важнее квотных слов в сообщении.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"rate limit exceeded; quota_exceeded docs"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::KeyRateLimit)
        );
        // LLMTR (07.12.2026): причина дневной квоты спрятана в
        // `error.details.reason`, а `type:"rate_limit_error"` маскирует её
        // под минутный лимит. Должно быть — квота модели, не ключа.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"message":"Free models are busy right now. Paid models are not affected. Please try again after 2026-12-08 15:56 UTC.","type":"rate_limit_error","details":{"reason":"free_quota_exhausted","resetAt":"2026-12-08T15:56:07.696Z","retryAfterSeconds":76353}}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::ModelQuotaExhausted)
        );
        // sandbase (07.12.2026): кода нет, только текст «Free model daily limit».
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"code":null,"message":"Free model daily limit reached: deepseek/deepseek-v4.1-flash:free allows 200 requests per day (UTC) on your account tier; it resets at 00:00 UTC."}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::ModelQuotaExhausted)
        );
        // Пустой 429 — Unknown с эскалацией.
        assert_eq!(
            classify_failure_with_body(429, "", &[], &[]),
            Some(FailureKind::Unknown)
        );
    }

    #[test]
    fn dahl_model_concurrency_is_channel_busy_not_key_rate_limit() {
        // dahl (08.12.2026): 429 `model_concurrency` — занята МОДЕЛЬ, ключ
        // здоров. С 09.12.2026 (B9) это отдельный класс `ChannelBusy`:
        // ключ не кулдаунится, связка прыгает к следующему участнику.
        for body in [
            r#"{"error":{"message":"Model concurrency limit reached","code":"model_concurrency"}}"#,
            r#"{"error":{"message":"model concurrency exceeded","type":"rate_limit_error"}}"#,
            // intern: лимит канала на модель, а не RPM ключа.
            r#"{"error":{"message":"Channel rate limit reached for model deepseek-v4","code":"rate_limit_exceeded"}}"#,
            // openrouter: очередь к провайдеру не дождалась слота.
            r#"{"error":{"message":"admission queue timeout","code":"admission_queue_timeout"}}"#,
        ] {
            let kind = classify_failure_with_body(429, body, &[], &[]);
            assert_eq!(kind, Some(FailureKind::ChannelBusy), "тело: {body}");
            let kind = kind.expect("класс");
            assert_eq!(
                kind.cooldown(None),
                Duration::ZERO,
                "ключ не виноват в занятости канала: кулдауна нет"
            );
            assert!(kind.is_retryable(), "занятость лечится повтором");
            assert!(!kind.deactivates_key(), "ключ не выключается");
        }
        // «Занято» статусом (5xx/503 с busy-кодом) — по-прежнему временная
        // недоступность провайдера, а не лимит канала: у неё своя пауза.
        assert_eq!(
            classify_failure_with_body(503, r#"{"error":{"message":"upstream_busy"}}"#, &[], &[]),
            Some(FailureKind::ProviderTransient)
        );
        // `parallel_key_limit` — лимит одновременных запросов НА КЛЮЧ:
        // лечится сменой ключа, остаётся KeyRateLimit.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"message":"parallel key limit exceeded","code":"parallel_key_limit"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::KeyRateLimit)
        );
    }

    #[test]
    fn infron_team_balance_and_llmtr_anti_bot_are_model_quota() {
        // 09.12.2026, разбор спеца (B10): оба ответа означают «модель/аккаунт
        // сейчас недоступны по деньгам/защите», а не «ключ мёртв». Раньше
        // 403 уводил ключ в `KeyDead` → выключение на диске, хотя ключ жив.
        assert_eq!(
            classify_failure_with_body(
                403,
                r#"{"error":{"message":"This model requires team balance","type":"invalid_request_error"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::ModelQuotaExhausted),
            "infron: «requires team balance» — квота модели, не мёртвый ключ"
        );
        assert_eq!(
            classify_failure_with_body(
                403,
                r#"{"error":{"message":"Request blocked: anti-bot check failed","code":"forbidden"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::ModelQuotaExhausted),
            "llmtr: «anti-bot check» — временная недоступность, не мёртвый ключ"
        );
        // Посторонний 403 без маркеров остаётся мёртвым ключом.
        assert_eq!(
            classify_failure_with_body(403, r#"{"error":{"message":"Invalid API key"}}"#, &[], &[]),
            Some(FailureKind::KeyDead)
        );
    }

    #[test]
    fn infron_free_markers_classify_as_quota_and_rate_limit() {
        // 10.12.2026, ТЗ спеца (10-ответ.md п.2.3) по официальной доке Infron:
        // баланс < $5 → «Free model requires account balance greater than
        // $4.999999» — это нехватка денег под free-моделью, а не мёртвый ключ.
        // Кода у этого отказа дока не называет, а живой трафик Infron шлёт
        // `tpm_rate_limit_exceeded`/`rate_limit_error` (02:46:34 в логе) —
        // фикстура без поля code, текст — дословно из доки.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"message":"Free model requires account balance greater than $4.999999","type":"rate_limit_error"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::ModelQuotaExhausted),
            "infron: «requires account balance» — квота модели/free-гейт, не мёртвый ключ"
        );
        // Всплеск TPM на аккаунте — минутный лимит ключа, лечится паузой/ротацией.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"message":"rate limit reached","code":"tpm_rate_limit_exceeded"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::KeyRateLimit),
            "infron: код «tpm_rate_limit_exceeded» — KeyRateLimit"
        );
        // Текстовый маркер скорости из доки: «Request rate increased too quickly».
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"message":"Request rate increased too quickly","code":"rate_limit_exceeded"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::KeyRateLimit),
            "infron: «request rate increased» — KeyRateLimit"
        );
    }

    #[test]
    fn google_free_tier_is_model_quota_even_next_to_rate_code() {
        // Google/Gemini (08.12.2026): дневная квота бесплатного тарифа модели.
        // Маркер конкретнее общего rate-кода, поэтому смотрит раньше него.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"code":429,"message":"Quota exceeded for quota metric 'free_tier_input_token_count'","status":"RESOURCE_EXHAUSTED"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::ModelQuotaExhausted)
        );
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"You exceeded your current quota: generate_content_free_tier_requests"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::ModelQuotaExhausted)
        );
        // Общий rate-код без маркера квоты модели — по-прежнему RPM ключа.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"Too many requests"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::KeyRateLimit)
        );
    }

    #[test]
    fn google_per_minute_quota_failure_is_rate_limit_with_ceil_retry() {
        let body = r#"[{"error":{"code":429,"message":"You exceeded your current quota, please check your plan and billing details. Please retry in 10.910317686s.","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"GenerateContentInputTokensPerModelPerMinute-FreeTier","quotaMetric":"generativelanguage.googleapis.com/generate_content_input_tokens_per_minute_free_tier"}]},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"10s"}]}}]"#;
        assert_eq!(
            classify_failure_with_body(429, body, &[], &[]),
            Some(FailureKind::KeyRateLimit),
            "Google PerMinute TPM — временный лимит ключа, не дневная квота"
        );
        assert_eq!(google_retry_info_delay(body), Some(Duration::from_secs(10)));
        assert_eq!(retry_in_duration_from_text(body), Some(Duration::from_secs(11)));
        assert_eq!(
            FailureKind::KeyRateLimit.retry_after_with_body(None, body),
            Some(Duration::from_secs(11)),
            "ceil(10.910317686s) = 11s"
        );
        assert_eq!(
            FailureKind::KeyRateLimit.cooldown(Some(Duration::from_secs(11))),
            Duration::from_secs(11)
        );
        // Массив верхнего уровня — единый корень для всех JSON-парсеров.
        let array_codes = r#"[{"error":{"code":"rate_limit_exceeded","type":"resource_exhausted"}}]"#;
        let codes = body_error_codes(array_codes);
        assert!(codes.iter().any(|c| c == "rate_limit_exceeded"));
        assert!(codes.iter().any(|c| c == "resource_exhausted"));
        assert_eq!(
            extract_error_meta(body).quota_id.as_deref(),
            Some("GenerateContentInputTokensPerModelPerMinute-FreeTier")
        );
        let reset = r#"[{"error":{"metadata":{"headers":{"X-RateLimit-Reset":"6m0s"}}}}]"#;
        assert_eq!(
            rate_limit_reset_from_body(reset),
            Some(Duration::from_secs(360))
        );
        let json = r#"[{"error":{"retryAfterSeconds":"7"}}]"#;
        assert_eq!(json_retry_after_seconds(json), Some(7));
    }

    #[test]
    fn google_quota_failure_per_day_and_mixed_are_model_quota() {
        let daily = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier","quotaMetric":"generativelanguage.googleapis.com/generate_requests_per_day_free_tier"}]}]}}]"#;
        assert_eq!(
            classify_failure_with_body(429, daily, &[], &[]),
            Some(FailureKind::ModelQuotaExhausted)
        );
        assert!(
            FailureKind::ModelQuotaExhausted.cooldown(None) >= Duration::from_secs(3600)
        );
        let mixed = r#"[{"error":{"code":429,"details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"GenerateContentInputTokensPerModelPerMinute-FreeTier"},{"quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]}]}}]"#;
        assert_eq!(
            classify_failure_with_body(429, mixed, &[], &[]),
            Some(FailureKind::ModelQuotaExhausted),
            "дневное ограничение жёстче минутного"
        );
    }

    #[test]
    fn google_per_minute_text_fallback_without_details() {
        let body = r#"{"error":{"code":429,"message":"Quota exceeded for input tokens per minute: generate_content_free_tier_input_token_count"}}"#;
        assert_eq!(
            classify_failure_with_body(429, body, &[], &[]),
            Some(FailureKind::KeyRateLimit)
        );
    }

    #[test]
    fn retry_in_text_supports_retry_in_and_spaced_units() {
        assert_eq!(
            retry_in_duration_from_text("Please retry in 2 min."),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            retry_in_duration_from_text("retry in 1.2s;"),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            retry_in_duration_from_text("try again in 4 seconds"),
            Some(Duration::from_secs(4))
        );
        assert_eq!(retry_in_duration_from_text("Please retry in 10s"), Some(Duration::from_secs(10)));
        assert_eq!(retry_in_duration_from_text("Please retry in 10.910317686s."), Some(Duration::from_secs(11)));
        assert_eq!(parse_duration_token("10.910317686s"), Some(Duration::from_secs_f64(10.910317686)));
    }

    #[test]
    fn openrouter_metadata_provider_error_code_is_read() {
        // OpenRouter прячет причину провайдера в metadata, а `error.code`
        // оставляет общим 429. Без чтения metadata занятость модели
        // классифицировалась бы как лимит ключа.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"code":429,"message":"Provider returned 429","metadata":{"provider_error_code":"model_concurrency"}}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::ChannelBusy)
        );
    }

    #[test]
    fn rate_limit_reset_header_and_metadata_headers_are_parsed() {
        // E5 (внешний разбор 09.12.2026): провайдеры называют срок сброса в
        // `X-RateLimit-Reset` в трёх видах; тело может повторять заголовки в
        // `error.metadata.headers`. Текстовые регулярки по телу не нужны.
        assert_eq!(
            parse_rate_limit_reset(Some("6m0s")),
            Some(Duration::from_secs(360)),
            "OpenAI: длительность в заголовке"
        );
        assert_eq!(
            parse_rate_limit_reset(Some("20ms")),
            Some(Duration::from_millis(20))
        );
        assert_eq!(
            parse_rate_limit_reset(Some("2.5s")),
            Some(Duration::from_millis(2500))
        );
        assert_eq!(
            parse_rate_limit_reset(Some("1h2m3s")),
            Some(Duration::from_secs(3723))
        );
        assert_eq!(
            parse_rate_limit_reset(Some("42")),
            Some(Duration::from_secs(42)),
            "голое число — секунды"
        );
        // Unix-эпоха: срок отсчитывается от «сейчас».
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let epoch = (now + 300).to_string();
        let wait = parse_rate_limit_reset(Some(&epoch)).expect("epoch");
        assert!(
            wait >= Duration::from_secs(295) && wait <= Duration::from_secs(300),
            "epoch → остаток: {wait:?}"
        );
        assert_eq!(parse_rate_limit_reset(Some("")), None);
        assert_eq!(parse_rate_limit_reset(Some("later")), None);

        // Тело с metadata.headers: ключ класса — тот же срок сброса.
        let body = r#"{"error":{"code":429,"message":"rate limited","metadata":{"headers":{"X-RateLimit-Reset":"45s","X-RateLimit-Reset-Requests":"6m0s"}}}}"#;
        assert_eq!(
            FailureKind::KeyRateLimit.retry_after_with_body(None, body),
            Some(Duration::from_secs(45)),
            "из двух сроков берём ближайший"
        );
        // Явный HTTP-заголовок авторитетнее тела.
        assert_eq!(
            FailureKind::KeyRateLimit.retry_after_with_body(Some(Duration::from_secs(7)), body),
            Some(Duration::from_secs(7))
        );
    }

    #[test]
    fn epoch_milliseconds_in_reset_are_not_read_as_seconds() {
        // Живой баг OpenRouter (09.12.2026): `X-RateLimit-Reset` = 1796860800000
        // (10.12.2026 00:00 UTC, 13 знаков) — это МИЛЛИСЕКУНДЫ. Старый разбор
        // видел секунды → ~1.79e12 с → карантин упирался в потолок 24 ч вместо
        // реальных ~4.5 ч до полуночи UTC.
        let ms = parse_rate_limit_reset(Some("1796860800000")).expect("эпоха-мс");
        assert!(
            ms < Duration::from_secs(86_400),
            "эпоха-мс не должна превращаться в сутки: {ms:?}"
        );
        // «Сейчас + 90 с» в миллисекундах — это ровно 90 с ожидания.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let soon = (now_ms + 90_000).to_string();
        let wait = parse_rate_limit_reset(Some(&soon)).expect("эпоха-мс рядом");
        assert!(
            wait >= Duration::from_secs(85) && wait <= Duration::from_secs(90),
            "мс → остаток до сброса: {wait:?}"
        );

        // Тот же разбор для JSON-ЧИСЛА в `metadata.headers` — второй такой же
        // баг: та ветка обходила `parse_rate_limit_reset` и делала `from_secs`.
        let body =
            r#"{"error":{"code":429,"metadata":{"headers":{"X-RateLimit-Reset":1796860800000}}}}"#;
        let wait = rate_limit_reset_from_body(body).expect("число в metadata");
        assert!(
            wait < Duration::from_secs(86_400),
            "число-эпоха-мс в теле тоже не сутки: {wait:?}"
        );
        // Число-эпоха-С в теле: срок = остаток до момента, а не 1.79e9 секунд.
        let now = now_ms / 1000;
        let body = format!(
            r#"{{"error":{{"metadata":{{"headers":{{"X-RateLimit-Reset":{}}}}}}}}}"#,
            now + 300
        );
        let wait = rate_limit_reset_from_body(&body).expect("число-эпоха-с");
        assert!(
            wait >= Duration::from_secs(295) && wait <= Duration::from_secs(300),
            "число-эпоха-с → остаток: {wait:?}"
        );
    }

    #[test]
    fn openrouter_free_models_per_day_is_a_model_quota() {
        // Живой 429 OpenRouter (09.12.2026). До правки здесь выходил
        // `KeyExhausted` (в тексте есть `per day`): карантин гасил ВСЕ модели
        // аккаунта — включая платные и освобождённые от лимита — до 00:00 UTC.
        let live = r#"{"error":{"code":429,"message":"Rate limit exceeded: free-models-per-day-high-balance. Add 10 credits to unlock 1000 free model requests per day","metadata":{"headers":{"X-RateLimit-Limit":"1000","X-RateLimit-Remaining":"0","X-RateLimit-Reset":"1796860800000"}}}}"#;
        assert_eq!(
            classify_failure_with_body(429, live, &[], &[]),
            Some(FailureKind::ModelQuotaExhausted),
            "дневная квота :free-модели — модельный карантин, не ключевой"
        );
        // С пользовательским маркером квоты (`remedy_hint` → «daily limit»)
        // вердикт тот же: явный маркер модели проверяется раньше текстовых.
        let hint = vec!["daily limit".to_string()];
        assert_eq!(
            classify_failure_with_body(429, live, &[], &hint),
            Some(FailureKind::ModelQuotaExhausted)
        );
        // `metadata.limit_source` — тоже источник кода: дневной и минутный.
        let daily = r#"{"error":{"code":429,"message":"rate limited","metadata":{"limit_source":"openrouter_free_tier_daily"}}}"#;
        assert_eq!(
            classify_failure_with_body(429, daily, &[], &[]),
            Some(FailureKind::ModelQuotaExhausted)
        );
        let minute = r#"{"error":{"code":429,"message":"rate limited","metadata":{"limit_source":"openrouter_free_tier_per_minute"}}}"#;
        assert_eq!(
            classify_failure_with_body(429, minute, &[], &[]),
            Some(FailureKind::KeyRateLimit),
            "минутный лимит аккаунта — по-прежнему лимит ключа: лечится ротацией"
        );
    }

    #[test]
    fn retry_after_from_body_honours_provider_reset() {
        let sandbase = r#"{"error":{"code":null,"message":"Free model daily limit reached: deepseek/deepseek-v4.1-flash:free allows 200 requests per day (UTC); it resets at 00:00 UTC."}}"#;
        let wait = FailureKind::ModelQuotaExhausted
            .retry_after_with_body(None, sandbase)
            .expect("срок из текста «resets at HH:MM UTC»");
        assert!(
            wait > Duration::ZERO && wait <= Duration::from_secs(86_400),
            "срок до ближайшего 00:00 UTC: {wait:?}"
        );
        // Кулдаун уважает срок и остаётся в границах квоты.
        let cooldown = FailureKind::ModelQuotaExhausted.cooldown(Some(wait));
        assert!(cooldown >= MIN_QUOTA_COOLDOWN && cooldown <= MAX_QUOTA_COOLDOWN);

        // LLMTR: `retryAfterSeconds` глубже `error.details`.
        let llmtr = r#"{"error":{"type":"rate_limit_error","details":{"reason":"free_quota_exhausted","retryAfterSeconds":76353}}}"#;
        assert_eq!(
            FailureKind::ModelQuotaExhausted.retry_after_with_body(None, llmtr),
            Some(Duration::from_secs(76_353))
        );
        // Строковая форма и заголовок-приоритет.
        assert_eq!(
            FailureKind::KeyExhausted.retry_after_with_body(None, r#"{"retryAfterSeconds":"7"}"#),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            FailureKind::KeyExhausted.retry_after_with_body(
                Some(Duration::from_secs(5)),
                r#"{"retryAfterSeconds":9999}"#
            ),
            Some(Duration::from_secs(5)),
            "заголовок авторитетнее тела"
        );
        // Без подсказки срока — None (кулдаун возьмёт класс-дефолт).
        assert_eq!(
            FailureKind::KeyExhausted.retry_after_with_body(None, "quota exceeded"),
            None
        );
    }

    #[test]
    fn quota_and_rate_limit_cooldowns_split_by_meaning() {
        // Квота: 1 мин … 24 ч, без подсказки — прежние 6 ч.
        assert_eq!(FailureKind::KeyExhausted.cooldown(None), EXHAUSTED_COOLDOWN);
        assert_eq!(
            FailureKind::KeyExhausted.cooldown(Some(Duration::from_secs(5))),
            MIN_QUOTA_COOLDOWN,
            "короче минуты квота не восстанавливается"
        );
        assert_eq!(
            FailureKind::ModelQuotaExhausted.cooldown(Some(Duration::from_secs(2 * 86_400))),
            MAX_QUOTA_COOLDOWN,
            "потолок — сутки"
        );
        // RPM: короткий Retry-After — законные 5 с, потолок — час.
        assert_eq!(
            FailureKind::KeyRateLimit.cooldown(None),
            DEFAULT_RATE_LIMIT_COOLDOWN
        );
        assert_eq!(
            FailureKind::KeyRateLimit.cooldown(Some(Duration::from_secs(3))),
            MIN_RATE_LIMIT_COOLDOWN
        );
        assert_eq!(
            FailureKind::KeyRateLimit.cooldown(Some(Duration::from_secs(7200))),
            Duration::from_secs(3600)
        );
    }

    #[test]
    fn llmtr_spending_limit_is_exhausted_not_dead() {
        // Живой случай 07.12.2026: LLMTR ответил 402 на живой ключ, а шлюз
        // трактовал это как мёртвый ключ и выключал его на диске навсегда.
        // Payment required — исчерпанный спендинг-лимит, ключ оживёт после сброса.
        let kind = classify_failure_with_body(
            402,
            r#"{"error":{"message":"This API key's spending limit has been reached","code":"spending_limit_exceeded"}}"#,
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(kind, FailureKind::KeyExhausted);
        assert!(!kind.deactivates_key());
        // Даже пустое тело 402 не должно выключать ключ.
        let empty = classify_failure_with_body(402, "", &[], &[]).unwrap();
        assert_eq!(empty, FailureKind::KeyExhausted);
        assert!(!empty.deactivates_key());
    }

    #[test]
    fn user_quota_markers_extend_classifier() {
        let extra = vec!["моя квота кончилась".to_string()];
        assert_eq!(
            classify_failure_with_body(429, "МОЯ КВОТА КОНЧИЛАСЬ", &[], &extra),
            Some(FailureKind::KeyExhausted)
        );
    }

    #[test]
    fn model_unavailable_is_its_own_bucket() {
        // Живой случай 01.12.2026: связка `foglare-combo` остановилась на первом
        // участнике, потому что 404 «model is unavailable» классифицировался как
        // BadRequest (финальный ответ). Это дефект маршрутизации: ответ обязан
        // прийти от следующего участника, ключ при этом жив.
        assert_eq!(
            classify_failure_with_body(
                404,
                r#"{"error":{"message":"The requested model is unavailable.","code":"model_unavailable"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::ModelUnavailable)
        );
        // Вариации формулировок релеев и вендоров.
        assert_eq!(
            classify_failure_with_body(404, r#"{"error":"model not found"}"#, &[], &[]),
            Some(FailureKind::ModelUnavailable)
        );
        assert_eq!(
            classify_failure_with_body(400, "Unknown model: foo", &[], &[]),
            Some(FailureKind::ModelUnavailable)
        );
        // Обычный 404 без маркеров модели остаётся ошибкой запроса.
        assert_eq!(
            classify_failure_with_body(404, r#"{"error":"no route"}"#, &[], &[]),
            Some(FailureKind::BadRequest)
        );
        // Тот же текст в 5xx — «сервис временно без модели»: ждать, а не
        // менять участника.
        assert_eq!(
            classify_failure_with_body(503, "model is unavailable", &[], &[]),
            Some(FailureKind::ProviderTransient)
        );
        // Ключ не виноват: ни кулдауна, ни деактивации, ни ретрая на том же
        // провайдере.
        assert_eq!(FailureKind::ModelUnavailable.cooldown(None), Duration::ZERO);
        assert!(!FailureKind::ModelUnavailable.deactivates_key());
        assert!(!FailureKind::ModelUnavailable.is_retryable());
    }

    #[test]
    fn model_deprecated_code_is_model_unavailable() {
        // infron (18.12.2026): `404 {"code":"model_deprecated", …}` — код без
        // привычной фразы `model has been deprecated`. До правки уходил в
        // `BadRequest` → в связке `Neutral` → 335 холостых запросов на мёртвую
        // модель вместо перехода к следующему участнику.
        assert_eq!(
            classify_failure_with_body(
                404,
                r#"{"error":{"message":"Model deprecated: sunset 2026-12-15","code":"model_deprecated"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::ModelUnavailable)
        );
        // Только текст, без кода — тот же класс.
        assert_eq!(
            classify_failure_with_body(404, "Model deprecated (sunset 2026-12-15)", &[], &[]),
            Some(FailureKind::ModelUnavailable)
        );
        // Код `model_not_found` — тоже недоступная модель, а не ошибка запроса.
        assert_eq!(
            classify_failure_with_body(
                404,
                r#"{"error":{"code":"model_not_found","message":"gone"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::ModelUnavailable)
        );
    }

    #[test]
    fn openrouter_shared_pool_is_provider_transient_not_key_limit() {
        // OpenRouter/Decart (18.12.2026): лимит исчерпан общим пулом апстрима,
        // ключ жив. Класс — transient: ключ не баним, другие модели того же
        // ключа (muse-ember) продолжают работать.
        let with_overloaded = r#"{"error":{"message":"z-ai/glm-5.3:free is temporarily rate-limited upstream. Please retry shortly.","code":429,"metadata":{"provider_error_code":"overloaded","limit_source":"upstream_provider_shared_pool"}}}"#;
        assert_eq!(
            classify_failure_with_body(429, with_overloaded, &[], &[]),
            Some(FailureKind::ProviderTransient)
        );
        // Без слова `overloaded` — раньше падало в `Unknown` (бан всего ключа
        // 60 с–2 ч). `limit_source` обязан решать это сам.
        let without_overloaded = r#"{"error":{"message":"z-ai/glm-5.3:free is temporarily rate-limited upstream.","code":429,"metadata":{"limit_source":"upstream_provider_shared_pool"}}}"#;
        assert_eq!(
            classify_failure_with_body(429, without_overloaded, &[], &[]),
            Some(FailureKind::ProviderTransient)
        );
        // Тот же текст без `limit_source` — минутный лимит ключа, а не Unknown.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"message":"temporarily rate-limited upstream"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::KeyRateLimit)
        );
    }

    #[test]
    fn extract_error_meta_reads_provider_code_and_limit_source() {
        let body = r#"{"error":{"code":429,"metadata":{"provider_error_code":"overloaded","limit_source":"upstream_provider_shared_pool"}}}"#;
        let meta = extract_error_meta(body);
        assert_eq!(meta.provider_error_code.as_deref(), Some("overloaded"));
        assert_eq!(
            meta.limit_source.as_deref(),
            Some("upstream_provider_shared_pool")
        );
        // Не-JSON и тело >64 КБ не парсим — пустые метаданные, без паники.
        assert_eq!(extract_error_meta("not json"), ErrorBodyMeta::default());
        let huge = "x".repeat(65 * 1024);
        assert_eq!(extract_error_meta(&huge), ErrorBodyMeta::default());
    }

    #[test]
    fn only_key_dead_deactivates_key() {
        assert!(FailureKind::KeyDead.deactivates_key());
        assert!(!FailureKind::KeyExhausted.deactivates_key());
        assert!(!FailureKind::KeyRateLimit.deactivates_key());
        assert!(!FailureKind::ProviderTransient.deactivates_key());
        assert!(!FailureKind::Unknown.deactivates_key());
        assert!(!FailureKind::BadRequest.deactivates_key());
        assert!(!FailureKind::ModelUnavailable.deactivates_key());
    }

    #[test]
    fn retryable_buckets_are_transient_only() {
        assert!(FailureKind::KeyRateLimit.is_retryable());
        assert!(FailureKind::ProviderTransient.is_retryable());
        assert!(FailureKind::Unknown.is_retryable());
        assert!(!FailureKind::BadRequest.is_retryable());
        assert!(!FailureKind::KeyDead.is_retryable());
        assert!(!FailureKind::KeyExhausted.is_retryable());
    }

    #[test]
    fn busy_codes_are_recognised_case_insensitively() {
        for code in BUSY_PROVIDER_CODES {
            assert_eq!(
                busy_kind_for_code(code, &[]),
                Some(FailureKind::ProviderTransient),
                "{code}"
            );
            assert_eq!(
                busy_kind_for_code(&code.to_uppercase(), &[]),
                Some(FailureKind::ProviderTransient),
                "верхний регистр {code}"
            );
        }
        assert_eq!(busy_kind_for_code("", &[]), None);
        assert_eq!(busy_kind_for_code("rate_limit_exceeded", &[]), None);
    }

    #[test]
    fn provider_configured_codes_extend_the_table() {
        let extra = vec!["custom_busy".to_string(), "  also_busy  ".to_string()];
        assert_eq!(
            busy_kind_for_code("custom_busy", &extra),
            Some(FailureKind::ProviderTransient)
        );
        assert_eq!(
            busy_kind_for_code("ALSO_BUSY", &extra),
            Some(FailureKind::ProviderTransient)
        );
        assert_eq!(
            busy_kind_for_code("upstream_busy", &extra),
            Some(FailureKind::ProviderTransient)
        );
        assert_eq!(busy_kind_for_code("", &["".to_string()]), None);
    }

    #[test]
    fn numeric_status_codes_are_transient() {
        // Google кладёт код числом внутри тела: `{"code":503,...}`.
        for code in TRANSIENT_STATUS_CODES {
            assert_eq!(
                busy_kind_for_code(code, &[]),
                Some(FailureKind::ProviderTransient),
                "числовой код {code}"
            );
        }
        // 429 в таблицу «занято» не входит: у лимита ключа своя корзина.
        assert_eq!(busy_kind_for_code("429", &[]), None);
        // Неизвестный числовой код — не занято.
        assert_eq!(busy_kind_for_code("418", &[]), None);
    }

    #[test]
    fn grpc_status_names_are_transient() {
        // Второе поле того же кадра Google.
        assert_eq!(
            busy_kind_for_code("UNAVAILABLE", &[]),
            Some(FailureKind::ProviderTransient)
        );
        assert_eq!(
            busy_kind_for_code("unavailable", &[]),
            Some(FailureKind::ProviderTransient),
            "регистр не важен"
        );
        assert_eq!(
            busy_kind_for_code("DEADLINE_EXCEEDED", &[]),
            Some(FailureKind::ProviderTransient)
        );
        // RESOURCE_EXHAUSTED двусмыслен (лимит ИЛИ квота) — в «занято» не входит.
        assert_eq!(busy_kind_for_code("RESOURCE_EXHAUSTED", &[]), None);
    }

    #[test]
    fn pair_of_codes_is_classified_as_one_refusal() {
        let none: &[String] = &[];
        // Живая форма Google: код числом + gRPC-статус.
        assert_eq!(
            busy_kind_for_codes(Some("503"), Some("UNAVAILABLE"), none),
            Some(FailureKind::ProviderTransient)
        );
        // Достаточно любого из двух.
        assert_eq!(
            busy_kind_for_codes(None, Some("UNAVAILABLE"), none),
            Some(FailureKind::ProviderTransient)
        );
        assert_eq!(
            busy_kind_for_codes(Some("503"), None, none),
            Some(FailureKind::ProviderTransient)
        );
        // Строковый код вендора по-прежнему работает.
        assert_eq!(
            busy_kind_for_codes(Some("upstream_busy"), None, none),
            Some(FailureKind::ProviderTransient)
        );
        // Ни одного известного обозначения — не занято.
        assert_eq!(
            busy_kind_for_codes(Some("boom"), Some("CRASHED"), none),
            None
        );
        assert_eq!(busy_kind_for_codes(None, None, none), None);
    }

    #[test]
    fn retry_after_is_lower_bound_for_rate_limit() {
        // Короткий Retry-After — законный сигнал: 2 с поднимаем только до
        // минимальных 5 с, а не до прежней минуты (dahl `parallel_key_limit`).
        assert_eq!(
            FailureKind::KeyRateLimit.cooldown(Some(Duration::from_secs(2))),
            MIN_RATE_LIMIT_COOLDOWN
        );
        assert_eq!(
            FailureKind::KeyRateLimit.cooldown(Some(Duration::from_secs(90))),
            Duration::from_secs(90)
        );
        assert_eq!(
            FailureKind::KeyRateLimit.cooldown(None),
            DEFAULT_RATE_LIMIT_COOLDOWN
        );
        // 5xx с Retry-After: 5 не короче обычных 15 с.
        assert_eq!(
            FailureKind::ProviderTransient.cooldown(Some(Duration::from_secs(5))),
            TRANSIENT_COOLDOWN
        );
    }

    #[test]
    fn unknown_cooldown_escalates_with_streak() {
        assert_eq!(
            FailureKind::Unknown.cooldown_with_streak(None, 1),
            Duration::from_secs(60)
        );
        assert_eq!(
            FailureKind::Unknown.cooldown_with_streak(None, 2),
            Duration::from_secs(300)
        );
        assert_eq!(
            FailureKind::Unknown.cooldown_with_streak(None, 3),
            Duration::from_secs(1800)
        );
        assert_eq!(
            FailureKind::Unknown.cooldown_with_streak(None, 4),
            Duration::from_secs(7200)
        );
        // У штатных корзин серия не меняет длительность.
        assert_eq!(
            FailureKind::ProviderTransient.cooldown_with_streak(None, 9),
            TRANSIENT_COOLDOWN
        );
    }

    #[test]
    fn unhinted_429_quota_exceeded_escalates_instead_of_immediate_6h() {
        // ТЗ спеца 10.12.2026 (08+09): живой Intern-ответ — 201 байт, голый
        // `429 quota_exceeded` без биллинг/дневных слов и без срока. Раньше код
        // `"quota_exceeded"` безусловно сидел в `KEY_QUOTA_CODES`, и первый же
        // отказ вешал ключу 6 ч. Теперь: доказанная квота — прежний жёсткий путь,
        // голый неподсказанный — эскалация по ключу.
        const INTERN: &str = r#"{"error":{"message":"quota exceeded","type":"quota_exceeded","param":null,"code":"quota_exceeded","trace_id":"t"},"request_id":"r"}"#;
        let keys = vec![key("a", true)];
        let rot = KeyRotation::new();
        let kind = classify_failure_with_body(429, INTERN, &[], &[]).expect("класс");
        assert_eq!(kind, FailureKind::QuotaExceededUnhinted);
        assert!(!kind.deactivates_key());
        assert!(kind.is_retryable(), "мягкая квота лечится повтором");
        let steps = [60u64, 300, 1800, 7200, 21600];
        for (i, &secs) in steps.iter().enumerate() {
            rot.mark_failure_for("intern", "a", kind, None, None);
            let remaining = rot
                .cooldown_remaining("intern", "a")
                .expect("кулдаун поставлен");
            assert!(
                remaining.as_secs() >= secs - 2 && remaining.as_secs() <= secs,
                "ступень {}: ждали ~{secs} с, осталось {:?}",
                i + 1,
                remaining
            );
            // Терминальность — только с 3-й ступени (streak >= 3).
            assert_eq!(
                rot.all_keys_terminal("intern", &keys, None),
                i + 1 >= 3,
                "ступень {}: all_keys_terminal",
                i + 1
            );
        }
        // Успех сбрасывает серию: следующий отказ снова ступень 1.
        rot.mark_success_for("intern", "a", None);
        rot.mark_failure_for("intern", "a", kind, None, None);
        let remaining = rot.cooldown_remaining("intern", "a").expect("кулдаун");
        assert!(
            remaining.as_secs() >= 58 && remaining.as_secs() <= 60,
            "после успеха серия с нуля: {:?}",
            remaining
        );
        assert!(!rot.all_keys_terminal("intern", &keys, None));

        // Доказанная квота по-прежнему жёсткая.
        assert_eq!(
            classify_failure_with_body(402, r#"{"error":{"code":"insufficient_quota"}}"#, &[], &[]),
            Some(FailureKind::KeyExhausted)
        );
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"code":"insufficient_user_quota"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::KeyExhausted)
        );
        // Биллинг-слово в тексте — тоже доказанная квота, не мягкая.
        assert_eq!(
            classify_failure_with_body(
                429,
                r#"{"error":{"message":"quota exceeded: credit balance too low"}}"#,
                &[],
                &[]
            ),
            Some(FailureKind::KeyExhausted)
        );
        // Явный срок от провайдера превращает голый quota_exceeded в жёсткую квоту.
        assert_eq!(
            classify_with_retry_after(429, INTERN, &[], &[], Some(Duration::from_secs(3600))),
            Some(FailureKind::KeyExhausted)
        );
        // Пользовательский маркер квоты — доказанная квота.
        assert_eq!(
            classify_failure_with_body(429, INTERN, &[], &["quota_exceeded".to_string()]),
            Some(FailureKind::KeyExhausted)
        );
    }

    #[test]
    fn rate_limit_reset_from_body_prefers_second_level_bucket() {
        // ТЗ спеца проверка №3: `20ms` от полного соседнего бакета не должен
        // побеждать `6m0s` в общем минимуме.
        let body = r#"{"error":{"metadata":{"headers":{"x-ratelimit-reset-requests":"6m0s","x-ratelimit-reset-tokens":"20ms"}}}}"#;
        assert_eq!(
            rate_limit_reset_from_body(body),
            Some(Duration::from_secs(360))
        );
    }

    #[test]
    fn backoff_respects_cap_and_jitter_bounds() {
        let cfg = retry_cfg();
        for attempt in 1..=8 {
            for seed in 0..32 {
                let d = backoff_delay_seeded(attempt, &cfg, seed);
                assert!(d <= Duration::from_millis(cfg.max_delay_ms), "{:?}", d);
                assert!(d >= Duration::from_millis(1), "{:?}", d);
            }
        }
        // 20 попыток не переполняют u64 и упираются в потолок.
        assert_eq!(
            backoff_delay_seeded(200, &cfg, 7),
            Duration::from_millis(cfg.max_delay_ms)
        );
    }

    #[test]
    fn positive_jitter_never_shortens_retry_after() {
        let d = Duration::from_secs(60);
        for seed in 0..32 {
            let j = positive_jitter(d, 20, seed);
            assert!(j >= d, "{:?}", j);
            assert!(j <= Duration::from_secs(72), "{:?}", j);
        }
    }

    #[test]
    fn parse_retry_after_seconds_form() {
        assert_eq!(parse_retry_after(Some("30")), Some(Duration::from_secs(30)));
        assert_eq!(
            parse_retry_after(Some("  7 ")),
            Some(Duration::from_secs(7))
        );
        assert_eq!(parse_retry_after(Some("")), None);
        assert_eq!(parse_retry_after(None), None);
        assert_eq!(parse_retry_after(Some("позже")), None);
    }

    #[test]
    fn parse_retry_after_keeps_provider_value() {
        // Срок провайдера не обрезаем: кулдаун ключа ограничивает класс отказа,
        // а клиенту нужен честный `Retry-After`.
        assert_eq!(
            parse_retry_after(Some("76353")),
            Some(Duration::from_secs(76353))
        );
    }

    #[test]
    fn parse_retry_after_http_date_form() {
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT")),
            Some(Duration::from_secs(0))
        );
        let future = parse_retry_after(Some("Wed, 21 Oct 2099 07:28:00 GMT")).expect("date");
        assert!(future > Duration::from_secs(60), "{:?}", future);
    }

    #[test]
    fn retry_after_from_tokenharbor_message() {
        let body = r#"{"error":"rate_limited","message":"Too many allowance checks from this address. Once a minute is plenty; try again in 10 s."}"#;
        assert_eq!(
            FailureKind::KeyRateLimit.retry_after_with_body(None, body),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            FailureKind::KeyRateLimit.retry_after_with_body(Some(Duration::from_secs(3)), body),
            Some(Duration::from_secs(3)),
            "заголовок авторитетнее тела"
        );
        assert_eq!(
            FailureKind::KeyRateLimit.retry_after_with_body(
                None,
                r#"{"error":"rate_limited","message":"try again in 4 seconds"}"#,
            ),
            Some(Duration::from_secs(4))
        );
    }

    #[test]
    fn fill_first_sticks_to_active_key() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true), key("c", true)];
        assert_eq!(rot.pick_key("groq", &keys, None), Some("a".to_string()));
        assert_eq!(rot.pick_key("groq", &keys, None), Some("a".to_string()));
        assert_eq!(rot.pick_key("groq", &keys, None), Some("a".to_string()));
    }

    #[test]
    fn fill_first_switches_on_failure_and_does_not_return() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        assert_eq!(rot.pick_key("groq", &keys, None), Some("a".to_string()));
        rot.mark_failure(
            "groq",
            "a",
            FailureKind::KeyRateLimit,
            Some(Duration::from_secs(60)),
        );
        assert_eq!(rot.pick_key("groq", &keys, None), Some("b".to_string()));
        // Кулдаун «a» истёк, но активным остаётся «b»: кэш не теряем.
        rot.clear_cooldown("groq", "a");
        assert_eq!(rot.pick_key("groq", &keys, None), Some("b".to_string()));
    }

    #[test]
    fn no_reset_when_all_keys_sleeping() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        rot.mark_failure(
            "groq",
            "a",
            FailureKind::KeyRateLimit,
            Some(Duration::from_secs(60)),
        );
        rot.mark_failure(
            "groq",
            "b",
            FailureKind::KeyRateLimit,
            Some(Duration::from_secs(60)),
        );
        assert_eq!(rot.pick_key("groq", &keys, None), None);
        assert!(rot.min_cooldown_remaining("groq", &keys, None).is_some());
        assert!(!rot.all_keys_terminal("groq", &keys, None));
    }

    #[test]
    fn all_terminal_detects_dead_and_exhausted_keys() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        rot.mark_failure("groq", "a", FailureKind::KeyDead, None);
        rot.mark_failure("groq", "b", FailureKind::KeyExhausted, None);
        assert!(rot.all_keys_terminal("groq", &keys, None));
    }

    #[test]
    fn model_quota_is_scoped_to_model() {
        assert!(!FailureKind::ModelQuotaExhausted.deactivates_key());
        assert!(!FailureKind::ModelQuotaExhausted.is_retryable());
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        assert_eq!(
            rot.pick_key_for("th", &keys, None, Some(":free"), KeyMode::FillFirst, None),
            Some("a".to_string())
        );
        rot.mark_failure_for(
            "th",
            "a",
            FailureKind::ModelQuotaExhausted,
            None,
            Some(":free"),
        );
        // Платная модель на том же ключе жива; free-модель уходит на b.
        assert!(rot.is_available_for("th", "a", "paid"));
        assert!(!rot.is_available_for("th", "a", ":free"));
        assert_eq!(
            rot.pick_key_for("th", &keys, None, Some(":free"), KeyMode::FillFirst, None),
            Some("b".to_string())
        );
        assert!(!rot.all_keys_terminal_for("th", &keys, None, Some(":free")));
        assert!(!rot.all_keys_terminal_for("th", &keys, None, Some("paid")));
        rot.mark_failure_for(
            "th",
            "b",
            FailureKind::ModelQuotaExhausted,
            None,
            Some(":free"),
        );
        assert!(rot.all_keys_terminal_for("th", &keys, None, Some(":free")));
        // Ложного «все ключи исчерпаны» для платной модели нет.
        assert!(!rot.all_keys_terminal_for("th", &keys, None, Some("paid")));
    }

    #[test]
    fn transient_after_model_quota_is_not_terminal() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true)];
        rot.mark_failure_for(
            "th",
            "a",
            FailureKind::ModelQuotaExhausted,
            None,
            Some(":free"),
        );
        assert!(rot.all_keys_terminal_for("th", &keys, None, Some(":free")));
        // Карантин той же пары истёк, и её срезал transient-отказ: это сон на
        // секунды, а не терминал — класс пары перезаписан вместе с кулдауном.
        rot.mark_failure_for(
            "th",
            "a",
            FailureKind::ProviderTransient,
            None,
            Some(":free"),
        );
        assert!(!rot.all_keys_terminal_for("th", &keys, None, Some(":free")));
    }

    #[test]
    fn probe_member_keys_distinguishes_ready_and_no_eligible() {
        let rot = KeyRotation::new();
        assert_eq!(
            rot.probe_member_keys("th", &[], None, Some(":free")),
            MemberKeysStatus::NoEligibleKeys
        );
        let keys = vec![key("a", false), key("b", false)];
        assert_eq!(
            rot.probe_member_keys("th", &keys, None, Some(":free")),
            MemberKeysStatus::NoEligibleKeys,
            "выключенные ключи не считаются подходящими"
        );
        let keys = vec![key("a", true), key("b", false)];
        assert_eq!(
            rot.probe_member_keys("th", &keys, None, Some(":free")),
            MemberKeysStatus::Ready
        );
        // Фильтр `allowed` сужает набор так же, как в pick_key_for.
        assert_eq!(
            rot.probe_member_keys("th", &keys, Some(&["b".to_string()]), Some(":free")),
            MemberKeysStatus::NoEligibleKeys
        );
    }

    #[test]
    fn probe_member_keys_reports_nearest_wakeup_and_terminality() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        rot.mark_failure("th", "a", FailureKind::KeyDead, None);
        rot.mark_failure("th", "b", FailureKind::ProviderTransient, None);
        match rot.probe_member_keys("th", &keys, None, Some(":free")) {
            MemberKeysStatus::AllCooling {
                remaining,
                terminal,
                kind,
            } => {
                assert!(remaining > Duration::ZERO, "{remaining:?}");
                assert!(!terminal, "transient-сон не терминален");
                assert_eq!(kind, Some(FailureKind::ProviderTransient));
            }
            other => panic!("ожидали AllCooling, получили {other:?}"),
        }
        // Оба ключа мертвы — ждать бессмысленно.
        rot.mark_failure("th", "b", FailureKind::KeyDead, None);
        match rot.probe_member_keys("th", &keys, None, Some(":free")) {
            MemberKeysStatus::AllCooling {
                terminal,
                kind,
                remaining,
            } => {
                assert!(terminal);
                assert_eq!(kind, Some(FailureKind::KeyDead));
                assert!(remaining > Duration::from_secs(60), "{remaining:?}");
            }
            other => panic!("ожидали AllCooling, получили {other:?}"),
        }
    }

    #[test]
    fn probe_member_keys_scopes_model_quota_to_model() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true)];
        rot.mark_failure_for(
            "th",
            "a",
            FailureKind::ModelQuotaExhausted,
            None,
            Some(":free"),
        );
        match rot.probe_member_keys("th", &keys, None, Some(":free")) {
            MemberKeysStatus::AllCooling { terminal, kind, .. } => {
                assert!(terminal, "квота модели — терминальный карантин");
                assert_eq!(kind, Some(FailureKind::ModelQuotaExhausted));
            }
            other => panic!("ожидали AllCooling, получили {other:?}"),
        }
        assert_eq!(
            rot.probe_member_keys("th", &keys, None, Some("paid")),
            MemberKeysStatus::Ready,
            "другая модель того же ключа готова"
        );
    }

    #[test]
    fn one_transient_key_keeps_terminal_false() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        rot.mark_failure("groq", "a", FailureKind::KeyDead, None);
        rot.mark_failure("groq", "b", FailureKind::ProviderTransient, None);
        assert!(!rot.all_keys_terminal("groq", &keys, None));
    }

    #[test]
    fn cooldown_is_scoped_per_provider() {
        let rot = KeyRotation::new();
        rot.mark_failure("groq", "a", FailureKind::KeyDead, None);
        let keys = vec![key("a", true)];
        assert_eq!(rot.pick_key("deepseek", &keys, None), Some("a".to_string()));
        assert_eq!(rot.pick_key("groq", &keys, None), None);
    }

    #[test]
    fn deactivated_key_is_never_a_candidate() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", false), key("b", true)];
        assert_eq!(rot.pick_key("groq", &keys, None), Some("b".to_string()));
    }

    #[test]
    fn allowed_subset_is_respected_and_ordered() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true), key("c", true)];
        let allowed = vec!["c".to_string()];
        assert_eq!(
            rot.pick_key("groq", &keys, Some(&allowed)),
            Some("c".to_string())
        );
    }

    #[test]
    fn mark_success_resets_streak_and_cooldown() {
        let rot = KeyRotation::new();
        rot.mark_failure("groq", "a", FailureKind::Unknown, None);
        assert!(!rot.is_available("groq", "a"));
        rot.mark_success("groq", "a");
        assert!(rot.is_available("groq", "a"));
        assert_eq!(rot.active_key("groq"), Some("a".to_string()));
    }

    #[test]
    fn clear_cdn_blocked_keeps_other_cooldowns() {
        // E4: CDN-блок жил на старом канале; смена релея/ключей его снимает,
        // а лимиты и квоты (свойства провайдера, а не канала) остаются.
        let rot = KeyRotation::new();
        rot.mark_failure("groq", "a", FailureKind::CdnBlocked, None);
        rot.mark_failure("groq", "b", FailureKind::KeyRateLimit, None);
        rot.mark_failure("other", "a", FailureKind::CdnBlocked, None);

        assert_eq!(rot.clear_cdn_blocked("groq"), 1, "снят ровно один кулдаун");
        assert!(rot.is_available("groq", "a"), "CDN-блок снят");
        assert!(
            !rot.is_available("groq", "b"),
            "лимит ключа — не про канал, остаётся"
        );
        assert!(
            !rot.is_available("other", "a"),
            "другой провайдер не тронут"
        );
    }

    #[test]
    fn clear_cooldown_makes_key_available_again() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true)];
        rot.mark_failure("groq", "a", FailureKind::KeyDead, None);
        assert_eq!(rot.pick_key("groq", &keys, None), None);
        rot.clear_cooldown("groq", "a");
        assert_eq!(rot.pick_key("groq", &keys, None), Some("a".to_string()));
    }

    #[test]
    fn expired_cooldown_becomes_available() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true)];
        // Реальный отказ ставит кулдаун с полом 60с (Retry-After — нижняя
        // граница, нулевой Retry-After пол не отменяет) — ключ спит.
        rot.mark_failure(
            "groq",
            "a",
            FailureKind::KeyRateLimit,
            Some(Duration::from_millis(0)),
        );
        assert_eq!(rot.pick_key("groq", &keys, None), None);
        // «Истечение» проверяем прямым сдвигом метки в прошлое: ждать 60с
        // в юнит-тесте нельзя, а семантика проверяется именно по Instant.
        {
            let mut st = rot.lock();
            st.cooldown.insert(
                ("groq".to_string(), "a".to_string()),
                Instant::now() - Duration::from_millis(1),
            );
        }
        assert_eq!(rot.pick_key("groq", &keys, None), Some("a".to_string()));
    }

    #[test]
    fn cooldown_map_does_not_grow_without_bound() {
        let rot = KeyRotation::new();
        // Кладём 200 уже истёкших кулдаунов (как после долгой работы):
        // следующая запись должна вычистить истёкшие, а не копить вечно.
        {
            let mut st = rot.lock();
            let past = Instant::now() - Duration::from_secs(1);
            for i in 0..200 {
                st.cooldown.insert((format!("groq"), format!("k{i}")), past);
            }
        }
        rot.mark_failure("groq", "fresh", FailureKind::KeyRateLimit, None);
        let len = rot.lock().cooldown.len();
        assert!(len <= 65, "истёкшие кулдауны не вычищены: {len}");
    }

    #[test]
    fn transient_cooldown_is_scoped_to_model() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true)];
        // 503 на deepseek — это свойство пары «ключ + модель», а не ключа.
        rot.mark_failure_for(
            "foglare",
            "a",
            FailureKind::ProviderTransient,
            None,
            Some("deepseek-chat"),
        );
        assert!(
            rot.is_available("foglare", "a"),
            "ключ целиком не должен спать"
        );
        assert!(!rot.is_available_for("foglare", "a", "deepseek-chat"));
        assert!(
            rot.is_available_for("foglare", "a", "glm-4.6"),
            "другая модель того же ключа доступна"
        );
        assert_eq!(
            rot.pick_key_for(
                "foglare",
                &keys,
                None,
                Some("glm-4.6"),
                KeyMode::FillFirst,
                None
            ),
            Some("a".to_string())
        );
        let rem = rot
            .min_cooldown_remaining_for("foglare", &keys, None, Some("deepseek-chat"))
            .expect("модель спит");
        assert!(rem > Duration::from_secs(10), "{rem:?}");
        assert_eq!(
            rot.min_cooldown_remaining_for("foglare", &keys, None, Some("glm-4.6")),
            None,
            "готовая модель не должна давать ожидание"
        );
        // Успех на этой модели снимает только её кулдаун.
        rot.mark_success_for("foglare", "a", Some("deepseek-chat"));
        assert!(rot.is_available_for("foglare", "a", "deepseek-chat"));
    }

    #[test]
    fn key_level_failure_still_blocks_all_models() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true)];
        // 429 — свойство ключа: модели неразличимы, ждём ключ целиком.
        rot.mark_failure(
            "groq",
            "a",
            FailureKind::KeyRateLimit,
            Some(Duration::from_secs(60)),
        );
        assert!(!rot.is_available("groq", "a"));
        assert!(!rot.is_available_for("groq", "a", "any-model"));
        assert_eq!(
            rot.pick_key_for(
                "groq",
                &keys,
                None,
                Some("any-model"),
                KeyMode::FillFirst,
                None
            ),
            None
        );
    }

    #[test]
    fn equal_distribution_distributes_and_sticks() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        let first = rot
            .pick_key_for(
                "google",
                &keys,
                None,
                None,
                KeyMode::EqualDistribution,
                Some("s1"),
            )
            .expect("ключ a");
        assert_eq!(first, "a");
        let second = rot
            .pick_key_for(
                "google",
                &keys,
                None,
                None,
                KeyMode::EqualDistribution,
                Some("s2"),
            )
            .expect("ключ b");
        assert_eq!(second, "b", "вторая сессия уходит на свободный ключ");
        // Ход той же сессии не меняет ключ: prompt-cache сохраняется.
        assert_eq!(
            rot.pick_key_for(
                "google",
                &keys,
                None,
                None,
                KeyMode::EqualDistribution,
                Some("s1")
            ),
            Some("a".to_string())
        );
        // Сбой ключа снимает привязку, сессия уходит на живой ключ.
        rot.mark_failure("google", "a", FailureKind::KeyRateLimit, None);
        assert_eq!(
            rot.pick_key_for(
                "google",
                &keys,
                None,
                None,
                KeyMode::EqualDistribution,
                Some("s1")
            ),
            Some("b".to_string())
        );
    }

    #[test]
    fn model_transient_rebinds_session_away() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        assert_eq!(
            rot.pick_key_for(
                "foglare",
                &keys,
                None,
                Some("m1"),
                KeyMode::EqualDistribution,
                Some("s1")
            ),
            Some("a".to_string())
        );
        rot.mark_failure_for(
            "foglare",
            "a",
            FailureKind::ProviderTransient,
            None,
            Some("m1"),
        );
        // Привязка к упавшей паре снята: та же сессия выбирает здоровый ключ.
        assert_eq!(
            rot.pick_key_for(
                "foglare",
                &keys,
                None,
                Some("m1"),
                KeyMode::EqualDistribution,
                Some("s1")
            ),
            Some("b".to_string())
        );
    }

    #[test]
    fn equal_distribution_without_session_falls_back_to_fill_first() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        for _ in 0..3 {
            assert_eq!(
                rot.pick_key_for(
                    "google",
                    &keys,
                    None,
                    None,
                    KeyMode::EqualDistribution,
                    None
                ),
                Some("a".to_string())
            );
        }
    }

    #[test]
    fn equal_distribution_counts_sessions_per_provider() {
        // Дефект (внешний разбор 09.12.2026): счётчик сессий фильтровал только
        // по `key_id`, а id ключей нумеруются ВНУТРИ провайдера (`k1, k2, …`).
        // Сессии google сдвигали выбор ключей у другого провайдера с теми же id.
        let rot = KeyRotation::new();
        let keys = vec![key("k1", true), key("k2", true)];
        // Сессии google распределяются по своим ключам: k1 → k2 → k1.
        for (session, expect) in [("s1", "k1"), ("s2", "k2"), ("s3", "k1")] {
            assert_eq!(
                rot.pick_key_for(
                    "google",
                    &keys,
                    None,
                    None,
                    KeyMode::EqualDistribution,
                    Some(session)
                ),
                Some(expect.to_string())
            );
        }
        // Первый запрос другого провайдера с теми же id: у него нет своих
        // сессий, значит оба ключа свободны и выбор — первый (k1). Глобальный
        // счётчик по `key_id` вернул бы k2 (у google k1 нагружен сильнее).
        assert_eq!(
            rot.pick_key_for(
                "anthropic",
                &keys,
                None,
                None,
                KeyMode::EqualDistribution,
                Some("other-1")
            ),
            Some("k1".to_string()),
            "сессии другого провайдера не должны сдвигать выбор"
        );
    }

    fn snap(
        reset_at: Option<SystemTime>,
        exhausted: bool,
        models_enabled: bool,
    ) -> KeyQuotaSnapshot {
        KeyQuotaSnapshot {
            reset_at,
            exhausted,
            models_enabled,
            used_pct: Some(0),
            observed_at: SystemTime::now(),
        }
    }

    fn future(d: Duration) -> SystemTime {
        SystemTime::now() + d
    }

    #[test]
    fn nearest_reset_picks_nearest_future_reset() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true), key("c", true)];
        rot.record_key_quota(
            "th",
            "uid-a",
            snap(Some(future(Duration::from_secs(3 * 86400))), false, true),
        );
        rot.record_key_quota(
            "th",
            "uid-b",
            snap(Some(future(Duration::from_secs(2 * 3600))), false, true),
        );
        assert_eq!(
            rot.pick_key_for(
                "th",
                &keys,
                None,
                Some("m:free"),
                KeyMode::NearestReset,
                None
            ),
            Some("b".to_string()),
            "ближайший будущий сброс важнее дальнего"
        );
    }

    #[test]
    fn nearest_reset_expired_and_unstarted_after_future_reset() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true), key("c", true)];
        rot.record_key_quota(
            "th",
            "uid-a",
            snap(
                Some(SystemTime::now() - Duration::from_secs(60)),
                false,
                true,
            ),
        );
        rot.record_key_quota(
            "th",
            "uid-b",
            snap(Some(future(Duration::from_secs(2 * 3600))), false, true),
        );
        rot.record_key_quota("th", "uid-c", snap(None, false, false));
        assert_eq!(
            rot.pick_key_for(
                "th",
                &keys,
                None,
                Some("m:free"),
                KeyMode::NearestReset,
                None
            ),
            Some("b".to_string()),
            "активное будущее окно раньше просроченного и неначатого"
        );

        // Без активных будущих окон просроченное и неначатое идут в порядке конфига.
        let rot2 = KeyRotation::new();
        rot2.record_key_quota("th", "uid-a", snap(None, false, true));
        rot2.record_key_quota(
            "th",
            "uid-b",
            snap(
                Some(SystemTime::now() - Duration::from_secs(60)),
                false,
                true,
            ),
        );
        assert_eq!(
            rot2.pick_key_for(
                "th",
                &keys,
                None,
                Some("m:free"),
                KeyMode::NearestReset,
                None
            ),
            Some("a".to_string())
        );
    }

    #[test]
    fn nearest_reset_keys_without_snapshot_come_last() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        rot.record_key_quota(
            "th",
            "uid-b",
            snap(Some(future(Duration::from_secs(3 * 86400))), false, true),
        );
        assert_eq!(
            rot.pick_key_for(
                "th",
                &keys,
                None,
                Some("m:free"),
                KeyMode::NearestReset,
                None
            ),
            Some("b".to_string()),
            "ключ со снимком важнее ключа без снимка"
        );
    }

    #[test]
    fn nearest_reset_penalizes_exhausted_or_disabled_only_on_free_models() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true), key("c", true)];
        rot.record_key_quota(
            "th",
            "uid-a",
            snap(Some(future(Duration::from_secs(3600))), true, true),
        );
        rot.record_key_quota(
            "th",
            "uid-b",
            snap(Some(future(Duration::from_secs(3 * 86400))), false, true),
        );
        rot.record_key_quota(
            "th",
            "uid-c",
            snap(Some(future(Duration::from_secs(2 * 3600))), false, false),
        );
        assert_eq!(
            rot.pick_key_for(
                "th",
                &keys,
                None,
                Some("m:free"),
                KeyMode::NearestReset,
                None
            ),
            Some("b".to_string()),
            "исчерпанный и выключенный free-tier штрафуются на :free"
        );
        // Если все исчерпаны — берётся ближайший будущий сброс.
        let rot_all = KeyRotation::new();
        rot_all.record_key_quota(
            "th",
            "uid-a",
            snap(Some(future(Duration::from_secs(3 * 86400))), true, true),
        );
        rot_all.record_key_quota(
            "th",
            "uid-b",
            snap(Some(future(Duration::from_secs(2 * 3600))), true, true),
        );
        assert_eq!(
            rot_all.pick_key_for(
                "th",
                &keys[..2],
                None,
                Some("m:free"),
                KeyMode::NearestReset,
                None
            ),
            Some("b".to_string())
        );
        // На платной модели штрафа нет.
        assert_eq!(
            rot.pick_key_for(
                "th",
                &keys,
                None,
                Some("deepseek-v4.1-flash"),
                KeyMode::NearestReset,
                None
            ),
            Some("a".to_string()),
            "на платной модели exhausted/models_enabled не штрафуют"
        );
    }

    #[test]
    fn nearest_reset_expired_exhausted_is_not_exhausted() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        let past = SystemTime::now() - Duration::from_secs(60);
        rot.record_key_quota("th", "uid-a", snap(Some(past), true, true));
        rot.record_key_quota("th", "uid-b", snap(Some(past), false, true));
        // Оба просрочены и без штрафа; tie-break — порядок конфига (a).
        assert_eq!(
            rot.pick_key_for(
                "th",
                &keys,
                None,
                Some("m:free"),
                KeyMode::NearestReset,
                None
            ),
            Some("a".to_string()),
            "exhausted с истёкшим reset_at не считается исчерпанным"
        );
    }

    #[test]
    fn nearest_reset_respects_cooldowns_and_allowed() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        rot.record_key_quota(
            "th",
            "uid-a",
            snap(Some(future(Duration::from_secs(3600))), false, true),
        );
        rot.record_key_quota(
            "th",
            "uid-b",
            snap(Some(future(Duration::from_secs(2 * 3600))), false, true),
        );
        rot.mark_failure_for(
            "th",
            "a",
            FailureKind::ProviderTransient,
            Some(Duration::from_secs(60)),
            Some("m:free"),
        );
        assert_eq!(
            rot.pick_key_for(
                "th",
                &keys,
                None,
                Some("m:free"),
                KeyMode::NearestReset,
                None
            ),
            Some("b".to_string()),
            "модельный кулдаун исключает ключ с минимальным reset_at"
        );
        rot.mark_failure(
            "th",
            "b",
            FailureKind::KeyRateLimit,
            Some(Duration::from_secs(60)),
        );
        assert_eq!(
            rot.pick_key_for(
                "th",
                &keys,
                None,
                Some("m:free"),
                KeyMode::NearestReset,
                None
            ),
            None,
            "оба ключа спят — возврат None без сброса кулдаунов"
        );
        let allowed = vec!["a".to_string()];
        rot.clear_all();
        rot.record_key_quota(
            "th",
            "uid-a",
            snap(Some(future(Duration::from_secs(3600))), false, true),
        );
        rot.record_key_quota(
            "th",
            "uid-b",
            snap(Some(future(Duration::from_secs(60))), false, true),
        );
        assert_eq!(
            rot.pick_key_for(
                "th",
                &keys,
                Some(&allowed),
                Some("m:free"),
                KeyMode::NearestReset,
                None
            ),
            Some("a".to_string()),
            "allowed ограничивает кандидатов"
        );
    }

    #[test]
    fn nearest_reset_does_not_touch_active_or_sessions() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true), key("b", true)];
        rot.record_key_quota(
            "th",
            "uid-b",
            snap(Some(future(Duration::from_secs(60))), false, true),
        );
        let _ = rot.pick_key_for(
            "th",
            &keys,
            None,
            None,
            KeyMode::EqualDistribution,
            Some("s1"),
        );
        let before_active = rot.state.lock().unwrap().active.clone();
        let before_sessions = rot.state.lock().unwrap().sessions.len();
        assert_eq!(
            rot.pick_key_for(
                "th",
                &keys,
                None,
                Some("m:free"),
                KeyMode::NearestReset,
                Some("s1")
            ),
            Some("b".to_string())
        );
        let state = rot.state.lock().unwrap();
        assert_eq!(state.active, before_active);
        assert_eq!(state.sessions.len(), before_sessions);
    }

    #[test]
    fn nearest_reset_snapshots_use_uid_not_id() {
        let rot = KeyRotation::new();
        let mut a = key("k", true);
        a.uid = "u1".to_string();
        let mut b = key("k", true);
        b.uid = "u2".to_string();
        rot.record_key_quota(
            "th",
            "u1",
            snap(Some(future(Duration::from_secs(60))), false, true),
        );
        rot.record_key_quota(
            "th",
            "u2",
            snap(Some(future(Duration::from_secs(3600))), true, true),
        );
        assert!(!rot.quota_snapshot("th", "u1").unwrap().exhausted);
        assert!(rot.quota_snapshot("th", "u2").unwrap().exhausted);
        assert_eq!(rot.state.lock().unwrap().quota.len(), 2);
        let _ = (a, b);
    }

    #[test]
    fn record_key_quota_keeps_cooldowns_and_clear_all_clears_quota() {
        let rot = KeyRotation::new();
        let keys = vec![key("a", true)];
        rot.mark_failure_for(
            "th",
            "a",
            FailureKind::ProviderTransient,
            Some(Duration::from_secs(60)),
            Some("m:free"),
        );
        rot.record_key_quota(
            "th",
            "uid-a",
            snap(Some(future(Duration::from_secs(60))), false, true),
        );
        assert!(rot.quota_snapshot("th", "uid-a").is_some());
        assert_eq!(
            rot.pick_key_for(
                "th",
                &keys,
                None,
                Some("m:free"),
                KeyMode::NearestReset,
                None
            ),
            None,
            "запись снимка не снимает модельный кулдаун"
        );
        rot.clear_all();
        assert!(rot.quota_snapshot("th", "uid-a").is_none());
    }
}
