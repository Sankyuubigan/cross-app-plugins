//! `build_knowledge` — сборка «досье» из базы знаний под конкретную карту и
//! вопрос. Порт `agents/astrologist/tools/build_knowledge.ts` 1-в-1.
//!
//! Вход — плоский JSON вида `{"lagna": "...", "planets": "...", "topic": "...",
//! "transits": "...", "dasha": "..."}`. Движок графа сериализует **каждое**
//! не-строковое значение в JSON-строку (`custom_tool.rs::build_args_json`),
//! поэтому все поля принимаются и строкой-JSON, и готовым объектом/массивом
//! (`normalize_field`).
//!
//! Состав досье:
//!   - файл лагны;
//!   - все 12 связок «управитель дома в доме» этой карты (7 грах-управителей,
//!     Раху/Кету владений не имеют);
//!   - йоги, детектированные в карте (`detect.rs`) — только они, секции из
//!     `yogas.md`; недетектированные в досье не попадают (§00.2: нельзя
//!     инжектить правило, которое модель применит вслепую);
//!   - гочара: ровно по одной транзитной секции на граху (дома от Луны);
//!   - правила периодов даш: универсальные + солнечные по состоянию Солнца;
//!   - файл темы вопроса (неизвестная/пустая тема → `general`).
//!
//! Любая недостающая часть БЗ, битый вход или детектированный id без секции в
//! базе — `Err`: честный отказ, workflow останавливается, тихой деградации нет.
//!
//! **Осознанное расхождение с эталоном (одно).** В TS-версии сводка получала
//! `args.transits` **до** нормализации, а движок всегда шлёт строку-JSON — и
//! `"…".grahas` в JS даёт `undefined`, поэтому сводка ВСЕГДА писала «Транзиты:
//! данные не переданы», даже когда транзиты были. Порт передаёт в сводку
//! нормализованное значение: ложное утверждение об отсутствии данных недопустимо
//! (§00.3). Состав и порядок блоков досье не изменены.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};

use crate::analysis::Dignity;
use crate::detect::{self, DetectPlanet, DetectTransit};
use crate::summary::build_chart_summary;
use crate::vedic::SIGNS;

/// Русское имя знака → файл лагны в `database/lagnas/`.
pub fn lagna_file_for(sign_ru: &str) -> Result<&'static str, String> {
    Ok(match sign_ru {
        "Овен" => "aries.md",
        "Телец" => "taurus.md",
        "Близнецы" => "gemini.md",
        "Рак" => "cancer.md",
        "Лев" => "leo.md",
        "Дева" => "virgo.md",
        "Весы" => "libra.md",
        "Скорпион" => "scorpio.md",
        "Стрелец" => "sagittarius.md",
        "Козерог" => "capricorn.md",
        "Водолей" => "aquarius.md",
        "Рыбы" => "pisces.md",
        _ => {
            return Err(format!(
                "неизвестный знак лагны \"{sign_ru}\" — файла в database/lagnas/ нет"
            ))
        }
    })
}

/// Русское имя знака → индекс 0..11 (источник — `SIGNS` из `vedic.rs`).
pub fn sign_index_for(sign_ru: &str) -> Result<usize, String> {
    SIGNS
        .iter()
        .position(|s| *s == sign_ru)
        .ok_or_else(|| format!("неизвестный знак \"{sign_ru}\" — нет в SIGNS (vedic_math.ts)"))
}

/// Тема → имя файла; пустая/неизвестная/не-строка → `general`
/// (тема — совет, а не контракт).
pub fn topic_file_for(topic: Option<&Value>) -> &'static str {
    match topic.and_then(|t| t.as_str()) {
        Some("career_finance") => "career_finance.md",
        Some("relationships") => "relationships.md",
        Some("health") => "health.md",
        Some("spirituality") => "spirituality.md",
        _ => "general.md",
    }
}

/// Целое из JSON-значения с семантикой `Number.isInteger`: `4` и `4.0` — целые,
/// `4.5` — нет. `Value::as_i64` сам по себе отвергает `4.0`, поэтому не годится.
fn as_integer(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    let f = v.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
        Some(f as i64)
    } else {
        None
    }
}

/// Имя «типа» значения для текста ошибки (в эталоне — `typeof`).
fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) | Value::Object(_) => "object",
    }
}

/// Принимает и JSON-строку (как сериализует движок), и готовое значение.
pub fn normalize_field(value: &Value, field_name: &str) -> Result<Value, String> {
    let candidate = if let Some(s) = value.as_str() {
        serde_json::from_str::<Value>(s).map_err(|_| {
            format!(
                "поле {field_name}: строка не является JSON: {}",
                s.chars().take(100).collect::<String>()
            )
        })?
    } else {
        value.clone()
    };
    if !candidate.is_object() && !candidate.is_array() {
        return Err(format!(
            "поле {field_name} обязано быть объектом/массивом, получено: {}",
            type_name(&candidate)
        ));
    }
    Ok(candidate)
}

