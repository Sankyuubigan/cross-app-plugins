//! Мета-поиск через публичные инстансы SearXNG — порт `searxng_search.ts` 1-в-1
//! по контракту (имя тула, схема, формат вывода) и по алгоритму (каскад
//! discovery → пул → цепочка/fan-out → классификация отказов → формат).
//!
//! Реальность публичных инстансов (2026): большинство защищено PoW-капчей,
//! rate-limit, гео-блоками, отключённым JSON API. Рабочий подход: браузерные
//! заголовки на каждый запрос, HTML-парсинг (JSON почти нигде не включён),
//! ленивый пул без предварительного probe, кулдаун на забанившие инстансы,
//! кеш рабочих инстансов (`searxng_cache.json` в `data_dir`).
//!
//! Объявленные отличия от TS (не меняют результат, названы честно):
//! - дедлайн на инстанс реализован таймаутом HTTP-запроса (15 с) — в TS был
//!   ещё и внешний `withDeadline`/`Promise.race` на 20 с; при таймауте запроса
//!   внешний дедлайн не успевает сработать, поведение совпадает;
//! - фоновое обновление кандидатов (`refreshCandidatesBackground`) выполняется
//!   синхронно при устаревании — без отдельного потока (в потребителе поиск и
//!   так блокирующий);
//! - кеш результатов — общий `cache.rs` ядра (тот же `search_cache.json`), как у
//!   остальных движков, а не отдельный файл.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::Value;

use crate::http::{normalize_http_url, request, strip_tags, RequestOpts};
use crate::{cache, stats};

const SEARX_SPACE_URL: &str = "https://searx.space/data/instances.json";
const INSTANCES_YML_URL: &str =
    "https://raw.githubusercontent.com/searxng/searx-instances/master/searxinstances/instances.yml";
const NOPLAGIARISM_JSON_URL: &str =
    "https://raw.githubusercontent.com/NoPlagiarism/instances-list/master/instances/search/searx/all.json";
const DISCOVERY_TIMEOUT_MS: u64 = 15_000;
const DISCOVERY_MAX_BYTES: usize = 8 * 1024 * 1024;
const CACHE_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const CANDIDATES_TTL_MS: i64 = 12 * 60 * 60 * 1000;
const CACHE_FILE: &str = "searxng_cache.json";
const CACHE_VERSION: u32 = 2;
const SEARCH_TIMEOUT_MS: u64 = 15_000;
const MAX_CANDIDATES: usize = 30;
const MAX_POOL_CANDIDATES: usize = 100;
const MAX_ATTEMPTS: usize = 7;
const MAX_JSON_ATTEMPTS: usize = 2;
const MAX_RESULTS: usize = 8;
const MIN_POOL_SCORE: i32 = 2;
const STEP_PAUSE_MS: u64 = 700;
const COOLDOWN_MS: i64 = 5 * 60 * 1000;
const HARD_COOLDOWN_MS: i64 = 30 * 60 * 1000;

const FALLBACK_SEED: [&str; 18] = [
    "https://searx.tiekoetter.com",
    "https://sx.catgirl.cloud",
    "https://search.mdosch.de",
    "https://search.liuzj.net",
    "https://searx.party",
    "https://etsi.me",
    "https://ooglester.com",
    "https://priv.au",
    "https://searx.ro",
    "https://searxng.site",
    "https://search.mectov.my.id",
    "https://metacat.online",
    "https://nyc1.sx.ggtyler.dev",
    "https://search.080609.xyz",
    "https://search.citw.lgbt",
    "https://search.federicociro.com",
    "https://searx.neocities.org",
    "https://search.seddens.net",
];

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

