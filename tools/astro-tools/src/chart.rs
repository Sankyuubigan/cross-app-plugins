//! Ядро натальной карты — порт `agents/astrologist/tools/calc_chart.ts` 1-в-1.
//!
//! Вход — содержимое `.jhd` (разбор в [`crate::jhd`]); выход — тот же JSON, что
//! печатал держатель *TS-версии* (`{"tool":"calc_chart", ...}`).
//!
//! Порядок грах фиксирован эталоном: Солнце, Луна, Марс, Меркурий, Юпитер,
//! Венера, Сатурн, Раху, Кету. Кету — всегда Раху + 180°, ретро всегда.
//!
//! Момент «сейчас» передаётся параметром `now_ms` (в TS это `Date.now()`):
//! без него тул недетерминирован, а тесты обязаны быть воспроизводимы.

use serde_json::{json, Map, Value};

use crate::analysis::{build_chart_analysis, CharaKarakas, KarakaScheme, PlanetInput};
use crate::ayanamsa::ayanamsa_lahiri;
use crate::ephemeris::{
    gast_deg, mean_node_tropical, tropical_longitude_deg, true_obliquity_deg, Body,
};
use crate::houses::tropical_ascendant;
use crate::jhd::JhdInput;
use crate::time::{degnorm, jd_ut_to_jd_et, DEG_TO_RAD};
use crate::vedic::{
    build_point_info, calculate_vimshottari, chain_to_plain, find_active_dasha_chain,
    find_upcoming_chain, generate_sub_periods, iso_from_ms, level_slices_of_chain, DashaPeriod,
    HouseInfo, PointInfo, DASHA_YEAR_DAYS, MS_PER_DAY, SIGNS,
};

/// Пресет ведической системы. В TS это `VEDIC_SYSTEM_CONFIG` из `vedic_system.ts`.
#[derive(Debug, Clone, Copy)]
pub struct SystemConfig {
    pub system: &'static str,
    pub name: &'static str,
    pub ayanamsha_name: &'static str,
    pub dasha_year_days: f64,
    pub dasha_year_name: &'static str,
    pub planetary_model: &'static str,
}

/// `drik` — единственный реализованный пресет (дефолт TS-версии).
pub const DRIK: SystemConfig = SystemConfig {
    system: "drik",
    name: "Drik ganita",
    ayanamsha_name: "Lahiri (Chitrapaksha)",
    dasha_year_days: 365.2425,
    dasha_year_name: "Normal solar year (365.2425 days, Gregorian)",
    planetary_model: "drik",
};

/// Схема чаракарак по умолчанию (`CHARA_KARAKA_SCHEME = "eight"` в TS).
pub const DEFAULT_KARAKA_SCHEME: KarakaScheme = KarakaScheme::Eight;

/// Одна граха в порядке эталона: ключ, русское имя, тело эфемерид (у узлов нет).
struct BodyDef {
    key: &'static str,
    name: &'static str,
    body: Option<Body>,
}

/// Порядок грах как в эталоне: Солнце..Сатурн, Раху, Кету.
const BODIES: [BodyDef; 9] = [
    BodyDef {
        key: "Sun",
        name: "Солнце",
        body: Some(Body::Sun),
    },
    BodyDef {
        key: "Moon",
        name: "Луна",
        body: Some(Body::Moon),
    },
    BodyDef {
        key: "Mars",
        name: "Марс",
        body: Some(Body::Mars),
    },
    BodyDef {
        key: "Mercury",
        name: "Меркурий",
        body: Some(Body::Mercury),
    },
    BodyDef {
        key: "Jupiter",
        name: "Юпитер",
        body: Some(Body::Jupiter),
    },
    BodyDef {
        key: "Venus",
        name: "Венера",
        body: Some(Body::Venus),
    },
    BodyDef {
        key: "Saturn",
        name: "Сатурн",
        body: Some(Body::Saturn),
    },
    BodyDef {
        key: "Rahu",
        name: "Раху",
        body: None,
    },
    BodyDef {
        key: "Ketu",
        name: "Кету",
        body: None,
    },
];