/// Валидированная связка «управляемый дом → дом, где стоит управитель».
#[derive(Debug, Clone, PartialEq)]
pub struct LordPlacement {
    pub lord: String,
    pub ruled: usize,
    pub placed: usize,
}

/// Выбранная секция базы знаний.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectedSection {
    pub heading: String,
    pub text: String,
}

fn planet_name(p: &Value) -> &str {
    p.get("name").and_then(|v| v.as_str()).unwrap_or("")
}

/// Валидация грах и пары «управляемый дом → дом, где стоит управитель».
/// Контракт карты: у 7 грах есть `ruled_houses_d1` (массив 1..12), у Раху/Кету —
/// `null`; суммарно покрыты ровно 12 домов без дублей.
pub fn lord_placements(planets: &[Value]) -> Result<Vec<LordPlacement>, String> {
    let mut seen: Vec<usize> = Vec::with_capacity(12);
    let mut placements: Vec<LordPlacement> = Vec::new();
    let mut lords_count = 0usize;
    for p in planets {
        let name = planet_name(p).to_string();
        let house = as_integer(p.get("house_d1"));
        let ruled = p.get("ruled_houses_d1");
        if ruled.is_none() || ruled == Some(&Value::Null) {
            continue; // Раху/Кету
        }
        let Some(ruled) = ruled.and_then(|v| v.as_array()) else {
            return Err(format!(
                "планета \"{name}\": ruled_houses_d1 не массив — данные calc_chart повреждены"
            ));
        };
        let house = match house {
            Some(h) if (1..=12).contains(&h) => h,
            _ => {
                return Err(format!(
                    "планета \"{name}\": дом house_d1 вне 1..12 ({})",
                    p.get("house_d1")
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "undefined".into())
                ))
            }
        };
        lords_count += 1;
        for h in ruled {
            let Some(h) = as_integer(Some(h)) else {
                return Err(format!("планета \"{name}\": дом владения вне 1..12 ({h})"));
            };
            if !(1..=12).contains(&h) {
                return Err(format!("планета \"{name}\": дом владения вне 1..12 ({h})"));
            }
            let h = h as usize;
            if seen.contains(&h) {
                return Err(format!(
                    "дом {h} заявлен как владение повторно (планета \"{name}\") — карта повреждена"
                ));
            }
            seen.push(h);
            placements.push(LordPlacement {
                lord: name.clone(),
                ruled: h,
                placed: house as usize,
            });
        }
    }
    if lords_count != 7 {
        return Err(format!(
            "ожидалось 7 грах-управителей (без Раху/Кету), получено {lords_count}"
        ));
    }
    if seen.len() != 12 {
        return Err(format!(
            "покрыто {} домов из 12 — владения грах в карте неполны",
            seen.len()
        ));
    }
    Ok(placements)
}

fn parse_dignity(name: &str, raw: Option<&Value>) -> Result<Option<Dignity>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let d = match s.as_str() {
                "exalted" => Dignity::Exalted,
                "moolatrikona" => Dignity::Moolatrikona,
                "own_sign" => Dignity::OwnSign,
                "debilitated" => Dignity::Debilitated,
                "neutral" => Dignity::Neutral,
                _ => return Err(format!("планета \"{name}\": некорректное dignity ({s})")),
            };
            Ok(Some(d))
        }
        Some(other) => Err(format!(
            "планета \"{name}\": некорректное dignity ({other})"
        )),
    }
}

/// JSON-грахи `calc_chart` → срез детекции. Русское имя должно быть известно
/// (`RU_NAME_TO_KEY`), достоинство — из словаря или `null` (узлы).
pub fn to_detect_planets(planets: &[Value]) -> Result<Vec<DetectPlanet>, String> {
    let mut mapped = Vec::with_capacity(planets.len());
    for p in planets {
        let name = planet_name(p);
        let Some(key) = detect::ru_name_to_key(name) else {
            return Err(format!(
                "планета с именем \"{name}\" не известна детекции (RU_NAME_TO_KEY)"
            ));
        };
        let Some(house) = as_integer(p.get("house_d1")) else {
            return Err(format!(
                "планета \"{name}\": дом house_d1 вне 1..12 ({})",
                p.get("house_d1")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "undefined".into())
            ));
        };
        if !(1..=12).contains(&house) {
            return Err(format!(
                "планета \"{name}\": дом house_d1 вне 1..12 ({house})"
            ));
        }
        let dignity = parse_dignity(name, p.get("dignity"))?;
        let ruled = match p.get("ruled_houses_d1") {
            None | Some(Value::Null) => None,
            Some(Value::Array(arr)) => {
                let mut hs = Vec::with_capacity(arr.len());
                for h in arr {
                    let Some(h) = as_integer(Some(h)) else {
                        return Err(format!("планета \"{name}\": дом владения вне 1..12 ({h})"));
                    };
                    hs.push(h as usize);
                }
                Some(hs)
            }
            Some(_) => {
                return Err(format!(
                    "планета \"{name}\": ruled_houses_d1 не массив — данные calc_chart повреждены"
                ))
            }
        };
        mapped.push(DetectPlanet {
            key: key.to_string(),
            house_d1: house as usize,
            dignity,
            ruled_houses_d1: ruled,
        });
    }
    if mapped.len() != 9 {
        return Err(format!("ожидалось 9 грах, получено {}", mapped.len()));
    }
    Ok(mapped)
}

