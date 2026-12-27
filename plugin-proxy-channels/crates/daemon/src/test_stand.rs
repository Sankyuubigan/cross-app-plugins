//! Живой тест каналов в демоне — перенос `dpi_gui/src-tauri/src/channel_test.rs`
//! (Тикет 6: desktop ProxyHydra → тонкий клиент демона).
//!
//! Принципы дословно из desktop-реализации:
//! - активный канал тестируется на своём боевом порту (второй mihomo не нужен);
//!   неактивный — тестовым mihomo на 7920 (REST 9120), гасится по выходу
//!   (TreeChild с kill-деревом в Drop);
//! - каждая проба — реальный HTTP через порт канала, эвристики запрещены:
//!   ошибка показывается как есть, без «считаем что ок»;
//! - тест = «работает СЕЙЧАС», не «стабильность 24/7»;
//! - тестовые конфиги — копии в `<data_dir>/test`, боевые не трогаем.
//!
//! Отличия от desktop (зафиксировано сознательно):
//! - psiphon-стенд с aether-сайдкаром демоном не поднимается: неактивный
//!   psiphon-канал — честная ошибка «включи канал и перетестируй»;
//! - прогресс-события Tauri (`channel-test-progress`) не эмитятся — у демона
//!   нет окна; ответ одного теста идентичен desktop `channel_test_one`.

use std::io::Read;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::state::DaemonState;

/// mixed-порт тестового mihomo (боевой — из реестра канала).
pub const TEST_MIXED_PORT: u16 = 7920;
/// external-controller тестового mihomo.
pub const TEST_REST_PORT: u16 = 9120;

const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const PORT_WAIT: Duration = Duration::from_secs(12);
/// Бюджет прогрева туннеля: холодный WG/AWG-handshake греется 10-25с — дольше
/// таймаута проб; без прогрева живые каналы ложно падали «МЁРТВ».
const WARMUP_BUDGET: Duration = Duration::from_secs(30);
/// Бюджет замера скорости: медленный канал даёт честную скорость по частичному
/// скачиванию, а не «0» за полный бюджет.
const SPEED_BUDGET: Duration = Duration::from_secs(20);
const SPEED_BYTES: usize = 10_000_000;
/// Страны, для которых гео-обход невозможен в принципе (ТСПУ/РКН режет выход
/// канала по стране) — гео-проба провалена независимо от HTTP-кодов.
const GEO_BLOCKED_COUNTRIES: &[&str] = &["RU", "BY", "CN", "HK", "IR", "KP", "SY", "CU"];
/// Порог видимого текста для SPA-шелла (aistudio): ниже — Unverified, не Open.
const MIN_VISIBLE_GEO: usize = 200;

// ---------- Пробы (реальный HTTP, без эвристик) ----------

/// Одна живая проба через порт канала.
#[derive(Clone, Debug)]
struct Probe {
    ok: bool,
    detail: String,
}

/// Самый глубокий источник ошибки (hyper), хвост до max символов: reqwest
/// прячет реальную причину («tunnel … 502») в source-цепочке.
fn err_tail(e: &reqwest::Error, max: usize) -> String {
    let mut cur: &dyn std::error::Error = e;
    while let Some(next) = cur.source() {
        cur = next;
    }
    let s = format!("{}", cur);
    s.chars().skip(s.chars().count().saturating_sub(max)).collect()
}

fn reqwest_err_short(e: &reqwest::Error) -> String {
    // Таймаут ПЕРВЫМ: connect-фаза тоже помечена is_connect (туннель висит).
    if e.is_timeout() {
        return String::from("таймаут — туннель не ответил вовремя");
    }
    if e.is_connect() {
        let tail = err_tail(e, 100);
        return format!(
            "dial не прошёл{}",
            if tail.is_empty() { String::new() } else { format!(": {}", tail) }
        );
    }
    let s = format!("{}", e);
    s.chars().take(120).collect()
}

fn proxied_client(port: u16, timeout: Duration) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .proxy(
            reqwest::Proxy::all(format!("http://127.0.0.1:{}", port))
                .map_err(|e| format!("не задать прокси: {}", e))?,
        )
        .timeout(timeout)
        .build()
        .map_err(|e| format!("не создать HTTP-клиент: {}", e))
}