/// Скорость среднего узла (град/сут), всегда попятная — константа эталона.
const NODE_SPEED_DEG: f64 = -0.0529539;

/// `Math.round(x * 10000) / 10000` — округление вывода.
///
/// ВАЖНО: `f64::round` в Rust и `Math.round` в JS расходятся на `.5` для
/// отрицательных чисел (JS округляет к +∞, Rust — от нуля). Все значения здесь
/// неотрицательны (долготы, градусы в знаке), поэтому совпадение полное.
pub fn r4(x: f64) -> f64 {
    (x * 10000.0).round() / 10000.0
}

/// Сидерическая долгота грахи + суточная скорость (град/сут) — порт `siderealPosition`.
fn sidereal_position(body: &BodyDef, _jd_ut: f64, jd_et: f64, ayanamsa: f64) -> (f64, f64) {
    if body.key == "Rahu" {
        return (
            degnorm(mean_node_tropical(jd_et) - ayanamsa),
            NODE_SPEED_DEG,
        );
    }
    if body.key == "Ketu" {
        // В TS здесь `NaN`: долгота досчитывается после Раху. Возвращаем
        // заглушку 0 и заполняем циклом ниже — значение всегда перезаписывается.
        return (f64::NAN, NODE_SPEED_DEG);
    }
    let b = body.body.expect("у не-узлов тело обязано быть");
    // Скорость — конечная разность через ±12 ч, БЕЗ нормализации (артефакт эталона).
    let lon_center = tropical_longitude_deg(b, jd_et);
    let lon_before = tropical_longitude_deg(b, jd_et - 0.5);
    let lon_after = tropical_longitude_deg(b, jd_et + 0.5);
    let speed = lon_after - lon_before;
    (degnorm(lon_center - ayanamsa), speed)
}

/// Дома Whole Sign от знака: 1..12, знак = (fromSign + h − 1) mod 12.
fn houses_for(from_sign: usize, planets: &[PointInfo], use_d9: bool) -> Vec<HouseInfo> {
    (1..=12)
        .map(|h| {
            let sign_idx = (from_sign + h - 1) % 12;
            let occupants: Vec<String> = planets
                .iter()
                .filter(|p| {
                    if use_d9 {
                        p.house_d9 == h
                    } else {
                        p.house_d1 == h
                    }
                })
                .map(|p| p.name.clone())
                .collect();
            HouseInfo {
                house_number: h,
                sign_idx,
                sign_name: SIGNS[sign_idx].to_string(),
                planets: occupants,
            }
        })
        .collect()
}

/// Округлённая точка в JSON — порт `roundPoint` (порядок ключей как в эталоне).
fn round_point(p: &PointInfo) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("name".into(), json!(p.name));
    m.insert("longitude".into(), json!(r4(p.longitude)));
    m.insert("retro".into(), json!(p.is_retrograde));
    m.insert("sign".into(), json!(p.sign_d1_name));
    m.insert("degree_in_sign".into(), json!(r4(p.degree_in_sign)));
    m.insert("deg".into(), json!(p.deg));
    m.insert("min".into(), json!(p.min));
    m.insert("sec".into(), json!((p.sec * 10.0).round() / 10.0));
    m.insert("nakshatra".into(), json!(p.nakshatra_name));
    m.insert("pada".into(), json!(p.pada));
    m.insert("house_d1".into(), json!(p.house_d1));
    m.insert("navamsha_sign".into(), json!(p.sign_d9_name));
    m.insert("house_d9".into(), json!(p.house_d9));
    m
}

/// Итог транзита: сидерическая долгота, ретро, дом натальной карты.
struct TransitPoint {
    info: PointInfo,
}

fn transit_of(body: &BodyDef, _jd_ut_now: f64, jd_et_now: f64, ayanamsa_now: f64) -> TransitPoint {
    let (lon, retro) = if body.key == "Rahu" {
        (degnorm(mean_node_tropical(jd_et_now) - ayanamsa_now), true)
    } else if body.key == "Ketu" {
        (
            degnorm(mean_node_tropical(jd_et_now) + 180.0 - ayanamsa_now),
            true,
        )
    } else {
        let b = body.body.expect("у не-узлов тело обязано быть");
        let center = tropical_longitude_deg(b, jd_et_now);
        let before = tropical_longitude_deg(b, jd_et_now - 0.5);
        let after = tropical_longitude_deg(b, jd_et_now + 0.5);
        (degnorm(center - ayanamsa_now), after - before < 0.0)
    };
    TransitPoint {
        info: build_point_info(body.name, lon, retro, 1, 1),
    }
}

