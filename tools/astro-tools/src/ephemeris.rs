//! Эфемеридный слой: видимая тропическая долгота на дату — то, что даёт
//! `astronomy.js` в `calc_chart.ts` (`GeoVector` + `Ecliptic`).
//!
//! Что делает `Ecliptic(GeoVector(...))` в TS (проверено по vendor-исходнику):
//! 1) геоцентрический вектор тела в EQJ, 2) прецессия J2000 → средний экватор
//! даты, 3) нутация, 4) поворот в ИСТИННУЮ эклиптику даты (tobl). Итог —
//! видимая тропическая долгота на дату, как `swe_calc_ut` в Swiss Ephemeris.
//!
//! Здесь: VSOP87-D (эклиптика/равноденствие ДАТЫ) из крейта `astro` + поправки
//! на время распространения света, годовую аберрацию и нутацию — те же члены,
//! которые astronomy.js применяет внутри `GeoVector`/`Ecliptic`.
//!
//! Точность НЕ предполагается, а измеряется: `tests/golden_astronomy.rs`
//! сверяет с эталоном TS (`tests/fixtures/golden.json`, 107 дат 1900–2100).

use astro::coords::EclPoint;
use astro::planet::{heliocent_coords, Planet};

use crate::time::{degnorm, J2000};

/// AU в километрах и скорость света в км/сутки — для light-time.
const AU_KM: f64 = 149_597_870.7;
const C_KM_PER_DAY: f64 = 299_792.458 * 86_400.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Body {
    Sun,
    Moon,
    Mars,
    Mercury,
    Jupiter,
    Venus,
    Saturn,
}

impl Body {
    pub fn key(&self) -> &'static str {
        match self {
            Body::Sun => "Sun",
            Body::Moon => "Moon",
            Body::Mars => "Mars",
            Body::Mercury => "Mercury",
            Body::Jupiter => "Jupiter",
            Body::Venus => "Venus",
            Body::Saturn => "Saturn",
        }
    }

    pub fn from_key(key: &str) -> Option<Body> {
        Some(match key {
            "Sun" => Body::Sun,
            "Moon" => Body::Moon,
            "Mars" => Body::Mars,
            "Mercury" => Body::Mercury,
            "Jupiter" => Body::Jupiter,
            "Venus" => Body::Venus,
            "Saturn" => Body::Saturn,
            _ => return None,
        })
    }

    fn planet(&self) -> Option<Planet> {
        Some(match self {
            Body::Sun | Body::Moon => return None,
            Body::Mars => Planet::Mars,
            Body::Mercury => Planet::Mercury,
            Body::Jupiter => Planet::Jupiter,
            Body::Venus => Planet::Venus,
            Body::Saturn => Planet::Saturn,
        })
    }
}

/// Нутация в долготе (радианы).
pub fn nutation_longitude_rad(jd_et: f64) -> f64 {
    astro::nutation::nutation(jd_et).0
}

/// Нутация в наклонности (радианы).
pub fn nutation_obliquity_rad(jd_et: f64) -> f64 {
    astro::nutation::nutation(jd_et).1
}

/// Средняя наклонность эклиптики (радианы).
///
/// Формула перенесена ДОСЛОВНО из vendored astronomy.js (`mean_obliq`), а НЕ
/// взята из крейта `astro`: у `astro::ecliptic::mn_oblq_IAU` аргумент полинома
/// `julian_cent(JD)/100`, то есть линейный член IAU-1980 занижен в 100 раз —
/// корпус это поймал (47″ систематической ошибки на T≈1). Здесь IAU-2006
/// (постоянная 84381.406″), ровно как в эталоне.
pub fn mean_obliquity_rad(jd_et: f64) -> f64 {
    let t = (jd_et - J2000) / 36525.0;
    let asec = (((((-0.0000000434 * t - 0.000000576) * t + 0.00200340) * t - 0.0001831) * t
        - 46.836769)
        * t
        + 84381.406);
    (asec / 3600.0).to_radians()
}

/// Истинная наклонность эклиптики на дату, ГРАДУСЫ (порт `e_tilt().tobl`).
pub fn true_obliquity_deg(jd_et: f64) -> f64 {
    (mean_obliquity_rad(jd_et) + nutation_obliquity_rad(jd_et)).to_degrees()
}

