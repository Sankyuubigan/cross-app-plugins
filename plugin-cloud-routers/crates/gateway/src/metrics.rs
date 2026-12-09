//! Метрики скорости и стабильности провайдеров для дашборда.
//!
//! Источник истины — **попытка** (один HTTP-вызов апстрима), а не клиентский
//! запрос. Один запрос King Orch может сделать до `max_attempts` попыток с
//! паузами до 120 с; если считать «скорость запроса», ретраи исказят картину:
//! успех после пяти отказов выглядел бы медленным, хотя виновата стабильность.
//!
//! Окно — **последние [`RETENTION_DAYS`] суток** на пару «провайдер + модель».
//! Сутки, а не число попыток: вопрос владельца звучит «что было за неделю», а
//! «последние 50 вызовов» на редком трафике (7–37 запросов в день) покрывали
//! непредсказуемый отрезок времени — от часа до месяца.
//!
//! История **переживает перезапуск шлюза**: [`Metrics::load`] поднимает её из
//! `<data_dir>/provider_series.json`, а [`Metrics::record`] сбрасывает на диск
//! не чаще [`FLUSH_EVERY`] и при штатном завершении (тот же приём, что в
//! [`crate::usage_store`]). Битый или отсутствующий файл — пустая история, а не
//! падение: метрики не влияют на маршрутизацию, терять из-за них шлюз нельзя.
//!
//! Время попытки хранится как миллисекунды эпохи (`AttemptRecord::at_ms`), а не
//! как `Instant`: `Instant` после перезапуска невосстановим, а без него окно
//! «7 суток» не переживёт рестарт. Честный трейд-офф: перевод системных часов
//! искажает окно (`Instant` был бы монотонным) — поэтому возраст и промежуток
//! считаются с клампом снизу.
//!
//! Агрегаты считаются на чтение, а не инкрементально: дрейфа между счётчиками
//! и выборкой не существует по построению.
//!
//! Метрики **read-only**: ни одна цифра здесь не влияет на выбор ключа,
//! ретраи или маршрутизацию.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Сколько суток покрывает окно статистики.
///
/// Сутки, а не число попыток: владелец спрашивает «что было за неделю», а
/// «последние 50 вызовов» на редком трафике покрывали случайный отрезок.
/// Совпадает с окном по умолчанию в `/api/usage`.
pub const RETENTION_DAYS: u64 = 7;

/// То же окно в миллисекундах — с ним сравнивается время попытки.
pub const RETENTION_MS: u64 = RETENTION_DAYS * 24 * 60 * 60 * 1000;

/// Потолок записей на серию — предохранитель от буйного дня.
///
/// При реальном трафике (7–37 запросов в день) за неделю набирается ~250
/// попыток, поэтому потолок не рабочий режим, а защита памяти.
pub const MAX_RECORDS_PER_SERIES: usize = 500;

/// Потолок числа серий (провайдер × модель): защита от роста карты.
pub const MAX_SERIES: usize = 200;

/// Файл истории в каталоге данных.
const FILE_NAME: &str = "provider_series.json";

/// Версия формата файла. Несовпадение → история начинается заново: читать
/// чужой формат «как получится» хуже, чем начать с чистого листа.
const FILE_VERSION: u32 = 1;

/// Как часто максимум сбрасывать историю на диск.
///
/// Тот же приём, что в [`crate::usage_store`]: файл на каждый ответ превратил
/// бы метрики в узкое место, а потеря последних секунд при аварийном убийстве
/// процесса — шум.
pub const FLUSH_EVERY: Duration = Duration::from_secs(10);

/// Текущее время в миллисекундах эпохи.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Исход попытки в терминах метрик.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AttemptOutcomeKind {
    /// Успех: апстрим отдал содержимое. Токены могут отсутствовать (`usage`
    /// не пришёл) — это отдельное поле, а не другой исход.
    Success,
    /// Отказ провайдера/канала: transient, rate limit, unknown, пустой 200,
    /// обрыв потока, поздний error-кадр.
    Fail,
    /// Отказ аккаунта (мёртвый ключ, исчерпанная квота). В `fail_rate`
    /// стабильности не входит: это про ключ, а не про сервер.
    KeyFail,
    /// Клиент закрыл соединение: не вина провайдера, в скорость не входит.
    Cancelled,
    /// Ошибка самого запроса (`BadRequest`): вина клиента, исключается везде.
    BadRequest,
    /// Модель недоступна у провайдера (`404 model is unavailable`): запрос
    /// валиден, ключ жив, канал в порядке — сервис не отдаёт эту модель.
    /// Это дефект конфигурации провайдера, а не стабильность канала, поэтому
    /// в обе дроби не входит (как `BadRequest`).
    ModelUnavailable,
}