/// Транзиты `calc_chart` → срез детекции (имя + проходимый дом натальной карты).
pub fn to_detect_transits(raw: &Value) -> Result<Vec<DetectTransit>, String> {
    let transits = normalize_field(raw, "transits")?;
    let Some(grahas) = transits.get("grahas") else {
        return Err("transits.grahas не массив — данные calc_chart повреждены".to_string());
    };
    let Some(grahas) = grahas.as_array() else {
        return Err("transits.grahas не массив — данные calc_chart повреждены".to_string());
    };
    let mut out = Vec::with_capacity(grahas.len());
    for g in grahas {
        let name = planet_name(g);
        if detect::ru_name_to_key(name).is_none() {
            return Err(format!("транзитная граха \"{name}\" не известна детекции"));
        }
        let Some(house) = as_integer(g.get("house_transited")) else {
            return Err(format!(
                "транзит \"{name}\": house_transited не число ({})",
                g.get("house_transited")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "undefined".into())
            ));
        };
        out.push(DetectTransit {
            name: name.to_string(),
            house_transited: house as usize,
        });
    }
    Ok(out)
}

/// Разбор заголовка «## Управитель N-го дома в M-м доме» (дословный эквивалент
/// `^## Управитель (\d+)-го дома в (\d+)-м доме\s*$`; `\d` — только ASCII).
fn bhava_heading_key(line: &str) -> Option<String> {
    let rest = line.strip_prefix("## Управитель ")?;
    let (ruled, rest) = split_ascii_digits(rest)?;
    let rest = rest.strip_prefix("-го дома в ")?;
    let (placed, rest) = split_ascii_digits(rest)?;
    let rest = rest.strip_prefix("-м доме")?;
    if !rest.chars().all(char::is_whitespace) {
        return None;
    }
    Some(format!("{ruled}-{placed}"))
}

/// Разбор заголовка «## <LatinId>» (`^## ([A-Za-z][A-Za-z0-9]*)\s*$`).
fn id_heading_key(line: &str) -> Option<String> {
    let rest = line.strip_prefix("## ")?;
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let mut end = first.len_utf8();
    for (i, c) in chars {
        if c.is_ascii_alphanumeric() {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    let (id, tail) = rest.split_at(end);
    if !tail.chars().all(char::is_whitespace) {
        return None;
    }
    Some(id.to_string())
}

/// Отрезать ведущие ASCII-цифры, вернуть (число, остаток).
fn split_ascii_digits(s: &str) -> Option<(u32, &str)> {
    let end = s
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    let (digits, rest) = s.split_at(end);
    Some((digits.parse::<u32>().ok()?, rest))
}

/// Секции «управитель N-го дома в M-м доме» файла bhava_lords.
fn parse_sections(
    md: &str,
    source_name: &str,
) -> Result<BTreeMap<String, SelectedSection>, String> {
    let mut map: BTreeMap<String, SelectedSection> = BTreeMap::new();
    let mut current: Option<(String, String, Vec<&str>)> = None;
    let mut flush = |current: &mut Option<(String, String, Vec<&str>)>,
                     map: &mut BTreeMap<String, SelectedSection>|
     -> Result<(), String> {
        if let Some((key, heading, body)) = current.take() {
            if map.contains_key(&key) {
                return Err(format!("{source_name}: дублирующаяся секция «{heading}»"));
            }
            map.insert(
                key,
                SelectedSection {
                    heading,
                    text: body.join("\n").trim().to_string(),
                },
            );
        }
        Ok(())
    };
    for line in md.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(key) = bhava_heading_key(line) {
            flush(&mut current, &mut map)?;
            current = Some((key, line.trim().to_string(), Vec::new()));
        } else if let Some((_, _, body)) = current.as_mut() {
            body.push(line);
        }
    }
    flush(&mut current, &mut map)?;
    Ok(map)
}

/// Секции-идентификаторы файлов yogas.md / gochara.md / dasha_rules.md.
fn parse_id_sections(
    md: &str,
    source_name: &str,
) -> Result<BTreeMap<String, SelectedSection>, String> {
    let mut map: BTreeMap<String, SelectedSection> = BTreeMap::new();
    let mut current: Option<(String, Vec<&str>)> = None;
    let mut flush = |current: &mut Option<(String, Vec<&str>)>,
                     map: &mut BTreeMap<String, SelectedSection>|
     -> Result<(), String> {
        if let Some((key, body)) = current.take() {
            if map.contains_key(&key) {
                return Err(format!("{source_name}: дублирующаяся секция «{key}»"));
            }
            map.insert(
                key.clone(),
                SelectedSection {
                    heading: format!("## {key}"),
                    text: body.join("\n").trim().to_string(),
                },
            );
        }
        Ok(())
    };
    for line in md.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(key) = id_heading_key(line) {
            flush(&mut current, &mut map)?;
            current = Some((key, Vec::new()));
        } else if let Some((_, body)) = current.as_mut() {
            body.push(line);
        }
    }
    flush(&mut current, &mut map)?;
    Ok(map)
}