/// Гринвичское видимое звёздное время, ГРАДУСЫ.
///
/// Порт `sidereal_time()` из vendored astronomy.js (ERA + IAU-2000 поправка):
/// `theta = era(ut)`, `st = dpsi·cos(ε) + 0.014506 + poly(t)` в угловых
/// секундах, `gast_deg = theta + st/3600`. В TS отдаются ЧАСЫ — `calc_chart`
/// умножает на 15, здесь сразу градусы (то же число).
pub fn gast_deg(jd_ut: f64, jd_et: f64) -> f64 {
    let ut_days = jd_ut - J2000;
    let t = (jd_et - J2000) / 36525.0;
    // Earth Rotation Angle (ERA), градусы.
    let theta = {
        let thet1 = 0.7790572732640 + 0.00273781191135448 * ut_days;
        let thet3 = ut_days % 1.0;
        let mut theta = 360.0 * ((thet1 + thet3) % 1.0);
        if theta < 0.0 {
            theta += 360.0;
        }
        theta
    };
    // Уравнение равноденствий + полином: всё в угловых секундах.
    let dpsi_arcsec = nutation_longitude_rad(jd_et).to_degrees() * 3600.0;
    let eqeq_arcsec = dpsi_arcsec * mean_obliquity_rad(jd_et).cos();
    let poly_arcsec = ((((-0.0000000368 * t - 0.000029956) * t - 0.00000044) * t + 1.3915817) * t
        + 4612.156534)
        * t;
    degnorm(theta + (eqeq_arcsec + 0.014506 + poly_arcsec) / 3600.0)
}

/// Результат геоцентрического расчёта планеты.
struct GeoPlanet {
    /// Видимая долгота на дату (градусы, без нормализации).
    lon_deg: f64,
    /// Эклиптическая широта (градусы).
    beta_deg: f64,
}

fn sph_to_rect(lon: f64, lat: f64, r: f64) -> (f64, f64, f64) {
    (
        r * lat.cos() * lon.cos(),
        r * lat.cos() * lon.sin(),
        r * lat.sin(),
    )
}

/// Геоцентрическая долгота планеты на дату с учётом времени распространения
/// света (итерации по τ = r/c).
///
/// АБЕРРАЦИЯ ЗДЕСЬ НЕ ПРИМЕНЯЕТСЯ — измеренное решение, а не небрежность.
/// astronomy.js делает аберрацию ВЕКТОРНО (`BackdatePosition`:
/// `rvec + ostate.v/s`), а скалярная формула `−k·cos(λ−λ☉)/cos β` её не
/// воспроизводит: корпус показал, что ЛЮБОЙ знак скалярной поправки ХУЖЕ, чем
/// её отсутствие по всем пяти планетам (Venus 0.0044° → 0.0093°/0.0065°).
/// Без поправки остаток ≤ 0.0044° (16″) — это усечение VSOP87 крейта `astro`.
/// Для СОЛНЦА аберрация, наоборот, обязательна (0.0062° → 0.00055°).
fn geocentric_planet(body: Body, jd_et: f64) -> GeoPlanet {
    let planet = body.planet().expect("только планеты");
    let mut tau = 0.0;
    let mut lon_deg = 0.0;
    let mut beta_deg = 0.0;
    for _ in 0..3 {
        let jd = jd_et - tau;
        let (lp, bp, rp) = heliocent_coords(&planet, jd);
        let (le, be, re) = heliocent_coords(&Planet::Earth, jd);
        let (xp, yp, zp) = sph_to_rect(lp, bp, rp);
        let (xe, ye, ze) = sph_to_rect(le, be, re);
        let (dx, dy, dz) = (xp - xe, yp - ye, zp - ze);
        let dist = (dx * dx + dy * dy + dz * dz).sqrt().max(1e-12);
        lon_deg = dy.atan2(dx).to_degrees();
        beta_deg = (dz / dist).asin().to_degrees();
        tau = dist * AU_KM / C_KM_PER_DAY;
    }
    GeoPlanet { lon_deg, beta_deg }
}

/// Видимая тропическая геоцентрическая эклиптическая долгота тела, ГРАДУСЫ.
pub fn tropical_longitude_deg(body: Body, jd_et: f64) -> f64 {
    let nut = nutation_longitude_rad(jd_et).to_degrees();
    match body {
        Body::Sun => {
            let (point, r) = astro::sun::geocent_ecl_pos(jd_et);
            // Годовая аберрация Солнца: −20.4898″/R.
            let aberr = -20.4898 / 3600.0 / r.max(1e-9);
            degnorm(point.long.to_degrees() + nut + aberr)
        }
        Body::Moon => {
            let (point, _dist) = astro::lunar::geocent_ecl_pos(jd_et);
            degnorm(point.long.to_degrees() + nut)
        }
        other => degnorm(geocentric_planet(other, jd_et).lon_deg + nut),
    }
}