impl AttemptOutcomeKind {
    /// Короткий ключ исхода для API/дашборда (`GET /api/metrics`): подпись
    /// «последняя попытка …» в карточке комбо. Строки — контракт с JS.
    pub fn key(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Fail => "fail",
            Self::KeyFail => "key_fail",
            Self::Cancelled => "cancelled",
            Self::BadRequest => "bad_request",
            Self::ModelUnavailable => "model_unavailable",
        }
    }

    /// Участвует ли попытка в знаменателе скорости и в доле отказов.
    ///
    /// `ModelUnavailable` входит: статистика должна отражать стабильность
    /// МОДЕЛИ у провайдера (требование владельца 07.12.26), а 404 «модели
    /// нет» — такая же недоступность, как 5xx. Скорость при этом не страдает:
    /// у 404 нет `completion_tokens`, поэтому его время в `speed_eff` не идёт.
    fn in_denominator(self) -> bool {
        matches!(self, Self::Success | Self::Fail | Self::ModelUnavailable)
    }

    /// Отказ канала связи (5xx/обрыв/пустой 200). Доля отказов считается как
    /// `(fail + model_unavailable) / attempts`, поэтому 404 здесь не дублируется.
    pub(crate) fn is_fail(self) -> bool {
        matches!(self, Self::Fail)
    }

    fn is_key_fail(self) -> bool {
        matches!(self, Self::KeyFail)
    }
}

/// Одна попытка — единица учёта.
///
/// Сериализуется целиком: это и есть запись истории на диске.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AttemptRecord {
    /// Момент завершения попытки, миллисекунды эпохи (для окна и сортировки).
    ///
    /// Эпоха, а не `Instant`: история обязана переживать перезапуск шлюза, а
    /// `Instant` после него невосстановим.
    pub at_ms: u64,
    pub outcome: AttemptOutcomeKind,
    /// Время до первого содержательного кадра. `None` — не дошло до контента.
    pub ttft_ms: Option<u64>,
    /// Время от первого кадра до конца тела. `None` — нет валидного TTFT.
    pub gen_ms: Option<u64>,
    /// Полное время попытки: старт запроса → конец тела/ошибка.
    pub wall_ms: u64,
    /// Ожидание перед этой попыткой (backoff/кулдаун). Входит в `speed_eff`,
    /// чтобы ретраи делали провайдера медленнее, а не бесплатными.
    pub wait_ms: u64,
    pub completion_tokens: Option<u64>,
    pub prompt_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    /// Reasoning-токены: **уже входят** в `completion_tokens` (OpenAI/Gemini).
    /// Хранятся отдельно только для разбивки в учёте; к сумме не прибавляются.
    pub reasoning_tokens: Option<u64>,
}

impl AttemptRecord {
    /// Попытка без данных о токенах (отказ на любой стадии).
    pub fn failure(outcome: AttemptOutcomeKind, wall_ms: u64, wait_ms: u64) -> Self {
        Self {
            at_ms: now_ms(),
            outcome,
            ttft_ms: None,
            gen_ms: None,
            wall_ms,
            wait_ms,
            completion_tokens: None,
            prompt_tokens: None,
            cached_tokens: None,
            reasoning_tokens: None,
        }
    }
}

/// Снимок агрегатов одной серии (провайдер+модель) или провайдера целиком.
#[derive(Debug, Clone, Default)]
pub struct SeriesSnapshot {
    pub attempts: usize,
    pub fails: usize,
    pub key_fails: usize,
    pub cancelled: usize,
    pub no_usage: usize,
    /// Отказы «модель недоступна у этого провайдера» (404). Входят в
    /// `fail_rate` вместе с `fails` (требование владельца 07.12.26: ошибки
    /// конфигурации — часть статистики стабильности модели), но считаются
    /// отдельно, чтобы подсказка называла причину.
    pub model_unavailable: usize,
    /// Эффективная скорость: `60 * Σ completion_tokens / Σ(wall+wait)`.
    /// `None` — нет ни одной попытки, годной для расчёта.
    pub speed_eff_tok_min: Option<f64>,
    /// Скорость генерации: `60 * Σ completion_tokens / Σ gen_sec`.
    /// `None` — нет стримовых ответов с валидным TTFT (`Σ gen < 100 мс`).
    pub speed_gen_tok_min: Option<f64>,
    pub ttft_ms_med: Option<u64>,
    pub cache_hit_ratio: Option<f64>,
    /// Сколько времени покрывает окно: от самой старой выборки до последней.
    pub span_ms: u64,
    /// Возраст самой последней попытки (мс): «когда провайдер работал».
    pub last_age_ms: Option<u64>,
    /// Возраст самого недавнего УСПЕХА (мс): «когда модель последний раз
    /// ответила». `None` — успешных попыток в окне не было вовсе. Отдельно от
    /// `last_age_ms`: свежая попытка-отказ не должна затирать факт, что две
    /// минуты назад модель работала (дашборд вкладки «Комбо»).
    pub last_success_age_ms: Option<u64>,
    /// Исход самой последней попытки в окне (по `at_ms`): мгновенная картина
    /// «живая сейчас или только что отказала» для той же подписи.
    pub last_outcome: Option<AttemptOutcomeKind>,
}