/// Транзитная строка JSON — порт объекта из `transits` (дом считается по
/// лагне натальной карты, поэтому `house_d1` перезаписывается после сборки).
fn transit_json(info: &PointInfo, lagna_d1: usize, lagna_d9: usize) -> Map<String, Value> {
    let info = build_point_info(
        &info.name,
        info.longitude,
        info.is_retrograde,
        lagna_d1,
        lagna_d9,
    );
    let mut m = Map::new();
    m.insert("name".into(), json!(info.name));
    m.insert("longitude".into(), json!(r4(info.longitude)));
    m.insert("sign".into(), json!(info.sign_d1_name));
    m.insert("degree_in_sign".into(), json!(r4(info.degree_in_sign)));
    m.insert("deg".into(), json!(info.deg));
    m.insert("min".into(), json!(info.min));
    m.insert("sec".into(), json!((info.sec * 10.0).round() / 10.0));
    m.insert("retro".into(), json!(info.is_retrograde));
    m.insert("nakshatra".into(), json!(info.nakshatra_name));
    m.insert("pada".into(), json!(info.pada));
    m.insert("house_transited".into(), json!(info.house_d1));
    m
}

/// `new Date(ms).toISOString()` в формате `ДД.ММ.ГГГГ` для даты рождения.
fn date_local(day: i64, month: i64, year: i64) -> String {
    format!("{day:02}.{month:02}.{year}")
}