fn probe_status(port: u16, url: &str, ok_status: impl Fn(u16) -> bool, what: &str) -> Probe {
    let t0 = Instant::now();
    let client = match proxied_client(port, PROBE_TIMEOUT) {
        Ok(c) => c,
        Err(e) => return Probe { ok: false, detail: format!("{}: {}", what, e) },
    };
    match client.get(url).send() {
        Ok(resp) => {
            let st = resp.status().as_u16();
            Probe {
                ok: ok_status(st),
                detail: format!("HTTP {} ({:.1}с)", st, t0.elapsed().as_secs_f64()),
            }
        }
        Err(e) => Probe { ok: false, detail: format!("{}: {}", what, reqwest_err_short(&e)) },
    }
}

/// YouTube — составная честная проба: HTTPS youtube.com (200 + маркер) И
/// медиа-домен googlevideo (<500). Если googlevideo упал — YouTube НЕ зелёный.
fn probe_youtube(port: u16) -> Probe {
    let client = match proxied_client(port, PROBE_TIMEOUT) {
        Ok(c) => c,
        Err(e) => return Probe { ok: false, detail: format!("ютуб: {}", e) },
    };
    let t0 = Instant::now();
    let mut yt_ok = false;
    let yt_detail;
    match client.get("https://www.youtube.com/").send() {
        Ok(resp) => {
            let st = resp.status().as_u16();
            let body = read_body_limited(resp, 64 * 1024);
            let low = body.to_lowercase();
            if st == 200 && (low.contains("ytinitialdata") || low.contains("<title>youtube")) {
                yt_ok = true;
                yt_detail = format!("youtube.com 200 ({:.1}с)", t0.elapsed().as_secs_f64());
            } else {
                yt_detail = format!("youtube.com HTTP {} (нет маркера, {:.0}б)", st, body.len());
            }
        }
        Err(e) => yt_detail = format!("youtube.com: {}", reqwest_err_short(&e)),
    }
    let media = probe_media(port);
    let ok = yt_ok && media.ok;
    let detail = if ok {
        format!("{}; медиа: {}", yt_detail, media.detail)
    } else if !yt_ok {
        format!("{}; медиа: {} — ЮТУБ НЕ РАБОТАЕТ", yt_detail, media.detail)
    } else {
        format!("{}; медиа: {} — ВИДЕО-ДОМЕН НЕДОСТУПЕН", yt_detail, media.detail)
    };
    Probe { ok, detail }
}

/// Медиа-путь (кэш-мисс googlevideo): любой серверный ответ < 500 = путь до
/// googlevideo не режется.
fn probe_media(port: u16) -> Probe {
    probe_status(port, "https://redirector.googlevideo.com/generate_204", |s| s < 500, "медиа (googlevideo)")
}

/// OpenRouter без ключа: GET /api/v1/models → 200 + JSON с "data";
/// POST /chat/completions с {} → 401 = API жив, 403/HTML = гео-блок/WAF.
fn probe_openrouter(port: u16) -> Probe {
    let client = match proxied_client(port, PROBE_TIMEOUT) {
        Ok(c) => c,
        Err(e) => return Probe { ok: false, detail: format!("openrouter: {}", e) },
    };
    let models_ok = match client.get("https://openrouter.ai/api/v1/models").send() {
        Ok(resp) => {
            let st = resp.status().as_u16();
            let body = read_body_limited(resp, 64 * 1024);
            st == 200 && body.contains("\"data\"")
        }
        Err(e) => return Probe { ok: false, detail: format!("openrouter: {}", reqwest_err_short(&e)) },
    };
    let post_detail = match client
        .post("https://openrouter.ai/api/v1/chat/completions")
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
    {
        Ok(resp) => format!("POST {}", resp.status().as_u16()),
        Err(e) => format!("POST: {}", reqwest_err_short(&e)),
    };
    Probe {
        ok: models_ok,
        detail: format!(
            "{}; {}",
            post_detail,
            if models_ok { "API жив" } else { "модели не отдались" }
        ),
    }
}

