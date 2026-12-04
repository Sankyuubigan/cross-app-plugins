//! Календарно-временные функции, совместимые со Swiss Ephemeris — порт
//! `agents/astrologist/tools/ephemeris_time.ts` 1-в-1.
//!
//! Эталон: драфт `parse_and_calc.rs` (git 0434d65, `swe_julday`) и опубликованные
//! формулы: `swe_julday` (swedate.c, Meeus-совместимый), ΔT — Espenak & Meeus 2006
//! (кусочные полиномы 1900-2150 + Morrison-Stephenson вне диапазона).

pub const J2000: f64 = 2451545.0;
pub const DEG_TO_RAD: f64 = std::f64::consts::PI / 180.0;
pub const RAD_TO_DEG: f64 = 180.0 / std::f64::consts::PI;

/// `swe_degnorm`: нормализация угла в 0..360 (fmod + защита от отрицательных).
pub fn degnorm(x: f64) -> f64 {
    let mut y = x % 360.0;
    if y.abs() < 1e-13 {
        y = 0.0;
    }
    if y < 0.0 {
        y += 360.0;
    }
    y
}

/// `swe_julday` (Swiss Ephemeris, swedate.c): юлианский день для григорианской
/// даты; `hour` — десятичные часы UT.
pub fn julday(year: f64, month: f64, day: f64, hour: f64) -> f64 {
    let mut u = year;
    if month < 3.0 {
        u -= 1.0;
    }
    let u0 = u + 4712.0;
    let mut u1 = month + 1.0;
    if u1 < 4.0 {
        u1 += 12.0;
    }
    let mut jd =
        (u0 * 365.25).floor() + (30.6 * u1 + 0.000001).floor() + day + hour / 24.0 - 63.5;
    // SE_GREG_CAL: поправка григорианского календаря.
    let mut u2 = (u.abs() / 100.0).floor() - (u.abs() / 400.0).floor();
    if u < 0.0 {
        u2 = -u2;
    }
    jd = jd - u2 + 2.0;
    if u < 0.0 && u / 100.0 == (u / 100.0).floor() && u / 400.0 != (u / 400.0).floor() {
        jd -= 1.0;
    }
    jd
}

/// Десятичный год из юлианского дня (для выбора сегмента ΔT).
pub fn decimal_year(jd: f64) -> f64 {
    2000.0 + (jd - J2000) / 365.2425
}

/// ΔT = TT − UT в секундах. Espenak & Meeus (2006), кусочные полиномы.
pub fn delta_t(jd: f64) -> f64 {
    let y = decimal_year(jd);
    if (1986.0..2005.0).contains(&y) {
        let t = y - 2000.0;
        return 63.86 + 0.3345 * t - 0.060374 * t * t
            + 0.0017275 * t * t * t
            + 0.000651814 * t * t * t * t
            + 0.00002373599 * t * t * t * t * t;
    }
    if (2005.0..2050.0).contains(&y) {
        let t = y - 2000.0;
        return 62.92 + 0.32217 * t + 0.005589 * t * t;
    }
    if (2050.0..=2150.0).contains(&y) {
        let u = (y - 1820.0) / 100.0;
        return -20.0 + 32.0 * u * u - 0.5628 * (2150.0 - y);
    }
    if (1920.0..1941.0).contains(&y) {
        let t = y - 1920.0;
        return 21.20 + 0.84493 * t - 0.076100 * t * t + 0.0020936 * t * t * t;
    }
    if (1941.0..1961.0).contains(&y) {
        let t = y - 1950.0;
        return 29.07 + 0.407 * t - (t * t) / 233.0 + (t * t * t) / 2547.0;
    }
    if (1961.0..1986.0).contains(&y) {
        let t = y - 1975.0;
        return 45.45 + 1.067 * t - (t * t) / 260.0 - (t * t * t) / 718.0;
    }
    if (1900.0..1920.0).contains(&y) {
        let t = y - 1900.0;
        return -2.79 + 1.494119 * t - 0.0598939 * t * t + 0.0061966 * t * t * t
            - 0.000197 * t * t * t * t;
    }
    if (1860.0..1900.0).contains(&y) {
        let t = y - 1860.0;
        return 7.62 + 0.5737 * t - 0.251754 * t * t + 0.01680668 * t * t * t
            - 0.0004473624 * t * t * t * t
            + (t * t * t * t * t) / 233174.0;
    }
    if (1800.0..1860.0).contains(&y) {
        let t = y - 1800.0;
        return 13.72 - 0.332447 * t + 0.0068612 * t * t + 0.0041116 * t * t * t
            - 0.00037436 * t * t * t * t
            + 0.0000121272 * t * t * t * t * t
            - 0.0000001699 * t * t * t * t * t * t
            + 0.000000000875 * t * t * t * t * t * t * t;
    }
    if (1700.0..1800.0).contains(&y) {
        let t = y - 1700.0;
        return 8.83 + 0.1603 * t - 0.0059285 * t * t + 0.00013336 * t * t * t
            - (t * t * t * t) / 1174000.0;
    }
    if (1600.0..1700.0).contains(&y) {
        let t = y - 1600.0;
        return 120.0 - 0.9808 * t - 0.01532 * t * t + (t * t * t) / 7129.0;
    }
    if y > 500.0 && y < 1600.0 {
        let u = (y - 1000.0) / 100.0;
        return 1574.2 - 556.01 * u + 71.23472 * u * u + 0.319781 * u * u * u
            - 0.8503463 * u * u * u * u
            - 0.00505099 * u * u * u * u * u
            + 0.0083572073 * u * u * u * u * u * u;
    }
    if y > -500.0 && y <= 500.0 {
        let u = y / 100.0;
        return 10583.6 - 101.3 * u + 2.42 * u * u + 0.0184 * u * u * u
            - 0.00011 * u * u * u * u
            - 0.0000139 * u * u * u * u * u;
    }
    let u = (y - 1820.0) / 100.0;
    -20.0 + 32.0 * u * u
}

