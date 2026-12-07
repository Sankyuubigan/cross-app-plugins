//! Детекция применимости записей VedAstro к конкретной карте — порт
//! `agents/astrologist/tools/vedastro_detect.ts` 1-в-1.
//!
//! Реестр computable-йог и даш-правил — единый источник правды: селектор
//! (`knowledge.rs`) берёт отсюда и список id, и сами предикаты.
//!
//! Все прочтения формулировок зафиксированы ДО реализации
//! (`tasks/29.10.26 Этап 2 — VedAstro обогащение базы знаний.md`):
//!   - соединение = один знак (одинаковый `house_d1`);
//!   - благодетели = Меркурий, Юпитер, Венера + растущая Луна (Луна во 2..7 доме
//!     от Солнца; без Луны Васуматхи было бы пустым правилом);
//!   - узлы считаются планетами там, где запись не делает исключений;
//!   - «свой знак или экзальтация» = dignity ∈ {exalted, moolatrikona, own_sign};
//!   - семейства «одна сторона / обе стороны» взаимоисключающие по классике;
//!   - самбандха = соединение ИЛИ взаимная дришти ИЛИ обмен знаками.
//!
//! Функции чистые: вход — минимальный срез карты (дом D1, достоинство,
//! владения), эфемерид и времени не касаются.

use crate::analysis::{drishti_houses, sign_lord_of, Dignity};

/// Русское имя грахи из `calc_chart` → латинский ключ.
pub fn ru_name_to_key(name: &str) -> Option<&'static str> {
    Some(match name {
        "Солнце" => "Sun",
        "Луна" => "Moon",
        "Марс" => "Mars",
        "Меркурий" => "Mercury",
        "Юпитер" => "Jupiter",
        "Венера" => "Venus",
        "Сатурн" => "Saturn",
        "Раху" => "Rahu",
        "Кету" => "Ketu",
        _ => return None,
    })
}

/// Все ключи грах в порядке эталона (`Object.values(RU_NAME_TO_KEY)`).
pub const ALL_KEYS: [&str; 9] = [
    "Sun", "Moon", "Mars", "Mercury", "Jupiter", "Venus", "Saturn", "Rahu", "Ketu",
];

/// Минимальный срез грахи, достаточный для всех детекций этапа.
#[derive(Debug, Clone, PartialEq)]
pub struct DetectPlanet {
    pub key: String,
    pub house_d1: usize,
    pub dignity: Option<Dignity>,
    pub ruled_houses_d1: Option<Vec<usize>>,
}

/// Срез транзитной грахи из `calc_chart.output.transits.grahas`.
#[derive(Debug, Clone)]
pub struct DetectTransit {
    pub name: String,
    pub house_transited: usize,
}

const KENDRA: [usize; 4] = [1, 4, 7, 10];
const UPACHAYA: [usize; 4] = [3, 6, 10, 11];
const BENEFIC_KEYS: [&str; 3] = ["Mercury", "Jupiter", "Venus"];
const MALEFICS: [&str; 4] = ["Mars", "Saturn", "Rahu", "Ketu"];
/// Планеты «второй/двенадцатой стороны» — все, кроме Солнца.
const NON_SUN_PLANETS: [&str; 7] = [
    "Mars", "Mercury", "Jupiter", "Venus", "Saturn", "Rahu", "Ketu",
];
/// В эталоне это `NON_SUN_PLANETS.filter(k => k !== "Moon")`, то есть **no-op**:
/// Луны в исходном наборе нет, наборы совпадают. Порт сохраняет это дословно,
/// чтобы не поменять смысл Веси/Васи/Обхаячари «по улучшению».
const NON_SUN_MOON_PLANETS: [&str; 7] = NON_SUN_PLANETS;
const SEVEN_GRAHAS: [&str; 7] = [
    "Sun", "Moon", "Mars", "Mercury", "Jupiter", "Venus", "Saturn",
];
const DUSTHANA: [usize; 3] = [6, 8, 12];

/// Дом-от-точки: номер дома `to_house`, если точка отсчёта стоит в `from_house`.
/// От лагны (`from_house = 1`) совпадает с номером дома.
fn house_from(from_house: usize, to_house: usize) -> usize {
    ((to_house + 12 - from_house) % 12) + 1
}