/// Браузерные заголовки: без них инстансы редиректят `/search` → `/` (index).
fn browser_headers() -> Vec<(String, String)> {
    [
        ("User-Agent", UA),
        ("Referer", "https://www.google.com/"),
        (
            "sec-ch-ua",
            r#""Chromium";v="126", "Google Chrome";v="126", "Not:A-Brand";v="99""#,
        ),
        ("sec-ch-ua-mobile", "?0"),
        ("sec-ch-ua-platform", "\"Windows\""),
        ("sec-fetch-site", "cross-site"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-user", "?1"),
        ("sec-fetch-dest", "document"),
        ("Accept-Language", "ru-RU,ru;q=0.9,en;q=0.8"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Json,
    Html,
}

#[derive(Debug, Clone)]
struct Working {
    url: String,
    mode: Mode,
    last_ok_ms: i64,
}

#[derive(Debug, Default)]
struct State {
    working: Vec<Working>,
    cooldowns: HashMap<String, i64>,
    candidates: Vec<String>,
    last_discovery_ms: i64,
    poolloaded: bool,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

// ───────────────────────────── Discovery ─────────────────────────────

/// Скоринг инстанса по данным searx.space: аптайм, сеть, версия, живые движки.
pub fn score_instance(info: &Value) -> i32 {
    let mut score = 0;
    let day = info
        .get("uptime")
        .and_then(|u| u.get("uptimeDay"))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    if day >= 99.0 {
        score += 3;
    } else if day >= 95.0 {
        score += 2;
    } else if day >= 90.0 {
        score += 1;
    } else {
        return 0;
    }
    let week = info
        .get("uptime")
        .and_then(|u| u.get("uptimeWeek"))
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    if week >= 95.0 {
        score += 1;
    }

    let net = info.get("network");
    if net
        .and_then(|n| n.get("error"))
        .map(|e| !e.is_null())
        .unwrap_or(false)
    {
        return 0;
    }
    if let Some(n) = net {
        if n.get("ipv6").and_then(|v| v.as_bool()).unwrap_or(false) {
            score += 1;
        }
        if n.get("dnssec").and_then(|v| v.as_bool()).unwrap_or(false) {
            score += 1;
        }
    }

    let version = info.get("version").and_then(|v| v.as_str()).unwrap_or("");
    if let Some(caps) = Regex::new(r"^(\d+)\.(\d+)\.(\d+)").ok().and_then(|re| {
        re.captures(version).map(|c| {
            c.get(1)
                .and_then(|m| m.as_str().parse::<i64>().ok())
                .unwrap_or(0)
        })
    }) {
        if caps >= 2024 {
            score += 1;
        }
        if caps >= 2025 {
            score += 1;
        }
    }

    let mut alive = 0;
    if let Some(engines) = info.get("engines").and_then(|e| e.as_object()) {
        for want in [
            "google",
            "google web",
            "bing",
            "brave",
            "duckduckgo",
            "duckduckgo web",
        ] {
            if let Some(e) = engines.get(want) {
                let err = e.get("error_rate").and_then(|v| v.as_f64()).unwrap_or(-1.0);
                if err <= 25.0 {
                    alive += 1;
                }
            }
        }
    }
    score + alive.min(4)
}

fn get_text(url: &str, timeout_ms: u64, max_bytes: usize) -> Result<String, String> {
    let opts = RequestOpts {
        timeout_ms: Some(timeout_ms),
        max_bytes: Some(max_bytes),
        ..Default::default()
    };
    crate::search::runtime()
        .block_on(request(url, &opts))
        .map_err(|e| e.message)
        .and_then(|res| {
            if res.status != 200 {
                Err(format!("HTTP {}", res.status))
            } else {
                Ok(res.text)
            }
        })
}

fn discover_searx_space() -> Result<Vec<String>, String> {
    let text = get_text(SEARX_SPACE_URL, DISCOVERY_TIMEOUT_MS, DISCOVERY_MAX_BYTES)
        .map_err(|e| format!("searx.space {e}"))?;
    let json: Value =
        serde_json::from_str(&text).map_err(|_| "searx.space: невалидный JSON".to_string())?;
    let Some(instances) = json.get("instances").and_then(|i| i.as_object()) else {
        return Ok(Vec::new());
    };
    let mut entries: Vec<(String, i32)> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for (raw_url, info) in instances {
        let Some(url) = normalize_http_url(raw_url, None) else {
            continue;
        };
        if seen.contains(&url) {
            continue;
        }
        seen.push(url.clone());
        let score = score_instance(info);
        if score >= MIN_POOL_SCORE {
            entries.push((url.trim_end_matches('/').to_string(), score));
        }
    }
    entries.sort_by(|a, b| b.1.cmp(&a.1));
    Ok(entries
        .into_iter()
        .take(MAX_CANDIDATES)
        .map(|(u, _)| u)
        .collect())
}

/// Порт `parseInstancesYaml`: строки `https://domain: {}` и `https://domain:`.
pub fn parse_instances_yaml(text: &str) -> Vec<String> {
    let Ok(re) = Regex::new(r"^\s*https://([^\s:{}]+(?::\d+)?)\s*:\s*(?:\{\})?\s*$") else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| re.captures(line))
        .filter_map(|c| {
            c.get(1)
                .map(|m| format!("https://{}", m.as_str().trim_end_matches('/')))
        })
        .collect()
}

fn discover_instances_yml() -> Result<Vec<String>, String> {
    let text = get_text(INSTANCES_YML_URL, DISCOVERY_TIMEOUT_MS, DISCOVERY_MAX_BYTES)
        .map_err(|e| format!("instances.yml {e}"))?;
    let urls = parse_instances_yaml(&text);
    if urls.is_empty() {
        return Err("instances.yml: пусто".to_string());
    }
    Ok(urls)
}

fn discover_noplagiarism() -> Result<Vec<String>, String> {
    let text = get_text(
        NOPLAGIARISM_JSON_URL,
        DISCOVERY_TIMEOUT_MS,
        DISCOVERY_MAX_BYTES,
    )
    .map_err(|e| format!("NoPlagiarism {e}"))?;
    let json: Value =
        serde_json::from_str(&text).map_err(|_| "NoPlagiarism: невалидный JSON".to_string())?;
    let urls: Vec<String> = json
        .get("instances")
        .and_then(|i| i.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|d| {
                    let raw = format!("https://{}", d.as_str().unwrap_or("").trim());
                    normalize_http_url(&raw, None).map(|u| u.trim_end_matches('/').to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    if urls.is_empty() {
        return Err("NoPlagiarism: пусто".to_string());
    }
    Ok(urls)
}

/// Каскад discovery: searx.space → instances.yml → NoPlagiarism → seed-лист.
pub fn discover_candidates() -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut all: Vec<String> = Vec::new();
    let sources: [(&str, fn() -> Result<Vec<String>, String>); 3] = [
        ("searx.space", discover_searx_space),
        ("instances.yml", discover_instances_yml),
        ("NoPlagiarism", discover_noplagiarism),
    ];
    let mut primary: Option<&str> = None;
    for (name, source) in sources {
        let urls = match source() {
            Ok(urls) => urls,
            Err(e) => {
                log::debug!("[SEARX] discovery: {name} недоступен — {e}");
                continue;
            }
        };
        if primary.is_none() {
            primary = Some(name);
            log::debug!("[SEARX] discovery: основной источник — {name}");
        }
        let added: Vec<String> = urls.into_iter().filter(|u| !seen.contains(u)).collect();
        for url in &added {
            seen.push(url.clone());
        }
        let added_len = added.len();
        all.extend(added);
        log::debug!(
            "[SEARX] discovery: {name} → +{added_len} (всего {})",
            all.len()
        );
        if primary != Some(name) && all.len() >= MAX_POOL_CANDIDATES {
            break;
        }
    }
    let seed_added: Vec<String> = FALLBACK_SEED
        .iter()
        .map(|s| s.to_string())
        .filter(|u| !seen.contains(u))
        .collect();
    let seed_len = seed_added.len();
    all.extend(seed_added);
    log::debug!(
        "[SEARX] discovery: seed-лист → +{seed_len} (всего {})",
        all.len()
    );
    all.truncate(MAX_POOL_CANDIDATES);
    all
}

// ───────────────────────────── Pool state ─────────────────────────────

fn cache_path(dir: &Path) -> std::path::PathBuf {
    dir.join(CACHE_FILE)
}

fn load_cache(dir: &Path) -> Option<Vec<Working>> {
    let raw = std::fs::read_to_string(cache_path(dir)).ok()?;
    let json: Value = serde_json::from_str(&raw).ok()?;
    if json.get("version").and_then(|v| v.as_u64()) != Some(CACHE_VERSION as u64) {
        return None;
    }
    let working: Vec<Working> = json
        .get("working")?
        .as_array()?
        .iter()
        .filter_map(|w| {
            let url = w.get("url")?.as_str()?.to_string();
            let mode = if w.get("mode")?.as_str()? == "json" {
                Mode::Json
            } else {
                Mode::Html
            };
            let last_ok_ms = w.get("lastOkTs")?.as_i64()?;
            Some(Working {
                url,
                mode,
                last_ok_ms,
            })
        })
        .collect();
    Some(working)
}

fn save_cache(dir: &Path, working: &[Working]) {
    let payload = serde_json::json!({
        "version": CACHE_VERSION,
        "fetchedAt": now_ms(),
        "working": working
            .iter()
            .map(|w| serde_json::json!({
                "url": w.url,
                "mode": if w.mode == Mode::Json { "json" } else { "html" },
                "lastOkTs": w.last_ok_ms,
            }))
            .collect::<Vec<_>>(),
    });
    if let Some(parent) = cache_path(dir).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(&payload) {
        if let Err(e) = std::fs::write(cache_path(dir), text) {
            log::debug!("[SEARX] не удалось сохранить кеш: {e}");
        }
    }
}

fn mark_working(url: &str, mode: Mode) {
    let mut st = state().lock().expect("state lock");
    if let Some(w) = st.working.iter_mut().find(|w| w.url == url) {
        // JSON приоритетнее HTML (как в TS).
        w.mode = mode;
        w.last_ok_ms = now_ms();
    } else {
        st.working.push(Working {
            url: url.to_string(),
            mode,
            last_ok_ms: now_ms(),
        });
    }
}

fn mark_failed(url: &str, hard: bool) {
    let mut st = state().lock().expect("state lock");
    st.cooldowns.insert(
        url.to_string(),
        now_ms() + if hard { HARD_COOLDOWN_MS } else { COOLDOWN_MS },
    );
}

fn is_in_cooldown(st: &State, url: &str) -> bool {
    st.cooldowns
        .get(url)
        .map(|until| now_ms() < *until)
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
struct Attempt {
    url: String,
    mode: Option<Mode>,
}

fn build_attempt_list(st: &State) -> Vec<Attempt> {
    let mut attempts: Vec<Attempt> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let fresh = |x: &Working| now_ms() - x.last_ok_ms < CACHE_TTL_MS;

    for w in st
        .working
        .iter()
        .filter(|x| fresh(x) && x.mode == Mode::Html)
    {
        if !seen.contains(&w.url) {
            seen.push(w.url.clone());
            attempts.push(Attempt {
                url: w.url.clone(),
                mode: Some(Mode::Html),
            });
        }
    }
    for url in &st.candidates {
        if seen.contains(url) {
            continue;
        }
        seen.push(url.clone());
        attempts.push(Attempt {
            url: url.clone(),
            mode: None,
        });
    }
    for w in st
        .working
        .iter()
        .filter(|x| fresh(x) && x.mode == Mode::Json)
        .take(MAX_JSON_ATTEMPTS)
    {
        if !seen.contains(&w.url) {
            seen.push(w.url.clone());
            attempts.push(Attempt {
                url: w.url.clone(),
                mode: Some(Mode::Json),
            });
        }
    }
    attempts.retain(|a| !is_in_cooldown(st, &a.url));
    attempts
}

/// Self-healing: перезаписать пул кандидатов и вернуть новый список попыток.
///
/// Захват `state()`-лока локализован здесь, наружу уходят только owned-данные.
/// Так guard структурно не может попасть в код, вызывающий сеть: `run_chain`/`run_fanout`
/// зовут `mark_working`/`mark_failed`, которые берут `state()` повторно, а
/// `std::sync::Mutex` нереентрантен — удержание guard'а до `run_*` давало вечный дедлок
/// (инцидент: полный провал всех инстансов → ветка self-healing → зависание).
fn refresh_candidates_and_build_retry(urls: Vec<String>) -> Vec<Attempt> {
    let mut st = state().lock().expect("state lock");
    st.candidates = urls;
    st.last_discovery_ms = now_ms();
    build_attempt_list(&st)
}

fn ensure_pool(data_dir: &Path) {
    {
        let st = state().lock().expect("state lock");
        if st.poolloaded {
            return;
        }
    }
    // Диск и сеть — ВНЕ `state()`-лока: guard не удерживается во время I/O, иначе
    // первый поиск залипал бы для всех потоков на всё время discovery.
    let cached = load_cache(data_dir);
    let (need_lazy, need_refresh) = {
        let st = state().lock().expect("state lock");
        let lazy = st.candidates.is_empty();
        let refresh = !lazy && now_ms() - st.last_discovery_ms > CANDIDATES_TTL_MS;
        (lazy, refresh)
    };
    let discovered = if need_lazy || need_refresh {
        Some(discover_candidates())
    } else {
        None
    };

    let mut st = state().lock().expect("state lock");
    if st.poolloaded {
        return; // другой поток успел наполнить пул, пока шёл discovery
    }
    if let Some(cached) = cached {
        let fresh: Vec<Working> = cached
            .into_iter()
            .filter(|w| now_ms() - w.last_ok_ms < CACHE_TTL_MS)
            .collect();
        if !fresh.is_empty() {
            log::debug!("[SEARX] рабочие инстансы из кеша: {}", fresh.len());
            st.working = fresh;
        }
    }
    if let Some(urls) = discovered {
        if need_lazy {
            log::debug!("[SEARX] кандидатов для lazy-пробы: {}", urls.len());
        } else {
            // Порт `refreshCandidatesBackground`, но синхронно (см. шапку модуля).
            log::debug!("[SEARX] кандидаты обновлены: {}", urls.len());
        }
        st.candidates = urls;
        st.last_discovery_ms = now_ms();
    }
    st.poolloaded = true;
}

// ───────────────────────────── Поиск по инстансу ─────────────────────────────

#[derive(Debug, Clone, Default)]
struct SearchOptsSx {
    limit: usize,
    language: String,
    time_range: String,
    min_score: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct SxResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub source: String,
    pub engines: String,
    pub score: Option<f64>,
    pub published: String,
}

fn build_query_url(base: &str, query: &str, opts: &SearchOptsSx, json: bool) -> String {
    let mut pairs: Vec<(&str, String)> = vec![
        ("q", query.to_string()),
        ("safesearch", "0".to_string()),
        (
            "language",
            if opts.language.is_empty() {
                "all".to_string()
            } else {
                opts.language.clone()
            },
        ),
        ("categories", "general".to_string()),
    ];
    if !opts.time_range.is_empty() {
        pairs.push(("time_range", opts.time_range.clone()));
    }
    if json {
        pairs.push(("format", "json".to_string()));
    }
    let refs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    format!("{base}/search?{}", crate::http::form_urlencoded(&refs))
}

fn normalize_json_result(r: &Value) -> Option<SxResult> {
    let url = normalize_http_url(r.get("url").and_then(|v| v.as_str()).unwrap_or(""), None)?;
    let title = strip_tags(r.get("title").and_then(|v| v.as_str()).unwrap_or(""));
    if title.is_empty() {
        return None;
    }
    let source = url::Url::parse(&url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_default();
    let engines = match r.get("engines") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|e| e.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        _ => r
            .get("engine")
            .and_then(|e| e.as_str())
            .unwrap_or("")
            .to_string(),
    };
    Some(SxResult {
        title: title.chars().take(200).collect(),
        url,
        snippet: strip_tags(r.get("content").and_then(|v| v.as_str()).unwrap_or(""))
            .chars()
            .take(400)
            .collect(),
        source,
        engines,
        score: r.get("score").and_then(|v| v.as_f64()),
        published: r
            .get("publishedDate")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

/// Точная причина отказа по статусу/заголовкам/телу ответа.
pub fn classify_http_failure(
    status: u16,
    headers: &[(String, String)],
    body: &str,
) -> (String, String) {
    let header = |name: &str| -> String {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let server = header("server").to_lowercase();
    let body_lower = body.to_lowercase();
    let cf = server.contains("cloudflare")
        || body_lower.contains("cf-mitigated")
        || body_lower.contains("cf-chl")
        || body_lower.contains("challenge-platform")
        || body_lower.contains("__cf_chl_opt");
    let waf = server.contains("sucuri")
        || server.contains("incapsula")
        || server.contains("imperva")
        || server.contains("akamai")
        || body_lower.contains("sucuri")
        || body_lower.contains("incapsula");
    let retry_after = header("retry-after");
    let has_rate_headers = headers.iter().any(|(k, _)| {
        let k = k.to_lowercase();
        k.contains("ratelimit") || k.contains("rate-limit")
    });

    if status == 429 {
        return (
            "rate-limit".into(),
            if retry_after.is_empty() {
                "429 rate limit".to_string()
            } else {
                format!("429 rate limit (повторить через ~{retry_after} сек)")
            },
        );
    }
    if cf {
        return (
            "cloudflare".into(),
            if status == 200 {
                "Cloudflare challenge".into()
            } else {
                "Cloudflare блок".into()
            },
        );
    }
    if waf {
        return (
            "waf".into(),
            if status == 200 {
                "WAF-страница".into()
            } else {
                "WAF-блок".into()
            },
        );
    }
    if status == 451 {
        return ("geo".into(), "451 (гео-блок)".into());
    }
    if status == 403 {
        return ("http-403".into(), "403 запрещено".into());
    }
    if status == 401 {
        return ("http-403".into(), "401 не авторизован".into());
    }
    if status != 200 {
        return ("http".into(), format!("HTTP {status}"));
    }
    if has_rate_headers {
        return (
            "rate-limit".into(),
            "rate-limit (по заголовкам ответа)".into(),
        );
    }
    let captcha = Regex::new(
        r"(?i)captcha|challenge|аномал|unusual traffic|verify you are human|attention required",
    )
    .map(|re| re.is_match(body))
    .unwrap_or(false);
    if captcha {
        return ("captcha".into(), "капча/челлендж".into());
    }
    let token = Regex::new(r#"(?i)searxng_token|name="token""#)
        .map(|re| re.is_match(body))
        .unwrap_or(false);
    if token {
        return ("token".into(), "требует searxng_token (CSRF-флоу)".into());
    }
    ("index".into(), "страница-форма (endpoint=index)".into())
}

#[derive(Debug, Default)]
struct Payload {
    results: Vec<SxResult>,
    answers: Vec<String>,
    infoboxes: Vec<Value>,
    corrections: Vec<String>,
}

async fn search_json_async(
    base: &str,
    query: &str,
    opts: &SearchOptsSx,
) -> Result<Payload, String> {
    let mut headers = browser_headers();
    headers.push(("Accept".to_string(), "application/json".to_string()));
    let res = request(
        &build_query_url(base, query, opts, true),
        &RequestOpts {
            timeout_ms: Some(SEARCH_TIMEOUT_MS),
            headers,
            ..Default::default()
        },
    )
    .await
    .map_err(|e| e.message)?;
    if res.status != 200 {
        let (_, msg) = classify_http_failure(res.status, &res.headers, &res.text);
        return Err(msg);
    }
    let json: Value =
        serde_json::from_str(&res.text).map_err(|_| "не-JSON (JSON API выключен)".to_string())?;
    let Some(items) = json.get("results").and_then(|r| r.as_array()) else {
        return Err("нет results в ответе".to_string());
    };
    Ok(Payload {
        results: items.iter().filter_map(normalize_json_result).collect(),
        answers: json
            .get("answers")
            .and_then(|a| a.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|a| strip_tags(&crate::http::unescape_html(&a.to_string())))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        infoboxes: json
            .get("infoboxes")
            .and_then(|i| i.as_array())
            .cloned()
            .unwrap_or_default(),
        corrections: json
            .get("corrections")
            .and_then(|c| c.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|c| {
                        c.as_str()
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| c.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// Парсер HTML-результатов SearXNG (`<article class="result ..."> … </article>`).
pub fn parse_html_results(html: &str, base: &str) -> Vec<SxResult> {
    let Ok(article_re) =
        Regex::new(r#"(?is)<article\b[^>]*class="[^"]*result[^"]*"[^>]*>[\s\S]*?</article>"#)
    else {
        return Vec::new();
    };
    let Ok(link_re) =
        Regex::new(r#"(?is)<h3[^>]*>\s*<a[^>]+href="([^"]+)"[^>]*>([\s\S]*?)</a>\s*</h3>"#)
    else {
        return Vec::new();
    };
    let Ok(desc_class_re) =
        Regex::new(r#"(?is)<p[^>]*class="[^"]*content[^"]*"[^>]*>([\s\S]*?)</p>"#)
    else {
        return Vec::new();
    };
    let Ok(desc_any_re) = Regex::new(r"(?is)<p[^>]*>([\s\S]*?)</p>") else {
        return Vec::new();
    };
    let Ok(engines_re) =
        Regex::new(r#"(?is)<div class="engines">[\s\S]*?<span[^>]*>([\s\S]*?)</span>"#)
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for block in article_re.find_iter(html) {
        let block = block.as_str();
        let Some(caps) = link_re.captures(block) else {
            continue;
        };
        let href = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let url = match normalize_http_url(href, Some(&format!("{base}/"))) {
            Some(u) => u,
            None => continue,
        };
        let title = strip_tags(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
        if title.is_empty() {
            continue;
        }
        let desc = desc_class_re
            .captures(block)
            .or_else(|| desc_any_re.captures(block))
            .and_then(|c| c.get(1).map(|m| strip_tags(m.as_str())))
            .unwrap_or_default();
        let engines = engines_re
            .captures(block)
            .and_then(|c| c.get(1).map(|m| strip_tags(m.as_str())))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "html".to_string());
        let source = url::Url::parse(&url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_string()))
            .unwrap_or_default();
        out.push(SxResult {
            title: title.chars().take(200).collect(),
            url,
            snippet: desc.chars().take(400).collect(),
            source,
            engines,
            score: None,
            published: String::new(),
        });
    }
    out
}

async fn search_html_async(
    base: &str,
    query: &str,
    opts: &SearchOptsSx,
) -> Result<Payload, String> {
    let res = request(
        &build_query_url(base, query, opts, false),
        &RequestOpts {
            timeout_ms: Some(SEARCH_TIMEOUT_MS),
            headers: browser_headers(),
            ..Default::default()
        },
    )
    .await
    .map_err(|e| e.message)?;
    if res.status != 200 {
        let (_, msg) = classify_http_failure(res.status, &res.headers, &res.text);
        return Err(msg);
    }
    let endpoint_re = Regex::new(r#"name="endpoint" content="([^"]+)""#).expect("константная");
    let endpoint = endpoint_re
        .captures(&res.text)
        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
        .unwrap_or_default();
    if endpoint != "results" {
        let (_, msg) = classify_http_failure(200, &res.headers, &res.text);
        return Err(msg);
    }
    Ok(Payload {
        results: parse_html_results(&res.text, base),
        ..Default::default()
    })
}

// ───────────────────────────── Результаты ─────────────────────────────

fn dedupe_key(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        return url.to_string();
    };
    parsed.set_fragment(None);
    let keys: Vec<String> = parsed.query_pairs().map(|(k, _)| k.to_string()).collect();
    let tracking: Vec<String> = keys
        .into_iter()
        .filter(|k| {
            let lower = k.to_lowercase();
            lower.starts_with("utm_")
                || lower.starts_with("fbclid")
                || lower.starts_with("gclid")
                || lower.starts_with("yclid")
                || lower == "from"
                || lower == "ref"
                || lower == "referrer"
                || lower == "source"
                || lower.starts_with("mc_")
                || lower.starts_with("spm")
        })
        .collect();
    if !tracking.is_empty() {
        let retained: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| !tracking.contains(&k.to_string()))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        parsed.set_query(None);
        if !retained.is_empty() {
            let mut pairs = parsed.query_pairs_mut();
            for (k, v) in &retained {
                pairs.append_pair(k, v);
            }
        }
    }
    parsed.to_string().trim_end_matches('/').to_string()
}

fn dedupe(results: Vec<SxResult>) -> Vec<SxResult> {
    let mut seen: Vec<String> = Vec::new();
    results
        .into_iter()
        .filter(|r| {
            if r.url.is_empty() {
                return false;
            }
            let key = dedupe_key(&r.url);
            if seen.contains(&key) {
                return false;
            }
            seen.push(key);
            true
        })
        .collect()
}

fn is_junk_result(r: &SxResult) -> bool {
    if r.url.is_empty() {
        return true;
    }
    Regex::new(r"(?i)/(redirect|goto|out|away|click|url)\b[/?]|url=.*%3A%2F%2F")
        .map(|re| re.is_match(&r.url))
        .unwrap_or(false)
}

fn normalize_results(results: Vec<SxResult>) -> Vec<SxResult> {
    dedupe(results.into_iter().filter(|r| !is_junk_result(r)).collect())
}

fn apply_min_score(results: Vec<SxResult>, min_score: Option<f64>) -> Vec<SxResult> {
    match min_score {
        Some(min) => results
            .into_iter()
            .filter(|r| r.score.map(|s| s >= min).unwrap_or(true))
            .collect(),
        None => results,
    }
}

#[derive(Debug, Default)]
struct RunResult {
    all: Vec<SxResult>,
    failures: Vec<String>,
    used: Vec<String>,
    answers: Vec<String>,
    infoboxes: Vec<Value>,
    corrections: Vec<String>,
}

fn classify_msg(msg: &str) -> &'static str {
    let lower = msg.to_lowercase();
    if lower.contains("rate limit") || lower.contains("ratelimit") {
        return "rate-limit";
    }
    if lower.contains("cloudflare") {
        return "cloudflare";
    }
    if lower.contains("waf") {
        return "waf";
    }
    if lower.contains("капча")
        || lower.contains("challenge")
        || lower.contains("unusual")
        || lower.contains("аномал")
        || lower.contains("verify")
    {
        return "captcha";
    }
    if lower.contains("searxng_token") || lower.contains("csrf") {
        return "token";
    }
    if lower.contains("451") || lower.contains("гео-блок") {
        return "geo";
    }
    if lower.contains("403")
        || lower.contains("401")
        || lower.contains("запрещено")
        || lower.contains("авторизован")
    {
        return "http-403";
    }
    if lower.contains("http ") {
        return "http";
    }
    if lower.contains("endpoint=index") || lower.contains("страница-форма") {
        return "index";
    }
    if lower.contains("json api") || lower.contains("не-json") {
        return "json-off";
    }
    if lower.contains("таймаут")
        || lower.contains("dns")
        || lower.contains("tls")
        || lower.contains("соединение")
        || lower.contains("недоступн")
        || lower.contains("сеть")
        || lower.contains("timeout")
    {
        return "network";
    }
    "other"
}

fn is_hard_failure(msg: &str) -> bool {
    Regex::new(r"(?i)капча|challenge|403|451|unusual|аномал|WAF|Cloudflare|searxng_token")
        .map(|re| re.is_match(msg))
        .unwrap_or(false)
}

async fn call_instance_async(
    att: &Attempt,
    query: &str,
    opts: &SearchOptsSx,
) -> Result<Payload, String> {
    match att.mode {
        Some(Mode::Json) => search_json_async(&att.url, query, opts).await,
        Some(Mode::Html) => search_html_async(&att.url, query, opts).await,
        // Неизвестный инстанс — пробуем HTML (JSON у большинства выключен).
        None => search_html_async(&att.url, query, opts).await,
    }
}

fn call_instance(att: &Attempt, query: &str, opts: &SearchOptsSx) -> Result<Payload, String> {
    crate::search::runtime().block_on(call_instance_async(att, query, opts))
}

fn run_chain(attempts: &[Attempt], query: &str, opts: &SearchOptsSx, data_dir: &Path) -> RunResult {
    let mut out = RunResult::default();
    let mut reasons: HashMap<String, i32> = HashMap::new();
    let mut tried = 0usize;
    for att in attempts {
        if tried >= MAX_ATTEMPTS || out.all.len() >= opts.limit {
            break;
        }
        tried += 1;
        let started = std::time::Instant::now();
        match call_instance(att, query, opts) {
            Ok(payload) => {
                mark_working(&att.url, att.mode.unwrap_or(Mode::Html));
                if !payload.results.is_empty() {
                    stats::record_engine_call(
                        data_dir,
                        &att.url,
                        true,
                        started.elapsed().as_millis() as u64,
                        None,
                    );
                    out.used.push(att.url.clone());
                    out.all.extend(payload.results);
                    out.answers.extend(payload.answers);
                    out.infoboxes.extend(payload.infoboxes);
                    out.corrections.extend(payload.corrections);
                }
            }
            Err(msg) => {
                mark_failed(&att.url, is_hard_failure(&msg));
                let kind = classify_msg(&msg);
                *reasons.entry(kind.to_string()).or_insert(0) += 1;
                log::debug!("[SEARX] ОШИБКА {} — {msg}", att.url);
                out.failures.push(format!("{}: {msg}", att.url));
            }
        }
        if out.all.len() < opts.limit {
            std::thread::sleep(std::time::Duration::from_millis(STEP_PAUSE_MS));
        }
    }
    log::debug!(
        "[SEARX] итог: {} рез. из {tried} попыток ({} ок, {} ошибок)",
        out.all.len(),
        out.used.len(),
        out.failures.len()
    );
    out
}

fn run_fanout(
    attempts: &[Attempt],
    query: &str,
    opts: &SearchOptsSx,
    data_dir: &Path,
) -> RunResult {
    let pool: Vec<Attempt> = attempts.iter().take(MAX_ATTEMPTS).cloned().collect();
    if pool.is_empty() {
        return run_chain(attempts, query, opts, data_dir);
    }
    let results = crate::search::runtime().block_on(async {
        futures_util::future::join_all(pool.iter().map(|att| call_instance_async(att, query, opts)))
            .await
    });
    let mut out = RunResult::default();
    for (att, result) in pool.iter().zip(results.into_iter()) {
        let url = att.url.clone();
        match result {
            Ok(payload) => {
                mark_working(&url, att.mode.unwrap_or(Mode::Html));
                if !payload.results.is_empty() {
                    stats::record_engine_call(data_dir, &url, true, 0, None);
                    out.used.push(url.clone());
                    out.all.extend(payload.results);
                    out.answers.extend(payload.answers);
                    out.infoboxes.extend(payload.infoboxes);
                    out.corrections.extend(payload.corrections);
                }
            }
            Err(msg) => {
                mark_failed(&url, is_hard_failure(&msg));
                stats::record_engine_call(data_dir, &url, false, 0, Some(&msg));
                out.failures.push(format!("{url}: {msg}"));
            }
        }
    }
    out
}

fn format_infobox(infobox: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    let title = strip_tags(
        infobox
            .get("infobox")
            .or_else(|| infobox.get("title"))
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    if !title.is_empty() {
        lines.push(format!("📌 {title}"));
    }
    if let Some(content) = infobox.get("content").and_then(|v| v.as_str()) {
        lines.push(strip_tags(content));
    }
    if let Some(urls) = infobox.get("urls").and_then(|u| u.as_array()) {
        let entries: Vec<String> = urls
            .iter()
            .take(3)
            .filter_map(|u| {
                let label = strip_tags(
                    u.get("title")
                        .or_else(|| u.get("url"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                );
                let url =
                    normalize_http_url(u.get("url").and_then(|v| v.as_str()).unwrap_or(""), None)?;
                Some(format!("- {label}: {url}"))
            })
            .filter(|l| l.contains("http"))
            .collect();
        if !entries.is_empty() {
            lines.push(entries.join("\n"));
        }
    }
    lines.join("\n").chars().take(600).collect()
}

fn format_results(res: &RunResult, limit: usize, min_score: Option<f64>) -> String {
    let mut lines: Vec<String> = Vec::new();
    if !res.answers.is_empty() {
        let items: Vec<String> = res.answers.iter().map(|a| format!("- {a}")).collect();
        lines.push(format!("Прямые ответы SearXNG:\n{}", items.join("\n")));
    }
    if let Some(first) = res.infoboxes.first() {
        let boxed = format_infobox(first);
        if !boxed.is_empty() {
            lines.push(boxed);
        }
    }
    if let Some(first) = res.corrections.first() {
        lines.push(format!("Уточнение запроса: {first}"));
    }

    let deduped: Vec<SxResult> = apply_min_score(normalize_results(res.all.clone()), min_score)
        .into_iter()
        .take(limit)
        .collect();
    for (i, r) in deduped.iter().enumerate() {
        let extra = format!(
            "{}{}",
            if r.source.is_empty() {
                String::new()
            } else {
                format!(" ({})", r.source)
            },
            if r.engines.is_empty() || r.engines == "html" {
                String::new()
            } else {
                format!(" [{}]", r.engines)
            }
        );
        lines.push(format!(
            "[{}] {}{extra}\nСсылка: {}\nОписание: {}",
            i + 1,
            r.title,
            r.url,
            if r.snippet.is_empty() {
                "—"
            } else {
                &r.snippet
            }
        ));
    }
    if !res.used.is_empty() {
        lines.push(format!("\nИнстансы: {}", res.used.join(", ")));
    }
    if !res.failures.is_empty() {
        lines.push(format!(
            "\n⚠️ Инстансы с ошибками: {}",
            res.failures.join("; ")
        ));
    }
    lines.join("\n")
}

/// Публичный вход: мета-поиск через инстансы SearXNG.
/// `data_dir` — каталог кешей/статистики (у хоста `ctx.bins_dir`).
pub fn search_searxng(args: &Value, data_dir: &Path) -> Result<String, crate::SearchError> {
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if query.is_empty() {
        return Err(crate::SearchError::Input(
            "SearxngSearch: укажи 'query'.".to_string(),
        ));
    }
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .map(|v| v.clamp(3, 20) as usize)
        .unwrap_or(MAX_RESULTS);
    let opts = SearchOptsSx {
        limit,
        language: args
            .get("language")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        time_range: args
            .get("time_range")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        min_score: args.get("min_score").and_then(|v| v.as_f64()),
    };

    let explicit_instance = args
        .get("instance")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let parallel = args
        .get("parallel")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Кеш результатов — общий с движками (тот же search_cache.json).
    let mode = if !explicit_instance.is_empty() {
        "instance"
    } else if parallel {
        "fanout"
    } else {
        "chain"
    };
    let mut engines: Vec<String> = vec![mode.to_string()];
    if !opts.language.is_empty() {
        engines.push(format!("lang:{}", opts.language));
    }
    if !opts.time_range.is_empty() {
        engines.push(format!("tr:{}", opts.time_range));
    }
    if let Some(ms) = opts.min_score {
        engines.push(format!("ms:{ms}"));
    }
    let key = cache::cache_key("searxng", &engines, false, &query);
    if let Some(cached) = cache::cache_get(data_dir, &key) {
        return Ok(cached);
    }

    let res = if !explicit_instance.is_empty() {
        let Some(base) = normalize_http_url(&explicit_instance, None) else {
            return Err(crate::SearchError::Input(format!(
                "SearxngSearch: невалидный URL инстанса: {explicit_instance}"
            )));
        };
        let attempts = vec![Attempt {
            url: base.trim_end_matches('/').to_string(),
            mode: Some(Mode::Html),
        }];
        run_chain(&attempts, &query, &opts, data_dir)
    } else {
        ensure_pool(data_dir);
        let attempts = {
            let st = state().lock().expect("state lock");
            build_attempt_list(&st)
        };
        let mut out = if parallel {
            run_fanout(&attempts, &query, &opts, data_dir)
        } else {
            run_chain(&attempts, &query, &opts, data_dir)
        };
        // Self-healing: все недоступны — обновляем кандидатов и повторяем.
        if out.all.is_empty() {
            let urls = discover_candidates();
            // Лок берёт хелпер и отпускает внутри себя (см. его док-комментарий):
            // иначе guard жил бы во время run_*, а mark_working/mark_failed берут
            // state() повторно — нереентрантный Mutex = вечный дедлок.
            let retry = refresh_candidates_and_build_retry(urls);
            out = if parallel {
                run_fanout(&retry, &query, &opts, data_dir)
            } else {
                run_chain(&retry, &query, &opts, data_dir)
            };
        }
        out
    };

    if res.all.is_empty() {
        let reasons = if res.failures.is_empty() {
            "все инстансы вернули пусто".to_string()
        } else {
            res.failures.join("; ")
        };
        return Err(crate::SearchError::Network(format!(
            "Поиск не дал результатов. Причины: {reasons}"
        )));
    }

    {
        let st = state().lock().expect("state lock");
        if !st.working.is_empty() {
            save_cache(data_dir, &st.working);
        }
    }

    let out = format_results(&res, limit, opts.min_score);
    cache::cache_put(data_dir, &key, &out);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instances_yaml_lines_parsed() {
        let yaml =
            "instances:\n  https://a.test:\n  https://b.test: {}\n  http://c.test:\n  junk\n";
        assert_eq!(
            parse_instances_yaml(yaml),
            vec!["https://a.test".to_string(), "https://b.test".to_string()]
        );
    }

    #[test]
    fn html_results_parsed_from_article_blocks() {
        let html = r#"<article class="result"><h3><a href="https://e.test/x">Заголовок</a></h3>
            <p class="content">Описание <b>блока</b></p>
            <div class="engines"><span>google</span></div></article>"#;
        let results = parse_html_results(html, "https://instance.test");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Заголовок");
        assert_eq!(results[0].url, "https://e.test/x");
        assert!(results[0].snippet.contains("Описание"));
        assert_eq!(results[0].engines, "google");
    }

    #[test]
    fn html_article_without_link_is_skipped() {
        let html = "<article class=\"result\"><p>нет ссылки</p></article>";
        assert!(parse_html_results(html, "https://i.test").is_empty());
    }

    #[test]
    fn classify_429_and_403_and_cloudflare() {
        assert_eq!(classify_http_failure(429, &[], "").0, "rate-limit");
        assert_eq!(classify_http_failure(403, &[], "").0, "http-403");
        assert_eq!(classify_http_failure(451, &[], "").0, "geo");
        let cf_headers = vec![("server".to_string(), "cloudflare".to_string())];
        assert_eq!(classify_http_failure(200, &cf_headers, "").0, "cloudflare");
        assert_eq!(
            classify_http_failure(200, &[], "unusual traffic detected").0,
            "captcha"
        );
        assert_eq!(classify_http_failure(200, &[], "page with form").0, "index");
    }

    #[test]
    fn dedupe_drops_tracking_and_duplicates() {
        let results = vec![
            SxResult {
                url: "https://a.test/x?utm_source=z".into(),
                title: "A".into(),
                snippet: String::new(),
                source: String::new(),
                engines: String::new(),
                score: None,
                published: String::new(),
            },
            SxResult {
                url: "https://a.test/x".into(),
                title: "A2".into(),
                snippet: String::new(),
                source: String::new(),
                engines: String::new(),
                score: None,
                published: String::new(),
            },
        ];
        assert_eq!(normalize_results(results).len(), 1);
    }

    #[test]
    fn junk_redirect_wrappers_filtered() {
        let junk = SxResult {
            url: "https://i.test/redirect?url=https%3A%2F%2Fevil".into(),
            title: "J".into(),
            snippet: String::new(),
            source: String::new(),
            engines: String::new(),
            score: None,
            published: String::new(),
        };
        assert!(is_junk_result(&junk));
        assert!(!is_junk_result(&SxResult {
            url: "https://a.test/article".into(),
            ..junk
        }));
    }

    #[test]
    fn min_score_keeps_null_scores() {
        let with_score = |score: Option<f64>| SxResult {
            url: "https://a.test".into(),
            title: "A".into(),
            snippet: String::new(),
            source: String::new(),
            engines: String::new(),
            score,
            published: String::new(),
        };
        let results = vec![
            with_score(Some(0.9)),
            with_score(Some(0.1)),
            with_score(None),
        ];
        assert_eq!(apply_min_score(results, Some(0.5)).len(), 2);
        assert_eq!(apply_min_score(vec![with_score(None)], Some(0.5)).len(), 1);
    }

    #[test]
    fn score_instance_rewards_uptime_and_engines() {
        let good = serde_json::json!({
            "uptime": {"uptimeDay": 99.5, "uptimeWeek": 98.0},
            "network": {"ipv6": true, "dnssec": true},
            "version": "2025.1.2",
            "engines": {"google": {"error_rate": 0.0}, "bing": {"error_rate": 1.0}}
        });
        assert!(score_instance(&good) >= MIN_POOL_SCORE);
        let dead = serde_json::json!({"uptime": {"uptimeDay": 10.0}});
        assert_eq!(score_instance(&dead), 0);
        let net_error = serde_json::json!({
            "uptime": {"uptimeDay": 99.0},
            "network": {"error": "down"}
        });
        assert_eq!(score_instance(&net_error), 0);
    }

    #[test]
    fn query_url_carries_expected_params() {
        let opts = SearchOptsSx {
            limit: 8,
            language: "ru".into(),
            time_range: "week".into(),
            min_score: None,
        };
        let url = build_query_url("https://i.test", "rust tauri", &opts, true);
        assert!(url.starts_with("https://i.test/search?"));
        assert!(url.contains("q=rust+tauri"));
        assert!(url.contains("safesearch=0"));
        assert!(url.contains("language=ru"));
        assert!(url.contains("categories=general"));
        assert!(url.contains("time_range=week"));
        assert!(url.contains("format=json"));
    }

    #[test]
    fn empty_query_is_input_error() {
        let dir = std::env::temp_dir();
        let err = search_searxng(&serde_json::json!({"query": "  "}), &dir).unwrap_err();
        assert!(matches!(err, crate::SearchError::Input(_)));
    }

    /// Регресс дедлока self-healing: retry-ветка держала `state()`-лок и внутри звала
    /// `run_chain`/`run_fanout` → `mark_working`/`mark_failed` → повторный `state().lock()`.
    /// `std::sync::Mutex` нереентрантен ⇒ вечное зависание на полном провале инстансов.
    /// Проба чисто локальная (без сети) и повторяет ровно повторный захват лока после
    /// сборки списка попыток; ожидание — с таймаутом, чтобы регресс падал, а не вешал прогон.
    #[test]
    fn self_healing_retry_releases_state_lock_before_reuse() {
        let retry = refresh_candidates_and_build_retry(vec!["http://127.0.0.1:9/".to_string()]);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].url, "http://127.0.0.1:9/");
        assert!(
            state().try_lock().is_ok(),
            "state()-лок удержан после сборки retry"
        );

        let url = retry[0].url.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // Ровно то, что зовут run_chain/run_fanout: повторный захват того же лока.
            mark_working(&url, Mode::Html);
            mark_failed(&url, false);
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("повторный захват state()-лока завис: guard удержан вызывающим кодом");

        // Чистка глобального пула — проба не должна влиять на другие тесты.
        let url = retry[0].url.clone();
        let mut st = state().lock().expect("state lock");
        st.working.retain(|w| w.url != url);
        st.cooldowns.remove(&url);
    }

    #[test]
    fn format_results_layout() {
        let res = RunResult {
            all: vec![SxResult {
                title: "T".into(),
                url: "https://a.test".into(),
                snippet: "S".into(),
                source: "a.test".into(),
                engines: "google".into(),
                score: None,
                published: String::new(),
            }],
            failures: vec!["https://b.test: 429".into()],
            used: vec!["https://i.test".into()],
            answers: vec!["ответ".into()],
            infoboxes: Vec::new(),
            corrections: Vec::new(),
        };
        let out = format_results(&res, 8, None);
        assert!(out.contains("Прямые ответы SearXNG"));
        assert!(out.contains("[1] T (a.test) [google]"));
        assert!(out.contains("Ссылка: https://a.test"));
        assert!(out.contains("Инстансы: https://i.test"));
        assert!(out.contains("Инстансы с ошибками"));
    }
}
