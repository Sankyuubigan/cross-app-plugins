//! Аналитический слой джйотиш поверх позиций грах — порт
//! `agents/astrologist/tools/chart_analysis.ts` 1-в-1.
//!
//! Функциональные управители домов, граха-дришти (со спец-аспектами Марса/
//! Юпитера/Сатурна), достоинства (муллатрикона/экзальтация/падение/свой знак),
//! сожжение, варготтама и чаракараки (Джаймини). Все функции чистые: таблицы
//! перенесены из TS без изменений (классическая доктрина Парашары, BPHS).

use serde_json::{json, Value};

/// Достоинство грахи в знаке.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dignity {
    Exalted,
    Moolatrikona,
    OwnSign,
    Debilitated,
    Neutral,
}

impl Dignity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Dignity::Exalted => "exalted",
            Dignity::Moolatrikona => "moolatrikona",
            Dignity::OwnSign => "own_sign",
            Dignity::Debilitated => "debilitated",
            Dignity::Neutral => "neutral",
        }
    }
}

/// Схема чаракарак: "seven" (без Раху) или "eight" (с Раху — дефолт JHora).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KarakaScheme {
    Seven,
    Eight,
}

impl KarakaScheme {
    pub fn as_str(&self) -> &'static str {
        match self {
            KarakaScheme::Seven => "seven",
            KarakaScheme::Eight => "eight",
        }
    }

    fn sequence(&self) -> &'static [&'static str] {
        match self {
            KarakaScheme::Seven => &["AK", "AmK", "BK", "MK", "PiK", "PK", "DK"],
            KarakaScheme::Eight => &["AK", "AmK", "BK", "MK", "PiK", "PK", "GK", "DK"],
        }
    }
}

/// Канонический порядок грах — тай-брейк чаракарак при равных градусах.
const CANONICAL_ORDER: [&str; 8] = [
    "Sun", "Moon", "Mars", "Mercury", "Jupiter", "Venus", "Saturn", "Rahu",
];

/// Знаки-владения семи грах (индексы 0..11 от Овна).
fn own_signs(key: &str) -> Option<&'static [usize]> {
    Some(match key {
        "Sun" => &[4],
        "Moon" => &[3],
        "Mars" => &[0, 7],
        "Mercury" => &[2, 5],
        "Jupiter" => &[8, 11],
        "Venus" => &[1, 6],
        "Saturn" => &[9, 10],
        _ => return None,
    })
}

/// Знак экзальтации; падение = (экзальтация + 6) % 12.
fn exalt_sign(key: &str) -> Option<usize> {
    Some(match key {
        "Sun" => 0,
        "Moon" => 1,
        "Mars" => 9,
        "Mercury" => 5,
        "Jupiter" => 3,
        "Venus" => 11,
        "Saturn" => 6,
        _ => return None,
    })
}

/// Муллатрикона: знак + диапазон градусов в знаке `[from, to)`.
fn moolatrikona(key: &str) -> Option<(usize, f64, f64)> {
    Some(match key {
        "Sun" => (4, 0.0, 20.0),
        "Moon" => (1, 3.0, 30.0),
        "Mars" => (0, 0.0, 12.0),
        "Mercury" => (5, 15.0, 20.0),
        "Jupiter" => (8, 0.0, 10.0),
        "Venus" => (6, 0.0, 15.0),
        "Saturn" => (10, 0.0, 20.0),
        _ => return None,
    })
}

/// Орбисы сожжения: (прямой, ретро).
fn combust_orb(key: &str) -> Option<(f64, f64)> {
    Some(match key {
        "Moon" => (12.0, 12.0),
        "Mars" => (17.0, 17.0),
        "Mercury" => (14.0, 12.0),
        "Jupiter" => (11.0, 11.0),
        "Venus" => (10.0, 8.0),
        "Saturn" => (15.0, 15.0),
        _ => return None,
    })
}

/// Спец-аспекты (смещения домов); остальные грахи смотрят только в 7-й.
fn special_aspects(key: &str) -> &'static [usize] {
    match key {
        "Mars" => &[4, 7, 8],
        "Jupiter" => &[5, 7, 9],
        "Saturn" => &[3, 7, 10],
        _ => &[7],
    }
}