impl SeriesSnapshot {
    /// Доля отказов: `(fail + model_unavailable) / attempts`.
    ///
    /// 404 «модель недоступна» — отказ для статистики: иначе снятая с тарифа
    /// модель держит «100% успешных» по старым 2xx (живой случай 07.12.26).
    /// `KeyFail`, `BadRequest`, `Cancelled` остаются вне дроби — это не
    /// стабильность модели. `attempts` — знаменатель по построению (успехи и
    /// отказы, прошедшие `in_denominator`), отказы второй раз не прибавляются.
    pub fn fail_rate(&self) -> Option<f64> {
        if self.attempts == 0 {
            return None;
        }
        Some((self.fails + self.model_unavailable) as f64 / self.attempts as f64)
    }

    /// «Мёртв» ли провайдер прямо сейчас: токенов ноль, но отказы есть.
    ///
    /// Отличие от «нет usage» (вердикт эксперта, п. 2): провайдер, который
    /// отвечает, но не шлёт `usage`, — не нулевой, а неизвестный.
    pub fn is_dead(&self) -> bool {
        self.speed_eff_tok_min.is_none() && self.fails > 0 && self.no_usage == 0
    }

    /// Провайдер отвечает, но токены не посчитать: `usage` не пришёл.
    pub fn is_usage_unknown(&self) -> bool {
        self.speed_eff_tok_min.is_none() && self.no_usage > 0 && self.fails == 0
    }
}

#[derive(Default)]
struct Series {
    records: VecDeque<AttemptRecord>,
}

impl Series {
    /// Добавить попытку и подрезать историю: окно [`RETENTION_MS`] и потолок
    /// [`MAX_RECORDS_PER_SERIES`].
    ///
    /// Записи приходят в порядке времени (попытка завершается «сейчас»),
    /// поэтому вытесняется всегда начало очереди.
    fn push(&mut self, rec: AttemptRecord) {
        self.records.push_back(rec);
        let cutoff = now_ms().saturating_sub(RETENTION_MS);
        while self.records.front().is_some_and(|r| r.at_ms < cutoff) {
            self.records.pop_front();
        }
        while self.records.len() > MAX_RECORDS_PER_SERIES {
            self.records.pop_front();
        }
    }

    /// Записи в пределах окна — ровно то, что попадает в агрегат.
    ///
    /// Фильтр нужен и на чтение: серия, в которую давно не писали, держит
    /// старые записи в памяти до следующего `push` (или до перезапуска).
    fn windowed(&self) -> Vec<AttemptRecord> {
        let cutoff = now_ms().saturating_sub(RETENTION_MS);
        self.records
            .iter()
            .filter(|r| r.at_ms >= cutoff)
            .cloned()
            .collect()
    }
}

/// Процесс-wide хранилище метрик.
pub struct Metrics {
    /// Ключ — `provider\u{1f}model`.
    series: Mutex<HashMap<String, Series>>,
    /// Каталог данных. `None` — чистая RAM-история (юнит-тесты, инструменты):
    /// тогда на диск ничего не пишется и читать нечего.
    data_dir: Option<PathBuf>,
    /// Момент последнего флаша (throttle), как в [`crate::usage_store`].
    /// Отдельный mutex, чтобы не держать карту серий во время записи файла.
    last_flush: Mutex<Instant>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

/// Файл истории: серии «провайдер + модель» с попытками за окно.
#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedFile {
    version: u32,
    series: Vec<PersistedSeries>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedSeries {
    provider: String,
    model: String,
    records: Vec<AttemptRecord>,
}

fn series_path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE_NAME)
}

/// Читать историю с диска. Любая проблема (нет файла, битый JSON, чужая
/// версия) — пустая история: метрики не стоят падения шлюза.
fn load_file(data_dir: &Path) -> HashMap<String, Series> {
    let path = series_path(data_dir);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return HashMap::new();
    };
    let parsed: PersistedFile = match serde_json::from_str(&raw) {
        Ok(p) => p,
        Err(e) => {
            log::warn!(
                "cloud-routers: история метрик {} не прочитана ({e}) — начинаю заново",
                path.display()
            );
            return HashMap::new();
        }
    };
    if parsed.version != FILE_VERSION {
        log::warn!(
            "cloud-routers: история метрик {} версии {} — ожидалась {FILE_VERSION}, начинаю заново",
            path.display(),
            parsed.version
        );
        return HashMap::new();
    }
    let cutoff = now_ms().saturating_sub(RETENTION_MS);
    let mut out = HashMap::new();
    for s in parsed.series {
        let mut series = Series::default();
        for rec in s.records.into_iter().filter(|r| r.at_ms >= cutoff) {
            series.records.push_back(rec);
        }
        if series.records.len() > MAX_RECORDS_PER_SERIES {
            let extra = series.records.len() - MAX_RECORDS_PER_SERIES;
            series.records.drain(..extra);
        }
        if !series.records.is_empty() {
            out.insert(series_key(&s.provider, &s.model), series);
        }
    }
    out
}

