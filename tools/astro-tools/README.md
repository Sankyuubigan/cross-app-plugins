# astro-tools (L1 — SSOT-ядро, Tauri-free)

**Назначение:** SSOT-ядро ведической астрологии агента «Астролог»: время и ΔT, прецессия Vondrák 2011, айанамша Лахири, тропический асцендент, эфемериды планет и узлов (VSOP87/ELP2000 через крейт `astro`), натальная карта D1/D9, Вимшоттари-даша, чаракараки, детекция йог/гочары/правил даш, парсер `.jhd` Jagannatha Hora и сборка досье из markdown-базы знаний. Это построчный порт TS-инструментов `agents/astrologist/tools/*.ts`: формулы не переинтерпретируются, совпадение с эталоном измеряется на золотом корпусе, а не предполагается (`src/lib.rs:1-6`). Карта слоёв L0–L5 — `D:\Projects\king_orch_3\docs\TOOL_ARCHITECTURE.md`.

**Кто использует:**
- L4-хост `D:\Projects\king_orch_3\src-tauri\src\domain\agent_tools\astrologist.rs` — единственный потребитель крейта в коде: `calc_chart_tool` (`astrologist.rs:38`, зовёт `astro_tools::chart::calc_chart`), `build_knowledge_tool` (`astrologist.rs:57`, зовёт `astro_tools::knowledge::build_knowledge`), `find_jhd_attachment_tool` (`astrologist.rs:74`, зовёт `astro_tools::find_jhd::find_jhd_attachment`).
- Зависимость объявлена в `D:\Projects\king_orch_3\src-tauri\Cargo.toml:74`.
- Агент/граф: `agents/astrologist/transitions/astrologist.yaml` — ровно три нативных ноды `native_tool: find_jhd_attachment` (`:106`), `calc_chart` (`:125`), `build_knowledge` (`:134`); сквозной тест боевого графа — `src-tauri/src/domain/agent_tools/astrologist.rs:205-278`.
- L3-адаптера нет: L4 зовёт L1 напрямую. Других потребителей в репозитории `cross-app-plugins` нет (rg по `astro_tools` вне крейта; крейт объявлен членом workspace в `Cargo.toml`).

**Публичный API:**
- `chart::calc_chart(&JhdInput, SystemConfig, KarakaScheme, now_ms: i64) -> Result<Value, String>` — полный JSON карты (`tool`, `birth`, `planets`, `lagna`, `houses_d1/d9`, `chara_karakas`, `dasha`, `transits`); момент «сейчас» параметром для детерминизма (`src/chart.rs:195-200`).
- `chart::DRIK: SystemConfig`, `chart::DEFAULT_KARAKA_SCHEME`, `chart::r4(f64) -> f64` — единственный реализованный пресет и правило округления (`src/chart.rs:42`, `:52`, `:82`).
- `jhd::parse_jhd(&str) -> Result<JhdInput, String>` — парсер `.jhd` (`src/jhd.rs:68`); `JhdInput` — разобранные дата/время/координаты/UTC-момент (`src/jhd.rs:19-40`).
- `find_jhd::find_jhd_attachment(&Value) -> Result<Value, String>` — выбор `.jhd` из вложений пользователя; `found:false` — успешный ответ (`src/find_jhd.rs:29`).
- `knowledge::build_knowledge(&Value, database_dir: &Path, tz_offset_minutes: i64) -> Result<Value, String>` — досье `{text, sections, ...}` из markdown-базы знаний (`src/knowledge.rs:610-614`).
- `summary::build_chart_summary(&Value) -> String` — человекочитаемая сводка из уже посчитанного JSON, без собственных расчётов (`src/summary.rs:215`).
- `detect::detect_yogas(&[DetectPlanet], lagna_sign_idx: i64) -> Result<Vec<String>, String>` — id сработавших йог из реестра `COMPUTABLE_YOGAS` (33 записи, `src/detect.rs:394`, `:478`).
- `detect::detect_dasha_rules(...) -> Result<Vec<String>, String>` — универсальные 9 правил + солнечные 5 (`src/detect.rs:493`, `:551`, `:560`).
- `detect::detect_gochara(&[DetectPlanet], &[DetectTransit]) -> Result<Vec<String>, String>` — транзиты от Луны (`src/detect.rs:582`).
- `analysis::{build_chart_analysis, chara_karakas, dignity_of, houses_owned, drishti_houses, is_combust, is_vargottama}` — достоинства, карака-схемы, управление домами, аспекты (`src/analysis.rs:127-327`).
- `ephemeris::{Body, tropical_longitude_deg, daily_speed_deg, mean_node_tropical, gast_deg, true_obliquity_deg, nutation_*_rad, mean_obliquity_rad}` — эфемеридные примитивы (`src/ephemeris.rs:26-228`).
- `time::{julday, decimal_year, delta_t, jd_ut_to_jd_et, degnorm, J2000, DEG_TO_RAD, RAD_TO_DEG}` — время/ΔT (`src/time.rs:8-131`).
- `ayanamsa::{precess, ayanamsa_lahiri, ayanamsa_surya_siddhanta}` (`src/ayanamsa.rs:192-246`).
- `houses::{tropical_ascendant, degnorm_h}` — асцендент по семантике `swehouse.c` (`src/houses.rs:113`, `:25`).
- `vedic::{SIGNS, NAKSHATRAS, DASHA_LORDS, DASHA_YEARS, PointInfo, HouseInfo, DashaPeriod, calculate_vimshottari, find_active_dasha_chain, generate_sub_periods, build_point_info, to_dms, iso_from_ms, chain_to_plain, level_slices_of_chain, find_upcoming_chain}` (`src/vedic.rs:9-302`).