/// Управитель знака (индекс 0..11 от Овна).
pub fn sign_lord_of(sign_idx: usize) -> String {
    for key in [
        "Sun", "Moon", "Mars", "Mercury", "Jupiter", "Venus", "Saturn",
    ] {
        if own_signs(key).unwrap().contains(&sign_idx) {
            return key.to_string();
        }
    }
    // Таблица OWN_SIGNS покрывает все 12 знаков — сюда попасть нельзя.
    String::new()
}

/// Дома, которыми планета владеет при данной лагне (1..12). Узлы → `None`.
pub fn houses_owned(lagna_sign_idx: usize, planet_key: &str) -> Option<Vec<usize>> {
    let owned = own_signs(planet_key)?;
    let mut houses: Vec<usize> = owned
        .iter()
        .map(|s| ((s + 12 - lagna_sign_idx) % 12) + 1)
        .collect();
    houses.sort_unstable();
    Some(houses)
}

/// Номера домов (1..12), на которые смотрит граха из `house_d1`.
pub fn drishti_houses(planet_key: &str, house_d1: usize) -> Vec<usize> {
    let mut houses: Vec<usize> = special_aspects(planet_key)
        .iter()
        .map(|k| ((house_d1 - 1 + (k - 1)) % 12) + 1)
        .collect();
    houses.sort_unstable();
    houses
}

/// Имена грах, стоящих в аспектируемых домах (порядок входного массива).
pub fn aspected_planet_names(
    houses: &[usize],
    planets: &[PlanetInput],
    self_name: &str,
) -> Vec<String> {
    planets
        .iter()
        .filter(|p| p.name != self_name && houses.contains(&p.house_d1))
        .map(|p| p.name.clone())
        .collect()
}

/// Достоинство в знаке: мoolatrikona → exalted → debilitated → own → neutral.
pub fn dignity_of(planet_key: &str, sign_idx: usize, deg_in_sign: f64) -> Option<Dignity> {
    let exalt = exalt_sign(planet_key)?;
    if let Some((sign, from, to)) = moolatrikona(planet_key) {
        if sign_idx == sign && deg_in_sign >= from && deg_in_sign < to {
            return Some(Dignity::Moolatrikona);
        }
    }
    if sign_idx == exalt {
        return Some(Dignity::Exalted);
    }
    if sign_idx == (exalt + 6) % 12 {
        return Some(Dignity::Debilitated);
    }
    if own_signs(planet_key)
        .map(|signs| signs.contains(&sign_idx))
        .unwrap_or(false)
    {
        return Some(Dignity::OwnSign);
    }
    Some(Dignity::Neutral)
}

/// Сожжение: дуга до Солнца меньше орбиса (ретро-орбис для Меркурия/Венеры).
pub fn is_combust(planet_key: &str, lon: f64, sun_lon: f64, is_retro: bool) -> Option<bool> {
    if planet_key == "Sun" {
        return Some(false);
    }
    let (direct, retro) = combust_orb(planet_key)?;
    let diff = (lon - sun_lon).abs();
    let arc = diff.min(360.0 - diff);
    Some(arc < if is_retro { retro } else { direct })
}

/// Варготтама: знак D1 совпадает со знаком D9.
pub fn is_vargottama(sign_d1_idx: usize, sign_d9_idx: usize) -> bool {
    sign_d1_idx == sign_d9_idx
}

/// Вход анализа по одной грахе.
#[derive(Debug, Clone)]
pub struct PlanetInput {
    pub key: String,
    pub name: String,
    pub lon: f64,
    pub is_retro: bool,
    pub sign_d1_idx: usize,
    pub sign_d9_idx: usize,
    pub house_d1: usize,
    pub degree_in_sign: f64,
}

/// Аналитические поля одной грахи (идут в JSON карты рядом с позицией).
#[derive(Debug, Clone, PartialEq)]
pub struct PlanetAnalysis {
    pub ruled_houses_d1: Option<Vec<usize>>,
    pub aspects_houses_d1: Vec<usize>,
    pub aspects_planets: Vec<String>,
    pub dignity: Option<Dignity>,
    pub combust: Option<bool>,
    pub is_vargottama: bool,
}

