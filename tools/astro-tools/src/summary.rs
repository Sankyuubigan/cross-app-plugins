//! Текстовая сводка карты человеческим языком — порт
//! `agents/astrologist/tools/chart_summary.ts` 1-в-1.
//!
//! Единственная работа модуля — превратить ДАННЫЕ `calc_chart` в читаемые
//! строки. Никаких расчётов по небу здесь НЕТ: всё, чего нет во входных данных,
//! честно помечается «данные не переданы», а не восполняется.
//!
//! Модуль чистый: вход — уже готовый JSON карты, выход — строка.

use serde_json::Value;

/// Значения поля `dignity` в выводе `calc_chart`.
fn dignity_ru(dignity: &str) -> Option<&'static str> {
    Some(match dignity {
        "exalted" => "экзальтация",
        "moolatrikona" => "муллатрикона",
        "own_sign" => "свой знак",
        "debilitated" => "падение",
        "neutral" => "нейтральна",
        _ => return None,
    })
}

fn level_ru(level: f64) -> String {
    match level as i64 {
        1 => "Махадаша".to_string(),
        2 => "Антардаша".to_string(),
        3 => "Пратьянтардаша".to_string(),
        4 => "Сукшма-даша".to_string(),
        5 => "Прана-даша".to_string(),
        _ => format!("уровень {}", level as i64),
    }
}

/// Безопасное чтение строки (в TS `typeof value === "string" ? value : ""`).
fn as_string(v: Option<&Value>) -> String {
    v.and_then(|v| v.as_str()).unwrap_or("").to_string()
}

/// Безопасное чтение конечного числа.
fn as_number(v: Option<&Value>) -> Option<f64> {
    v.and_then(|v| v.as_f64()).filter(|n| n.is_finite())
}

/// `Math.round` для неотрицательных минут — как `padStart(2, "0")`.
fn fmt_deg_min(deg: Option<&Value>, min: Option<&Value>) -> String {
    let Some(deg) = as_number(deg) else {
        return String::new();
    };
    let real_min = as_number(min).map(|m| m.round() as i64).unwrap_or(0);
    format!("{}°{:02}'", deg as i64, real_min)
}

/// «31.10.2026 22:17» — детерминированный формат без Intl.
pub fn fmt_date_time(iso: &str, tz_offset_minutes: i64) -> String {
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(iso) else {
        return String::new();
    };
    let shifted = dt.with_timezone(&chrono::Utc) + chrono::Duration::minutes(tz_offset_minutes);
    shifted.format("%d.%m.%Y %H:%M").to_string()
}

/// «31.10.2026» — только дата.
pub fn fmt_date_short(iso: &str, tz_offset_minutes: i64) -> String {
    let full = fmt_date_time(iso, tz_offset_minutes);
    full.chars().take(10).collect()
}

/// Лагна: «Лагна: Стрелец (14°00', накшатра Мула).»
fn lagna_line(lagna: Option<&Value>) -> String {
    let Some(lagna) = lagna.filter(|v| v.is_object()) else {
        return "Лагна: данные не переданы.".to_string();
    };
    let sign = as_string(lagna.get("sign"));
    if sign.is_empty() {
        return "Лагна: данные не переданы.".to_string();
    }
    let degree = fmt_deg_min(lagna.get("deg"), lagna.get("min"));
    let nakshatra = as_string(lagna.get("nakshatra"));
    let degree_part = if !degree.is_empty() {
        if nakshatra.is_empty() {
            format!(" ({degree})")
        } else {
            format!(" ({degree}, накшатра {nakshatra})")
        }
    } else if !nakshatra.is_empty() {
        format!(" (накшатра {nakshatra})")
    } else {
        String::new()
    };
    format!("Лагна: {sign}{degree_part}.")
}