/// Гео-обход — составная честная проба: country gate (выход в заблокированной
/// стране → FAIL) + OpenRouter + AI Studio/Gemini (SPA-шелл < MIN_VISIBLE_GEO
/// = Unverified, не OK).
fn probe_geo(port: u16, country: &Option<String>) -> Probe {
    if let Some(cc) = country {
        if GEO_BLOCKED_COUNTRIES.contains(&cc.to_uppercase().as_str()) {
            return Probe {
                ok: false,
                detail: format!("гео: выход в {} — гео-обхода нет (ТСПУ/РКН)", cc),
            };
        }
    }
    let or = probe_openrouter(port);
    if !or.ok {
        return Probe { ok: false, detail: format!("гео: openrouter недоступен ({})", or.detail) };
    }
    let client = match proxied_client(port, PROBE_TIMEOUT) {
        Ok(c) => c,
        Err(e) => return Probe { ok: false, detail: format!("гео: {}", e) },
    };
    let mut ai_ok = false;
    let mut ai_detail;
    match client.get("https://aistudio.google.com/").send() {
        Ok(resp) => {
            let st = resp.status().as_u16();
            let body = read_body_limited(resp, 64 * 1024);
            let low = body.to_lowercase();
            if st == 403 || low.contains("/available-regions") || body_looks_region_restricted(&low) {
                ai_detail = format!("aistudio: блок (HTTP {} или regional-ограничение)", st);
            } else if (200..400).contains(&st) {
                let vis = visible_text_len(&low);
                if vis < MIN_VISIBLE_GEO {
                    ai_detail = format!("aistudio: SPA-шелл ({}б видимого текста) — Unverified", vis);
                } else {
                    ai_ok = true;
                    ai_detail = format!("aistudio: 200 ({}б)", body.len());
                }
            } else {
                ai_detail = format!("aistudio: HTTP {}", st);
            }
        }
        Err(e) => ai_detail = format!("aistudio: {}", reqwest_err_short(&e)),
    }
    // Gemini — доп. проверка с браузерным UA, две попытки (анти-флейк).
    if !ai_ok {
        for attempt in 0..2 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(2));
            }
            match client
                .get("https://gemini.google.com/")
                .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/120")
                .send()
            {
                Ok(resp) => {
                    let st = resp.status().as_u16();
                    if (200..400).contains(&st) {
                        ai_ok = true;
                        ai_detail.push_str(&format!("; gemini: {} (попытка {})", st, attempt + 1));
                        break;
                    }
                    ai_detail.push_str(&format!("; gemini: HTTP {}", st));
                }
                Err(e) => ai_detail.push_str(&format!(
                    "; gemini: {} (попытка {})",
                    reqwest_err_short(&e),
                    attempt + 1
                )),
            }
        }
    }
    if ai_ok {
        Probe { ok: true, detail: format!("гео OK ({}; {})", or.detail, ai_detail) }
    } else {
        Probe { ok: false, detail: format!("гео: {}; {}", or.detail, ai_detail) }
    }
}

/// Страна выхода: ip-эхо через канал (ipwho.is → ipinfo.io фолбэк) — данные,
/// не эвристика.
fn probe_country(port: u16) -> (Option<String>, Probe) {
    let client = match proxied_client(port, PROBE_TIMEOUT) {
        Ok(c) => c,
        Err(e) => return (None, Probe { ok: false, detail: format!("страна: {}", e) }),
    };
    if let Ok(resp) = client.get("https://ipwho.is/").send() {
        if resp.status().is_success() {
            if let Ok(v) = resp.json::<Value>() {
                if let Some(cc) = v["country_code"].as_str() {
                    if !cc.is_empty() {
                        let ip = v["ip"].as_str().unwrap_or("?");
                        let asn = v["connection"]["asn"].as_i64().unwrap_or(0);
                        let org = v["connection"]["org"].as_str().unwrap_or("");
                        let asn_str = if asn > 0 { format!("AS{}", asn) } else { String::new() };
                        return (
                            Some(cc.to_string()),
                            Probe {
                                ok: true,
                                detail: format!(
                                    "выход {} (IP {}, {})",
                                    cc,
                                    ip,
                                    if !org.is_empty() { format!("{} {}", asn_str, org) } else { asn_str }
                                ),
                            },
                        );
                    }
                }
            }
        }
    }
    match client.get("https://ipinfo.io/json").send() {
        Ok(resp) => match resp.json::<Value>() {
            Ok(v) => match v["country"].as_str() {
                Some(cc) => (
                    Some(cc.to_string()),
                    Probe { ok: true, detail: format!("выход {} (ipinfo)", cc) },
                ),
                None => (None, Probe { ok: false, detail: String::from("страна: ipinfo без country") }),
            },
            Err(e) => (None, Probe { ok: false, detail: format!("страна: ipinfo не парсится: {}", e) }),
        },
        Err(e) => (None, Probe { ok: false, detail: format!("страна: {}", reqwest_err_short(&e)) }),
    }
}