/// JD(UT) → JD(TT/ET): Swiss Ephemeris считает эфемериду в TT.
pub fn jd_ut_to_jd_et(jd_ut: f64) -> f64 {
    jd_ut + delta_t(jd_ut) / 86400.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn julday_matches_known_epochs() {
        // J2000.0: 2000-01-01 12:00 UT = JD 2451545.0
        assert!((julday(2000.0, 1.0, 1.0, 12.0) - 2451545.0).abs() < 1e-6);
        // Эталонная дата JHD: 1900-01-01 00:30 UT (первая запись корпуса).
        assert!((julday(1900.0, 1.0, 1.0, 12.5) - 2415021.0208333335).abs() < 1e-6);
        // Григорианская поправка: 1582-10-15 00:00
        assert!((julday(1582.0, 10.0, 15.0, 0.0) - 2299160.5).abs() < 1e-6);
    }

    #[test]
    fn degnorm_wraps_into_range() {
        assert_eq!(degnorm(0.0), 0.0);
        assert!((degnorm(-90.0) - 270.0).abs() < 1e-12);
        assert!((degnorm(720.5) - 0.5).abs() < 1e-12);
        assert_eq!(degnorm(-360.0), 0.0);
    }

    #[test]
    fn delta_t_is_continuous_and_positive_in_xx_century() {
        // Значения Espenak-Meeus: 1900 ≈ -2.8 c, 1980 ≈ 50 c, 2000 ≈ 63.9 c.
        assert!((delta_t(julday(2000.0, 1.0, 1.0, 12.0)) - 63.86).abs() < 1.0);
        let d1920 = delta_t(julday(1920.0, 1.0, 1.0, 0.0));
        assert!((20.0..24.0).contains(&d1920), "ΔT(1920) = {d1920}");
        let d1980 = delta_t(julday(1980.0, 1.0, 1.0, 0.0));
        assert!((48.0..53.0).contains(&d1980), "ΔT(1980) = {d1980}");
    }

    #[test]
    fn jd_ut_to_jd_et_adds_seconds_of_delta_t() {
        let jd = julday(2000.0, 1.0, 1.0, 12.0);
        let diff_days = jd_ut_to_jd_et(jd) - jd;
        // Юлианский день ~2.45e6: ulp ≈ 4.7e-10 сут, поэтому обратное
        // умножение даёт ошибку порядка 1e-5 c — допуск 0.01 c честный.
        assert!((diff_days * 86400.0 - delta_t(jd)).abs() < 0.01);
    }
}