/// Записать историю на диск (атомарно). Возвращает человекочитаемую ошибку:
/// вызывающий пишет её в журнал и живёт дальше.
fn save_file(data_dir: &Path, map: &HashMap<String, Series>) -> Result<(), String> {
    let file = PersistedFile {
        version: FILE_VERSION,
        series: map
            .iter()
            .map(|(key, series)| {
                let (provider, model) = split_key(key);
                PersistedSeries {
                    provider: provider.to_string(),
                    model: model.to_string(),
                    records: series.records.iter().cloned().collect(),
                }
            })
            .collect(),
    };
    let json = serde_json::to_string(&file).map_err(|e| e.to_string())?;
    let path = series_path(data_dir);
    cloud_routers_core::store::write_atomic(&path, &json)
        .map_err(|e| format!("Не удалось записать {}: {e}", path.display()))
}

/// Ключ серии. `\u{1f}` (unit separator) не встречается в id провайдеров и
/// моделей, поэтому склейка однозначна.
fn series_key(provider: &str, model: &str) -> String {
    format!("{provider}\u{1f}{model}")
}

fn split_key(key: &str) -> (&str, &str) {
    match key.split_once('\u{1f}') {
        Some((p, m)) => (p, m),
        None => (key, ""),
    }
}

impl Metrics {
    /// История только в памяти: на диск не пишется. Так живут юнит-тесты и
    /// инструменты, которым файл ни к чему.
    pub fn new() -> Self {
        Self {
            series: Mutex::new(HashMap::new()),
            data_dir: None,
            last_flush: Mutex::new(Instant::now()),
        }
    }

    /// Поднять историю из каталога данных: шлюз обязан видеть неделю и после
    /// перезапуска (обновление, падение, ручной стоп).
    pub fn load(data_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            series: Mutex::new(load_file(data_dir)),
            data_dir: Some(data_dir.to_path_buf()),
            last_flush: Mutex::new(Instant::now()),
        })
    }

    /// Сколько серий сейчас в памяти (для диагностики и тестов).
    pub fn series_count(&self) -> usize {
        self.series.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Принудительный флаш на диск (мимо throttle). Для тестов и завершения.
    pub fn flush(&self) -> Result<(), String> {
        self.flush_inner()
    }

    /// Записать попытку. Никогда не паникует и не блокирует вызывающего
    /// надолго: критическая секция — только вставка в очередь.
    pub fn record(&self, provider: &str, model: &str, rec: AttemptRecord) {
        {
            let mut map = self.series.lock().unwrap_or_else(|e| e.into_inner());
            if !map.contains_key(&series_key(provider, model)) && map.len() >= MAX_SERIES {
                // Эвикция самой «старой» серии: у неё самая давняя последняя
                // попытка. O(n) по 200 ключам — незначимо.
                if let Some(victim) = map
                    .iter()
                    .min_by_key(|(_, s)| s.records.back().map(|r| r.at_ms))
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&victim);
                }
            }
            map.entry(series_key(provider, model))
                .or_default()
                .push(rec);
        }
        self.maybe_flush();
    }

    /// Снапшот одной серии (в пределах окна).
    pub fn series(&self, provider: &str, model: &str) -> SeriesSnapshot {
        let map = self.series.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&series_key(provider, model))
            .map(|s| snapshot(s.windowed()))
            .unwrap_or_default()
    }

    /// Снапшот по провайдеру: слияние всех его моделей в пределах окна.
    ///
    /// Окно — общее время (7 суток) для всех участников, поэтому провайдер с
    /// десятью моделями не получает в десять раз более длинную историю.
    pub fn provider(&self, provider: &str) -> (SeriesSnapshot, Vec<(String, SeriesSnapshot)>) {
        let map = self.series.lock().unwrap_or_else(|e| e.into_inner());
        let mut merged: Vec<AttemptRecord> = Vec::new();
        let mut models: Vec<(String, SeriesSnapshot)> = Vec::new();
        for (key, series) in map.iter() {
            let (prov, model) = split_key(key);
            if prov != provider {
                continue;
            }
            let records = series.windowed();
            if records.is_empty() {
                continue;
            }
            models.push((model.to_string(), snapshot(records.clone())));
            merged.extend(records);
        }
        merged.sort_by_key(|r| r.at_ms);
        models.sort_by(|a, b| a.0.cmp(&b.0));
        (snapshot(merged), models)
    }

    /// Все провайдеры, по которым есть хотя бы одна попытка.
    pub fn providers(&self) -> Vec<String> {
        let map = self.series.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<String> = map
            .keys()
            .map(|k| split_key(k).0.to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        out.shrink_to_fit();
        out
    }

    /// Сбросить историю на диск, если с прошлого раза прошло [`FLUSH_EVERY`].
    fn maybe_flush(&self) {
        let due = {
            let mut last = self.last_flush.lock().unwrap_or_else(|e| e.into_inner());
            if last.elapsed() < FLUSH_EVERY {
                false
            } else {
                *last = Instant::now();
                true
            }
        };
        if due {
            if let Err(e) = self.flush_inner() {
                log::warn!("cloud-routers: история метрик не сохранена: {e}");
            }
        }
    }

    /// Записать историю целиком. RAM-only хранилище молча ничего не делает.
    fn flush_inner(&self) -> Result<(), String> {
        let Some(data_dir) = self.data_dir.as_deref() else {
            return Ok(());
        };
        let map = self.series.lock().unwrap_or_else(|e| e.into_inner());
        save_file(data_dir, &map)
    }
}

