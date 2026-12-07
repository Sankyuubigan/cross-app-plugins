//! Метрики скорости и стабильности провайдеров для дашборда.
//!
//! Источник истины — **попытка** (один HTTP-вызов апстрима), а не клиентский
//! запрос. Один запрос King Orch может сделать до `max_attempts` попыток с
//! паузами до 120 с; если считать «скорость запроса», ретраи исказят картину:
//! успех после пяти отказов выглядел бы медленным, хотя виновата стабильность.
//!
//! Кольцо на пару «провайдер + модель» хранит последние [`WINDOW`] попыток.
//! Минутное окно здесь неприменимо: трафик редкий (7–37 запросов в день) и
//! «отказов в минуту» большую часть времени означало бы пустоту.
//! `WINDOW = 50` выбран так, чтобы один полный ретрай-цикл (`max_attempts = 20`)
//! не вытеснял всю предыдущую историю провайдера.
//!
//! Хранение — RAM-only, как [`crate::logbuf::EventLog`]: дашборд честно
//! подписывает окно «с запуска шлюза ЧЧ:ММ», а не выдаёт его за историю.
//! Агрегаты считаются на чтение, а не инкрементально: дрейфа между счётчиками
//! и выборкой не существует по построению.
//!
//! Метрики **read-only**: ни одна цифра здесь не влияет на выбор ключа,
//! ретраи или маршрутизацию.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Размер кольца на пару «провайдер + модель».
///
/// Вердикт эксперта (Q3): 50, а не 20 — иначе один запрос, прогнавший все
/// 20 ретраев, вытеснит всю предыдущую историю провайдера.
pub const WINDOW: usize = 50;

/// Потолок числа колец (провайдер × модель): защита от роста карты.
pub const MAX_SERIES: usize = 200;

/// Исход попытки в терминах метрик.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    /// Участвует ли попытка в знаменателе скорости и в доле отказов.
    fn in_denominator(self) -> bool {
        matches!(self, Self::Success | Self::Fail)
    }

    pub(crate) fn is_fail(self) -> bool {
        matches!(self, Self::Fail)
    }

    fn is_key_fail(self) -> bool {
        matches!(self, Self::KeyFail)
    }
}

/// Одна попытка — единица учёта.
#[derive(Debug, Clone)]
pub struct AttemptRecord {
    /// Момент завершения попытки (для возраста окна и сортировки).
    pub at: Instant,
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
            at: Instant::now(),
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
    /// Отказы «модель недоступна у этого провайдера». Не входят ни в скорость,
    /// ни в `fail_rate`: канал может быть здоров, а модель снята с тарифа.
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
}

impl SeriesSnapshot {
    /// Доля отказов провайдера: только `Fail` (не `KeyFail`, не `BadRequest`).
    ///
    /// `attempts` — знаменатель по построению (успехи и отказы, прошедшие
    /// фильтр `in_denominator`), поэтому отказы второй раз не прибавляются.
    pub fn fail_rate(&self) -> Option<f64> {
        if self.attempts == 0 {
            return None;
        }
        Some(self.fails as f64 / self.attempts as f64)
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
    fn push(&mut self, rec: AttemptRecord) {
        if self.records.len() >= WINDOW {
            self.records.pop_front();
        }
        self.records.push_back(rec);
    }
}

/// Процесс-wide хранилище метрик.
#[derive(Default)]
pub struct Metrics {
    /// Ключ — `provider\u{1f}model`.
    series: Mutex<HashMap<String, Series>>,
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
    pub fn new() -> Self {
        Self::default()
    }

    /// Записать попытку. Никогда не паникует и не блокирует вызывающего
    /// надолго: критическая секция — только вставка в кольцо.
    pub fn record(&self, provider: &str, model: &str, rec: AttemptRecord) {
        let mut map = self.series.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(&series_key(provider, model)) && map.len() >= MAX_SERIES {
            // Эвикция самой «старой» серии: у неё самая давняя последняя
            // попытка. O(n) по 200 ключам — незначимо.
            if let Some(victim) = map
                .iter()
                .min_by_key(|(_, s)| s.records.back().map(|r| r.at))
                .map(|(k, _)| k.clone())
            {
                map.remove(&victim);
            }
        }
        map.entry(series_key(provider, model))
            .or_default()
            .push(rec);
    }

    /// Снапшот одной серии.
    pub fn series(&self, provider: &str, model: &str) -> SeriesSnapshot {
        let map = self.series.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&series_key(provider, model))
            .map(|s| snapshot(s.records.iter().cloned().collect()))
            .unwrap_or_default()
    }