impl PlanetAnalysis {
    pub fn to_json(&self) -> Value {
        json!({
            "ruled_houses_d1": self.ruled_houses_d1,
            "aspects_houses_d1": self.aspects_houses_d1,
            "aspects_planets": self.aspects_planets,
            "dignity": self.dignity.map(|d| d.as_str()),
            "combust": self.combust,
            "is_vargottama": self.is_vargottama,
        })
    }
}

/// Результат чаракарак.
#[derive(Debug, Clone, PartialEq)]
pub struct CharaKarakas {
    pub scheme: KarakaScheme,
    /// (карака — имя грахи), в порядке AK..DK.
    pub karakas: Vec<(String, String)>,
}

impl CharaKarakas {
    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("scheme".to_string(), json!(self.scheme.as_str()));
        for (karaka, name) in &self.karakas {
            map.insert(karaka.clone(), json!(name));
        }
        Value::Object(map)
    }
}

/// Полный анализ карты.
#[derive(Debug, Clone, PartialEq)]
pub struct ChartAnalysis {
    /// key грахи → анализ (порядок входного массива).
    pub planets: Vec<(String, PlanetAnalysis)>,
    pub chara_karakas: CharaKarakas,
}

/// Чаракараки по убыванию градуса в знаке (Раху — с перевёрнутым градусом).
pub fn chara_karakas(
    inputs: &[(String, String, f64)], // (key, name, degree_in_sign)
    scheme: KarakaScheme,
) -> Result<CharaKarakas, String> {
    let sequence = scheme.sequence();
    let mut eligible: Vec<(String, String, f64)> = inputs
        .iter()
        .filter(|(key, _, _)| key != "Ketu" && !(scheme == KarakaScheme::Seven && key == "Rahu"))
        .map(|(key, name, degree)| {
            let degree = if key == "Rahu" {
                30.0 - degree
            } else {
                *degree
            };
            (key.clone(), name.clone(), degree)
        })
        .collect();
    if eligible.len() != sequence.len() {
        return Err(format!(
            "charaKarakas: ожидалось {} грах для схемы \"{}\", получено {}",
            sequence.len(),
            scheme.as_str(),
            eligible.len()
        ));
    }
    let rank = |key: &str| {
        CANONICAL_ORDER
            .iter()
            .position(|k| *k == key)
            .unwrap_or(CANONICAL_ORDER.len())
    };
    eligible.sort_by(|a, b| {
        b.2.partial_cmp(&a.2)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| rank(&a.0).cmp(&rank(&b.0)))
    });
    let karakas = sequence
        .iter()
        .enumerate()
        .map(|(i, karaka)| ((*karaka).to_string(), eligible[i].1.clone()))
        .collect();
    Ok(CharaKarakas { scheme, karakas })
}