impl Drop for Metrics {
    fn drop(&mut self) {
        // Штатное завершение (в т.ч. выключение через API): терять последние
        // секунды истории незачем.
        if self.data_dir.is_some() {
            if let Err(e) = self.flush_inner() {
                log::warn!("cloud-routers: финальный флаш метрик не удался: {e}");
            }
        }
    }
}

/// Посчитать агрегаты по выборке.
///
/// Правила (вердикт эксперта):
/// - `NoUsage`, `Cancelled`, `BadRequest` исключаются из **обеих** частей
///   дроби скорости — смешанный трафик (King Orch без `usage` + сторонний с
///   `usage`) иначе занижает скорость вдвое;
/// - `speed_eff` взвешен по времени, а не «среднее средних»: длинная
///   генерация даёт больше токенов и должна весить больше;
/// - `speed_gen` — только стримы с валидным TTFT и `Σ gen >= 100 мс`;
/// - медиана TTFT, а не среднее: один ответ с TTFT 160 с сдвинул бы среднее
///   на десятки секунд.
fn snapshot(records: Vec<AttemptRecord>) -> SeriesSnapshot {
    if records.is_empty() {
        return SeriesSnapshot::default();
    }
    let mut s = SeriesSnapshot::default();
    let mut eff_tokens: u64 = 0;
    let mut eff_millis: u64 = 0;
    let mut gen_tokens: u64 = 0;
    let mut gen_millis: u64 = 0;
    let mut ttfts: Vec<u64> = Vec::new();
    let mut cached: u64 = 0;
    let mut prompt: u64 = 0;

    for r in &records {
        if r.outcome.is_fail() {
            s.fails += 1;
        }
        if r.outcome.is_key_fail() {
            s.key_fails += 1;
        }
        if r.outcome == AttemptOutcomeKind::Cancelled {
            s.cancelled += 1;
        }
        if r.outcome == AttemptOutcomeKind::ModelUnavailable {
            s.model_unavailable += 1;
        }
        if !r.outcome.in_denominator() {
            continue;
        }
        s.attempts += 1;
        match r.completion_tokens {
            Some(tokens) => {
                eff_tokens += tokens;
                eff_millis += r.wall_ms + r.wait_ms;
                if let (Some(gen), Some(_ttft)) = (r.gen_ms, r.ttft_ms) {
                    if gen > 0 && tokens > 0 {
                        gen_tokens += tokens;
                        gen_millis += gen;
                    }
                }
                if let Some(c) = r.cached_tokens {
                    cached += c;
                }
                if let Some(p) = r.prompt_tokens {
                    prompt += p;
                }
            }
            None => {
                // Ответ без usage. Считаем только УСПЕХ: у отказа токенов не
                // бывает по определению, и если писать его сюда, флаг «usage
                // неизвестен» загорится у мёртвого провайдера, а `is_dead`
                // (`no_usage == 0`) не сработает никогда.
                if r.outcome == AttemptOutcomeKind::Success {
                    s.no_usage += 1;
                }
            }
        }
        if let Some(ttft) = r.ttft_ms {
            ttfts.push(ttft);
        }
    }

    if eff_millis > 0 && eff_tokens > 0 {
        s.speed_eff_tok_min = Some(60.0 * eff_tokens as f64 / (eff_millis as f64 / 1000.0));
    }
    // Порог 100 мс: короткие ответы пришли одним чанком, деление на
    // микросекунды дало бы миллионы «токенов в минуту».
    if gen_millis >= 100 && gen_tokens > 0 {
        s.speed_gen_tok_min = Some(60.0 * gen_tokens as f64 / (gen_millis as f64 / 1000.0));
    }
    if !ttfts.is_empty() {
        ttfts.sort_unstable();
        s.ttft_ms_med = Some(ttfts[ttfts.len() / 2]);
    }
    if prompt > 0 {
        s.cache_hit_ratio = Some(cached as f64 / prompt as f64);
    }
    // Промежуток и возраст — от миллисекунд эпохи. Кламп снизу: при переводе
    // системных часов назад «отрицательный» возраст хуже, чем нулевой.
    if let (Some(first), Some(last)) = (
        records.iter().map(|r| r.at_ms).min(),
        records.iter().map(|r| r.at_ms).max(),
    ) {
        s.span_ms = last.saturating_sub(first);
    }
    s.last_age_ms = records
        .iter()
        .map(|r| r.at_ms)
        .max()
        .map(|at| now_ms().saturating_sub(at));
    // Последний успех и исход последней попытки — по тому же `at_ms`.
    // Успех здесь — именно `Success`: `Cancelled` означает «клиент ушёл
    // посреди ответа», а не «модель ответила».
    s.last_success_age_ms = records
        .iter()
        .filter(|r| r.outcome == AttemptOutcomeKind::Success)
        .map(|r| r.at_ms)
        .max()
        .map(|at| now_ms().saturating_sub(at));
    s.last_outcome = records.iter().max_by_key(|r| r.at_ms).map(|r| r.outcome);
    s
}