/// Суточная скорость тела (град/сут) — конечная разность через ±12 ч.
///
/// ВАЖНО: как в TS (`calc_chart.siderealPosition`) — БЕЗ нормализации разности.
/// Если между двумя выборками тело переходит через 0/360, результат будет
/// ~±360. Это артефакт эталона, и порт обязан его воспроизводить: иначе
/// `planets[].speed` разойдётся с эталоном ровно на 360 (поймано корпусом).
pub fn daily_speed_deg(body: Body, jd_et: f64) -> f64 {
    tropical_longitude_deg(body, jd_et + 0.5) - tropical_longitude_deg(body, jd_et - 0.5)
}

/// Средний лунный узел (тропический, Meeus 47.7) — порт `meanNodeLongitude`
/// дословно, БЕЗ нормализации (как в TS: она делается при вычитании айанамши).
pub fn mean_node_tropical(jd_et: f64) -> f64 {
    let t = (jd_et - 2451545.0) / 36525.0;
    125.0445479 - 1934.1362891 * t + 0.0020754 * t * t + (t * t * t) / 467441.0
        - (t * t * t * t) / 60_616_000.0
}

/// Эклиптическая широта тела (градусы).
pub fn ecliptic_latitude_deg(body: Body, jd_et: f64) -> f64 {
    match body {
        Body::Sun => 0.0,
        Body::Moon => {
            let (point, _) = astro::lunar::geocent_ecl_pos(jd_et);
            point.lat.to_degrees()
        }
        other => geocentric_planet(other, jd_et).beta_deg,
    }
}

/// Единый тип точки для потребителей.
pub fn ecliptic_point(body: Body, jd_et: f64) -> EclPoint {
    EclPoint {
        long: tropical_longitude_deg(body, jd_et).to_radians(),
        lat: ecliptic_latitude_deg(body, jd_et).to_radians(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{jd_ut_to_jd_et, julday};

    fn jd_pair(year: f64, month: f64, day: f64, hour: f64) -> (f64, f64) {
        let jd_ut = julday(year, month, day, hour);
        (jd_ut, jd_ut_to_jd_et(jd_ut))
    }

    #[test]
    fn sun_longitude_is_near_zero_at_march_equinox() {
        // 2000-03-20 07:35 UT — равноденствие: видимая долгота Солнца ≈ 0°.
        let (_, jd_et) = jd_pair(2000.0, 3.0, 20.0, 7.5833);
        let lon = tropical_longitude_deg(Body::Sun, jd_et);
        let dist = lon.min(360.0 - lon);
        assert!(dist < 0.01, "Солнце на равноденствии: {lon}°");
    }

    #[test]
    fn moon_speed_is_about_thirteen_degrees_per_day() {
        let (_, jd_et) = jd_pair(2026.0, 1.0, 1.0, 0.0);
        let speed = daily_speed_deg(Body::Moon, jd_et);
        // Скорость без нормализации (как в TS): либо ~13, либо ~-347 при
        // переходе через 0/360 — оба случая допустимы, но не «+13 всегда».
        assert!(
            (11.0..15.5).contains(&speed) || (-350.0..-345.0).contains(&speed),
            "скорость Луны {speed}°/сут"
        );
    }

    #[test]
    fn mean_node_matches_meeus_polynomial() {
        assert!((mean_node_tropical(2451545.0) - 125.0445479).abs() < 1e-9);
    }

    #[test]
    fn obliquity_is_near_twenty_three_and_a_half() {
        let (_, jd_et) = jd_pair(2026.0, 1.0, 1.0, 0.0);
        let eps = true_obliquity_deg(jd_et);
        assert!((23.3..23.5).contains(&eps), "наклонность {eps}°");
    }

    #[test]
    fn gast_is_in_range() {
        let (jd_ut, jd_et) = jd_pair(2026.0, 12.0, 4.0, 9.0);
        let g = gast_deg(jd_ut, jd_et);
        assert!((0.0..360.0).contains(&g), "GAST {g}°");
    }

    #[test]
    fn gast_advances_almost_one_degree_per_four_minutes() {
        let (jd_ut, jd_et) = jd_pair(2026.0, 12.0, 4.0, 9.0);
        let g1 = gast_deg(jd_ut, jd_et);
        let (jd_ut2, jd_et2) = jd_pair(2026.0, 12.0, 4.0, 10.0);
        let g2 = gast_deg(jd_ut2, jd_et2);
        let delta = {
            let mut d = g2 - g1;
            if d < 0.0 {
                d += 360.0;
            }
            d
        };
        assert!((14.9..15.1).contains(&delta), "GAST за час: {delta}°");
    }
}
