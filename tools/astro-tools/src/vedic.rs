//! Ведическая математика: знаки, накшатры, пад­ы, навамша D9, дома и дерево
//! Вимшоттари-даш — порт `agents/astrologist/tools/vedic_math.ts` 1-в-1.
//!
//! Формулы перенесены дословно (включая `Math.floor`-семантику и `Math.round`
//! для миллисекунд): любое «улучшение» здесь сдвигало бы периоды даш.

use chrono::{DateTime, SecondsFormat, Utc};

pub const SIGNS: [&str; 12] = [
    "Овен",
    "Телец",
    "Близнецы",
    "Рак",
    "Лев",
    "Дева",
    "Весы",
    "Скорпион",
    "Стрелец",
    "Козерог",
    "Водолей",
    "Рыбы",
];

pub const NAKSHATRAS: [&str; 27] = [
    "Ашвини",
    "Бхарани",
    "Криттика",
    "Рохини",
    "Мригашира",
    "Ардра",
    "Пунарвасу",
    "Пушья",
    "Ашлеша",
    "Магха",
    "Пурва Пхалгуни",
    "Уттара Пхалгуни",
    "Хаста",
    "Читра",
    "Свати",
    "Вишакха",
    "Анурадха",
    "Джйештха",
    "Мула",
    "Пурва Ашадха",
    "Уттара Ашадха",
    "Шравана",
    "Дхаништха",
    "Шатабхиша",
    "Пурва Бхадрапада",
    "Уттара Бхадрапада",
    "Ревати",
];

pub const DASHA_LORDS: [&str; 9] = [
    "Кету",
    "Венера",
    "Солнце",
    "Луна",
    "Марс",
    "Раху",
    "Юпитер",
    "Сатурн",
    "Меркурий",
];

pub const DASHA_YEARS: [f64; 9] = [7.0, 20.0, 6.0, 10.0, 7.0, 18.0, 16.0, 19.0, 17.0];

/// Длина года даши Sri Surya Siddhanta («Year with 360 tithis») — дефолт
/// `calculate_vimshottari`; боевой тул передаёт год из пресета системы.
pub const DASHA_YEAR_DAYS: f64 = 354.3670680;

pub const MS_PER_DAY: f64 = 86_400_000.0;

/// Описание точки (планета/лагна) — порт `PointInfo`.
#[derive(Debug, Clone, PartialEq)]
pub struct PointInfo {
    pub name: String,
    pub longitude: f64,
    pub is_retrograde: bool,
    pub sign_d1_idx: usize,
    pub sign_d1_name: String,
    pub degree_in_sign: f64,
    pub deg: f64,
    pub min: f64,
    pub sec: f64,
    pub nakshatra_idx: usize,
    pub nakshatra_name: String,
    pub pada: usize,
    pub house_d1: usize,
    pub sign_d9_idx: usize,
    pub sign_d9_name: String,
    pub house_d9: usize,
}

/// Дом Раши (порт `HouseInfo`).
#[derive(Debug, Clone, PartialEq)]
pub struct HouseInfo {
    pub house_number: usize,
    pub sign_idx: usize,
    pub sign_name: String,
    pub planets: Vec<String>,
}

/// Период даши (порт `DashaPeriod`).
#[derive(Debug, Clone, PartialEq)]
pub struct DashaPeriod {
    /// 1=MD, 2=AD, 3=PD, 4=SD, 5=PAD
    pub level: usize,
    pub lord_idx: usize,
    pub lord_name: String,
    /// epoch ms UTC
    pub start_ms: i64,
    pub end_ms: i64,
    pub sub_periods: Vec<DashaPeriod>,
}

impl DashaPeriod {
    /// Идентичность периода для `indexOf`-семантики TS (те же три поля).
    fn same(&self, other: &DashaPeriod) -> bool {
        self.level == other.level
            && self.lord_idx == other.lord_idx
            && self.start_ms == other.start_ms
    }
}

/// Десятичные градусы → целые градусы/минуты/секунды (порт `toDms`).
pub fn to_dms(deg_decimal: f64) -> (f64, f64, f64) {
    let d = deg_decimal.floor();
    let m_full = (deg_decimal - d) * 60.0;
    let m = m_full.floor();
    let s = (m_full - m) * 60.0;
    (d, m, s)
}

