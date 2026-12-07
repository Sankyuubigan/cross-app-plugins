//! Айанамша Sri Surya Siddhanta и Lahiri + долгосрочная прецессия
//! Vondrák/Capitaine/Wallace 2011 — порт `agents/astrologist/tools/ayanamsa.ts`
//! 1-в-1 (таблицы скопированы из оригинала, но не переинтерпретированы).
//!
//! Источники: Vondrák et al., A&A 534, A22 (2011) — полиномы и периодические
//! члены прецессии/наклонности; константы эпохи айанамши — определение режимов
//! Swiss Ephemeris (`SE_SIDM_SURYASIDDHANTA`, `SE_SIDM_LAHIRI`).
//!
//! Алгоритм повторяет семантику `swi_get_ayanamsa_ex` (без `SE_SIDBIT_ECL_DATE`):
//! точка весеннего равноденствия даты прецессируется к эпохе t0, её
//! эклиптическая долгота на эпохе t0 с обратным знаком + начальное значение.
//! Замыкание: `ayanamsa(t0) === 0` для Surya Siddhanta по построению.

use crate::time::{degnorm, delta_t, J2000, RAD_TO_DEG};

const AS2R: f64 = (std::f64::consts::PI / 180.0) / 3600.0;
const D2PI: f64 = 2.0 * std::f64::consts::PI;
const EPS0: f64 = 84381.406 * AS2R;

/// Эпоха айанамши Surya Siddhanta (JD UT) и начальное значение (0 по определению).
const AYA_T0_SS_UT: f64 = 1903396.8128654;
const AYA_T0_SS_VALUE: f64 = 0.0;

/// Эпоха Lahiri: CRC 1956 (JD 2435553.5), t0 в TT/ET, значение 23°15′ минус
/// нутация (Wahr 1980).
const AYA_T0_LAHIRI_ET: f64 = 2435553.5;
const AYA_T0_LAHIRI_VALUE: f64 = 23.250182778 - 0.004658035;

// ── Vondrák 2011: прецессия эклиптики (p, q) ────────────────────────────────
// Полиномы (асек), степени t^0..t^3, t = века от J2000.
const PQ_POLY: [[f64; 2]; 4] = [
    [5851.607687, -1600.886300],
    [-0.1189000, 1.1689818],
    [-0.00028913, -0.00000020],
    [0.000000101, -0.000000437],
];
// Периодические члены: [периоды, cos-p, cos-q, sin-p, sin-q] (асек).
const PQ_PER: [&[f64]; 5] = [
    &[708.15, 2309.0, 1620.0, 492.2, 1183.0, 622.0, 882.0, 547.0],
    &[
        -5486.751211,
        -17.127623,
        -617.517403,
        413.44294,
        78.614193,
        -180.732815,
        -87.676083,
        46.140315,
    ],
    // Коэффициенты по erratum A&A 541, C1 (2012):
    &[
        -684.66156,
        2446.28388,
        399.671049,
        -356.652376,
        -186.387003,
        -316.80007,
        198.296701,
        101.135679,
    ],
    &[
        667.66673,
        -2354.886252,
        -428.152441,
        376.202861,
        184.778874,
        335.321713,
        -185.138669,
        -120.97283,
    ],
    &[
        -5523.863691,
        -549.74745,
        -310.998056,
        421.535876,
        -36.776172,
        -145.278396,
        -34.74445,
        22.885731,
    ],
];

// ── Vondrák 2011: прецессия экватора (x, y) ─────────────────────────────────
const XY_POLY: [[f64; 2]; 4] = [
    [5453.282155, -73750.930350],
    [0.4252841, -0.7675452],
    [-0.00037173, -0.00018725],
    [-0.000000152, 0.000000231],
];
const XY_PER: [&[f64]; 5] = [
    &[
        256.75, 708.15, 274.2, 241.45, 2309.0, 492.2, 396.1, 288.9, 231.1, 1610.0, 620.0, 157.87,
        220.3, 1200.0,
    ],
    &[
        -819.940624,
        -8444.676815,
        2600.009459,
        2755.17563,
        -167.659835,
        871.855056,
        44.769698,
        -512.313065,
        -819.415595,
        -538.071099,
        -189.793622,
        -402.922932,
        179.516345,
        -9.814756,
    ],
    &[
        75004.344875,
        624.033993,
        1251.136893,
        -1102.212834,
        -2660.66498,
        699.291817,
        153.16722,
        -950.865637,
        499.754645,
        -145.18821,
        558.116553,
        -23.923029,
        -165.405086,
        9.344131,
    ],
    &[
        81491.287984,
        787.163481,
        1251.296102,
        -1257.950837,
        -2966.79973,
        639.744522,
        131.600209,
        -445.040117,
        584.522874,
        -89.756563,
        524.42963,
        -13.549067,
        -210.157124,
        -44.919798,
    ],
    &[
        1558.515853,
        7774.939698,
        -2219.534038,
        -2523.969396,
        247.850422,
        -846.485643,
        -1393.124055,
        368.526116,
        749.045012,
        444.704518,
        235.934465,
        374.049623,
        -171.33018,
        -22.899655,
    ],
];