/// Первое число в заголовке — номер управляемого дома (порядок чтения).
fn first_number(heading: &str) -> u64 {
    let mut digits = String::new();
    for c in heading.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else if !digits.is_empty() {
            break;
        }
    }
    digits.parse().unwrap_or(0)
}

/// Выборка связок этой карты из содержимого обоих файлов bhava_lords.
/// Отсутствующая секция — ошибка с полным списком недостающего (fail-fast).
pub fn select_bhava_sections(
    md_low: &str,
    md_high: &str,
    placements: &[LordPlacement],
) -> Result<Vec<SelectedSection>, String> {
    let low = parse_sections(md_low, "bhava_lords_1_6.md")?;
    let high = parse_sections(md_high, "bhava_lords_7_12.md")?;
    let mut missing: Vec<String> = Vec::new();
    let mut selected: Vec<SelectedSection> = Vec::new();
    for p in placements {
        let key = format!("{}-{}", p.ruled, p.placed);
        let section = if p.ruled <= 6 {
            low.get(&key)
        } else {
            high.get(&key)
        };
        match section {
            Some(s) => selected.push(s.clone()),
            None => missing.push(format!(
                "управитель {}-го дома ({}) в {}-м",
                p.ruled, p.lord, p.placed
            )),
        }
    }
    if !missing.is_empty() {
        return Err(format!("в базе знаний нет секций: {}", missing.join("; ")));
    }
    // Порядок секций — по номеру управляемого дома (1..12), читается логичнее.
    selected.sort_by_key(|s| first_number(&s.heading));
    Ok(selected)
}

/// Секции-идентификаторы по списку id (порядок списка сохраняется).
/// Детектированный id без секции в базе — fail-fast (битая БЗ, а не тихий пропуск).
pub fn select_id_sections(
    md: &str,
    source_name: &str,
    ids: &[String],
) -> Result<Vec<SelectedSection>, String> {
    let map = parse_id_sections(md, source_name)?;
    let missing: Vec<&str> = ids
        .iter()
        .filter(|id| !map.contains_key(id.as_str()))
        .map(|id| id.as_str())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "{source_name}: нет секций для детектированных записей: {}",
            missing.join(", ")
        ));
    }
    Ok(ids.iter().map(|id| map[id.as_str()].clone()).collect())
}

/// Всё, что нужно для сборки текста досье (файлы уже прочитаны).
pub struct KnowledgeInput<'a> {
    pub chart_summary: &'a str,
    pub lagna_sign: &'a str,
    pub placements: &'a [LordPlacement],
    pub topic_file: &'a str,
    pub lagna_content: &'a str,
    pub low_content: &'a str,
    pub high_content: &'a str,
    pub topic_content: &'a str,
    pub yogas_content: &'a str,
    pub gochara_content: &'a str,
    pub dasha_rules_content: &'a str,
    pub detected_yoga_ids: &'a [String],
    pub detected_gochara_ids: &'a [String],
    pub detected_dasha_rule_ids: &'a [String],
}

/// Секции «id-файла» в текст досье; пустой набор — честная строка вместо пустоты.
fn id_sections_block(
    md: &str,
    source_name: &str,
    ids: &[String],
    empty_note: &str,
) -> Result<String, String> {
    if ids.is_empty() {
        return Ok(empty_note.to_string());
    }
    Ok(select_id_sections(md, source_name, ids)?
        .iter()
        .map(|s| format!("{}\n{}", s.heading, s.text))
        .collect::<Vec<_>>()
        .join("\n\n"))
}