    /// Снапшот по провайдеру: слияние колец всех его моделей, последние
    /// [`WINDOW`] по времени (а не сумма всех колец — иначе провайдер с
    /// десятью моделями имел бы в десять раз более «длинную» историю).
    pub fn provider(&self, provider: &str) -> (SeriesSnapshot, Vec<(String, SeriesSnapshot)>) {
        let map = self.series.lock().unwrap_or_else(|e| e.into_inner());
        let mut merged: Vec<AttemptRecord> = Vec::new();
        let mut models: Vec<(String, SeriesSnapshot)> = Vec::new();
        for (key, series) in map.iter() {
            let (prov, model) = split_key(key);
            if prov != provider {
                continue;
            }
            let records: Vec<AttemptRecord> = series.records.iter().cloned().collect();
            models.push((model.to_string(), snapshot(records.clone())));
            merged.extend(records);
        }
        merged.sort_by_key(|r| r.at);
        if merged.len() > WINDOW {
            merged.drain(..merged.len() - WINDOW);
        }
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

    /// Сколько серий в памяти (для диагностики/тестов).
    pub fn series_count(&self) -> usize {
        self.series.lock().unwrap_or_else(|e| e.into_inner()).len()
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
    if let (Some(first), Some(last)) = (
        records.iter().map(|r| r.at).min(),
        records.iter().map(|r| r.at).max(),
    ) {
        s.span_ms = last.saturating_duration_since(first).as_millis() as u64;
    }
    s.last_age_ms = records
        .iter()
        .map(|r| r.at)
        .max()
        .map(|t| t.elapsed().as_millis() as u64);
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
            at: Instant::now(),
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
        let mut m = Metrics::new();
        m.record("p", "m", ok(100, 900, 100, 1000, 0));
        for _ in 0..3 {
            m.record(
                "p",
                "m",
                AttemptRecord {
                    at: Instant::now(),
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

    #[test]
    fn cancels_and_bad_requests_do_not_touch_denominator() {
        let mut m = Metrics::new();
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
        let mut m = Metrics::new();
        m.record("p", "m", ok(60, 1000, 100, 1000, 0));
        let fast = m.series("p", "m").speed_eff_tok_min.unwrap();
        let mut m2 = Metrics::new();
        m2.record("p", "m", ok(60, 1000, 100, 1000, 9000));
        let slow = m2.series("p", "m").speed_eff_tok_min.unwrap();
        assert!((fast / slow - 10.0).abs() < 0.1);
    }

    #[test]
    fn key_fails_do_not_pollute_fail_rate() {
        let mut m = Metrics::new();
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
    fn dead_provider_is_not_usage_unknown() {
        let mut m = Metrics::new();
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
        let mut m = Metrics::new();
        for _ in 0..3 {
            m.record(
                "p",
                "m",
                AttemptRecord {
                    at: Instant::now(),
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
        let mut m = Metrics::new();
        m.record("p", "m", ok(50, 0, 20, 20, 0));
        assert_eq!(m.series("p", "m").speed_gen_tok_min, None);
        // 50 мс генерации — тоже ниже порога 100 мс.
        let mut m2 = Metrics::new();
        m2.record("p", "m", ok(50, 50, 20, 70, 0));
        assert_eq!(m2.series("p", "m").speed_gen_tok_min, None);
    }

    #[test]
    fn ring_keeps_last_n_and_survives_retry_storm() {
        // 30 хороших попыток, затем шторм из 20 отказов: кольцо N=50
        // сохраняет все 30 хороших и 20 отказов.
        let mut m = Metrics::new();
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
    fn window_is_capped() {
        let mut m = Metrics::new();
        for _ in 0..WINDOW + 25 {
            m.record("p", "m", ok(1, 200, 50, 250, 0));
        }
        assert_eq!(m.series("p", "m").attempts, WINDOW);
    }

    #[test]
    fn provider_merge_takes_last_n_by_time() {
        let mut m = Metrics::new();
        for _ in 0..40 {
            m.record("p", "a", ok(1, 200, 50, 250, 0));
        }
        for _ in 0..40 {
            m.record("p", "b", ok(1, 200, 50, 250, 0));
        }
        let (snap, models) = m.provider("p");
        assert_eq!(snap.attempts, WINDOW, "слияние моделей ограничено WINDOW");
        assert_eq!(models.len(), 2);
    }

    #[test]
    fn cache_hit_ratio_uses_cached_over_prompt() {
        let mut m = Metrics::new();
        m.record("p", "m", ok(10, 500, 50, 600, 0));
        let s = m.series("p", "m");
        assert!((s.cache_hit_ratio.unwrap() - 0.8).abs() < 0.001);
    }

    #[test]
    fn series_cap_evicts_oldest() {
        let mut m = Metrics::new();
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