fn own_or_exalt(dignity: Option<Dignity>) -> bool {
    matches!(
        dignity,
        Some(Dignity::Exalted) | Some(Dignity::Moolatrikona) | Some(Dignity::OwnSign)
    )
}

/// Срез карты с доступом по ключу.
struct ByKey<'a> {
    planets: &'a [DetectPlanet],
}

impl<'a> ByKey<'a> {
    fn get(&self, key: &str) -> Result<&'a DetectPlanet, String> {
        self.planets
            .iter()
            .find(|p| p.key == key)
            .ok_or_else(|| format!("detect: в карте нет грахи {key} — детекция невозможна"))
    }

    fn values(&self) -> &'a [DetectPlanet] {
        self.planets
    }

    /// Благодетели: Меркурий, Юпитер, Венера и растущая Луна (шукла-пакша —
    /// Луна во 2..7 доме от Солнца).
    fn is_benefic(&self, key: &str) -> Result<bool, String> {
        if BENEFIC_KEYS.contains(&key) {
            return Ok(true);
        }
        if key == "Moon" {
            let n = house_from(self.get("Sun")?.house_d1, self.get("Moon")?.house_d1);
            return Ok((2..=7).contains(&n));
        }
        Ok(false)
    }

    /// Занят ли n-й дом от точки отсчёта благодетелем.
    fn occupied_by_benefic(&self, from_house: usize, n: usize) -> Result<bool, String> {
        for p in self.values() {
            if self.is_benefic(&p.key)? && house_from(from_house, p.house_d1) == n {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Занят ли n-й дом от точки отсчёта хотя бы одной грахой из набора.
    fn occupied(&self, from_house: usize, n: usize, keys: &[&str]) -> Result<bool, String> {
        for key in keys {
            if house_from(from_house, self.get(key)?.house_d1) == n {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn lord_of_house(&self, house: usize) -> Result<&'a DetectPlanet, String> {
        self.planets
            .iter()
            .find(|p| {
                p.ruled_houses_d1
                    .as_ref()
                    .map(|hs| hs.contains(&house))
                    .unwrap_or(false)
            })
            .ok_or_else(|| format!("detect: управитель дома {house} не найден в карте"))
    }
}

/// Контекст карты для предикатов — порт `YogaContext`.
struct Ctx<'a> {
    by: ByKey<'a>,
    lagna_sign_idx: usize,
}

impl<'a> Ctx<'a> {
    fn sign_idx_of_house(&self, house_d1: usize) -> usize {
        (self.lagna_sign_idx + house_d1 - 1) % 12
    }

    fn house_of(&self, key: &str) -> Result<usize, String> {
        Ok(self.by.get(key)?.house_d1)
    }

    fn house_from_moon(&self, key: &str) -> Result<usize, String> {
        Ok(house_from(
            self.by.get("Moon")?.house_d1,
            self.house_of(key)?,
        ))
    }

    fn lord_of_house(&self, house: usize) -> Result<&'a DetectPlanet, String> {
        self.by.lord_of_house(house)
    }

    /// Самбандха: соединение ИЛИ взаимная дришти ИЛИ обмен знаками.
    fn sambandha(&self, a: &str, b: &str) -> Result<bool, String> {
        let pa = self.by.get(a)?;
        let pb = self.by.get(b)?;
        if pa.house_d1 == pb.house_d1 {
            return Ok(true); // соединение = один знак
        }
        let asp_a = drishti_houses(a, pa.house_d1);
        let asp_b = drishti_houses(b, pb.house_d1);
        if asp_a.contains(&pb.house_d1) && asp_b.contains(&pa.house_d1) {
            return Ok(true);
        }
        // обмен знаками: a стоит в знаке b, b — в знаке a
        Ok(sign_lord_of(self.sign_idx_of_house(pa.house_d1)) == b
            && sign_lord_of(self.sign_idx_of_house(pb.house_d1)) == a)
    }
}

/// Малика: 7 грах занимают 7 подряд идущих домов от `start_house`
/// (с закольцовкой через 12-й).
fn malika(ctx: &Ctx, start_house: usize) -> Result<bool, String> {
    let mut houses: Vec<usize> = Vec::with_capacity(7);
    for key in SEVEN_GRAHAS {
        houses.push(ctx.house_of(key)?);
    }
    houses.sort_unstable();
    let mut expected: Vec<usize> = (0..7).map(|i| (start_house - 1 + i) % 12 + 1).collect();
    expected.sort_unstable();
    Ok(houses == expected)
}

/// Панча-махапуруша: граха в кендре от лагны в своём знаке/экзальтации/муллатриконе.
fn mahapurusha(ctx: &Ctx, key: &str) -> Result<bool, String> {
    let p = ctx.by.get(key)?;
    Ok(KENDRA.contains(&p.house_d1) && own_or_exalt(p.dignity))
}

// ── Реестр computable-йог ────────────────────────────────────────────────────

fn yoga_mercury_ashtakavarga(c: &Ctx) -> Result<bool, String> {
    // Управитель знака Меркурия в дустхане (6/8/12).
    let mercury = c.by.get("Mercury")?;
    let lord_key = sign_lord_of(c.sign_idx_of_house(mercury.house_d1));
    Ok(DUSTHANA.contains(&c.by.get(&lord_key)?.house_d1))
}

fn yoga_gajakesari(c: &Ctx) -> Result<bool, String> {
    Ok(KENDRA.contains(&c.house_from_moon("Jupiter")?))
}

fn yoga_sunapha(c: &Ctx) -> Result<bool, String> {
    let moon = c.house_of("Moon")?;
    Ok(c.by.occupied(moon, 2, &NON_SUN_PLANETS)? && !c.by.occupied(moon, 12, &NON_SUN_PLANETS)?)
}

fn yoga_anapha(c: &Ctx) -> Result<bool, String> {
    let moon = c.house_of("Moon")?;
    Ok(c.by.occupied(moon, 12, &NON_SUN_PLANETS)? && !c.by.occupied(moon, 2, &NON_SUN_PLANETS)?)
}

fn yoga_dhurdhura(c: &Ctx) -> Result<bool, String> {
    let moon = c.house_of("Moon")?;
    Ok(c.by.occupied(moon, 2, &NON_SUN_PLANETS)? && c.by.occupied(moon, 12, &NON_SUN_PLANETS)?)
}

fn yoga_kemadruma(c: &Ctx) -> Result<bool, String> {
    let moon = c.house_of("Moon")?;
    Ok(!c.by.occupied(moon, 2, &NON_SUN_PLANETS)? && !c.by.occupied(moon, 12, &NON_SUN_PLANETS)?)
}

fn yoga_chandra_mangala(c: &Ctx) -> Result<bool, String> {
    Ok(c.house_of("Mars")? == c.house_of("Moon")?)
}

fn yoga_adhi(c: &Ctx) -> Result<bool, String> {
    let moon = c.house_of("Moon")?;
    for n in [6, 7, 8] {
        if !c.by.occupied(moon, n, &BENEFIC_KEYS)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn yoga_chatussagara(c: &Ctx) -> Result<bool, String> {
    for h in KENDRA {
        if !c.by.values().iter().any(|p| p.house_d1 == h) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn yoga_vasumathi(c: &Ctx) -> Result<bool, String> {
    // Все четыре упачайи заняты благодетелями — от лагны ИЛИ от Луны.
    let mut from_lagna = true;
    for n in UPACHAYA {
        if !c.by.occupied_by_benefic(1, n)? {
            from_lagna = false;
            break;
        }
    }
    if from_lagna {
        return Ok(true);
    }
    let moon = c.house_of("Moon")?;
    for n in UPACHAYA {
        if !c.by.occupied_by_benefic(moon, n)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn yoga_rajalakshana(c: &Ctx) -> Result<bool, String> {
    for key in ["Jupiter", "Venus", "Mercury", "Moon"] {
        if !KENDRA.contains(&c.house_of(key)?) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn yoga_sakata(c: &Ctx) -> Result<bool, String> {
    Ok(DUSTHANA.contains(&house_from(c.house_of("Jupiter")?, c.house_of("Moon")?)))
}

fn yoga_amala(c: &Ctx) -> Result<bool, String> {
    if c.by.occupied_by_benefic(1, 10)? {
        return Ok(true);
    }
    let moon = c.house_of("Moon")?;
    c.by.occupied_by_benefic(moon, 10)
}

fn yoga_vesi(c: &Ctx) -> Result<bool, String> {
    let sun = c.house_of("Sun")?;
    Ok(c.by.occupied(sun, 2, &NON_SUN_MOON_PLANETS)?
        && !c.by.occupied(sun, 12, &NON_SUN_MOON_PLANETS)?)
}

fn yoga_vasi(c: &Ctx) -> Result<bool, String> {
    let sun = c.house_of("Sun")?;
    Ok(c.by.occupied(sun, 12, &NON_SUN_MOON_PLANETS)?
        && !c.by.occupied(sun, 2, &NON_SUN_MOON_PLANETS)?)
}

fn yoga_obhayachari(c: &Ctx) -> Result<bool, String> {
    let sun = c.house_of("Sun")?;
    Ok(c.by.occupied(sun, 2, &NON_SUN_MOON_PLANETS)?
        && c.by.occupied(sun, 12, &NON_SUN_MOON_PLANETS)?)
}

fn yoga_hamsa(c: &Ctx) -> Result<bool, String> {
    mahapurusha(c, "Jupiter")
}
fn yoga_malavya(c: &Ctx) -> Result<bool, String> {
    mahapurusha(c, "Venus")
}
fn yoga_sasa(c: &Ctx) -> Result<bool, String> {
    mahapurusha(c, "Saturn")
}
fn yoga_ruchaka(c: &Ctx) -> Result<bool, String> {
    mahapurusha(c, "Mars")
}
fn yoga_bhadra(c: &Ctx) -> Result<bool, String> {
    mahapurusha(c, "Mercury")
}

fn yoga_budha_aditya(c: &Ctx) -> Result<bool, String> {
    Ok(c.house_of("Mercury")? == c.house_of("Sun")?)
}

fn yoga_chapa(c: &Ctx) -> Result<bool, String> {
    // Лагна-управитель экзальтирован, 4-й и 10-й управители обменялись домами.
    let lagna_lord = c.by.get(&sign_lord_of(c.lagna_sign_idx))?;
    Ok(lagna_lord.dignity == Some(Dignity::Exalted)
        && c.lord_of_house(4)?.house_d1 == 10
        && c.lord_of_house(10)?.house_d1 == 4)
}

fn yoga_sreenatha(c: &Ctx) -> Result<bool, String> {
    // Экзальтированный управитель 7-го в 10-м, 10-й вместе с 9-м управителем.
    let lord7 = c.lord_of_house(7)?;
    Ok(lord7.dignity == Some(Dignity::Exalted)
        && lord7.house_d1 == 10
        && c.lord_of_house(10)?.house_d1 == c.lord_of_house(9)?.house_d1)
}

fn yoga_lagna_malika(c: &Ctx) -> Result<bool, String> {
    malika(c, 1)
}
fn yoga_dhana_malika(c: &Ctx) -> Result<bool, String> {
    malika(c, 2)
}
fn yoga_vikrama_malika(c: &Ctx) -> Result<bool, String> {
    malika(c, 3)
}
fn yoga_sukha_malika(c: &Ctx) -> Result<bool, String> {
    malika(c, 4)
}
fn yoga_putra_malika(c: &Ctx) -> Result<bool, String> {
    malika(c, 5)
}
fn yoga_satru_malika(c: &Ctx) -> Result<bool, String> {
    malika(c, 6)
}
fn yoga_kalatra_malika(c: &Ctx) -> Result<bool, String> {
    malika(c, 7)
}
fn yoga_randhra_malika(c: &Ctx) -> Result<bool, String> {
    malika(c, 8)
}
fn yoga_bhagya_malika(c: &Ctx) -> Result<bool, String> {
    malika(c, 9)
}

/// Реестр computable-йог: id записи VedAstro → предикат карты.
/// **Порядок элементов — порядок секций в `yogas.md`** (в эталоне это порядок
/// ключей объекта); менять порядок нельзя — от него зависит текст базы знаний.
pub const COMPUTABLE_YOGAS: [(&str, fn(&Ctx) -> Result<bool, String>); 33] = [
    ("MercuryAshtakavargaYoga12B", yoga_mercury_ashtakavarga),
    ("GajakesariYoga", yoga_gajakesari),
    ("SunaphaYoga", yoga_sunapha),
    ("AnaphaYoga", yoga_anapha),
    ("DhurdhuraYoga", yoga_dhurdhura),
    ("KemadrumaYoga", yoga_kemadruma),
    ("ChandraMangalaYoga", yoga_chandra_mangala),
    ("AdhiYoga", yoga_adhi),
    ("ChatussagaraYoga", yoga_chatussagara),
    ("VasumathiYoga", yoga_vasumathi),
    ("RajalakshanaYoga", yoga_rajalakshana),
    ("SakataYoga", yoga_sakata),
    ("AmalaYoga", yoga_amala),
    ("VesiYoga", yoga_vesi),
    ("VasiYoga", yoga_vasi),
    ("ObhayachariYoga", yoga_obhayachari),
    ("HamsaYoga", yoga_hamsa),
    ("MalavyaYoga", yoga_malavya),
    ("SasaYoga", yoga_sasa),
    ("RuchakaYoga", yoga_ruchaka),
    ("BhadraYoga", yoga_bhadra),
    ("BudhaAdityaYoga", yoga_budha_aditya),
    ("ChapaYoga", yoga_chapa),
    ("SreenathaYoga", yoga_sreenatha),
    ("LagnaMalikaYoga", yoga_lagna_malika),
    ("DhanaMalikaYoga", yoga_dhana_malika),
    ("VikramaMalikaYoga", yoga_vikrama_malika),
    ("SukhaMalikaYoga", yoga_sukha_malika),
    ("PutraMalikaYoga", yoga_putra_malika),
    ("SatruMalikaYoga", yoga_satru_malika),
    ("KalatraMalikaYoga", yoga_kalatra_malika),
    ("RandhraMalikaYoga", yoga_randhra_malika),
    ("BhagyaMalikaYoga", yoga_bhagya_malika),
];

/// Полный список id computable-йог в порядке `yogas.md`.
pub fn computable_yoga_ids() -> Vec<&'static str> {
    COMPUTABLE_YOGAS.iter().map(|(id, _)| *id).collect()
}

fn validate_lagna(lagna_sign_idx: i64, fname: &str) -> Result<(), String> {
    if !(0..=11).contains(&lagna_sign_idx) {
        return Err(format!("{fname}: лагна вне 0..11 ({lagna_sign_idx})"));
    }
    Ok(())
}

/// Валидация набора грах: без повторов, дома 1..12, все 9 ключей на месте.
fn validate_planets(planets: &[DetectPlanet], fname: &str) -> Result<(), String> {
    for (i, p) in planets.iter().enumerate() {
        if planets[..i].iter().any(|q| q.key == p.key) {
            return Err(format!("{fname}: граха {} встречается повторно", p.key));
        }
        if !(1..=12).contains(&p.house_d1) {
            return Err(format!(
                "{fname}: дом грахи {} вне 1..12 ({})",
                p.key, p.house_d1
            ));
        }
    }
    for key in ALL_KEYS {
        if !planets.iter().any(|p| p.key == key) {
            return Err(format!("{fname}: в карте нет грахи {key}"));
        }
    }
    Ok(())
}

fn build_ctx<'a>(
    planets: &'a [DetectPlanet],
    lagna_sign_idx: i64,
    fname: &str,
) -> Result<Ctx<'a>, String> {
    validate_lagna(lagna_sign_idx, fname)?;
    validate_planets(planets, fname)?;
    Ok(Ctx {
        by: ByKey { planets },
        lagna_sign_idx: lagna_sign_idx as usize,
    })
}

/// Детекция йог. `planets` — ровно 9 грах (Sun..Ketu); недостающая граха,
/// битый дом или повторный ключ — честная ошибка (fail-fast, без тихих пропусков).
pub fn detect_yogas(planets: &[DetectPlanet], lagna_sign_idx: i64) -> Result<Vec<String>, String> {
    let ctx = build_ctx(planets, lagna_sign_idx, "detectYogas")?;
    let mut found = Vec::new();
    for (id, pred) in COMPUTABLE_YOGAS {
        if pred(&ctx)? {
            found.push((*id).to_string());
        }
    }
    Ok(found)
}

// ── Даш-правила (DasaSpecialRules) ───────────────────────────────────────────

/// Универсальные правила периодов: применимы к любой карте (условие в записи
/// пустое, содержание — как трактовать даши управителей конкретных домов).
pub const UNIVERSAL_DASHA_RULES: [&str; 9] = [
    "Lord6And8Dasa",
    "Lord5And9Dasa",
    "Lord5And9DasaBhukti",
    "BhuktiDasaLordInBadHouses",
    "Lord2Dasa",
    "Lord3Dasa",
    "LagnaLordDasa",
    "Saturn4thDasa",
    "Jupiter6thDasa",
];

fn sun_elevated(c: &Ctx) -> Result<bool, String> {
    Ok(c.by.get("Sun")?.dignity == Some(Dignity::Exalted))
}

fn sun_with_lord_9_or_10(c: &Ctx) -> Result<bool, String> {
    // «Sun in good position, in own house or joined with lord of 9 or 10».
    let sun = c.by.get("Sun")?;
    if sun.dignity == Some(Dignity::OwnSign) || sun.dignity == Some(Dignity::Moolatrikona) {
        return Ok(true);
    }
    for n in [9, 10] {
        let lord = c.lord_of_house(n)?;
        if lord.key != "Sun" && lord.house_d1 == sun.house_d1 {
            return Ok(true);
        }
    }
    Ok(false)
}

fn sun_with_lord_5(c: &Ctx) -> Result<bool, String> {
    // «С управителем дома» = соединение с ДРУГОЙ планетой; если Солнце само
    // управитель дома (5-й для Овна/Льва, 2-й для Рака) — соединение с самим
    // собой тривиально и правило не считается выполненным.
    let lord5 = c.lord_of_house(5)?;
    Ok(lord5.key != "Sun" && lord5.house_d1 == c.by.get("Sun")?.house_d1)
}

fn sun_with_lord_2(c: &Ctx) -> Result<bool, String> {
    let lord2 = c.lord_of_house(2)?;
    Ok(lord2.key != "Sun" && c.sambandha("Sun", &lord2.key)?)
}

fn sun_bad_position(c: &Ctx) -> Result<bool, String> {
    let sun = c.by.get("Sun")?;
    if sun.dignity == Some(Dignity::Debilitated) || [6, 8].contains(&sun.house_d1) {
        return Ok(true);
    }
    for p in c.by.values() {
        if p.key != "Sun" && p.house_d1 == sun.house_d1 && MALEFICS.contains(&p.key.as_str()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Солнечные правила: применимы, только если состояние Солнца в карте совпадает.
pub const SUN_DASHA_RULES: [(&str, fn(&Ctx) -> Result<bool, String>); 5] = [
    ("ElevatedSunDasa", sun_elevated),
    ("SunWithLord9Or10Dasa", sun_with_lord_9_or_10),
    ("SunWithLord5Dasa", sun_with_lord_5),
    ("SunWithLord2Dasa", sun_with_lord_2),
    ("SunBadPositionDasa", sun_bad_position),
];

/// Детекция даш-правил: универсальные (всегда) + солнечные (по состоянию Солнца).
pub fn detect_dasha_rules(
    planets: &[DetectPlanet],
    lagna_sign_idx: i64,
) -> Result<Vec<String>, String> {
    let ctx = build_ctx(planets, lagna_sign_idx, "detectDashaRules")?;
    let mut out: Vec<String> = UNIVERSAL_DASHA_RULES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    for (id, pred) in SUN_DASHA_RULES {
        if pred(&ctx)? {
            out.push(id.to_string());
        }
    }
    Ok(out)
}

// ── Gochara (транзиты от Луны) ───────────────────────────────────────────────

/// Транзитные записи Gochara считаются от знака рождения Луны. Дом-от-Луны
/// транзитной грахи = ((house_transited − house_Луны + 12) mod 12) + 1, где
/// `house_transited` — дом НАТАЛЬНОЙ карты от лагны, который граха проходит.
pub fn detect_gochara(
    planets: &[DetectPlanet],
    transits: &[DetectTransit],
) -> Result<Vec<String>, String> {
    let moon_house = planets
        .iter()
        .find(|p| p.key == "Moon")
        .map(|p| p.house_d1)
        .ok_or_else(|| "detectGochara: в карте нет Луны — гочара не определяется".to_string())?;
    let mut out = Vec::with_capacity(transits.len());
    for t in transits {
        let Some(key) = ru_name_to_key(&t.name) else {
            return Err(format!(
                "detectGochara: неизвестная транзитная граха \"{}\"",
                t.name
            ));
        };
        if !(1..=12).contains(&t.house_transited) {
            return Err(format!(
                "detectGochara: дом транзита \"{}\" вне 1..12 ({})",
                t.name, t.house_transited
            ));
        }
        out.push(format!(
            "{key}GocharaInHouse{}",
            house_from(moon_house, t.house_transited)
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planet(
        key: &str,
        house_d1: usize,
        dignity: Option<Dignity>,
        ruled: Option<Vec<usize>>,
    ) -> DetectPlanet {
        DetectPlanet {
            key: key.to_string(),
            house_d1,
            dignity,
            ruled_houses_d1: ruled,
        }
    }

    /// Полная карта: 9 грах, владения покрывают 12 домов (как в `calc_chart`).
    fn full_chart() -> Vec<DetectPlanet> {
        vec![
            planet("Sun", 1, Some(Dignity::Exalted), Some(vec![5])),
            planet("Moon", 4, Some(Dignity::Neutral), Some(vec![4])),
            planet("Mars", 7, Some(Dignity::OwnSign), Some(vec![1, 8])),
            planet("Mercury", 2, Some(Dignity::Neutral), Some(vec![3, 6])),
            planet("Jupiter", 5, Some(Dignity::Neutral), Some(vec![9, 12])),
            planet("Venus", 10, Some(Dignity::Exalted), Some(vec![2, 7])),
            planet("Saturn", 11, Some(Dignity::Neutral), Some(vec![10, 11])),
            planet("Rahu", 3, None, None),
            planet("Ketu", 9, None, None),
        ]
    }

    #[test]
    fn ru_names_map_to_keys() {
        assert_eq!(ru_name_to_key("Солнце"), Some("Sun"));
        assert_eq!(ru_name_to_key("Кету"), Some("Ketu"));
        assert_eq!(ru_name_to_key("Плутон"), None);
    }

    #[test]
    fn house_from_wraps_around_twelve() {
        assert_eq!(house_from(1, 1), 1);
        assert_eq!(house_from(1, 7), 7);
        assert_eq!(house_from(4, 1), 10);
        assert_eq!(house_from(12, 1), 2);
        assert_eq!(house_from(4, 4), 1);
    }

    #[test]
    fn registry_has_thirty_three_yogas_in_document_order() {
        let ids = computable_yoga_ids();
        assert_eq!(ids.len(), 33, "{ids:?}");
        assert_eq!(ids[0], "MercuryAshtakavargaYoga12B");
        assert_eq!(ids[ids.len() - 1], "BhagyaMalikaYoga");
        // Порядок как в yogas.md: малики идут с 1-го по 9-й дом.
        let malikas = [
            "LagnaMalikaYoga",
            "DhanaMalikaYoga",
            "VikramaMalikaYoga",
            "SukhaMalikaYoga",
            "PutraMalikaYoga",
            "SatruMalikaYoga",
            "KalatraMalikaYoga",
            "RandhraMalikaYoga",
            "BhagyaMalikaYoga",
        ];
        let start = ids.iter().position(|i| *i == malikas[0]).unwrap();
        for (i, id) in malikas.iter().enumerate() {
            assert_eq!(ids[start + i], *id, "{ids:?}");
        }
    }

    #[test]
    fn detect_yogas_returns_only_registry_ids() {
        let ids = detect_yogas(&full_chart(), 0).expect("детекция прошла");
        let registry = computable_yoga_ids();
        for id in &ids {
            assert!(
                registry.contains(&id.as_str()),
                "id {id} обязан быть в реестре"
            );
        }
    }

    #[test]
    fn malika_needs_seven_consecutive_houses() {
        // Все 7 грах в домах 1..7 подряд → LagnaMalikaYoga, но не DhanaMalikaYoga.
        let mut planets = full_chart();
        for (i, key) in SEVEN_GRAHAS.iter().enumerate() {
            planets.iter_mut().find(|p| p.key == *key).unwrap().house_d1 = i + 1;
        }
        let ids = detect_yogas(&planets, 0).unwrap();
        assert!(ids.contains(&"LagnaMalikaYoga".to_string()), "{ids:?}");
        assert!(!ids.contains(&"DhanaMalikaYoga".to_string()), "{ids:?}");
        // Дома 2..8 — DhanaMalikaYoga, но не Lagna.
        let mut planets = full_chart();
        for (i, key) in SEVEN_GRAHAS.iter().enumerate() {
            planets.iter_mut().find(|p| p.key == *key).unwrap().house_d1 = i + 2;
        }
        let ids = detect_yogas(&planets, 0).unwrap();
        assert!(ids.contains(&"DhanaMalikaYoga".to_string()), "{ids:?}");
        assert!(!ids.contains(&"LagnaMalikaYoga".to_string()), "{ids:?}");
    }

    #[test]
    fn kemadruma_is_negation_of_sunapha_and_anapha() {
        // Луна в 4-м, никто не стоит в 3-м и 5-м → Кемадрума.
        let mut planets = full_chart();
        let layout = [
            ("Moon", 4),
            ("Sun", 7),
            ("Mars", 9),
            ("Mercury", 10),
            ("Jupiter", 1),
            ("Venus", 2),
            ("Saturn", 12),
            ("Rahu", 6),
            ("Ketu", 8),
        ];
        for (key, house) in layout {
            planets.iter_mut().find(|p| p.key == key).unwrap().house_d1 = house;
        }
        let ids = detect_yogas(&planets, 0).unwrap();
        assert!(ids.contains(&"KemadrumaYoga".to_string()), "{ids:?}");
        assert!(!ids.contains(&"SunaphaYoga".to_string()), "{ids:?}");
        assert!(!ids.contains(&"AnaphaYoga".to_string()), "{ids:?}");
        assert!(!ids.contains(&"DhurdhuraYoga".to_string()), "{ids:?}");
    }

    #[test]
    fn moon_in_waxing_half_is_benefic() {
        // Солнце в 1-м, Луна в 4-м → 4-й дом от Солнца → благодетель.
        let by = ByKey {
            planets: &full_chart(),
        };
        assert!(by.is_benefic("Moon").unwrap());
        assert!(by.is_benefic("Mercury").unwrap());
        assert!(!by.is_benefic("Mars").unwrap());
    }

    #[test]
    fn missing_planet_is_honest_error() {
        let mut planets = full_chart();
        planets.retain(|p| p.key != "Jupiter");
        let err = detect_yogas(&planets, 0).unwrap_err();
        assert!(err.contains("нет грахи Jupiter"), "{err}");
    }

    #[test]
    fn bad_lagna_is_refused() {
        let err = detect_yogas(&full_chart(), 12).unwrap_err();
        assert!(err.contains("лагна вне 0..11"), "{err}");
        let err = detect_yogas(&full_chart(), -1).unwrap_err();
        assert!(err.contains("лагна вне 0..11"), "{err}");
    }

    #[test]
    fn dasha_rules_always_include_all_universal() {
        let rules = detect_dasha_rules(&full_chart(), 0).unwrap();
        for id in UNIVERSAL_DASHA_RULES {
            assert!(
                rules.contains(&id.to_string()),
                "нет универсального правила {id}"
            );
        }
        // Карта теста: Солнце в 1-м, экзальтированное (Овен) → ElevatedSunDasa.
        assert!(rules.contains(&"ElevatedSunDasa".to_string()), "{rules:?}");
    }

    #[test]
    fn gochara_uses_house_from_moon() {
        let transits = vec![DetectTransit {
            name: "Юпитер".into(),
            house_transited: 4,
        }];
        let ids = detect_gochara(&full_chart(), &transits).unwrap();
        assert_eq!(ids, vec!["JupiterGocharaInHouse1".to_string()]);
        let transits = vec![DetectTransit {
            name: "Сатурн".into(),
            house_transited: 10,
        }];
        let ids = detect_gochara(&full_chart(), &transits).unwrap();
        assert_eq!(ids, vec!["SaturnGocharaInHouse7".to_string()]);
    }

    #[test]
    fn gochara_rejects_bad_transit_house() {
        let transits = vec![DetectTransit {
            name: "Марс".into(),
            house_transited: 13,
        }];
        let err = detect_gochara(&full_chart(), &transits).unwrap_err();
        assert!(err.contains("вне 1..12"), "{err}");
    }
}