/// Сборка итогового текста досье.
pub fn assemble_text(input: &KnowledgeInput) -> Result<String, String> {
    let sections = select_bhava_sections(input.low_content, input.high_content, input.placements)?;
    let yogas_block = id_sections_block(
        input.yogas_content,
        "yogas.md",
        input.detected_yoga_ids,
        "Детектируемых йог этого набора в карте не обнаружено.",
    )?;
    let gochara_block = id_sections_block(
        input.gochara_content,
        "gochara.md",
        input.detected_gochara_ids,
        "Транзитные секции гочары не выбраны (список транзитных грах пуст).",
    )?;
    let dasha_block = id_sections_block(
        input.dasha_rules_content,
        "dasha_rules.md",
        input.detected_dasha_rule_ids,
        "Правил периодов даш не выбрано.",
    )?;
    let bhava_text = sections
        .iter()
        .map(|s| format!("{}\n{}", s.heading, s.text))
        .collect::<Vec<_>>()
        .join("\n\n");
    let topic_stem = input.topic_file.replacen(".md", "", 1);
    let parts: [String; 12] = [
        input.chart_summary.to_string(),
        format!(
            "=== ФУНКЦИОНАЛЬНАЯ ПРИРОДА ГРАХ ДЛЯ ЛАГНЫ {} ===",
            input.lagna_sign.to_uppercase()
        ),
        input.lagna_content.trim().to_string(),
        "=== УПРАВИТЕЛИ ДОМОВ В ДОМАХ (связки этой карты) ===".to_string(),
        bhava_text,
        "=== ЙОГИ ЭТОЙ КАРТЫ (детектированы автоматически; применять только этот список) ==="
            .to_string(),
        yogas_block,
        "=== ТРАНЗИТЫ GOCHARA: ЭФФЕКТ ТЕКУЩЕГО ТРАНЗИТА КАЖДОЙ ГРАХИ (номер дома — от Луны) ==="
            .to_string(),
        gochara_block,
        "=== ПРАВИЛА ПЕРИОДОВ ДАШ (универсальные и по состоянию Солнца) ===".to_string(),
        dasha_block,
        format!("=== ПРАВИЛА ТЕМЫ ВОПРОСА: {topic_stem} ==="),
    ];
    let mut all: Vec<String> = parts.to_vec();
    all.push(input.topic_content.trim().to_string());
    Ok(all.join("\n\n"))
}

fn read_db(database_dir: &Path, rel: &str) -> Result<String, String> {
    std::fs::read_to_string(database_dir.join(rel))
        .map_err(|e| format!("файл базы знаний database/{rel} не прочитан: {e}"))
}