/// Полный анализ карты (порт `buildChartAnalysis`).
pub fn build_chart_analysis(
    planets: &[PlanetInput],
    lagna_sign_idx: usize,
    scheme: KarakaScheme,
) -> Result<ChartAnalysis, String> {
    let sun = planets.iter().find(|p| p.key == "Sun").ok_or_else(|| {
        "buildChartAnalysis: в карте нет Солнца — сожжение не определяется".to_string()
    })?;
    let mut per_planet: Vec<(String, PlanetAnalysis)> = Vec::with_capacity(planets.len());
    for p in planets {
        let houses = drishti_houses(&p.key, p.house_d1);
        per_planet.push((
            p.key.clone(),
            PlanetAnalysis {
                ruled_houses_d1: houses_owned(lagna_sign_idx, &p.key),
                aspects_houses_d1: houses.clone(),
                aspects_planets: aspected_planet_names(&houses, planets, &p.name),
                dignity: dignity_of(&p.key, p.sign_d1_idx, p.degree_in_sign),
                combust: is_combust(&p.key, p.lon, sun.lon, p.is_retro),
                is_vargottama: is_vargottama(p.sign_d1_idx, p.sign_d9_idx),
            },
        ));
    }
    let karaka_inputs: Vec<(String, String, f64)> = planets
        .iter()
        .map(|p| (p.key.clone(), p.name.clone(), p.degree_in_sign))
        .collect();
    Ok(ChartAnalysis {
        planets: per_planet,
        chara_karakas: chara_karakas(&karaka_inputs, scheme)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planet(key: &str, house: usize, sign: usize, degree: f64) -> PlanetInput {
        PlanetInput {
            key: key.to_string(),
            name: key.to_string(),
            lon: sign as f64 * 30.0 + degree,
            is_retro: false,
            sign_d1_idx: sign,
            sign_d9_idx: sign,
            house_d1: house,
            degree_in_sign: degree,
        }
    }

    #[test]
    fn sign_lords_cover_all_twelve_signs() {
        let lords: Vec<String> = (0..12).map(sign_lord_of).collect();
        assert_eq!(
            lords,
            vec![
                "Mars", "Venus", "Mercury", "Moon", "Sun", "Mercury", "Venus", "Mars", "Jupiter",
                "Saturn", "Saturn", "Jupiter"
            ]
        );
    }

    #[test]
    fn houses_owned_for_aries_lagna() {
        // Лагна Овен (0): Солнце владеет 5-м (Лев), Марс — 1-м и 8-м.
        assert_eq!(houses_owned(0, "Sun"), Some(vec![5]));
        assert_eq!(houses_owned(0, "Mars"), Some(vec![1, 8]));
        assert_eq!(houses_owned(0, "Rahu"), None);
    }

    #[test]
    fn drishti_general_and_special_aspects() {
        // Общий аспект: 7-й дом от 1-го = 7.
        assert_eq!(drishti_houses("Sun", 1), vec![7]);
        // Марс из 1-го: 4, 7, 8.
        assert_eq!(drishti_houses("Mars", 1), vec![4, 7, 8]);
        assert_eq!(drishti_houses("Jupiter", 1), vec![5, 7, 9]);
        assert_eq!(drishti_houses("Saturn", 1), vec![3, 7, 10]);
    }

    #[test]
    fn dignity_table_follows_ts_order() {
        // Солнце в Овне 5° → экзальтация.
        assert_eq!(dignity_of("Sun", 0, 5.0), Some(Dignity::Exalted));
        // Солнце во Льве 10° → муллатрикона (0..20 Льва).
        assert_eq!(dignity_of("Sun", 4, 10.0), Some(Dignity::Moolatrikona));
        // Солнце во Льве 25° → свой знак (вне муллатриконы).
        assert_eq!(dignity_of("Sun", 4, 25.0), Some(Dignity::OwnSign));
        // Солнце в Весах → падение.
        assert_eq!(dignity_of("Sun", 6, 5.0), Some(Dignity::Debilitated));
        // Солнце в Тельце → нейтрально.
        assert_eq!(dignity_of("Sun", 1, 5.0), Some(Dignity::Neutral));
        // Узлы — без мнения.
        assert_eq!(dignity_of("Rahu", 0, 5.0), None);
    }

    #[test]
    fn moolatrikona_bounds_are_half_open() {
        assert_eq!(dignity_of("Mercury", 5, 15.0), Some(Dignity::Moolatrikona));
        assert_eq!(
            dignity_of("Mercury", 5, 19.999),
            Some(Dignity::Moolatrikona)
        );
        // У Меркурия знак экзальтации = знак муллатриконы (Дева), поэтому за
        // верхней границей он «exalted», а не «own_sign» — ровно как в TS.
        assert_eq!(dignity_of("Mercury", 5, 20.0), Some(Dignity::Exalted));
    }

    #[test]
    fn combustion_uses_orb_and_retro_variant() {
        // Венера: 10° прямое, 8° ретро.
        assert_eq!(is_combust("Venus", 100.0, 105.0, false), Some(true));
        assert_eq!(is_combust("Venus", 100.0, 109.0, false), Some(true));
        assert_eq!(is_combust("Venus", 100.0, 109.0, true), Some(false));
        // Через 0/360: дуга считается по кратчайшему пути.
        assert_eq!(is_combust("Moon", 358.0, 2.0, false), Some(true));
        // Солнце не сожжено, узлы — null.
        assert_eq!(is_combust("Sun", 0.0, 0.0, false), Some(false));
        assert_eq!(is_combust("Rahu", 0.0, 0.0, false), None);
    }

    #[test]
    fn chara_karakas_eight_scheme_puts_rahu_by_reversed_degree() {
        let inputs: Vec<(String, String, f64)> = vec![
            ("Sun", "Солнце", 10.0),
            ("Moon", "Луна", 25.0),
            ("Mars", "Марс", 5.0),
            ("Mercury", "Меркурий", 12.0),
            ("Jupiter", "Юпитер", 2.0),
            ("Venus", "Венера", 20.0),
            ("Saturn", "Сатурн", 15.0),
            ("Rahu", "Раху", 28.0), // перевёрнутый: 30 − 28 = 2
        ]
        .into_iter()
        .map(|(k, n, d)| (k.to_string(), n.to_string(), d))
        .collect();
        let result = chara_karakas(&inputs, KarakaScheme::Eight).unwrap();
        assert_eq!(result.scheme, KarakaScheme::Eight);
        assert_eq!(result.karakas.len(), 8);
        // Самый высокий градус (Луна 25) → AK.
        assert_eq!(result.karakas[0], ("AK".to_string(), "Луна".to_string()));
        assert_eq!(result.karakas[7].0, "DK");
    }

    #[test]
    fn chara_karakas_seven_scheme_excludes_rahu() {
        let inputs: Vec<(String, String, f64)> = vec![
            ("Sun", "Солнце", 10.0),
            ("Moon", "Луна", 25.0),
            ("Mars", "Марс", 5.0),
            ("Mercury", "Меркурий", 12.0),
            ("Jupiter", "Юпитер", 2.0),
            ("Venus", "Венера", 20.0),
            ("Saturn", "Сатурн", 15.0),
        ]
        .into_iter()
        .map(|(k, n, d)| (k.to_string(), n.to_string(), d))
        .collect();
        let result = chara_karakas(&inputs, KarakaScheme::Seven).unwrap();
        assert_eq!(result.karakas.len(), 7);
        assert_eq!(result.karakas[6].0, "DK");
    }

    #[test]
    fn chara_karakas_rejects_wrong_count() {
        let inputs = vec![("Sun".to_string(), "Солнце".to_string(), 1.0)];
        let err = chara_karakas(&inputs, KarakaScheme::Eight).unwrap_err();
        assert!(err.contains("ожидалось 8"), "{err}");
    }

    #[test]
    fn build_analysis_adds_all_fields_per_planet() {
        let planets = vec![
            planet("Sun", 1, 0, 10.0),
            planet("Moon", 4, 3, 12.0),
            planet("Mars", 1, 0, 5.0),
            planet("Mercury", 2, 1, 12.0),
            planet("Jupiter", 9, 8, 2.0),
            planet("Venus", 7, 6, 20.0),
            planet("Saturn", 10, 9, 15.0),
            planet("Rahu", 11, 10, 28.0),
            planet("Ketu", 5, 4, 28.0),
        ];
        let analysis = build_chart_analysis(&planets, 0, KarakaScheme::Eight).unwrap();
        assert_eq!(analysis.planets.len(), 9);
        let sun = &analysis.planets[0].1;
        assert_eq!(sun.ruled_houses_d1, Some(vec![5]));
        assert_eq!(sun.dignity, Some(Dignity::Exalted));
        assert_eq!(sun.combust, Some(false));
        // Раху: владений нет, сожжение не определяется.
        let rahu = analysis
            .planets
            .iter()
            .find(|(k, _)| k == "Rahu")
            .map(|(_, a)| a)
            .unwrap();
        assert_eq!(rahu.ruled_houses_d1, None);
        assert_eq!(rahu.combust, None);
        assert_eq!(analysis.chara_karakas.karakas.len(), 8);
    }

    #[test]
    fn analysis_without_sun_is_honest_error() {
        let planets = vec![planet("Moon", 1, 0, 1.0)];
        let err = build_chart_analysis(&planets, 0, KarakaScheme::Eight).unwrap_err();
        assert!(err.contains("нет Солнца"), "{err}");
    }
}