/// Unix-время старта шлюза (для подписи «с запуска ЧЧ:ММ» в дашборде).
pub fn unix_now_minus(uptime: Duration) -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_sub(uptime)
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(tokens: u64, gen_ms: u64, ttft_ms: u64, wall_ms: u64, wait_ms: u64) -> AttemptRecord {
        AttemptRecord {
            at_ms: crate::metrics::now_ms(),
            outcome: AttemptOutcomeKind::Success,
            ttft_ms: Some(ttft_ms),
            gen_ms: Some(gen_ms),
            wall_ms,
            wait_ms,
            completion_tokens: Some(tokens),
            prompt_tokens: Some(tokens * 10),
            cached_tokens: Some(tokens * 8),
            reasoning_tokens: None,
        }
    }

    #[test]
    fn no_usage_is_excluded_from_both_parts_of_the_ratio() {
        // Один ответ с usage (100 токенов за 1 с) и три без usage.
        // Скорость обязана быть 6000/мин, а не 1500/мин.
        let m = Metrics::new();
        m.record("p", "m", ok(100, 900, 100, 1000, 0));
        for _ in 0..3 {
            m.record(
                "p",
                "m",
                AttemptRecord {
                    at_ms: now_ms(),
                    outcome: AttemptOutcomeKind::Success,
                    ttft_ms: Some(50),
                    gen_ms: Some(500),
                    wall_ms: 30_000,
                    wait_ms: 0,
                    completion_tokens: None,
                    prompt_tokens: None,
                    cached_tokens: None,
                    reasoning_tokens: None,
                },
            );
        }
        let s = m.series("p", "m");
        let speed = s.speed_eff_tok_min.expect("скорость должна считаться");
        assert!((speed - 6000.0).abs() < 1.0, "speed_eff={speed}");
        assert_eq!(s.no_usage, 3);
    }

    fn record_at(m: &Metrics, at_ms: u64, outcome: AttemptOutcomeKind) {
        let mut r = ok(10, 100, 10, 100, 0);
        r.at_ms = at_ms;
        r.outcome = outcome;
        m.record("p", "m", r);
    }

    #[test]
    fn snapshot_knows_last_success_age_and_last_outcome() {
        let now = now_ms();
        let m = Metrics::new();
        // Только отказы: успеха нет, исход последней попытки — отказ.
        record_at(&m, now - 60_000, AttemptOutcomeKind::Fail);
        let s = m.series("p", "m");
        assert_eq!(s.last_success_age_ms, None, "успеха ещё не было");
        assert_eq!(s.last_outcome, Some(AttemptOutcomeKind::Fail));

        // Успех свежее обоих: возраст успеха — от него, исход — успех.
        record_at(&m, now - 5_000, AttemptOutcomeKind::Success);
        let s = m.series("p", "m");
        let age = s.last_success_age_ms.expect("успех был");
        assert!(age >= 5_000 && age < 65_000, "возраст успеха {age} мс");
        assert_eq!(s.last_outcome, Some(AttemptOutcomeKind::Success));

        // Отказ после успеха: возраст успеха не должен сдвигаться.
        record_at(&m, now - 1_000, AttemptOutcomeKind::Fail);
        let s = m.series("p", "m");
        let age = s.last_success_age_ms.expect("успех был");
        assert!(age >= 5_000 && age < 65_000, "возраст успеха {age} мс");
        assert_eq!(s.last_outcome, Some(AttemptOutcomeKind::Fail));
    }

    #[test]
    fn cancels_and_bad_requests_do_not_touch_denominator() {
        let m = Metrics::new();
        m.record("p", "m", ok(60, 1000, 100, 1000, 0));
        m.record(
            "p",
            "m",
            AttemptRecord::failure(AttemptOutcomeKind::Cancelled, 60_000, 0),
        );
        m.record(
            "p",
            "m",
            AttemptRecord::failure(AttemptOutcomeKind::BadRequest, 1, 0),
        );
        let s = m.series("p", "m");
        assert_eq!(s.attempts, 1);
        assert_eq!(s.fails, 0);
        assert_eq!(s.cancelled, 1);
        assert!((s.speed_eff_tok_min.unwrap() - 3600.0).abs() < 1.0);
    }

    #[test]
    fn waits_make_provider_slower() {
        // Те же 60 токенов за 1 с, но с ожиданием 9 с: скорость падает в 10 раз.
        let m = Metrics::new();
        m.record("p", "m", ok(60, 1000, 100, 1000, 0));
        let fast = m.series("p", "m").speed_eff_tok_min.unwrap();
        let m2 = Metrics::new();
        m2.record("p", "m", ok(60, 1000, 100, 1000, 9000));
        let slow = m2.series("p", "m").speed_eff_tok_min.unwrap();
        assert!((fast / slow - 10.0).abs() < 0.1);
    }

    #[test]
    fn key_fails_do_not_pollute_fail_rate() {
        let m = Metrics::new();
        for _ in 0..4 {
            m.record("p", "m", ok(10, 500, 50, 600, 0));
        }
        m.record(
            "p",
            "m",
            AttemptRecord::failure(AttemptOutcomeKind::KeyFail, 100, 0),
        );
        let s = m.series("p", "m");
        assert_eq!(s.key_fails, 1);
        assert_eq!(s.fails, 0);
        assert_eq!(s.fail_rate(), Some(0.0));
    }

    #[test]
    fn model_unavailable_counts_as_failure_in_success_rate() {
        let m = Metrics::new();
        for _ in 0..2 {
            m.record("p", "m", ok(10, 500, 50, 600, 0));
        }
        for _ in 0..2 {
            m.record(
                "p",
                "m",
                AttemptRecord::failure(AttemptOutcomeKind::ModelUnavailable, 100, 0),
            );
        }
        let s = m.series("p", "m");
        // 404 модели — ошибка конфигурации, но в статистике это отказ модели:
        // 2 успеха + 2 недоступности = 50%, а не 100% (живой случай 07.12.26).
        assert_eq!(s.attempts, 4);
        assert_eq!(s.fails, 0); // канал связи не падал
        assert_eq!(s.model_unavailable, 2);
        assert_eq!(s.fail_rate(), Some(0.5));
    }

    #[test]
    fn model_unavailable_only_is_zero_percent_not_no_data() {
        let m = Metrics::new();
        m.record(
            "p",
            "m",
            AttemptRecord::failure(AttemptOutcomeKind::ModelUnavailable, 100, 0),
        );
        let s = m.series("p", "m");
        assert_eq!(s.attempts, 1);
        assert_eq!(s.fail_rate(), Some(1.0));
    }

    #[test]
    fn dead_provider_is_not_usage_unknown() {
        let m = Metrics::new();
        for _ in 0..3 {
            m.record(
                "p",
                "m",
                AttemptRecord::failure(AttemptOutcomeKind::Fail, 500, 0),
            );
        }
        let s = m.series("p", "m");
        assert!(s.is_dead());
        assert!(!s.is_usage_unknown());
        assert_eq!(s.speed_eff_tok_min, None);
        // `attempts` — все попытки, годные для статистики провайдера (успехи
        // И отказы): отказы уже внутри, отдельно прибавлять их нельзя.
        assert_eq!(s.attempts, 3);
        assert_eq!(s.fail_rate(), Some(1.0));
    }

    #[test]
    fn answering_provider_without_usage_is_unknown_not_zero() {
        let m = Metrics::new();
        for _ in 0..3 {
            m.record(
                "p",
                "m",
                AttemptRecord {
                    at_ms: now_ms(),
                    outcome: AttemptOutcomeKind::Success,
                    ttft_ms: Some(80),
                    gen_ms: Some(400),
                    wall_ms: 500,
                    wait_ms: 0,
                    completion_tokens: None,
                    prompt_tokens: None,
                    cached_tokens: None,
                    reasoning_tokens: None,
                },
            );
        }
        let s = m.series("p", "m");
        assert!(!s.is_dead());
        assert!(s.is_usage_unknown());
    }

    #[test]
    fn short_generation_does_not_produce_absurd_speed() {
        // Ответ одним чанком: gen = 0 мс. speed_gen обязан быть None.
        let m = Metrics::new();
        m.record("p", "m", ok(50, 0, 20, 20, 0));
        assert_eq!(m.series("p", "m").speed_gen_tok_min, None);
        // 50 мс генерации — тоже ниже порога 100 мс.
        let m2 = Metrics::new();
        m2.record("p", "m", ok(50, 50, 20, 70, 0));
        assert_eq!(m2.series("p", "m").speed_gen_tok_min, None);
    }

    #[test]
    fn window_keeps_recent_history_and_ignores_stale_records() {
        // 30 хороших попыток, затем шторм из 20 отказов: окно 7 суток держит
        // всё, что случилось в эти сутки, то есть всю историю теста.
        let m = Metrics::new();
        for _ in 0..30 {
            m.record("p", "m", ok(10, 200, 50, 250, 0));
        }
        for _ in 0..20 {
            m.record(
                "p",
                "m",
                AttemptRecord::failure(AttemptOutcomeKind::Fail, 500, 120_000),
            );
        }
        let s = m.series("p", "m");
        assert_eq!(s.attempts, 50);
        assert_eq!(s.fails, 20);
        // Один шторм из 20 не стёр историю: скорость осталась положительной.
        assert!(s.speed_eff_tok_min.is_some());
    }

    #[test]
    fn series_is_capped_by_record_limit() {
        // Предохранитель памяти: даже если все записи внутри окна, в серии не
        // может быть больше MAX_RECORDS_PER_SERIES записей.
        let m = Metrics::new();
        for _ in 0..MAX_RECORDS_PER_SERIES + 25 {
            m.record("p", "m", ok(1, 200, 50, 250, 0));
        }
        assert_eq!(m.series("p", "m").attempts, MAX_RECORDS_PER_SERIES);
    }

    #[test]
    fn provider_merge_covers_all_models_within_window() {
        // Окно — общее время для всех моделей: агрегат провайдера складывает
        // выборки моделей, ограничивает их только 7 суток.
        let m = Metrics::new();
        for _ in 0..40 {
            m.record("p", "a", ok(1, 200, 50, 250, 0));
        }
        for _ in 0..40 {
            m.record("p", "b", ok(1, 200, 50, 250, 0));
        }
        let (snap, models) = m.provider("p");
        assert_eq!(snap.attempts, 80);
        assert_eq!(models.len(), 2);
    }

    #[test]
    fn records_older_than_window_are_excluded() {
        let m = Metrics::new();
        let mut old = ok(10, 200, 50, 250, 0);
        old.at_ms = now_ms().saturating_sub(RETENTION_MS + 60_000);
        m.record("p", "m", old);
        m.record("p", "m", ok(10, 200, 50, 250, 0));
        assert_eq!(
            m.series("p", "m").attempts,
            1,
            "запись старше 7 суток в агрегат не входит"
        );
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cr_gw_metrics_{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("каталог теста");
        dir
    }

    #[test]
    fn history_survives_restart_via_disk() {
        let dir = tmp_dir("roundtrip");
        {
            let m = Metrics::load(&dir);
            m.record("p", "m", ok(100, 900, 100, 1000, 0));
            m.record(
                "p",
                "m",
                AttemptRecord::failure(AttemptOutcomeKind::Fail, 500, 0),
            );
            m.flush().expect("флаш истории");
            assert_eq!(m.series("p", "m").attempts, 2);
        }
        // Новый процесс читает то же, что записал прошлый.
        let m2 = Metrics::load(&dir);
        let s2 = m2.series("p", "m");
        assert_eq!(s2.attempts, 2, "история пережила перезапуск");
        assert_eq!(s2.fails, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn broken_history_file_is_not_fatal() {
        let dir = tmp_dir("broken");
        std::fs::write(series_path(&dir), "{это не json").unwrap();
        let m = Metrics::load(&dir);
        assert_eq!(
            m.series_count(),
            0,
            "битый файл — пустая история, не паника"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn foreign_version_starts_empty() {
        let dir = tmp_dir("version");
        std::fs::write(series_path(&dir), r#"{"version":999,"series":[]}"#).unwrap();
        let m = Metrics::load(&dir);
        assert_eq!(m.series_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_records_are_dropped_on_load() {
        let dir = tmp_dir("stale");
        let json = serde_json::json!({
            "version": FILE_VERSION,
            "series": [{
                "provider": "p",
                "model": "m",
                "records": [{
                    "at_ms": now_ms().saturating_sub(RETENTION_MS + 3_600_000),
                    "outcome": "Fail",
                    "ttft_ms": null,
                    "gen_ms": null,
                    "wall_ms": 10,
                    "wait_ms": 0,
                    "completion_tokens": null,
                    "prompt_tokens": null,
                    "cached_tokens": null,
                    "reasoning_tokens": null
                }]
            }]
        });
        std::fs::write(series_path(&dir), json.to_string()).unwrap();
        let m = Metrics::load(&dir);
        assert_eq!(m.series_count(), 0, "записи старше окна не грузятся");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_hit_ratio_uses_cached_over_prompt() {
        let m = Metrics::new();
        m.record("p", "m", ok(10, 500, 50, 600, 0));
        let s = m.series("p", "m");
        assert!((s.cache_hit_ratio.unwrap() - 0.8).abs() < 0.001);
    }

    #[test]
    fn series_cap_evicts_oldest() {
        let m = Metrics::new();
        for i in 0..MAX_SERIES + 5 {
            m.record("p", &format!("m{i}"), ok(1, 200, 50, 250, 0));
        }
        assert_eq!(m.series_count(), MAX_SERIES);
    }

    #[test]
    fn unknown_provider_is_empty_snapshot() {
        let m = Metrics::new();
        let s = m.series("nope", "nope");
        assert_eq!(s.attempts, 0);
        assert_eq!(s.fail_rate(), None);
        assert_eq!(s.speed_eff_tok_min, None);
    }
}