/// Точка входа тула: `args` — то, что пришло из графа; `database_dir` —
/// `agents/astrologist/database`; `tz_offset_minutes` — сдвиг зоны отображения
/// дат (UTC+2 → 120), в эталоне `-new Date().getTimezoneOffset()`.
pub fn build_knowledge(
    args: &Value,
    database_dir: &Path,
    tz_offset_minutes: i64,
) -> Result<Value, String> {
    let args = normalize_field(args, "args")?;
    let Some(args_obj) = args.as_object() else {
        return Err("поле args обязано быть объектом/массивом, получено: array".to_string());
    };
    let field = |name: &str| args_obj.get(name).cloned().unwrap_or(Value::Null);

    let lagna = normalize_field(&field("lagna"), "lagna")?;
    let planets = normalize_field(&field("planets"), "planets")?;
    let dasha = normalize_field(&field("dasha"), "dasha")?;
    let transits = normalize_field(&field("transits"), "transits")?;

    let Some(planets_arr) = planets.as_array() else {
        return Err("поле planets обязано быть массивом грах".to_string());
    };
    let sign = lagna
        .get("sign")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if sign.is_empty() {
        return Err("в lagna нет строкового поля sign — данные calc_chart повреждены".to_string());
    }

    // Сводка истины человеческим языком: дериват данных calc_chart, без
    // собственных расчётов.
    let summary_input = json!({
        "lagna": lagna,
        "planets": planets_arr,
        "dasha": dasha,
        "transits": transits,
        "tzOffsetMinutes": tz_offset_minutes,
    });
    let chart_summary = build_chart_summary(&summary_input);

    let placements = lord_placements(planets_arr)?;
    let detect_planets = to_detect_planets(planets_arr)?;
    let detect_transits = to_detect_transits(&transits)?;
    let lagna_idx = sign_index_for(&sign)? as i64;

    let detected_yoga_ids = detect::detect_yogas(&detect_planets, lagna_idx)?;
    let detected_gochara_ids = detect::detect_gochara(&detect_planets, &detect_transits)?;
    let detected_dasha_rule_ids = detect::detect_dasha_rules(&detect_planets, lagna_idx)?;

    let lagna_file = lagna_file_for(&sign)?;
    let topic_file = topic_file_for(args_obj.get("topic"));

    let lagna_rel = format!("lagnas/{lagna_file}");
    let topic_rel = format!("topics/{topic_file}");
    let lagna_content = read_db(database_dir, &lagna_rel)?;
    let low_content = read_db(database_dir, "bhava_lords_1_6.md")?;
    let high_content = read_db(database_dir, "bhava_lords_7_12.md")?;
    let topic_content = read_db(database_dir, &topic_rel)?;
    let yogas_content = read_db(database_dir, "yogas.md")?;
    let gochara_content = read_db(database_dir, "gochara.md")?;
    let dasha_rules_content = read_db(database_dir, "dasha_rules.md")?;

    let text = assemble_text(&KnowledgeInput {
        chart_summary: &chart_summary,
        lagna_sign: &sign,
        placements: &placements,
        topic_file,
        lagna_content: &lagna_content,
        low_content: &low_content,
        high_content: &high_content,
        topic_content: &topic_content,
        yogas_content: &yogas_content,
        gochara_content: &gochara_content,
        dasha_rules_content: &dasha_rules_content,
        detected_yoga_ids: &detected_yoga_ids,
        detected_gochara_ids: &detected_gochara_ids,
        detected_dasha_rule_ids: &detected_dasha_rule_ids,
    })?;

    Ok(json!({
        "text": text,
        "files_used": [
            lagna_rel,
            "bhava_lords_1_6.md",
            "bhava_lords_7_12.md",
            "yogas.md",
            "gochara.md",
            "dasha_rules.md",
            topic_rel,
        ],
        "sections": placements.len()
            + detected_yoga_ids.len()
            + detected_gochara_ids.len()
            + detected_dasha_rule_ids.len(),
        "detected": {
            "yogas": detected_yoga_ids,
            "gochara": detected_gochara_ids,
            "dasha_rules": detected_dasha_rule_ids,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chart_planets() -> Vec<Value> {
        // Та же карта, что в тестах detect.rs: владения покрывают 12 домов.
        vec![
            json!({"name":"Солнце","house_d1":1,"dignity":"exalted","ruled_houses_d1":[5]}),
            json!({"name":"Луна","house_d1":4,"dignity":"neutral","ruled_houses_d1":[4]}),
            json!({"name":"Марс","house_d1":7,"dignity":"own_sign","ruled_houses_d1":[1,8]}),
            json!({"name":"Меркурий","house_d1":2,"dignity":"neutral","ruled_houses_d1":[3,6]}),
            json!({"name":"Юпитер","house_d1":5,"dignity":"neutral","ruled_houses_d1":[9,12]}),
            json!({"name":"Венера","house_d1":10,"dignity":"exalted","ruled_houses_d1":[2,7]}),
            json!({"name":"Сатурн","house_d1":11,"dignity":"neutral","ruled_houses_d1":[10,11]}),
            json!({"name":"Раху","house_d1":3,"dignity":null,"ruled_houses_d1":null}),
            json!({"name":"Кету","house_d1":9,"dignity":null,"ruled_houses_d1":null}),
        ]
    }

    fn bhava_md(rows: &[(usize, usize)]) -> String {
        rows.iter()
            .map(|(r, p)| format!("## Управитель {r}-го дома в {p}-м доме\n\nтекст {r}-{p}\n"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn lagna_and_topic_files_resolve() {
        assert_eq!(lagna_file_for("Стрелец").unwrap(), "sagittarius.md");
        assert!(lagna_file_for("Змееносец")
            .unwrap_err()
            .contains("неизвестный знак"));
        assert_eq!(topic_file_for(Some(&json!("health"))), "health.md");
        assert_eq!(topic_file_for(Some(&json!("нет такой"))), "general.md");
        assert_eq!(topic_file_for(None), "general.md");
        assert_eq!(topic_file_for(Some(&json!(42))), "general.md");
    }

    #[test]
    fn sign_index_follows_signs_order() {
        assert_eq!(sign_index_for("Овен").unwrap(), 0);
        assert_eq!(sign_index_for("Стрелец").unwrap(), 8);
        assert_eq!(sign_index_for("Рыбы").unwrap(), 11);
        assert!(sign_index_for("Змееносец").is_err());
    }

    #[test]
    fn normalize_field_accepts_string_json_and_objects() {
        let s = normalize_field(&json!("{\"a\":1}"), "args").unwrap();
        assert_eq!(s["a"], 1);
        let o = normalize_field(&json!({"a":1}), "args").unwrap();
        assert_eq!(o["a"], 1);
        let arr = normalize_field(&json!("[1,2]"), "args").unwrap();
        assert_eq!(arr.as_array().unwrap().len(), 2);
        let err = normalize_field(&json!("не json"), "planets").unwrap_err();
        assert!(
            err.contains("поле planets: строка не является JSON"),
            "{err}"
        );
        let err = normalize_field(&json!(5), "lagna").unwrap_err();
        assert!(err.contains("обязано быть объектом/массивом"), "{err}");
    }

    #[test]
    fn lord_placements_cover_all_twelve_houses() {
        let placements = lord_placements(&chart_planets()).unwrap();
        assert_eq!(placements.len(), 12);
        let mut houses: Vec<usize> = placements.iter().map(|p| p.ruled).collect();
        houses.sort_unstable();
        assert_eq!(houses, (1..=12).collect::<Vec<_>>());
        // Порядок — как идут грахи в карте: Солнце (5-й), Луна (4-й), Марс (1,8)…
        assert_eq!(
            placements[0],
            LordPlacement {
                lord: "Солнце".into(),
                ruled: 5,
                placed: 1
            }
        );
        assert_eq!(
            placements[1],
            LordPlacement {
                lord: "Луна".into(),
                ruled: 4,
                placed: 4
            }
        );
    }

    #[test]
    fn lord_placements_rejects_missing_lord() {
        let mut planets = chart_planets();
        planets.retain(|p| p.get("name").and_then(|v| v.as_str()) != Some("Кету"));
        // Кету владений не имеет — набор владений не меняется, но грах теперь 8.
        // Ошибку даёт проверка «7 управителей» только при потере управителя:
        planets.retain(|p| p.get("name").and_then(|v| v.as_str()) != Some("Сатурн"));
        let err = lord_placements(&planets).unwrap_err();
        assert!(err.contains("покрыто") || err.contains("7 грах"), "{err}");
    }

    #[test]
    fn duplicate_ownership_is_refused() {
        let mut planets = chart_planets();
        planets[0]["ruled_houses_d1"] = json!([5, 4]); // 4-й уже у Луны
        let err = lord_placements(&planets).unwrap_err();
        assert!(err.contains("повторно"), "{err}");
    }

    #[test]
    fn detect_planets_requires_nine_and_known_names() {
        assert_eq!(to_detect_planets(&chart_planets()).unwrap().len(), 9);
        let mut planets = chart_planets();
        planets[0]["name"] = json!("Плутон");
        let err = to_detect_planets(&planets).unwrap_err();
        assert!(err.contains("не известна детекции"), "{err}");
        let mut planets = chart_planets();
        planets.pop();
        let err = to_detect_planets(&planets).unwrap_err();
        assert!(err.contains("ожидалось 9 грах"), "{err}");
    }

    #[test]
    fn detect_transits_reads_string_json() {
        let raw = json!("{\"grahas\":[{\"name\":\"Юпитер\",\"house_transited\":4}]}");
        let t = to_detect_transits(&raw).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].name, "Юпитер");
        assert_eq!(t[0].house_transited, 4);
        let err = to_detect_transits(&json!({"grahas": 5})).unwrap_err();
        assert!(err.contains("transits.grahas не массив"), "{err}");
    }

    #[test]
    fn bhava_sections_sort_by_ruled_house() {
        let placements = lord_placements(&chart_planets()).unwrap();
        let low = bhava_md(&[(5, 1), (4, 4), (1, 7), (3, 2), (6, 2), (2, 10)]);
        let high = bhava_md(&[(8, 7), (9, 5), (12, 5), (7, 10), (10, 11), (11, 11)]);
        let sections = select_bhava_sections(&low, &high, &placements).unwrap();
        assert_eq!(sections.len(), 12);
        let numbers: Vec<u64> = sections.iter().map(|s| first_number(&s.heading)).collect();
        let mut sorted = numbers.clone();
        sorted.sort_unstable();
        assert_eq!(
            numbers, sorted,
            "секции обязаны идти по номеру дома: {numbers:?}"
        );
        assert_eq!(numbers[0], 1);
        assert_eq!(numbers[11], 12);
    }

    #[test]
    fn missing_bhava_section_lists_everything_missing() {
        let placements = lord_placements(&chart_planets()).unwrap();
        let low = bhava_md(&[(5, 1)]);
        let high = String::new();
        let err = select_bhava_sections(&low, &high, &placements).unwrap_err();
        assert!(err.contains("в базе знаний нет секций"), "{err}");
        assert!(err.contains("управитель 4-го дома (Луна) в 4-м"), "{err}");
        // Все 11 недостающих перечислены, а не только первый.
        assert_eq!(err.matches("управитель").count(), 11, "{err}");
    }

    #[test]
    fn duplicate_section_heading_is_refused() {
        let md = format!("{}{}", bhava_md(&[(5, 1)]), bhava_md(&[(5, 1)]));
        let err = parse_sections(&md, "bhava_lords_1_6.md").unwrap_err();
        assert!(err.contains("дублирующаяся секция"), "{err}");
    }

    #[test]
    fn id_sections_preserve_request_order() {
        let md = "## GajakesariYoga\n\nтекст гаджа\n\n## HamsaYoga\n\nтекст хамсы\n";
        let ids = vec!["HamsaYoga".to_string(), "GajakesariYoga".to_string()];
        let sections = select_id_sections(md, "yogas.md", &ids).unwrap();
        assert_eq!(sections[0].heading, "## HamsaYoga");
        assert_eq!(sections[1].heading, "## GajakesariYoga");
        assert_eq!(sections[0].text, "текст хамсы");
    }

    #[test]
    fn detected_id_without_section_is_fail_fast() {
        let md = "## GajakesariYoga\n\nтекст\n";
        let ids = vec!["GajakesariYoga".to_string(), "HamsaYoga".to_string()];
        let err = select_id_sections(md, "yogas.md", &ids).unwrap_err();
        assert!(
            err.contains("нет секций для детектированных записей: HamsaYoga"),
            "{err}"
        );
    }

    #[test]
    fn heading_parsers_reject_non_matching_shapes() {
        assert!(bhava_heading_key("## Управитель 3-го дома в 7-м доме").is_some());
        assert!(bhava_heading_key("## Управитель 3-го дома в 7-м доме   ").is_some());
        assert!(bhava_heading_key("### Управитель 3-го дома в 7-м доме").is_none());
        assert!(bhava_heading_key("## Управитель 3-го дома в 7-м доме и ещё").is_none());
        assert!(bhava_heading_key("## Управитель 3-го дома в 7-м доме\t").is_some());
        assert!(id_heading_key("## HamsaYoga").is_some());
        assert!(id_heading_key("## HamsaYoga ").is_some());
        assert!(id_heading_key("## Hamsa Yoga").is_none());
        assert!(id_heading_key("## 9Malika").is_none());
        assert!(id_heading_key("## HamsaYoga лишнее").is_none());
    }

    #[test]
    fn assemble_text_contains_every_block_in_order() {
        let placements = lord_placements(&chart_planets()).unwrap();
        let low = bhava_md(&[(5, 1), (4, 4), (1, 7), (3, 2), (6, 2), (2, 10)]);
        let high = bhava_md(&[(8, 7), (9, 5), (12, 5), (7, 10), (10, 11), (11, 11)]);
        let input = KnowledgeInput {
            chart_summary: "СВОДКА",
            lagna_sign: "Стрелец",
            placements: &placements,
            topic_file: "health.md",
            lagna_content: "  природа знака  ",
            low_content: &low,
            high_content: &high,
            topic_content: "  тема здоровья  ",
            yogas_content: "## HamsaYoga\n\nтекст хамсы\n",
            gochara_content: "## JupiterGocharaInHouse1\n\nтекст гочары\n",
            dasha_rules_content: "## Lord2Dasa\n\nтекст даши\n",
            detected_yoga_ids: &["HamsaYoga".to_string()],
            detected_gochara_ids: &["JupiterGocharaInHouse1".to_string()],
            detected_dasha_rule_ids: &["Lord2Dasa".to_string()],
        };
        let text = assemble_text(&input).unwrap();
        let order = [
            "СВОДКА",
            "=== ФУНКЦИОНАЛЬНАЯ ПРИРОДА ГРАХ ДЛЯ ЛАГНЫ СТРЕЛЕЦ ===",
            "природа знака",
            "=== УПРАВИТЕЛИ ДОМОВ В ДОМАХ (связки этой карты) ===",
            "=== ЙОГИ ЭТОЙ КАРТЫ",
            "## HamsaYoga",
            "=== ТРАНЗИТЫ GOCHARA",
            "## JupiterGocharaInHouse1",
            "=== ПРАВИЛА ПЕРИОДОВ ДАШ",
            "## Lord2Dasa",
            "=== ПРАВИЛА ТЕМЫ ВОПРОСА: health ===",
            "тема здоровья",
        ];
        let mut pos = 0usize;
        for needle in order {
            let found = text[pos..]
                .find(needle)
                .unwrap_or_else(|| panic!("нет блока {needle} после позиции {pos}:\n{text}"));
            pos += found + needle.len();
        }
    }

    #[test]
    fn empty_detection_gets_honest_notes() {
        let placements = lord_placements(&chart_planets()).unwrap();
        let low = bhava_md(&[(5, 1), (4, 4), (1, 7), (3, 2), (6, 2), (2, 10)]);
        let high = bhava_md(&[(8, 7), (9, 5), (12, 5), (7, 10), (10, 11), (11, 11)]);
        let input = KnowledgeInput {
            chart_summary: "СВОДКА",
            lagna_sign: "Стрелец",
            placements: &placements,
            topic_file: "general.md",
            lagna_content: "",
            low_content: &low,
            high_content: &high,
            topic_content: "",
            yogas_content: "",
            gochara_content: "",
            dasha_rules_content: "",
            detected_yoga_ids: &[],
            detected_gochara_ids: &[],
            detected_dasha_rule_ids: &[],
        };
        let text = assemble_text(&input).unwrap();
        assert!(
            text.contains("Детектируемых йог этого набора в карте не обнаружено."),
            "{text}"
        );
        assert!(
            text.contains("Транзитные секции гочары не выбраны"),
            "{text}"
        );
        assert!(text.contains("Правил периодов даш не выбрано."), "{text}");
    }
}