/// Полный расчёт карты. `now_ms` — момент «сейчас» (epoch ms), `jhd_path` —
/// путь только для текста ошибок (сам разбор уже выполнен вызывающим).
pub fn calc_chart(
    input: &JhdInput,
    system: SystemConfig,
    scheme: KarakaScheme,
    now_ms: i64,
) -> Result<Value, String> {
    // Честный отказ вместо тихо неверных чисел (как в TS): планетная модель
    // Сурья-сиддханты не реализована.
    if system.planetary_model == "sss" {
        return Err(
            "планетная модель Sri Surya Siddhanta ещё не реализована (см. vedic_system.ts); \
             переключите VEDIC_SYSTEM на \"drik\""
                .to_string(),
        );
    }

    let jd_ut = input.julian_day_ut;
    let jd_et = jd_ut_to_jd_et(jd_ut);
    let ayanamsa = ayanamsa_lahiri(jd_ut);

    // ── Лагна: RAMC (видимое звёздное время + долгота) и истинная наклонность ──
    let armc = degnorm(gast_deg(jd_ut, jd_et) + input.longitude_east);
    let eps_true_rad = true_obliquity_deg(jd_et) * DEG_TO_RAD;
    let asc_tropical = tropical_ascendant(armc, eps_true_rad, input.latitude_north);
    let lagna_lon = degnorm(asc_tropical - ayanamsa);

    let lagna_d1_sign = (lagna_lon / 30.0).floor() as usize;
    let lagna_d9_sign = (((lagna_lon * 108.0) / 360.0).floor() as usize) % 12;
    let lagna = build_point_info(
        "Лагна (Asc)",
        lagna_lon,
        false,
        lagna_d1_sign,
        lagna_d9_sign,
    );

    // ── Грахи ──
    let mut positions: Vec<(&'static str, f64, f64)> = Vec::with_capacity(9);
    for body in &BODIES {
        let (lon, speed) = sidereal_position(body, jd_ut, jd_et, ayanamsa);
        positions.push((body.key, lon, speed));
    }
    // Кету = Раху + 180°, скорость Раху.
    let rahu_lon = positions
        .iter()
        .find(|(k, _, _)| *k == "Rahu")
        .map(|(_, lon, _)| *lon)
        .ok_or("calc_chart: в позициях нет Раху — расчёт невозможен")?;
    let rahu_speed = positions
        .iter()
        .find(|(k, _, _)| *k == "Rahu")
        .map(|(_, _, s)| *s)
        .ok_or("calc_chart: в позициях нет Раху — расчёт невозможен")?;
    for slot in positions.iter_mut() {
        if slot.0 == "Ketu" {
            *slot = ("Ketu", degnorm(rahu_lon + 180.0), rahu_speed);
        }
    }

    let planets: Vec<PointInfo> = BODIES
        .iter()
        .map(|body| {
            let (_, lon, speed) = positions
                .iter()
                .find(|(k, _, _)| *k == body.key)
                .expect("позиция грахи посчитана выше");
            let is_retro = body.key == "Rahu" || body.key == "Ketu" || *speed < 0.0;
            build_point_info(body.name, *lon, is_retro, lagna_d1_sign, lagna_d9_sign)
        })
        .collect();

    let moon_lon = planets
        .iter()
        .find(|p| p.name == "Луна")
        .map(|p| p.longitude)
        .ok_or("calc_chart: в карте нет Луны — Вимшоттари не строится")?;

    // ── Дома D1/D9 (Whole Sign от лагны) ──
    let houses_d1 = houses_for(lagna_d1_sign, &planets, false);
    let houses_d9 = houses_for(lagna_d9_sign, &planets, true);

    // ── Аналитический слой ──
    let analysis_input: Vec<PlanetInput> = planets
        .iter()
        .zip(BODIES.iter())
        .map(|(p, body)| PlanetInput {
            key: body.key.to_string(),
            name: p.name.clone(),
            lon: p.longitude,
            is_retro: p.is_retrograde,
            sign_d1_idx: p.sign_d1_idx,
            sign_d9_idx: p.sign_d9_idx,
            house_d1: p.house_d1,
            degree_in_sign: p.degree_in_sign,
        })
        .collect();
    let analysis = build_chart_analysis(&analysis_input, lagna_d1_sign, scheme)?;

    // ── Вимшоттари: 9 махадаш + активная цепочка ──
    let dasha_tree = calculate_vimshottari(moon_lon, input.birth_utc_ms, 3, system.dasha_year_days);
    let mut active_chain = find_active_dasha_chain(&dasha_tree, now_ms);
    let mut level_lists = level_slices_of_chain(&dasha_tree, &active_chain);

    // Достраиваем SD и PAD только вдоль активной ветки (всё дерево 5 уровней —
    // 53к узлов, поэтому уровни 4-5 генерируются точечно).
    if active_chain.len() == 3 {
        let pd = active_chain[2].clone();
        let pd_days = (pd.end_ms - pd.start_ms) as f64 / MS_PER_DAY;
        let sds = generate_sub_periods(4, 4, pd.lord_idx, pd.start_ms, pd_days);
        match sds
            .iter()
            .find(|p| now_ms >= p.start_ms && now_ms < p.end_ms)
            .cloned()
        {
            Some(active_sd) => {
                let sd_days = (active_sd.end_ms - active_sd.start_ms) as f64 / MS_PER_DAY;
                let pads =
                    generate_sub_periods(5, 5, active_sd.lord_idx, active_sd.start_ms, sd_days);
                let active_pad = pads
                    .iter()
                    .find(|p| now_ms >= p.start_ms && now_ms < p.end_ms)
                    .cloned();
                active_chain.push(active_sd);
                if let Some(pad) = active_pad.clone() {
                    active_chain.push(pad);
                }
                level_lists.push(sds);
                if active_pad.is_some() {
                    level_lists.push(pads);
                }
            }
            None => {
                // Ветка эталона: дописать уже начавшиеся SD и обрезать до 3.
                let started: Vec<DashaPeriod> =
                    sds.into_iter().filter(|p| now_ms >= p.start_ms).collect();
                active_chain.extend(started);
                active_chain.truncate(3);
            }
        }
    }
    let upcoming_chain = find_upcoming_chain(&active_chain, &level_lists);

    // ── Транзиты на «сейчас» ──
    let jd_ut_now = now_ms as f64 / 1000.0 / 86400.0 + 2440587.5;
    let jd_et_now = jd_ut_to_jd_et(jd_ut_now);
    let ayanamsa_now = ayanamsa_lahiri(jd_ut_now);
    let transit_points: Vec<TransitPoint> = BODIES
        .iter()
        .map(|body| transit_of(body, jd_ut_now, jd_et_now, ayanamsa_now))
        .collect();

    // ── Сборка JSON (порядок ключей как в эталоне) ──
    let mut out = Map::new();
    out.insert("tool".into(), json!("calc_chart"));

    let mut birth = Map::new();
    birth.insert("city".into(), json!(input.city));
    birth.insert("country".into(), json!(input.country));
    birth.insert(
        "date_local".into(),
        json!(date_local(input.day, input.month, input.year)),
    );
    birth.insert("hour_local".into(), json!(input.hour_local));
    birth.insert("timezone_offset".into(), json!(input.timezone_offset));
    birth.insert("longitude_east".into(), json!(input.longitude_east));
    birth.insert("latitude_north".into(), json!(input.latitude_north));
    birth.insert("utc_iso".into(), json!(input.birth_utc_iso));
    birth.insert("jd_ut".into(), json!(r4(jd_ut)));
    out.insert("birth".into(), Value::Object(birth));

    let mut sys = Map::new();
    sys.insert("key".into(), json!(system.system));
    sys.insert("name".into(), json!(system.name));
    sys.insert("planetary_model".into(), json!(system.planetary_model));
    out.insert("system".into(), Value::Object(sys));

    let mut ayan = Map::new();
    ayan.insert("name".into(), json!(system.ayanamsha_name));
    ayan.insert("value".into(), json!(r4(ayanamsa)));
    out.insert("ayanamsha".into(), Value::Object(ayan));

    out.insert("lagna".into(), Value::Object(round_point(&lagna)));

    // Чаракараки: scheme + карака-ключи в порядке AK..DK.
    out.insert(
        "chara_karakas".into(),
        chara_karakas_json(&analysis.chara_karakas),
    );

    // Грахи + аналитические поля (слияние без потери порядка).
    let planets_json: Vec<Value> = planets
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let mut m = round_point(p);
            let extra = &analysis.planets[i].1;
            for (k, v) in extra_fields(extra) {
                m.insert(k, v);
            }
            Value::Object(m)
        })
        .collect();
    out.insert("planets".into(), json!(planets_json));

    out.insert("houses_d1".into(), houses_json(&houses_d1));
    out.insert("houses_d9".into(), houses_json(&houses_d9));

    let mut dasha = Map::new();
    dasha.insert("year_days_setting".into(), json!(system.dasha_year_name));
    let maha: Vec<Value> = dasha_tree
        .iter()
        .map(|md| {
            json!({
                "lord": md.lord_name,
                "start": iso_from_ms(md.start_ms),
                "end": iso_from_ms(md.end_ms),
            })
        })
        .collect();
    dasha.insert("maha_dashas".into(), json!(maha));
    dasha.insert("active_chain".into(), json!(chain_to_plain(&active_chain)));
    dasha.insert("upcoming".into(), json!(chain_to_plain(&upcoming_chain)));
    dasha.insert("now_iso".into(), json!(iso_from_ms(now_ms)));
    out.insert("dasha".into(), Value::Object(dasha));

    let mut transits = Map::new();
    transits.insert("now_iso".into(), json!(iso_from_ms(now_ms)));
    transits.insert("jd_ut".into(), json!(r4(jd_ut_now)));
    transits.insert("ayanamsha".into(), json!(r4(ayanamsa_now)));
    let grahas: Vec<Value> = transit_points
        .iter()
        .map(|t| Value::Object(transit_json(&t.info, lagna_d1_sign, lagna_d9_sign)))
        .collect();
    transits.insert("grahas".into(), json!(grahas));
    out.insert("transits".into(), Value::Object(transits));

    Ok(Value::Object(out))
}