**Модули:**

| Файл | Ответственность |
|---|---|
| `src/lib.rs` | Объявление 12 модулей; правило порта 1:1 и ссылка на золотой корпус. |
| `src/time.rs` | `swe_julday`, десятичный год, ΔT (Espenak & Meeus 2006 + полиномы), UT→ET, `degnorm`. |
| `src/ayanamsa.rs` | Прецессия Vondrák 2011 (полиномиально-периодические таблицы), айанамша Лахири и Сурья-сиддханта. |
| `src/houses.rs` | Тропический асцендент (`Asc1/Asc2`, полярные поправки) и локальная копия `degnorm_h`. |
| `src/ephemeris.rs` | Обёртка над крейтом `astro`: долготы/скорости/широты тел, средний узел, нутация, истинная наклонность, GAST. |
| `src/chart.rs` | Сборка карты: лагна, 9 грах фиксированного порядка, Кету = Раху+180°, D1/D9, чаракараки, транзиты, Вимшоттари. |
| `src/analysis.rs` | Достоинства грах, управление домами, аспекты (drishti), сожжение, варготтама, чаракараки, агрегат анализа. |
| `src/vedic.rs` | Справочники знаков/накшатр/даша-лордов, `to_dms`, `PointInfo`/`HouseInfo`/`DashaPeriod`, дерево Вимшоттари и активная цепочка. |
| `src/detect.rs` | Реестр 33 вычислимых йог, 9 универсальных + 5 солнечных правил даш, гочара; fail-fast на некорректных грахах. |
| `src/jhd.rs` | Парсер файлов Jagannatha Hora: строки даты/времени, инверсия знаков JHora, город/страна, юлианский день. |
| `src/find_jhd.rs` | Выбор `.jhd` из плоского списка вложений: приоритет `current` над `history`, при равенстве — последний. |
| `src/knowledge.rs` | Сборка досье: валидация входов, нормализация строк-JSON, выбор секций markdown-БД (лагна, бхавы, йоги, гочара, даша, тема). |
| `src/summary.rs` | Текстовые строки сводки из уже вычисленных данных; отсутствующие блоки помечаются «данные не переданы». |

**Контракты и инварианты:**
- Порт формул 1:1 без переинтерпретации; совпадение с эталоном TS проверяется на золотом корпусе из 107 дат 1900–2100 (`tests/fixtures/golden.json`, поле `jd_ut` — 107 вхождений): допуск `TOL_DEG = 0.01°`, `TOL_JD = 1e-5` (`tests/golden_astronomy.rs:13-18`); корпус обновляется только перегенерацией (`tests/golden_astronomy.rs:1-8`).
- Порядок 9 грах фиксирован эталоном: Солнце, Луна, Марс, Меркурий, Юпитер, Венера, Сатурн, Раху, Кету (`src/chart.rs:6-7`, таблица `BODIES` — `src/chart.rs:62`).
- Кету всегда Раху + 180°, скорость Раху, ретро всегда (`src/chart.rs:231-246`).
- Нереализованная модель Сурья-сиддханты — честный `Err`, а не тихо неверные числа (`src/chart.rs:203-208`).
- В JHora восток записан со знаком минус; пояс и долгота инвертируются при разборе (`src/jhd.rs:11-16`).
- `find_jhd`: `found:false` — НЕ ошибка (маршрутизацию делает `condition_check` графа); ошибка только на битый вход (`src/find_jhd.rs:10-11`, `:20-22`, `:88-90`).
- Сводка не восполняет отсутствующие данные: каждый блок честно пишет «данные не переданы» (`src/summary.rs:6`, `:72-76`, `:234`, `:259`, `:285`).
- `build_knowledge` валидирует входы ДО чтения базы знаний: обязателен строковый `lagna.sign` (`src/knowledge.rs:634-636`), массив `planets` (`:626-628`), 7 грах-управителей (`:206`); чтение файлов БД — только после этого (`src/knowledge.rs:649-666`).
- `detect_*` — fail-fast: неизвестная транзитная граха или отсутствие Луны дают `Err` с текстом, а не пустой результат (`src/detect.rs:582-605`).
- `vedic`-справочники (знаки, накшатры, годы даш) — константы-таблицы (`src/vedic.rs:9-64`).

