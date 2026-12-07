//! Сверка Rust-порта с ЭТАЛОНОМ TS (`golden.json`, 107 дат 1900–2100).
//!
//! Корпус сгенерирован `king_orch_3/src-tauri/tests/fixtures/astrologist/
//! generate_golden.ts` на текущей TS-реализации (`drik` + Lahiri) и скопирован
//! сюда. Обновлять его можно ТОЛЬКО перегенерацией — руками числа не править.
//!
//! Допуск объявлен здесь и не расширяется под результат: 0.01° (36″) на углы —
//! это ≈25× заявленной точности модели (1.4″), то есть ловит реальные ошибки
//! порта, а не шум модели.

use astro_tools::{ayanamsa, ephemeris, houses, time};

const TOL_DEG: f64 = 0.01;
const TOL_JD: f64 = 1e-5;

fn load_corpus() -> serde_json::Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/golden.json");
    let text = std::fs::read_to_string(path).expect("корпус golden.json читается");
    serde_json::from_str(&text).expect("корпус — валидный JSON")
}

/// Разница углов с учётом перехода через 0/360.
fn angle_delta(a: f64, b: f64) -> f64 {
    let mut d = (a - b) % 360.0;
    if d > 180.0 {
        d -= 360.0;
    }
    if d < -180.0 {
        d += 360.0;
    }
    d.abs()
}

struct Report {
    /// метрика → (максимум расхождения, номер даты)
    by_metric: std::collections::BTreeMap<String, (f64, usize)>,
}

impl Report {
    fn new() -> Self {
        Report {
            by_metric: std::collections::BTreeMap::new(),
        }
    }

    fn push(&mut self, metric: &str, case_index: usize, delta: f64) {
        let entry = self
            .by_metric
            .entry(metric.to_string())
            .or_insert((0.0, case_index));
        if delta > entry.0 {
            *entry = (delta, case_index);
        }
    }

    fn max(&self) -> f64 {
        self.by_metric.values().map(|(d, _)| *d).fold(0.0, f64::max)
    }

    fn print(&self) {
        eprintln!("=== сверка с TS-эталоном (макс. по каждой метрике) ===");
        for (metric, (delta, index)) in &self.by_metric {
            eprintln!("  {metric:<24} {delta:.6}°  (дата #{index})");
        }
    }
}

#[test]
fn rust_matches_ts_golden_corpus() {
    let corpus = load_corpus();
    let cases = corpus["cases"].as_array().expect("cases — массив");
    assert!(cases.len() >= 100, "корпус обязан быть представительным");

    let mut report = Report::new();

    for (index, case) in cases.iter().enumerate() {
        let input = &case["input"];
        let year = input["year"].as_f64().unwrap();
        let month = input["month"].as_f64().unwrap();
        let day = input["day"].as_f64().unwrap();
        let hour_local = input["hour_local"].as_f64().unwrap();
        let tz = input["tz_offset"].as_f64().unwrap();
        let lon_east = input["lon_east"].as_f64().unwrap();
        let lat_north = input["lat_north"].as_f64().unwrap();

        let hour_ut = hour_local - tz;
        let jd_ut = time::julday(year, month, day, hour_ut);
        let jd_et = time::jd_ut_to_jd_et(jd_ut);

        report.push(
            "jd_ut",
            index,
            (jd_ut - case["jd_ut"].as_f64().unwrap()).abs(),
        );
        report.push(
            "jd_et",
            index,
            (jd_et - case["jd_et"].as_f64().unwrap()).abs(),
        );
        report.push(
            "ayanamsa_lahiri",
            index,
            angle_delta(
                ayanamsa::ayanamsa_lahiri(jd_ut),
                case["ayanamsa_lahiri"].as_f64().unwrap(),
            ),
        );
        report.push(
            "ayanamsa_sss",
            index,
            angle_delta(
                ayanamsa::ayanamsa_surya_siddhanta(jd_ut),
                case["ayanamsa_surya_siddhanta"].as_f64().unwrap(),
            ),
        );

        let gast_deg_ts = case["gast_hours"].as_f64().unwrap() * 15.0;
        report.push(
            "gast",
            index,
            angle_delta(ephemeris::gast_deg(jd_ut, jd_et), gast_deg_ts),
        );
        report.push(
            "obliquity",
            index,
            (ephemeris::true_obliquity_deg(jd_et) - case["obliquity_true_deg"].as_f64().unwrap())
                .abs(),
        );

        let armc = time::degnorm(gast_deg_ts + lon_east);
        report.push(
            "armc",
            index,
            angle_delta(armc, case["armc"].as_f64().unwrap()),
        );

        let eps_rad = ephemeris::true_obliquity_deg(jd_et).to_radians();
        report.push(
            "ascendant",
            index,
            angle_delta(
                houses::tropical_ascendant(armc, eps_rad, lat_north),
                case["ascendant_tropical"].as_f64().unwrap(),
            ),
        );

        report.push(
            "mean_node",
            index,
            (ephemeris::mean_node_tropical(jd_et) - case["mean_node_tropical"].as_f64().unwrap())
                .abs(),
        );

        if let Some(tropical) = case["tropical"].as_object() {
            for (key, expected) in tropical {
                let Some(body) = ephemeris::Body::from_key(key) else {
                    continue;
                };
                report.push(
                    &format!("{key}.lon"),
                    index,
                    angle_delta(
                        ephemeris::tropical_longitude_deg(body, jd_et),
                        expected["lon"].as_f64().unwrap(),
                    ),
                );
                report.push(
                    &format!("{key}.speed"),
                    index,
                    (ephemeris::daily_speed_deg(body, jd_et) - expected["speed"].as_f64().unwrap())
                        .abs(),
                );
            }
        }
    }

    report.print();
    eprintln!(
        "максимум по всем метрикам: {:.6}°, допуск {TOL_DEG}°",
        report.max()
    );

    assert!(
        report.max() <= TOL_DEG,
        "порт разошёлся с эталоном: максимум {:.6}° > {TOL_DEG}°",
        report.max()
    );
}

#[test]
fn julday_and_delta_t_match_the_corpus_exactly() {
    // Время — основание всего остального: здесь допуск жёсткий.
    let corpus = load_corpus();
    for (index, case) in corpus["cases"].as_array().unwrap().iter().enumerate() {
        let input = &case["input"];
        let hour_ut = input["hour_local"].as_f64().unwrap() - input["tz_offset"].as_f64().unwrap();
        let jd_ut = time::julday(
            input["year"].as_f64().unwrap(),
            input["month"].as_f64().unwrap(),
            input["day"].as_f64().unwrap(),
            hour_ut,
        );
        let want_ut = case["jd_ut"].as_f64().unwrap();
        assert!(
            (jd_ut - want_ut).abs() <= TOL_JD,
            "[{index}] jd_ut: {jd_ut} vs {want_ut}"
        );
        let want_et = case["jd_et"].as_f64().unwrap();
        assert!(
            (time::jd_ut_to_jd_et(jd_ut) - want_et).abs() <= TOL_JD,
            "[{index}] jd_et"
        );
    }
}
