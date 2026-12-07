//! Парсер файлов натальных данных Jagannatha Hora (`.jhd`) — порт
//! `agents/astrologist/tools/jhd_parser.ts` 1-в-1 (тот в свою очередь — порт
//! драфта `parse_and_calc.rs`, git 0434d65, `JhdInput::from_jhd_str`).
//!
//! Формат JHora:
//! - строки 0..2 — месяц, день, год (каждый на своей строке);
//! - строки 3..6 — время и координаты в формате «ГГ.ММСС» (8.3 → 8ч03м;
//!   34.1530 → 34°15′30″);
//! - В JHora восток записан со знаком минус (и пояс, и долгота) — знаки
//!   инвертируются;
//! - строки 12/13 — город/страна, `^` заменяет пробелы;
//! - строка 7 — высота (может быть пустой).

use crate::time::julday;

/// Разобранные данные натальной карты (порт `JhdInput`).
#[derive(Debug, Clone, PartialEq)]
pub struct JhdInput {
    pub year: i64,
    pub month: i64,
    pub day: i64,
    /// Десятичные часы локального времени рождения.
    pub hour_local: f64,
    /// Часовой пояс, часы относительно UTC (восток — положительный).
    pub timezone_offset: f64,
    /// Географическая долгота в градусах (восток — положительный).
    pub longitude_east: f64,
    /// Географическая широта в градусах (север — положительный).
    pub latitude_north: f64,
    pub altitude: f64,
    pub city: String,
    pub country: String,
    /// Момент рождения в UTC (ISO 8601 с миллисекундами).
    pub birth_utc_iso: String,
    /// Момент рождения в UTC, миллисекунды эпохи Unix.
    pub birth_utc_ms: i64,
    /// Юлианский день рождения (UT).
    pub julian_day_ut: f64,
}

/// Формат JHora «ГГ.ММСС» → десятичные градусы/часы (порт `parse_jhora_dms`).
pub fn parse_jhora_dms(val: f64) -> f64 {
    let sign = if val < 0.0 { -1.0 } else { 1.0 };
    let abs_val = val.abs();
    let deg = abs_val.floor();
    let min_sec = (abs_val - deg) * 100.0;
    let min = (min_sec + 1e-9).floor();
    let sec = (min_sec - min) * 100.0;
    sign * (deg + min / 60.0 + sec / 3600.0)
}