/// Сборка описания точки из сидерической долготы (порт `buildPointInfo`).
pub fn build_point_info(
    name: &str,
    lon: f64,
    is_retro: bool,
    lagna_d1_sign: usize,
    lagna_d9_sign: usize,
) -> PointInfo {
    let norm_lon = ((lon % 360.0) + 360.0) % 360.0;
    let sign_d1_idx = (norm_lon / 30.0).floor() as usize;
    let degree_in_sign = norm_lon % 30.0;
    let (deg, min, sec) = to_dms(degree_in_sign);

    let nakshatra_idx = ((norm_lon * 27.0) / 360.0).floor() as usize;
    let total_pada = ((norm_lon * 108.0) / 360.0).floor() as usize;
    let pada = (total_pada % 4) + 1;
    let sign_d9_idx = total_pada % 12;

    let house_d1 = ((sign_d1_idx + 12 - lagna_d1_sign) % 12) + 1;
    let house_d9 = ((sign_d9_idx + 12 - lagna_d9_sign) % 12) + 1;

    PointInfo {
        name: name.to_string(),
        longitude: norm_lon,
        is_retrograde: is_retro,
        sign_d1_idx,
        sign_d1_name: SIGNS[sign_d1_idx].to_string(),
        degree_in_sign,
        deg,
        min,
        sec,
        nakshatra_idx,
        nakshatra_name: NAKSHATRAS[nakshatra_idx].to_string(),
        pada,
        house_d1,
        sign_d9_idx,
        sign_d9_name: SIGNS[sign_d9_idx].to_string(),
        house_d9,
    }
}

/// Рекурсивная генерация подпериодов AD → PD → SD → PAD (порт `generateSubPeriods`).
pub fn generate_sub_periods(
    current_level: usize,
    max_level: usize,
    start_lord_idx: usize,
    parent_start_ms: i64,
    parent_duration_days: f64,
) -> Vec<DashaPeriod> {
    if current_level > max_level {
        return Vec::new();
    }
    let mut periods = Vec::with_capacity(9);
    let mut cursor_ms = parent_start_ms;
    for i in 0..9 {
        let lord_idx = (start_lord_idx + i) % 9;
        let sub_duration_days = parent_duration_days * (DASHA_YEARS[lord_idx] / 120.0);
        let duration_ms = (sub_duration_days * MS_PER_DAY).round() as i64;
        let end_ms = cursor_ms + duration_ms;
        periods.push(DashaPeriod {
            level: current_level,
            lord_idx,
            lord_name: DASHA_LORDS[lord_idx].to_string(),
            start_ms: cursor_ms,
            end_ms,
            sub_periods: generate_sub_periods(
                current_level + 1,
                max_level,
                lord_idx,
                cursor_ms,
                sub_duration_days,
            ),
        });
        cursor_ms = end_ms;
    }
    periods
}

/// Дерево Вимшоттари от сидерической долготы Луны (порт `calculateVimshottari`).
/// Начало первой махадаши восстанавливается назад от рождения по доле
/// пройденной накшатры — вложенные уровни идут точно.
pub fn calculate_vimshottari(
    moon_lon: f64,
    birth_utc_ms: i64,
    max_level: usize,
    year_days: f64,
) -> Vec<DashaPeriod> {
    let norm_moon = ((moon_lon % 360.0) + 360.0) % 360.0;
    let nak_span = 360.0 / 27.0;
    let nak_idx = (norm_moon / nak_span).floor() as usize;
    let first_lord_idx = nak_idx % 9;

    let deg_in_nak = norm_moon % nak_span;
    let fraction_passed = deg_in_nak / nak_span;

    let first_md_full_days = DASHA_YEARS[first_lord_idx] * year_days;
    let elapsed_ms = (first_md_full_days * fraction_passed * MS_PER_DAY).round() as i64;
    let mut cursor_ms = birth_utc_ms - elapsed_ms;

    let mut mahadashas = Vec::with_capacity(9);
    for i in 0..9 {
        let lord_idx = (first_lord_idx + i) % 9;
        let md_days = DASHA_YEARS[lord_idx] * year_days;
        let md_ms = (md_days * MS_PER_DAY).round() as i64;
        let end_ms = cursor_ms + md_ms;
        mahadashas.push(DashaPeriod {
            level: 1,
            lord_idx,
            lord_name: DASHA_LORDS[lord_idx].to_string(),
            start_ms: cursor_ms,
            end_ms,
            sub_periods: generate_sub_periods(2, max_level, lord_idx, cursor_ms, md_days),
        });
        cursor_ms = end_ms;
    }
    mahadashas
}