// ── Vondrák 2011: наклонность эклиптики (swi_ldp_peps) ─────────────────────
const EPS_POLY: [[f64; 2]; 4] = [
    [8134.017132, 84028.206305],
    [5043.0520035, 0.3624445],
    [-0.00710733, -0.00004039],
    [0.000000271, -0.000000110],
];
const EPS_PER: [&[f64]; 5] = [
    &[
        409.90, 396.15, 537.22, 402.90, 417.15, 288.92, 4043.00, 306.00, 277.00, 203.00,
    ],
    &[
        -6908.287473,
        -3198.706291,
        1453.674527,
        -857.748557,
        1173.231614,
        -156.981465,
        371.836550,
        -216.619040,
        193.691479,
        11.891524,
    ],
    &[
        753.872780,
        -247.805823,
        379.471484,
        -53.880558,
        -90.109153,
        -353.600190,
        -63.115353,
        -28.248187,
        17.703387,
        38.911307,
    ],
    &[
        -2845.175469,
        449.844989,
        -1255.915323,
        886.736783,
        418.887514,
        997.912441,
        -240.979710,
        76.541307,
        -36.788069,
        -170.964086,
    ],
    &[
        -1704.720302,
        -862.308358,
        447.832178,
        -889.571909,
        190.402846,
        -56.564991,
        -296.222622,
        -75.859952,
        67.473503,
        3.014055,
    ],
];

/// Полином + периодика → (p, q) в радианах.
fn poly_periodic(poly: &[[f64; 2]; 4], per: &[&[f64]; 5], jd: f64) -> (f64, f64) {
    let t = (jd - J2000) / 36525.0;
    let mut p = 0.0;
    let mut q = 0.0;
    let w = D2PI * t;
    let periods = per[0];
    for i in 0..periods.len() {
        let a = w / periods[i];
        let s = a.sin();
        let c = a.cos();
        p += c * per[1][i] + s * per[3][i];
        q += c * per[2][i] + s * per[4][i];
    }
    let mut mult = 1.0;
    for term in poly {
        p += term[0] * mult;
        q += term[1] * mult;
        mult *= t;
    }
    (p * AS2R, q * AS2R)
}

/// Средняя наклонность эклиптики (рад), модель Vondrák (`swi_ldp_peps`).
/// Это НЕ `astro::ecliptic::mn_oblq_IAU` — здесь та же таблица, что в TS.
fn vondrak_mean_obliquity(jd: f64) -> f64 {
    poly_periodic(&EPS_POLY, &EPS_PER, jd).1
}

/// Полюс эклиптики эпохи jd (вектор).
fn ecliptic_pole(jd: f64) -> [f64; 3] {
    let (p, q) = poly_periodic(&PQ_POLY, &PQ_PER, jd);
    let mut z = 1.0 - p * p - q * q;
    if z < 0.0 {
        z = 0.0;
    } else {
        z = z.sqrt();
    }
    let s = EPS0.sin();
    let c = EPS0.cos();
    [p, -q * c - z * s, -q * s + z * c]
}

/// Полюс экватора эпохи jd (вектор).
fn equator_pole(jd: f64) -> [f64; 3] {
    let (x, y) = poly_periodic(&XY_POLY, &XY_PER, jd);
    let w = x * x + y * y;
    [x, y, if w < 1.0 { (1.0 - w).sqrt() } else { 0.0 }]
}