/// Порт JS `Number(raw)`: пустая строка и строка из пробелов дают 0
/// (`Number("") === 0`), нечисло — отказ. Шестнадцатеричные литералы JS
/// (`0x10`) не поддержаны — в `.jhd` их не бывает, и это объявлено честно.
fn js_number(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    trimmed.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn parse_finite(raw: &str, what: &str) -> Result<f64, String> {
    js_number(raw).ok_or_else(|| format!("Нечисловое значение в .jhd для {what}: \"{raw}\""))
}

/// Разбор содержимого `.jhd`. `Err` — честное сообщение (в TS это `throw`).
pub fn parse_jhd(content: &str) -> Result<JhdInput, String> {
    let lines: Vec<String> = content
        .split('\n')
        .map(|l| l.trim_end_matches('\r').trim().to_string())
        .collect();
    if lines.len() < 14 {
        return Err(format!(
            "Файл .jhd повреждён или содержит меньше 14 строк (найдено {})",
            lines.len()
        ));
    }

    let month = parse_finite(&lines[0], "месяц")?.trunc() as i64;
    let day = parse_finite(&lines[1], "день")?.trunc() as i64;
    let year = parse_finite(&lines[2], "год")?.trunc() as i64;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || !(-4800..=9999).contains(&year) {
        return Err(format!(
            "Неправдоподобная дата в .jhd: {day}.{month}.{year}"
        ));
    }

    let raw_time = parse_finite(&lines[3], "время")?;
    let raw_tz = parse_finite(&lines[4], "часовой пояс")?;
    let raw_lon = parse_finite(&lines[5], "долгота")?;
    let raw_lat = parse_finite(&lines[6], "широта")?;
    let altitude = js_number(&lines[7]).unwrap_or(0.0);

    let hour_local = parse_jhora_dms(raw_time);
    // В JHora восток записан со знаком минус.
    let timezone_offset = -parse_jhora_dms(raw_tz);
    let longitude_east = -parse_jhora_dms(raw_lon);
    let latitude_north = parse_jhora_dms(raw_lat);

    let city = lines[12].replace('^', " ");
    let country = lines[13].replace('^', " ");

    // Точное время UTC: из юлианского дня напрямую (JD 2440587.5 = эпоха Unix).
    let hour_ut = hour_local - timezone_offset;
    let julian_day_ut = julday(year as f64, month as f64, day as f64, hour_ut);
    let birth_utc_ms = ((julian_day_ut - 2440587.5) * 86400.0 * 1000.0).round() as i64;
    let birth_utc_iso = crate::vedic::iso_from_ms(birth_utc_ms);

    Ok(JhdInput {
        year,
        month,
        day,
        hour_local,
        timezone_offset,
        longitude_east,
        latitude_north,
        altitude,
        city,
        country,
        birth_utc_iso,
        birth_utc_ms,
        julian_day_ut,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Реалистичный `.jhd` в формате JHora (14 строк, 8-11 — поля давления).
    fn sample_jhd() -> String {
        [
            "12",          // месяц
            "4",           // день
            "1985",        // год
            "8.30",        // 8ч30м (формат «ГГ.ММСС»: дробная часть = ММСС)
            "-3.0",        // пояс: восток со знаком минус → +3
            "-37.36",      // долгота: 37°36′ восточной
            "55.45",       // широта: 55°45′
            "150",         // высота
            "0",           // давление (игнор)
            "0",           // (игнор)
            "0",           // (игнор)
            "0",           // (игнор)
            "Москва^Сити", // город, ^ = пробел
            "Россия",
        ]
        .join("\n")
    }

    #[test]
    fn jhora_dms_parses_composite_format() {
        // Дробная часть читается как ММСС: 8.30 → 8ч30м (а не 8ч03м — в
        // шапке TS-файла опечатка «8.3 → 8ч03м»; авторитетна формула).
        assert!((parse_jhora_dms(8.30) - 8.5).abs() < 1e-12);
        assert!(
            (parse_jhora_dms(34.1530) - (34.0 + 15.0 / 60.0 + 30.0 / 3600.0)).abs() < 1e-12,
            "34.1530 должно быть 34°15′30″"
        );
        assert!((parse_jhora_dms(-3.0) + 3.0).abs() < 1e-12);
        assert_eq!(parse_jhora_dms(0.0), 0.0);
    }

    #[test]
    fn parses_sample_and_flips_jhora_signs() {
        let input = parse_jhd(&sample_jhd()).expect("образец разобран");
        assert_eq!((input.year, input.month, input.day), (1985, 12, 4));
        assert!((input.hour_local - 8.5).abs() < 1e-12);
        assert!(
            (input.timezone_offset - 3.0).abs() < 1e-12,
            "восток инвертируется"
        );
        assert!(
            (input.longitude_east - 37.6).abs() < 1e-9,
            "37°36′ = 37.6°, восток инвертируется: {}",
            input.longitude_east
        );
        assert!((input.latitude_north - (55.0 + 45.0 / 60.0)).abs() < 1e-12);
        assert_eq!(input.city, "Москва Сити");
        assert_eq!(input.country, "Россия");
        assert_eq!(input.altitude, 150.0);
        assert!(input.birth_utc_iso.ends_with('Z'));
        assert!(input.birth_utc_ms > 0);
    }

    #[test]
    fn empty_altitude_line_is_zero_not_error() {
        let text = sample_jhd();
        let mut lines: Vec<&str> = text.split('\n').collect();
        lines[7] = "";
        let input = parse_jhd(&lines.join("\n")).expect("пустая высота — не ошибка");
        assert_eq!(input.altitude, 0.0);
    }

    #[test]
    fn too_few_lines_is_honest_refusal() {
        let err = parse_jhd("1\n2\n3").unwrap_err();
        assert!(err.contains("меньше 14 строк"), "{err}");
        assert!(err.contains("найдено 3"), "в тексте число строк: {err}");
    }

    #[test]
    fn non_numeric_field_names_the_field() {
        let text = sample_jhd();
        let mut lines: Vec<&str> = text.split('\n').collect();
        lines[3] = "полдень";
        let err = parse_jhd(&lines.join("\n")).unwrap_err();
        assert!(err.contains("для время"), "{err}");
        assert!(err.contains("полдень"), "{err}");
    }

    #[test]
    fn implausible_date_is_refused() {
        let text = sample_jhd();
        let mut lines: Vec<&str> = text.split('\n').collect();
        lines[0] = "13";
        let err = parse_jhd(&lines.join("\n")).unwrap_err();
        assert!(err.contains("Неправдоподобная дата"), "{err}");
    }

    #[test]
    fn crlf_is_tolerated() {
        let crlf = sample_jhd().replace('\n', "\r\n");
        let input = parse_jhd(&crlf).expect("CRLF разобран");
        assert_eq!(input.year, 1985);
    }

    #[test]
    fn birth_utc_is_julian_based() {
        // 1985-12-04 08:30 местного (+3) = 05:30 UT.
        let input = parse_jhd(&sample_jhd()).unwrap();
        let expected_jd = julday(1985.0, 12.0, 4.0, 8.5 - 3.0);
        assert!((input.julian_day_ut - expected_jd).abs() < 1e-9);
        let expected_ms = ((expected_jd - 2440587.5) * 86400.0 * 1000.0).round() as i64;
        assert_eq!(input.birth_utc_ms, expected_ms);
    }
}