/// Активная цепочка [MD, AD, PD, SD, PAD] на момент `target_ms`
/// (порт `findActiveDashaChain`): спуск по дереву, каждый уровень — одна ветка.
pub fn find_active_dasha_chain(tree: &[DashaPeriod], target_ms: i64) -> Vec<DashaPeriod> {
    let mut chain = Vec::new();
    let mut slice: &[DashaPeriod] = tree;
    loop {
        let Some(period) = slice
            .iter()
            .find(|p| target_ms >= p.start_ms && target_ms < p.end_ms)
        else {
            break;
        };
        chain.push(period.clone());
        if period.sub_periods.is_empty() {
            break;
        }
        slice = &period.sub_periods;
    }
    chain
}

/// ISO-8601 с миллисекундами и `Z` — как `new Date(ms).toISOString()`.
pub fn iso_from_ms(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_else(|| "Invalid Date".to_string())
}

/// Плоский список цепочки (порт `chainToPlain`).
pub fn chain_to_plain(chain: &[DashaPeriod]) -> Vec<serde_json::Value> {
    chain
        .iter()
        .map(|p| {
            serde_json::json!({
                "level": p.level,
                "lord": p.lord_name,
                "startIso": iso_from_ms(p.start_ms),
                "endIso": iso_from_ms(p.end_ms),
            })
        })
        .collect()
}

/// Братские списки каждого уровня активной ветки (порт `levelSlicesOfChain`).
pub fn level_slices_of_chain<'a>(
    tree: &'a [DashaPeriod],
    chain: &[DashaPeriod],
) -> Vec<Vec<DashaPeriod>> {
    let mut slices: Vec<Vec<DashaPeriod>> = Vec::new();
    let mut slice: Option<&[DashaPeriod]> = Some(tree);
    for period in chain {
        let Some(current) = slice else { break };
        slices.push(current.to_vec());
        slice = Some(&period.sub_periods);
    }
    slices
}

