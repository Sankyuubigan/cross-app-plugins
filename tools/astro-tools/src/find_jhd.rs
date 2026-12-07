//! Поиск файла натальных данных `.jhd` среди вложений пользователя — порт
//! `agents/astrologist/tools/find_jhd_attachment.ts` 1-в-1.
//!
//! Контракт: аргумент — плоский JSON вида
//! `{"attachments": "[{\"file_name\":..., \"file_path\":..., \"origin\":...}]"}`.
//! Движок резолвит `{{ nodes.X.output.attachments }}` в строку, поэтому поле
//! принимается и строкой-JSON, и реальным массивом.
//!
//! Выход: `{"found": true|false, "path": "...", "file_name": "..."}`.
//! **`found: false` — НЕ ошибка**: маршрутизацию делает `condition_check` графа.
//! Ошибкой считается только битый вход (нет поля, не JSON, не массив).
//!
//! Приоритет: вложение текущего запроса (`current`) перед историей (`history`);
//! среди равных — самое свежее (история идёт от старых к новым, поэтому берётся
//! последний подходящий элемент).

use serde_json::{json, Value};

/// Не найдено — это успешный ответ, а не ошибка.
fn not_found() -> Value {
    json!({ "found": false, "path": "", "file_name": "" })
}

fn attachment_field<'a>(r: &'a Value, name: &str) -> Option<&'a str> {
    r.get(name).and_then(|v| v.as_str())
}

/// Точка входа тула. `args` — то, что пришло из графа.
pub fn find_jhd_attachment(args: &Value) -> Result<Value, String> {
    // В эталоне `JSON.parse(rawArgs)` уже даёт значение; у нас args приходит
    // разобранным, но строку тоже принимаем (ручной вызов, тесты).
    let parsed: Value = match args {
        Value::String(s) => serde_json::from_str(s).map_err(|_| {
            format!(
                "аргументы не JSON: {}",
                s.chars().take(120).collect::<String>()
            )
        })?,
        other => other.clone(),
    };

    // Поле attachments может прийти строкой (шаблонная подстановка) или массивом.
    let mut list: Value = if parsed.is_object() {
        match parsed.get("attachments") {
            Some(v) => v.clone(),
            None => return Err("в аргументах нет поля attachments".to_string()),
        }
    } else {
        parsed
    };

    if let Some(s) = list.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() || trimmed == "[]" || trimmed == "null" {
            return Ok(not_found());
        }
        list = serde_json::from_str(trimmed).map_err(|_| {
            format!(
                "поле attachments — не JSON-массив: {}",
                trimmed.chars().take(120).collect::<String>()
            )
        })?;
    }

    let Some(refs) = list.as_array() else {
        return Err("attachments обязан быть массивом".to_string());
    };

    // Кандидаты: имя оканчивается на .jhd (без учёта регистра) и путь непустой.
    let candidates: Vec<&Value> = refs
        .iter()
        .filter(|r| {
            attachment_field(r, "file_name")
                .map(|n| n.to_lowercase().ends_with(".jhd"))
                .unwrap_or(false)
                && attachment_field(r, "file_path")
                    .map(|p| !p.is_empty())
                    .unwrap_or(false)
        })
        .collect();

    // Приоритет текущего запроса; при равенстве — последний в списке (свежее).
    let by_origin = |origin: &str| {
        candidates
            .iter()
            .rev()
            .find(|r| attachment_field(r, "origin") == Some(origin))
            .copied()
    };
    let chosen = by_origin("current")
        .or_else(|| by_origin("history"))
        .or_else(|| candidates.last().copied());

    let Some(chosen) = chosen else {
        return Ok(not_found());
    };
    Ok(json!({
        "found": true,
        "path": attachment_field(chosen, "file_path").unwrap_or(""),
        "file_name": attachment_field(chosen, "file_name").unwrap_or(""),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refs_json(items: &str) -> Value {
        json!({ "attachments": items })
    }

    #[test]
    fn missing_attachments_field_is_an_error() {
        let err = find_jhd_attachment(&json!({"other": 1})).unwrap_err();
        assert!(err.contains("нет поля attachments"), "{err}");
    }

    #[test]
    fn empty_list_is_not_found_not_an_error() {
        for empty in ["[]", "", "   ", "null"] {
            let out = find_jhd_attachment(&refs_json(empty)).unwrap();
            assert_eq!(out["found"], false, "{empty:?}");
            assert_eq!(out["path"], "");
        }
        let out = find_jhd_attachment(&json!({"attachments": []})).unwrap();
        assert_eq!(out["found"], false);
    }

    #[test]
    fn non_json_string_is_refused() {
        let err = find_jhd_attachment(&refs_json("не json")).unwrap_err();
        assert!(err.contains("не JSON-массив"), "{err}");
    }

    #[test]
    fn non_array_value_is_refused() {
        let err = find_jhd_attachment(&json!({"attachments": 42})).unwrap_err();
        assert!(err.contains("обязан быть массивом"), "{err}");
    }

    #[test]
    fn picks_jhd_attachment_from_string_json() {
        let items = r#"[{"file_name":"card.png","file_path":"C:/a/card.png","origin":"current"},
                        {"file_name":"natal.JHD","file_path":"C:/a/natal.jhd","origin":"current"}]"#;
        let out = find_jhd_attachment(&refs_json(items)).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["path"], "C:/a/natal.jhd");
        assert_eq!(out["file_name"], "natal.JHD");
    }

    #[test]
    fn current_wins_over_history_even_if_history_is_later() {
        let items = r#"[{"file_name":"new.jhd","file_path":"C:/h/new.jhd","origin":"history"},
                        {"file_name":"old.jhd","file_path":"C:/c/old.jhd","origin":"current"}]"#;
        let out = find_jhd_attachment(&refs_json(items)).unwrap();
        assert_eq!(out["path"], "C:/c/old.jhd");
    }

    #[test]
    fn among_equal_origins_the_last_wins() {
        let items = r#"[{"file_name":"a.jhd","file_path":"C:/a.jhd","origin":"history"},
                        {"file_name":"b.jhd","file_path":"C:/b.jhd","origin":"history"}]"#;
        let out = find_jhd_attachment(&refs_json(items)).unwrap();
        assert_eq!(out["path"], "C:/b.jhd");
    }

    #[test]
    fn unknown_origin_is_a_last_resort() {
        let items = r#"[{"file_name":"a.jhd","file_path":"C:/a.jhd","origin":"other"}]"#;
        let out = find_jhd_attachment(&refs_json(items)).unwrap();
        assert_eq!(out["found"], true);
        assert_eq!(out["path"], "C:/a.jhd");
    }

    #[test]
    fn entries_without_path_or_extension_are_skipped() {
        let items = r#"[{"file_name":"a.jhd","file_path":null},
                        {"file_name":"a.jhd","file_path":""},
                        {"file_name":"a.txt","file_path":"C:/a.txt"},
                        {"file_name":"a.jhd"}]"#;
        let out = find_jhd_attachment(&refs_json(items)).unwrap();
        assert_eq!(out["found"], false);
    }

    #[test]
    fn real_array_and_plain_array_args_are_accepted() {
        let arr = json!([{"file_name":"a.jhd","file_path":"C:/a.jhd","origin":"current"}]);
        let out = find_jhd_attachment(&arr).unwrap();
        assert_eq!(out["path"], "C:/a.jhd");
        let out = find_jhd_attachment(&json!({"attachments": arr})).unwrap();
        assert_eq!(out["path"], "C:/a.jhd");
    }
}