/// Порядок карак в JSON эталона: `scheme`, затем AK..DK (а не алфавит).
fn chara_karakas_json(k: &CharaKarakas) -> Value {
    let mut m = Map::new();
    m.insert("scheme".into(), json!(k.scheme.as_str()));
    for (karaka, name) in &k.karakas {
        m.insert(karaka.clone(), json!(name));
    }
    Value::Object(m)
}

fn houses_json(houses: &[HouseInfo]) -> Value {
    let arr: Vec<Value> = houses
        .iter()
        .map(|h| {
            json!({
                "house_number": h.house_number,
                "sign_idx": h.sign_idx,
                "sign_name": h.sign_name,
                "planets": h.planets,
            })
        })
        .collect();
    json!(arr)
}

/// Аналитические поля грахи в порядке эталона (спред `...analysis.planets[key]`).
fn extra_fields(a: &crate::analysis::PlanetAnalysis) -> Vec<(String, Value)> {
    let v = a.to_json();
    let mut out = Vec::new();
    for key in [
        "ruled_houses_d1",
        "aspects_houses_d1",
        "aspects_planets",
        "dignity",
        "combust",
        "is_vargottama",
    ] {
        if let Some(val) = v.get(key) {
            out.push((key.to_string(), val.clone()));
        }
    }
    out
}