/// Скорость: 10 МБ с Google Storage (НЕ Cloudflare — его PoP врёт), чтение
/// чанками с бюджетом — медленный канал даёт честную скорость по частичному
/// скачиванию.
fn probe_speed(port: u16) -> Probe {
    let client = match proxied_client(port, Duration::from_secs(30)) {
        Ok(c) => c,
        Err(e) => return Probe { ok: false, detail: format!("скорость: {}", e) },
    };
    let url = "https://storage.googleapis.com/chrome-for-testing-public/131.0.6778.85/linux64/chrome-linux64.zip";
    let mut resp = match client
        .get(url)
        .header("Range", format!("bytes=0-{}", SPEED_BYTES - 1))
        .send()
    {
        Ok(r) => r,
        Err(e) => return Probe { ok: false, detail: format!("скорость: {}", reqwest_err_short(&e)) },
    };
    if !resp.status().is_success() {
        return Probe { ok: false, detail: format!("скорость: HTTP {}", resp.status()) };
    }
    let t0 = Instant::now();
    let mut total = 0usize;
    let mut err = String::new();
    let mut buf = [0u8; 16384];
    while t0.elapsed() < SPEED_BUDGET {
        match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) => {
                err = format!("{}", e);
                break;
            }
        }
    }
    let secs = t0.elapsed().as_secs_f64();
    if total == 0 {
        return Probe {
            ok: false,
            detail: format!(
                "скорость: 0 байт за {:.1}с{}",
                secs,
                if err.is_empty() { String::new() } else { format!(" ({})", err) }
            ),
        };
    }
    let mbps = total as f64 / 1e6 / secs.max(0.001);
    Probe {
        ok: mbps > 0.05,
        detail: format!("{:.1} МБ/с ({} КБ за {:.1}с)", mbps, total / 1024, secs),
    }
}