**Зависимости:**
- `serde`, `serde_json` — JSON-контракты; `astro = "2"` — VSOP87/ELP2000 на чистом Rust, без C (`Cargo.toml:14-17`); `chrono` — ISO-8601 с миллисекундами для даш (`Cargo.toml:18-19`).
- Сеть: нет. Процессы: нет. GPU: нет. `unsafe`: 0 (rg по `src`).
- Диск: только чтение markdown-базы знаний через `std::fs::read_to_string` (`src/knowledge.rs:602-605`); путь передаёт вызывающий (`src-tauri/src/domain/agent_tools/astrologist.rs:68`), крейт сам файлы не ищет.
- Крейт полностью синхронный (без tokio); блокирующее чтение БД в async-контексте не встречается, потому что L4-адаптер синхронный.

**Тесты:** 102 теста (`rg -c "#\[test\]"` по `src` и `tests`: 100 модульных + 2 в `tests/golden_astronomy.rs`). Покрывают: время/ΔT и `jd_ut_to_jd_et`, айанамшу и прецессию, асцендент, эфемериды — против золотого корпуса 107 дат (`tests/golden_astronomy.rs`); парсер `.jhd` (8 тестов, включая CRLF и пустую высоту); вывод `calc_chart` (9); детекцию йог/даш/гочары (12); выбор секций и валидацию базы знаний (16); сводку (6); `find_jhd` (10). Сетевых тестов нет. Запуск: из корня `D:\Projects\cross-app-plugins` — `cargo test -p astro-tools`; либо в каталоге крейта — `cargo test`. Золотой тест требует `tests/fixtures/golden.json` (в репозитории есть).

**Границы (что крейт НЕ делает):**
- Не ходит в сеть, не запускает процессы, не использует GPU и Tauri.
- Не читает `.jhd` сам: `find_jhd` только выбирает путь из переданного списка вложений, чтение файла делает L4 (`src-tauri/src/domain/agent_tools/astrologist.rs:47-48`).
- Не ищет базу знаний на диске: каталог `database_dir` передаёт вызывающий; крейт лишь читает объявленные относительные файлы.
- Не вызывает LLM и не формирует промпты; текст досье — детерминированная сборка markdown-секций.
- Не реализует планетную модель Сурья-сиддханты (честный отказ, `src/chart.rs:203-208`), не поддерживает другие аянамши/даша-системы кроме объявленных пресетов.
- Не валидирует безопасность пути `.jhd` (суффикс и непустой путь — всё, что проверяется, `src/find_jhd.rs:64-74`); политика доступа к файлам — за вызывающим.

**Места для ревьюера:**
- `expect()` в прод-пути (инварианты таблиц, но паника при их нарушении): `src/chart.rs:96` и `:158` (`.expect("у не-узлов тело обязано быть")`), `src/chart.rs:254` (`.expect("позиция грахи посчитана выше")`), `src/ephemeris.rs:160` (`.expect("только планеты")`).
- Дублирование формулы: `src/time.rs:13` (`degnorm`) и `src/houses.rs:25` (`degnorm_h`) — идентичные тела, помечены как «локальная копия, как `degnormH` в TS»; риск расхождения при правке одной из них.
- Тихая деградация вместо ошибки: `src/vedic.rs:265-270` — невалидный `ms` даёт строку `"Invalid Date"` в JSON, а не `Err`; `src/summary.rs:55-60` — непарсящийся ISO даёт пустую строку, дата молча исчезает из досье.
- Блокирующее дисковое I/O: `src/knowledge.rs:602-605`, чтение каждого раздела БД заново на каждый вызов, без кеша и лимита размера.
- Точность эталона: допуск `0.01°` (36″) при заявленной точности модели 1.4″ (`tests/golden_astronomy.rs:13`, комментарий `:16-18`) — ошибки порта меньше 36″ тестом не ловятся; это осознанный выбор, но верхняя граница чувствительности именно такова.
- Магические таблицы, проверяемые только корпусом: 33 йоги (`src/detect.rs:394`), правила даш (`:493`, `:551`), таблицы достоинств/аспектов (`src/analysis.rs:13-174`), полином ΔT (`src/time.rs:56`), годы даш (`src/vedic.rs:58-62`).
- Путь из вложений без санитизации: `src/find_jhd.rs:29-96` возвращает `file_path` как есть (проверяется только суффикс `.jhd` и непустота); фактическое чтение произвольного пути — в L4 (`src-tauri/src/domain/agent_tools/astrologist.rs:47-48`), то есть доверие к списку вложений делегировано вызывающему.
- `src/time.rs:26` — `julday` принимает `f64` для года/месяца/дня; целочисленность входа не проверяется типом.