/// Следующие (после активных) периоды каждого уровня (порт `findUpcomingChain`).
pub fn find_upcoming_chain(
    chain: &[DashaPeriod],
    level_lists: &[Vec<DashaPeriod>],
) -> Vec<DashaPeriod> {
    let mut upcoming = Vec::new();
    for (i, period) in chain.iter().enumerate() {
        let Some(siblings) = level_lists.get(i) else {
            continue;
        };
        if let Some(idx) = siblings.iter().position(|p| p.same(period)) {
            if idx + 1 < siblings.len() {
                upcoming.push(siblings[idx + 1].clone());
            }
        }
    }
    upcoming
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_have_expected_sizes() {
        assert_eq!(SIGNS.len(), 12);
        assert_eq!(NAKSHATRAS.len(), 27);
        assert_eq!(DASHA_LORDS.len(), 9);
        assert_eq!(DASHA_YEARS.iter().sum::<f64>(), 120.0);
    }

    #[test]
    fn to_dms_splits_degrees() {
        let (d, m, s) = to_dms(15.5);
        assert_eq!((d, m), (15.0, 30.0));
        assert!(s.abs() < 1e-9);
    }

    #[test]
    fn build_point_info_aries_start() {
        let p = build_point_info("Тест", 0.0, false, 0, 0);
        assert_eq!(p.sign_d1_idx, 0);
        assert_eq!(p.sign_d1_name, "Овен");
        assert_eq!(p.nakshatra_idx, 0);
        assert_eq!(p.nakshatra_name, "Ашвини");
        assert_eq!(p.pada, 1);
        assert_eq!(p.sign_d9_idx, 0);
        assert_eq!(p.house_d1, 1);
        assert_eq!(p.house_d9, 1);
    }

    #[test]
    fn build_point_info_30_degrees_is_taurus_krittika() {
        let p = build_point_info("Тест", 30.0, true, 0, 0);
        assert_eq!(p.sign_d1_idx, 1);
        assert_eq!(p.sign_d1_name, "Телец");
        assert_eq!(p.nakshatra_idx, 2);
        assert_eq!(p.nakshatra_name, "Криттика");
        assert!(p.is_retrograde);
        assert_eq!(p.house_d1, 2);
    }

    #[test]
    fn point_info_normalizes_negative_longitudes() {
        let p = build_point_info("Тест", -10.0, false, 0, 0);
        assert!((p.longitude - 350.0).abs() < 1e-9);
        assert_eq!(p.sign_d1_idx, 11);
        assert_eq!(p.nakshatra_name, "Ревати");
    }

    #[test]
    fn vimshottari_has_nine_mahadashas_summing_to_120_years() {
        let birth = 1_767_225_600_000_i64; // 2026-01-01T00:00:00Z
        let tree = calculate_vimshottari(123.4, birth, 2, 365.2425);
        assert_eq!(tree.len(), 9);
        let total_ms: i64 = tree.iter().map(|p| p.end_ms - p.start_ms).sum();
        let expected = (120.0 * 365.2425 * MS_PER_DAY).round() as i64;
        assert!(
            (total_ms - expected).abs() <= 9,
            "сумма махадаш {total_ms} мс vs {expected} мс (округление по 9 периодам)"
        );
        // Каждая махадаша несёт 9 подпериодов (max_level=2 → AD).
        assert!(tree.iter().all(|p| p.sub_periods.len() == 9));
    }

    #[test]
    fn vimshottari_first_lord_matches_moon_nakshatra() {
        // Луна в Ашвини (0..13°20′) → первая махадаша Кету (индекс 0).
        let birth = 1_767_225_600_000_i64;
        let tree = calculate_vimshottari(1.0, birth, 1, 365.2425);
        assert_eq!(tree[0].lord_name, "Кету");
        // Луна в Рохини (4-я накшатра, 46°40′..60°) → idx 3 % 9 = 3 → Луна.
        let tree = calculate_vimshottari(50.0, birth, 1, 365.2425);
        assert_eq!(tree[0].lord_name, "Луна");
    }

    #[test]
    fn first_mahadasha_starts_before_birth() {
        let birth = 1_767_225_600_000_i64;
        // Значения взяты ВНУТРИ накшатр, не на границах: 200.0° — это ровно
        // 15 накшатр, и там доля пройденного = 0/1 в зависимости от float —
        // пограничный случай, который в TS ведёт себя так же неоднозначно.
        for moon in [0.1, 45.0, 123.4, 200.5, 359.9] {
            let tree = calculate_vimshottari(moon, birth, 1, 365.2425);
            assert!(
                tree[0].start_ms <= birth && tree[0].end_ms > birth,
                "для Луны {moon}° рождение обязано попадать в первую махадашу"
            );
        }
    }

    #[test]
    fn active_chain_descends_and_is_consistent() {
        let birth = 1_767_225_600_000_i64;
        let tree = calculate_vimshottari(123.4, birth, 3, 365.2425);
        let chain = find_active_dasha_chain(&tree, birth);
        assert_eq!(chain.len(), 3, "MD → AD → PD");
        for window in chain.windows(2) {
            assert!(window[0].level + 1 == window[1].level);
            assert!(
                window[1].start_ms >= window[0].start_ms && window[1].end_ms <= window[0].end_ms,
                "подпериод обязан лежать внутри родителя"
            );
        }
    }

    #[test]
    fn chain_to_plain_gives_iso_strings() {
        let birth = 1_767_225_600_000_i64;
        let tree = calculate_vimshottari(123.4, birth, 1, 365.2425);
        let chain = find_active_dasha_chain(&tree, birth);
        let plain = chain_to_plain(&chain);
        let start = plain[0]["startIso"].as_str().unwrap();
        assert!(start.ends_with('Z'), "ISO с Z: {start}");
        assert_eq!(start.len(), 24, "миллисекунды, как toISOString: {start}");
    }

    #[test]
    fn upcoming_chain_returns_next_siblings_only() {
        let birth = 1_767_225_600_000_i64;
        let tree = calculate_vimshottari(123.4, birth, 2, 365.2425);
        let chain = find_active_dasha_chain(&tree, birth);
        let slices = level_slices_of_chain(&tree, &chain);
        let upcoming = find_upcoming_chain(&chain, &slices);
        assert_eq!(upcoming.len(), 2, "MD и AD имеют соседей");
        // Сосед махадаши — всегда следующий по каталогу лорд.
        let active_md_idx = tree.iter().position(|p| p.same(&chain[0])).unwrap();
        assert_eq!(
            upcoming[0].lord_idx,
            tree[active_md_idx + 1].lord_idx,
            "следующая махадаша — сосед в списке"
        );
    }
}