fn cross(a: &[f64; 3], b: &[f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Матрица прецессии J2000 → эпоха jd (строки = базис эпохи).
fn precession_matrix(jd: f64) -> [f64; 9] {
    let peqr = equator_pole(jd);
    let pecl = ecliptic_pole(jd);
    let v = cross(&peqr, &pecl);
    let w = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    let eqx = [v[0] / w, v[1] / w, v[2] / w];
    let v2 = cross(&peqr, &eqx);
    [
        eqx[0], eqx[1], eqx[2], v2[0], v2[1], v2[2], peqr[0], peqr[1], peqr[2],
    ]
}

/// Прецессия вектора (семантика `swi_precess`/`precess_3`).
/// `direction = -1`: из J2000 в эпоху jd; `direction = +1`: из эпохи jd в J2000.
pub fn precess(vec: &[f64; 3], jd: f64, direction: i32) -> [f64; 3] {
    if jd == J2000 {
        return *vec;
    }
    let m = precession_matrix(jd);
    let mut out = [0.0_f64; 3];
    if direction == -1 {
        for i in 0..3 {
            out[i] = vec[0] * m[i * 3] + vec[1] * m[i * 3 + 1] + vec[2] * m[i * 3 + 2];
        }
    } else {
        for i in 0..3 {
            out[i] = vec[0] * m[i] + vec[1] * m[i + 3] + vec[2] * m[i + 6];
        }
    }
    out
}

/// Поворот экваториальных координат в эклиптические эпохи `eps` (рад).
fn equatorial_to_ecliptic(vec: &[f64; 3], eps: f64) -> [f64; 3] {
    let s = eps.sin();
    let c = eps.cos();
    [vec[0], vec[1] * c + vec[2] * s, -vec[1] * s + vec[2] * c]
}

/// Айанамша по эпохальным константам — семантика `swi_get_ayanamsa_ex`.
fn ayanamsa_from_epoch(jd_ut: f64, t0_jd: f64, t0_is_ut: bool, ayan_t0: f64) -> f64 {
    let jd_et = jd_ut + delta_t(jd_ut) / 86400.0;
    let t0_et = if t0_is_ut {
        t0_jd + delta_t(t0_jd) / 86400.0
    } else {
        t0_jd
    };

    let mut x = [1.0, 0.0, 0.0];
    if jd_et != J2000 {
        x = precess(&x, jd_et, 1);
    }
    if t0_et != J2000 {
        x = precess(&x, t0_et, -1);
    }

    let eps = vondrak_mean_obliquity(t0_et);
    let ecl = equatorial_to_ecliptic(&x, eps);
    let lon = ecl[1].atan2(ecl[0]) * RAD_TO_DEG;
    degnorm(-lon + ayan_t0)
}

/// Айанамша Sri Surya Siddhanta (SE_SIDM_SURYASIDDHANTA): t0 в UT.
pub fn ayanamsa_surya_siddhanta(jd_ut: f64) -> f64 {
    ayanamsa_from_epoch(jd_ut, AYA_T0_SS_UT, true, AYA_T0_SS_VALUE)
}

/// Айанамша Lahiri (Chitrapaksha) — SE_SIDM_LAHIRI: эпоха CRC 1956 в TT.
pub fn ayanamsa_lahiri(jd_ut: f64) -> f64 {
    ayanamsa_from_epoch(jd_ut, AYA_T0_LAHIRI_ET, false, AYA_T0_LAHIRI_VALUE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{jd_ut_to_jd_et, julday};

    #[test]
    fn surya_siddhanta_closes_at_its_own_epoch() {
        // Внутренняя проверка замыкания из TS: ayanamsa(t0) === 0 по построению.
        let value = ayanamsa_surya_siddhanta(AYA_T0_SS_UT);
        assert!(value < 1e-6 || (360.0 - value) < 1e-6, "замыкание: {value}");
    }

    #[test]
    fn lahiri_is_about_24_degrees_in_2026() {
        let jd_ut = julday(2026.0, 1.0, 1.0, 0.0);
        let value = ayanamsa_lahiri(jd_ut);
        assert!(
            (24.0..24.5).contains(&value),
            "Lahiri 2026: {value}° (ожидание ≈24.2°)"
        );
    }

    #[test]
    fn lahiri_advances_one_degree_per_about_72_years() {
        let a = ayanamsa_lahiri(julday(2000.0, 1.0, 1.0, 0.0));
        let b = ayanamsa_lahiri(julday(2072.0, 1.0, 1.0, 0.0));
        let delta = b - a;
        assert!(
            (0.9..1.1).contains(&delta),
            "прецессия за 72 года: {delta}°"
        );
    }

    #[test]
    fn ayanamsa_is_in_360_range() {
        for year in [1900.0, 1950.0, 2000.0, 2050.0, 2100.0] {
            let jd = jd_ut_to_jd_et(julday(year, 6.0, 1.0, 0.0));
            let v = ayanamsa_lahiri(jd);
            assert!((0.0..360.0).contains(&v), "{year}: {v}");
        }
    }
}