/// Прочитать тело ответа с лимитом байт (не блокироваться на бесконечном теле).
fn read_body_limited(mut resp: reqwest::blocking::Response, max: usize) -> String {
    let mut buf = Vec::with_capacity(max.min(8192));
    let mut chunk = [0u8; 8192];
    let mut total = 0usize;
    while total < max {
        match resp.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                total += n;
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Маркеры регионального ограничения в теле живой 200-страницы (дословно из
/// dpi_gui `diagnostics_probe::body_looks_region_restricted`).
fn body_looks_region_restricted(low_text: &str) -> bool {
    low_text.contains("not available in your country")
        || low_text.contains("not available in your region")
        || low_text.contains("not available in your area")
        || low_text.contains("unavailable in your region")
        || low_text.contains("not supported in your region")
        || low_text.contains("location is not supported")
        || low_text.contains("your region is not supported")
        || low_text.contains("country is not supported")
        || low_text.contains("not available from your location")
        || low_text.contains("недоступен в вашем регионе")
        || low_text.contains("не поддерживается для вашего региона")
        || low_text.contains("ограничен для вашего региона")
}

/// Длина видимого текста HTML (дословно из dpi_gui `site_probe::visible_text_len`):
/// у SPA-оболочки — десятки байт, у контентной страницы — сотни и больше.
fn visible_text_len(page: &str) -> usize {
    let low = page.to_lowercase();
    let mut visible = 0usize;
    let mut in_tag = false;
    let mut in_script = false;
    let mut in_style = false;
    let mut i = 0usize;
    while i < low.len() {
        let rest = &low[i..];
        if !in_tag && rest.starts_with("<script") {
            in_script = true;
            in_tag = true;
            i += 7;
            continue;
        }
        if !in_tag && rest.starts_with("<style") {
            in_style = true;
            in_tag = true;
            i += 6;
            continue;
        }
        if rest.starts_with("</script") {
            in_script = false;
            in_tag = true;
            i += 8;
            continue;
        }
        if rest.starts_with("</style") {
            in_style = false;
            in_tag = true;
            i += 7;
            continue;
        }
        let ch = low[i..].chars().next().unwrap_or('\u{fffd}');
        i += ch.len_utf8();
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag && !in_script && !in_style && !ch.is_whitespace() => {
                visible += ch.len_utf8();
            }
            _ => {}
        }
    }
    visible
}

/// Итог по каналу — честная матрица: РАБОТАЕТ = youtube && geo; ЧАСТИЧНО =
/// ровно одна из двух; НЕ РАБОТАЕТ = обе упали (даже если спидтест прошёл).
fn verdict(y: &Probe, g: &Probe, cc: &Option<String>) -> (&'static str, String) {
    let y_ok = y.ok;
    let g_ok = g.ok;
    if y_ok && g_ok {
        return ("ok", String::from("все пробы прошли"));
    }
    if !y_ok && !g_ok {
        let mut parts = Vec::new();
        if y.detail.contains("ВИДЕО-ДОМЕН") || y.detail.contains("медиа") {
            parts.push("видео (googlevideo) недоступно".to_string());
        } else {
            parts.push(format!("ютуб: {}", short_reason(&y.detail)));
        }
        parts.push(format!("гео: {}", short_reason(&g.detail)));
        if cc.as_deref() == Some("RU") {
            parts.push("выход в РФ".to_string());
        }
        return ("dead", parts.join("; "));
    }
    let mut note = Vec::new();
    if !y_ok {
        note.push(format!("ютуб: {}", short_reason(&y.detail)));
    }
    if !g_ok {
        note.push(format!("гео: {}", short_reason(&g.detail)));
    }
    let which = if y_ok { "только YouTube (без гео)" } else { "только гео (без YouTube)" };
    ("partial", format!("{} — {}", which, note.join("; ")))
}

/// Короткая причина из detail (до первого ';' или '(' — суть без таймингов).
fn short_reason(detail: &str) -> String {
    let s = detail.split(';').next().unwrap_or(detail);
    let s = s.split('(').next().unwrap_or(s).trim();
    if s.chars().count() > 60 {
        let cut: String = s.chars().take(57).collect();
        format!("{}…", cut)
    } else {
        s.to_string()
    }
}

/// Прогрев туннеля: поллим youtube generate_204 до первого отклика (холодный
/// WG/AWG-handshake греется 10-25с). Порт стенда умер — честная причина сразу.
fn warmup_channel(port: u16) -> Probe {
    let t0 = Instant::now();
    let mut last = Probe { ok: false, detail: String::from("бюджет не стартовал") };
    while t0.elapsed() < WARMUP_BUDGET {
        if !crate::mihomo::port_alive(port) {
            return Probe {
                ok: false,
                detail: format!("порт {} закрылся после старта — тестовый mihomo умер", port),
            };
        }
        last = probe_status(port, "http://www.youtube.com/generate_204", |s| s == 204, "прогрев");
        if last.ok {
            return Probe {
                ok: true,
                detail: format!("туннель готов за {:.1}с", t0.elapsed().as_secs_f64()),
            };
        }
        std::thread::sleep(Duration::from_millis(1200));
    }
    last
}

// ---------- Тестовый стенд ----------

/// Имена всех исходящих/групп (proxy-groups[].name + proxies[].name) — для
/// валидации target'а правила (наивный split ломается на логических правилах).
fn outbound_names(v: &serde_yaml::Value) -> Vec<String> {
    let mut names = Vec::new();
    for key in ["proxy-groups", "proxies"] {
        if let Some(seq) = v.get(key).and_then(|x| x.as_sequence()) {
            for item in seq {
                if let Some(n) = item.get("name").and_then(|n| n.as_str()) {
                    names.push(n.to_string());
                }
            }
        }
    }
    names
}

/// Target одного правила mihomo; None для DIRECT/REJECT/PASS и пустых.
/// Логические правила (AND/OR/NOT) — target последний элемент.
fn extract_rule_target(rule: &str) -> Option<&str> {
    let parts: Vec<&str> = rule.split(',').map(|s| s.trim()).collect();
    let head = *parts.first()?;
    let target = if matches!(head, "AND" | "OR" | "NOT") {
        parts.last()?
    } else if head == "MATCH" {
        parts.get(1)?
    } else {
        parts.get(2)?
    };
    let t = target.trim();
    if t.is_empty() || matches!(t, "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS") {
        None
    } else {
        Some(t)
    }
}

/// Группа выхода туннеля: target MATCH-правила на настоящую группу, иначе
/// первое туннельное правило (валидация по именам групп отсекает мусор).
fn tunnel_group_of_rules(v: &serde_yaml::Value) -> Option<String> {
    let known = outbound_names(v);
    if known.is_empty() {
        return None;
    }
    let rules = v.get("rules")?.as_sequence()?;
    let strs: Vec<&str> = rules.iter().filter_map(|x| x.as_str()).collect();
    if let Some(match_rule) = strs
        .iter()
        .find(|r| r.split(',').map(str::trim).next() == Some("MATCH"))
    {
        if let Some(t) = extract_rule_target(match_rule) {
            if known.iter().any(|n| n == t) {
                return Some(t.to_string());
            }
        }
    }
    strs.iter().find_map(|r| {
        let t = extract_rule_target(r)?;
        known.iter().any(|n| n == t).then(|| t.to_string())
    })
}

/// IP-эхо и speed-пробы должны идти ЧЕРЕЗ ТУННЕЛЬ в ТЕСТОВОМ конфиге:
/// сгенерированные профили гоняют через канал только адресатов из правил,
/// остальное — MATCH,DIRECT (иначе проба страны ловит собственный IP юзера).
/// Правила препендим в начало списка; группу — из первого туннельного правила.
fn prepend_echo_rules(yaml_text: &str) -> Result<String, String> {
    let mut v: serde_yaml::Value =
        serde_yaml::from_str(yaml_text).map_err(|e| format!("тестовый конфиг не YAML: {}", e))?;
    if v.get("rules").and_then(|r| r.as_sequence()).is_none() {
        return Ok(yaml_text.to_string());
    }
    let Some(group) = tunnel_group_of_rules(&v) else {
        return Ok(yaml_text.to_string());
    };
    if let Some(seq) = v.get_mut("rules").and_then(|r| r.as_sequence_mut()) {
        for echo in [
            format!("DOMAIN,ipwho.is,{}", group),
            format!("DOMAIN,ipinfo.io,{}", group),
            format!("DOMAIN-SUFFIX,cloudflare.com,{}", group),
        ] {
            seq.insert(0, serde_yaml::Value::String(echo));
        }
    }
    serde_yaml::to_string(&v).map_err(|e| format!("тестовый конфиг не сериализуется: {}", e))
}

/// Тестовый mihomo: `-d` = data_dir (провайдеры резолвятся как в бою),
/// stdout/stderr в лог-файл (там причина, если порт не поднялся).
fn spawn_test_mihomo(
    state: &DaemonState,
    cfg: &std::path::Path,
    config: &Value,
) -> Result<crate::win::win::TreeChild, String> {
    let engine = crate::mihomo::resolve_engine(&state.data_dir, config)?;
    let log = state.data_dir.join("test").join("mihomo_test.log");
    let out = std::fs::File::create(&log)
        .map_err(|e| format!("не открыть лог {}: {}", log.display(), e))?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(&engine);
    cmd.arg("-d")
        .arg(&state.data_dir)
        .arg("-f")
        .arg(cfg)
        .current_dir(&state.data_dir)
        .stdout(std::process::Stdio::from(out))
        .stderr(std::process::Stdio::from(err));
    crate::win::win::TreeChild::spawn(&mut cmd)
        .map_err(|e| format!("Ошибка запуска mihomo: {}", e))
}

/// Хвост лога — честная причина падения тестового mihomo.
fn log_tail(path: &std::path::Path, max_lines: usize) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn wait_port(
    port: u16,
    child: &mut crate::win::win::TreeChild,
    log: &std::path::Path,
) -> Result<(), String> {
    let t0 = Instant::now();
    while t0.elapsed() < PORT_WAIT {
        if crate::mihomo::port_alive(port) {
            return Ok(());
        }
        if !child.is_alive() {
            return Err(format!(
                "тестовый mihomo умер, не подняв порт {}. Хвост лога {}:\n{}",
                port,
                log.display(),
                log_tail(log, 15)
            ));
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    Err(format!(
        "порт {} не поднялся за {:.0}с. Хвост лога {}:\n{}",
        port,
        PORT_WAIT.as_secs_f32(),
        log.display(),
        log_tail(log, 15)
    ))
}

impl DaemonState {
    /// Живой тест одного канала (`POST /api/channels/:id/test`). Активный — на
    /// его боевом порту, неактивный — тестовый mihomo на 7920 (гасится по
    /// выходу). Формат ответа — дословно desktop `channel_test_one`.
    pub fn test_channel(&self, id: &str) -> Result<Value, String> {
        let t0 = Instant::now();
        if id.contains('\\') || id.contains('/') || id.contains("..") {
            return Err(format!("Недопустимый id канала: «{}»", id));
        }
        let Some((kind, port, config)) = self.channel_meta(id) else {
            return Err(format!("канал «{}» не найден", id));
        };
        let name = self
            .registry
            .lock()
            .ok()
            .and_then(|r| {
                r.instances
                    .get(id)
                    .and_then(|i| i.get("name"))
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
            .unwrap_or_else(|| id.to_string());
        if kind == proxy_channels_core::channels::DPI {
            return Err(format!(
                "DPI-канал «{}» не тестируется через mihomo — его проверяет диагностика обхода",
                id
            ));
        }
        let active = self.is_mihomo_running(id);
        // Тестовый mihomo живёт до конца функции (Drop гасит дерево): если
        // владение отдать во вложенный блок, пробы поймают закрытый порт.
        let mut _stand: Option<crate::win::win::TreeChild> = None;
        let port = if active {
            if !crate::mihomo::port_alive(port) {
                // Честный статус, не «МЁРТВ»: канал включён, но движок не
                // отвечает — канал не тестировался вообще.
                return Ok(json!({
                    "id": id, "name": name, "status": "not_running", "active": true, "port": port,
                    "note": "боевой mihomo не отвечает — выключи и включи канал заново, потом перетестируй",
                    "elapsed": 0
                }));
            }
            port
        } else {
            if kind == proxy_channels_core::channels::PSIPHON {
                // psiphon-стенд требует aether-сайдкара — демоном не
                // поднимается; честная ошибка вместо ложного «МЁРТВ».
                return Err(format!(
                    "psiphon-канал «{}» не запущен — тестовый стенд с aether демоном не поднимается; включи канал и перетестируй",
                    id
                ));
            }
            let combat = self.profile_text(id, &kind, &config)?;
            let patched = crate::mihomo::patch_instance_yaml(&combat, TEST_MIXED_PORT, TEST_REST_PORT)?;
            let text = prepend_echo_rules(&patched)?;
            let dir = self.data_dir.join("test");
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("не создать {}: {}", dir.display(), e))?;
            let path = dir.join(format!("{}.yaml", id));
            std::fs::write(&path, &text)
                .map_err(|e| format!("не записать {}: {}", path.display(), e))?;
            let log = dir.join("mihomo_test.log");
            let mut child = spawn_test_mihomo(self, &path, &config)?;
            wait_port(TEST_MIXED_PORT, &mut child, &log)?;
            _stand = Some(child);
            TEST_MIXED_PORT
        };

        let _w = warmup_channel(port);
        // Страна нужна ПЕРЕД гео-пробой (country gate: RU/BY/... = блок).
        let (cc, _cc_probe) = probe_country(port);
        let y = probe_youtube(port);
        let g = probe_geo(port, &cc);
        let s = probe_speed(port);
        let (status, note) = verdict(&y, &g, &cc);

        Ok(json!({
            "id": id, "name": name, "status": status, "note": note,
            "active": active, "port": port, "country": cc,
            "youtube": { "ok": y.ok, "detail": y.detail },
            "geo": { "ok": g.ok, "detail": g.detail },
            "speed": { "ok": s.ok, "detail": s.detail },
            "elapsed": t0.elapsed().as_secs()
        }))
    }

    /// Тест всех каналов реестра по порядку (`POST /api/channels/test_all`).
    /// DPI пропускается (нет mihomo); ошибка одного канала — строка-ошибка в
    /// его результате, тест остальных продолжается.
    pub fn test_all(&self) -> Result<Value, String> {
        let ids: Vec<String> = {
            let reg = self
                .registry
                .lock()
                .map_err(|_| "registry lock poisoned".to_string())?;
            reg.order
                .iter()
                .filter(|id| reg.kind_of(id).as_deref() != Some(proxy_channels_core::channels::DPI))
                .cloned()
                .collect()
        };
        let mut results = Vec::new();
        for id in &ids {
            let name = self
                .registry
                .lock()
                .ok()
                .and_then(|r| {
                    r.instances
                        .get(id)
                        .and_then(|i| i.get("name"))
                        .and_then(|v| v.as_str())
                        .map(String::from)
                })
                .unwrap_or_else(|| id.clone());
            let r = match self.test_channel(id) {
                Ok(v) => v,
                Err(e) => json!({ "id": id, "name": name, "status": "dead", "error": e }),
            };
            results.push(r);
        }
        Ok(json!({ "ok": true, "results": results, "total": results.len() }))
    }
}