/// Длина года даши по умолчанию (для внешних потребителей и тестов).
pub const DEFAULT_DASHA_YEAR_DAYS: f64 = DASHA_YEAR_DAYS;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jhd::parse_jhd;

    fn sample_jhd() -> String {
        [
            "12",
            "4",
            "1985",
            "8.30",
            "-3.0",
            "-37.36",
            "55.45",
            "150",
            "0",
            "0",
            "0",
            "0",
            "Москва^Сити",
            "Россия",
        ]
        .join("\n")
    }

    fn fixed_now() -> i64 {
        // 2026-01-01T00:00:00Z — фиксированный момент для воспроизводимости.
        1_767_225_600_000
    }

    #[test]
    fn r4_rounds_to_four_decimals() {
        assert_eq!(r4(1.234_567), 1.2346);
        assert_eq!(r4(0.000_049), 0.0);
    }

    #[test]
    fn calc_chart_has_expected_top_level_shape() {
        let input = parse_jhd(&sample_jhd()).unwrap();
        let out = calc_chart(&input, DRIK, DEFAULT_KARAKA_SCHEME, fixed_now()).unwrap();
        assert_eq!(out["tool"], "calc_chart");
        for key in [
            "birth",
            "system",
            "ayanamsha",
            "lagna",
            "chara_karakas",
            "planets",
            "houses_d1",
            "houses_d9",
            "dasha",
            "transits",
        ] {
            assert!(out.get(key).is_some(), "в выводе обязан быть ключ {key}");
        }
        assert_eq!(out["planets"].as_array().unwrap().len(), 9);
        assert_eq!(out["houses_d1"].as_array().unwrap().len(), 12);
        assert_eq!(out["houses_d9"].as_array().unwrap().len(), 12);
        assert_eq!(out["dasha"]["maha_dashas"].as_array().unwrap().len(), 9);
        assert_eq!(out["transits"]["grahas"].as_array().unwrap().len(), 9);
        assert_eq!(out["birth"]["date_local"], "04.12.1985");
    }

    #[test]
    fn planets_follow_reference_order_and_ketu_opposes_rahu() {
        let input = parse_jhd(&sample_jhd()).unwrap();
        let out = calc_chart(&input, DRIK, DEFAULT_KARAKA_SCHEME, fixed_now()).unwrap();
        let names: Vec<&str> = out["planets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "Солнце",
                "Луна",
                "Марс",
                "Меркурий",
                "Юпитер",
                "Венера",
                "Сатурн",
                "Раху",
                "Кету"
            ]
        );
        let rahu = out["planets"][7]["longitude"].as_f64().unwrap();
        let ketu = out["planets"][8]["longitude"].as_f64().unwrap();
        let diff = (ketu - rahu).rem_euclid(360.0);
        assert!(
            (diff - 180.0).abs() < 0.01,
            "Кету напротив Раху: {rahu} vs {ketu}"
        );
        assert_eq!(out["planets"][7]["retro"], true);
        assert_eq!(out["planets"][8]["retro"], true);
    }

    #[test]
    fn every_planet_carries_analysis_fields() {
        let input = parse_jhd(&sample_jhd()).unwrap();
        let out = calc_chart(&input, DRIK, DEFAULT_KARAKA_SCHEME, fixed_now()).unwrap();
        for p in out["planets"].as_array().unwrap() {
            for key in [
                "ruled_houses_d1",
                "aspects_houses_d1",
                "aspects_planets",
                "dignity",
                "combust",
                "is_vargottama",
            ] {
                assert!(p.get(key).is_some(), "у грахи нет поля {key}: {p}");
            }
        }
        // Раху/Кету владений не имеют.
        assert!(out["planets"][7]["ruled_houses_d1"].is_null());
        assert!(out["planets"][8]["ruled_houses_d1"].is_null());
    }

    #[test]
    fn chara_karakas_has_eight_entries() {
        let input = parse_jhd(&sample_jhd()).unwrap();
        let out = calc_chart(&input, DRIK, DEFAULT_KARAKA_SCHEME, fixed_now()).unwrap();
        let ck = &out["chara_karakas"];
        assert_eq!(ck["scheme"], "eight");
        assert!(ck["AK"].is_string());
        assert!(ck["DK"].is_string());
    }

    #[test]
    fn houses_are_whole_sign_from_lagna() {
        let input = parse_jhd(&sample_jhd()).unwrap();
        let out = calc_chart(&input, DRIK, DEFAULT_KARAKA_SCHEME, fixed_now()).unwrap();
        let lagna_sign = out["lagna"]["sign"].as_str().unwrap();
        let sign_idx = crate::vedic::SIGNS
            .iter()
            .position(|s| *s == lagna_sign)
            .unwrap();
        assert_eq!(
            out["houses_d1"][0]["sign_idx"].as_u64().unwrap() as usize,
            sign_idx
        );
        for (i, h) in out["houses_d1"].as_array().unwrap().iter().enumerate() {
            let expected = (sign_idx + i) % 12;
            assert_eq!(h["sign_idx"].as_u64().unwrap() as usize, expected);
            assert_eq!(h["house_number"].as_u64().unwrap() as usize, i + 1);
        }
    }

    #[test]
    fn active_dasha_chain_is_consistent() {
        let input = parse_jhd(&sample_jhd()).unwrap();
        let out = calc_chart(&input, DRIK, DEFAULT_KARAKA_SCHEME, fixed_now()).unwrap();
        let chain = out["dasha"]["active_chain"].as_array().unwrap();
        assert!(!chain.is_empty(), "активная цепочка не пуста");
        let mut prev_level = 0u64;
        for entry in chain {
            let level = entry["level"].as_u64().unwrap();
            assert_eq!(level, prev_level + 1, "уровни идут подряд: {chain:?}");
            prev_level = level;
            assert!(entry["startIso"].as_str().unwrap().ends_with('Z'));
        }
    }

    #[test]
    fn sss_model_is_honest_refusal() {
        let input = parse_jhd(&sample_jhd()).unwrap();
        let sss = SystemConfig {
            system: "sss",
            name: "Sri Surya Siddhanta",
            ayanamsha_name: "Sri Surya Siddhanta (SE_SIDM_SURYASIDDHANTA)",
            dasha_year_days: 354.3670680,
            dasha_year_name: "Year with 360 tithis",
            planetary_model: "sss",
        };
        let err = calc_chart(&input, sss, DEFAULT_KARAKA_SCHEME, fixed_now()).unwrap_err();
        assert!(err.contains("не реализована"), "{err}");
    }

    #[test]
    fn transit_houses_count_from_natal_lagna() {
        let input = parse_jhd(&sample_jhd()).unwrap();
        let out = calc_chart(&input, DRIK, DEFAULT_KARAKA_SCHEME, fixed_now()).unwrap();
        for g in out["transits"]["grahas"].as_array().unwrap() {
            let house = g["house_transited"].as_u64().unwrap();
            assert!((1..=12).contains(&house), "дом транзита в 1..12: {g}");
        }
    }
}