/// Строка одной грахи рождения.
pub fn planet_line(p: &Value) -> String {
    let name = {
        let n = as_string(p.get("name"));
        if n.is_empty() {
            "неизвестная граха".to_string()
        } else {
            n
        }
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(house) = as_number(p.get("house_d1")) {
        parts.push(format!("дом {}", house as i64));
    }
    let degree = fmt_deg_min(p.get("deg"), p.get("min"));
    let sign = as_string(p.get("sign"));
    let place = [sign, degree]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if !place.is_empty() {
        parts.push(place);
    }
    let nakshatra = as_string(p.get("nakshatra"));
    if !nakshatra.is_empty() {
        parts.push(format!("накшатра {nakshatra}"));
    }
    if p.get("retro").and_then(|v| v.as_bool()) == Some(true) {
        parts.push("ретро".to_string());
    }
    if p.get("combust").and_then(|v| v.as_bool()) == Some(true) {
        parts.push("сожжён Солнцем".to_string());
    }
    if p.get("is_vargottama").and_then(|v| v.as_bool()) == Some(true) {
        parts.push("варготтама".to_string());
    }
    let ruled: Vec<i64> = p
        .get("ruled_houses_d1")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|h| h.as_i64()).collect())
        .unwrap_or_default();
    if ruled.len() == 1 {
        parts.push(format!("управитель дома {}", ruled[0]));
    } else if ruled.len() > 1 {
        parts.push(format!(
            "управитель домов {}",
            ruled
                .iter()
                .map(|h| h.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let dignity = as_string(p.get("dignity"));
    if let Some(ru) = dignity_ru(&dignity) {
        parts.push(ru.to_string());
    }
    format!("- {name}: {}.", parts.join(", "))
}

/// Строка одного транзитного положения (дом — от лагны).
pub fn transit_line(t: &Value) -> String {
    let name = {
        let n = as_string(t.get("name"));
        if n.is_empty() {
            "неизвестная граха".to_string()
        } else {
            n
        }
    };
    let mut parts: Vec<String> = Vec::new();
    let sign = as_string(t.get("sign"));
    let degree = fmt_deg_min(t.get("deg"), t.get("min"));
    if !sign.is_empty() {
        parts.push(if degree.is_empty() {
            sign
        } else {
            format!("{sign} ({degree})")
        });
    }
    if let Some(house) = as_number(t.get("house_transited")) {
        parts.push(format!("проходит дом {} от лагны", house as i64));
    }
    if t.get("retro").and_then(|v| v.as_bool()) == Some(true) {
        parts.push("ретро".to_string());
    }
    format!("- {name}: {}.", parts.join(", "))
}

fn dasha_period_text(entry: &Value, tz_offset_minutes: i64) -> String {
    let level = as_number(entry.get("level")).unwrap_or(0.0);
    let lord = {
        let l = as_string(entry.get("lord"));
        if l.is_empty() {
            "?".to_string()
        } else {
            l
        }
    };
    let start_iso = as_string(entry.get("startIso"));
    let end_iso = as_string(entry.get("endIso"));
    let start = if start_iso.is_empty() {
        "?".to_string()
    } else {
        fmt_date_time(&start_iso, tz_offset_minutes)
    };
    let end = if end_iso.is_empty() {
        "?".to_string()
    } else {
        fmt_date_time(&end_iso, tz_offset_minutes)
    };
    format!("{} {} ({start} — {end})", level_ru(level), lord)
}

fn dasha_upcoming_text(entry: &Value, tz_offset_minutes: i64) -> String {
    let level = as_number(entry.get("level")).unwrap_or(0.0);
    let lord = {
        let l = as_string(entry.get("lord"));
        if l.is_empty() {
            "?".to_string()
        } else {
            l
        }
    };
    let start_iso = as_string(entry.get("startIso"));
    let end_iso = as_string(entry.get("endIso"));
    let start = if start_iso.is_empty() {
        "?".to_string()
    } else {
        fmt_date_time(&start_iso, tz_offset_minutes)
    };
    let end = if end_iso.is_empty() {
        "?".to_string()
    } else {
        fmt_date_time(&end_iso, tz_offset_minutes)
    };
    format!("{} {} (с {start} до {end})", level_ru(level), lord)
}

/// Читаемая сводка-истина. Никогда не падает: отсутствие данных — честная строка.
pub fn build_chart_summary(input: &Value) -> String {
    let tz = as_number(input.get("tzOffsetMinutes")).unwrap_or(0.0) as i64;
    let mut lines: Vec<String> = Vec::new();
    lines.push(
        "=== СВОДКА ИСТИННОЙ КАРТЫ НА СЕЙЧАС (рассчитано кодом; это истина, не менять и не \
         додумывать) ==="
            .to_string(),
    );

    lines.push(lagna_line(input.get("lagna")));

    let planets = input.get("planets").and_then(|v| v.as_array());
    match planets {
        Some(arr) if !arr.is_empty() => {
            lines.push("Грахи рождения (дом D1 от лагны):".to_string());
            for p in arr {
                lines.push(planet_line(p));
            }
        }
        _ => lines.push("Грахи: данные не переданы.".to_string()),
    }

    let dasha = input.get("dasha").filter(|v| v.is_object());
    let now_iso_raw = input
        .get("nowIso")
        .or_else(|| dasha.and_then(|d| d.get("now_iso")));
    let now_iso = as_string(now_iso_raw);
    let chain = dasha
        .and_then(|d| d.get("active_chain"))
        .and_then(|v| v.as_array());
    match chain {
        Some(arr) if !arr.is_empty() => {
            let now_prefix = if now_iso.is_empty() {
                String::new()
            } else {
                format!(" на {}", fmt_date_short(&now_iso, tz))
            };
            let chain_text = arr
                .iter()
                .map(|e| dasha_period_text(e, tz))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("Текущий период (Даши){now_prefix}: {chain_text}."));
        }
        _ => lines.push("Текущий период: данные не переданы.".to_string()),
    }

    let upcoming = dasha
        .and_then(|d| d.get("upcoming"))
        .and_then(|v| v.as_array());
    if let Some(arr) = upcoming.filter(|a| !a.is_empty()) {
        let text = arr
            .iter()
            .map(|e| dasha_upcoming_text(e, tz))
            .collect::<Vec<_>>()
            .join("; ");
        lines.push(format!("Следующие периоды после текущих: {text}."));
    }

    let grahas = input
        .get("transits")
        .and_then(|t| t.get("grahas"))
        .and_then(|v| v.as_array());
    match grahas {
        Some(arr) if !arr.is_empty() => {
            lines.push("Транзиты сейчас (дома от лагны):".to_string());
            for t in arr {
                lines.push(transit_line(t));
            }
        }
        _ => lines.push("Транзиты: данные не переданы.".to_string()),
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chart() -> Value {
        json!({
            "lagna": { "sign": "Стрелец", "deg": 14, "min": 5.4, "nakshatra": "Мула" },
            "planets": [
                {
                    "name": "Солнце", "house_d1": 5, "sign": "Овен", "deg": 12, "min": 30,
                    "retro": false, "combust": false, "is_vargottama": false,
                    "nakshatra": "Ашвини", "ruled_houses_d1": [9], "dignity": "exalted"
                },
                {
                    "name": "Сатурн", "house_d1": 3, "sign": "Водолей", "deg": 2, "min": 7.9,
                    "retro": true, "combust": false, "is_vargottama": true,
                    "nakshatra": "Дхаништха", "ruled_houses_d1": [2, 3], "dignity": "own_sign"
                }
            ],
            "dasha": {
                "now_iso": "2026-01-01T00:00:00.000Z",
                "active_chain": [
                    { "level": 1, "lord": "Сатурн", "startIso": "2015-03-01T00:00:00.000Z",
                      "endIso": "2034-03-01T00:00:00.000Z" }
                ],
                "upcoming": [
                    { "level": 1, "lord": "Меркурий", "startIso": "2034-03-01T00:00:00.000Z",
                      "endIso": "2051-03-01T00:00:00.000Z" }
                ]
            },
            "transits": { "grahas": [
                { "name": "Юпитер", "sign": "Близнецы", "deg": 8, "min": 12,
                  "house_transited": 7, "retro": false }
            ] },
            "tzOffsetMinutes": 0
        })
    }

    #[test]
    fn summary_contains_all_blocks() {
        let text = build_chart_summary(&chart());
        assert!(text.contains("СВОДКА ИСТИННОЙ КАРТЫ"), "{text}");
        assert!(
            text.contains("Лагна: Стрелец (14°05', накшатра Мула)."),
            "{text}"
        );
        assert!(text.contains("Грахи рождения (дом D1 от лагны):"), "{text}");
        assert!(text.contains("управитель дома 9"), "{text}");
        assert!(text.contains("управитель домов 2, 3"), "{text}");
        assert!(text.contains("экзальтация"), "{text}");
        assert!(text.contains("варготтама"), "{text}");
        assert!(
            text.contains("Текущий период (Даши) на 01.01.2026:"),
            "{text}"
        );
        assert!(text.contains("Махадаша Сатурн"), "{text}");
        assert!(text.contains("Следующие периоды после текущих:"), "{text}");
        assert!(text.contains("проходит дом 7 от лагны"), "{text}");
    }

    #[test]
    fn missing_data_is_honest_not_invented() {
        let text = build_chart_summary(&json!({}));
        assert!(text.contains("Лагна: данные не переданы."), "{text}");
        assert!(text.contains("Грахи: данные не переданы."), "{text}");
        assert!(
            text.contains("Текущий период: данные не переданы."),
            "{text}"
        );
        assert!(text.contains("Транзиты: данные не переданы."), "{text}");
        assert!(
            !text.contains("Следующие периоды"),
            "нет данных — нет строки: {text}"
        );
    }

    #[test]
    fn fmt_date_time_shifts_zone() {
        // UTC+2 → +120 минут.
        assert_eq!(
            fmt_date_time("2026-10-31T20:17:00.000Z", 120),
            "31.10.2026 22:17"
        );
        assert_eq!(
            fmt_date_time("2026-10-31T20:17:00.000Z", 0),
            "31.10.2026 20:17"
        );
        assert_eq!(
            fmt_date_short("2026-10-31T20:17:00.000Z", 120),
            "31.10.2026"
        );
        assert_eq!(fmt_date_time("не дата", 0), "");
    }

    #[test]
    fn degrees_pad_minutes_to_two_digits() {
        let p = json!({ "name": "Луна", "deg": 3, "min": 4.6 });
        assert!(planet_line(&p).contains("3°05'"), "{}", planet_line(&p));
    }

    #[test]
    fn retro_and_combust_flags_appear_only_when_true() {
        let yes = json!({ "name": "Марс", "retro": true, "combust": true });
        let line = planet_line(&yes);
        assert!(line.contains("ретро"));
        assert!(line.contains("сожжён Солнцем"));
        let no = json!({ "name": "Марс", "retro": false, "combust": false });
        let line = planet_line(&no);
        assert!(!line.contains("ретро"), "{line}");
        assert!(!line.contains("сожжён"), "{line}");
    }

    #[test]
    fn unknown_dasha_level_falls_back_to_number() {
        let entry = json!({ "level": 6, "lord": "Венера",
            "startIso": "2026-01-01T00:00:00.000Z", "endIso": "2026-02-01T00:00:00.000Z" });
        assert!(dasha_period_text(&entry, 0).starts_with("уровень 6"));
    }
}
