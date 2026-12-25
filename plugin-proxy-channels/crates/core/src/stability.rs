//! Учёт стабильности каналов (порт ProxyHydra `stability.rs` в чистом виде):
//! 24ч окно по часовым бакетам, строгая 204-проба, вердикт по контракту
//! `metrics_contract`. Без глобалов/тарget/проберов — хранилище передаётся
//! явно (`StabilityStore`), сеть/таймеры — забота демона.

use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;

use crate::metrics_contract::{
    CHANNEL_MIN_PROBES, CHANNEL_MIN_SPAN_SECS, CHANNEL_PROBE_LABEL, CHANNEL_PROBE_URL,
    CHANNEL_STABLE_COVERED_HOURS, WINDOW_HOURS,
};

pub const PROBE_INTERVAL_SECS: u64 = 60;
pub const PROBE_TIMEOUT_SECS: u64 = 10;
pub const SAVE_THROTTLE_SECS: u64 = 60;
const RECENT_LIMIT: usize = 10;
const EXIT_KEYS_LIMIT: usize = 32;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bucket {
    pub hour: u64,
    pub ok: u64,
    pub fail: u64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProbeSample {
    pub ts: u64,
    pub ok: bool,
    pub err: String,
    pub exit_group: String,
    pub exit_node: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct History {
    pub buckets: Vec<Bucket>,
    pub ok_total: u64,
    pub fail_total: u64,
    pub last_ok_ts: u64,
    pub last_fail_ts: u64,
    pub last_error: String,
    pub config_epoch: String,
    pub first_ts: u64,
    pub last_ts: u64,
    pub recent: VecDeque<ProbeSample>,
    /// 24ч-бакеты по выбранному выходу (selected entry MATCH-группы).
    pub by_exit: BTreeMap<String, Vec<Bucket>>,
}

/// Хранилище истории (TCP/общие ряды + отдельный UDP-ряд DPI).
#[derive(Clone, Debug, Default)]
pub struct StabilityStore {
    pub instances: BTreeMap<String, History>,
    pub udp: BTreeMap<String, History>,
}

fn hour_of(ts: u64) -> u64 {
    ts / 3600
}

/// Строгая классификация нейтральной пробы `generate_204`: успех ТОЛЬКО 204.
pub fn classify_204(status: Option<u16>) -> (bool, String) {
    match status {
        Some(204) => (true, String::new()),
        Some(code) => (false, format!("HTTP {}", code)),
        None => (false, "нет ответа".to_string()),
    }
}

fn bump_buckets(buckets: &mut Vec<Bucket>, ok: bool, ts: u64) {
    let hour = hour_of(ts);
    if let Some(b) = buckets.last_mut().filter(|b| b.hour == hour) {
        if ok {
            b.ok += 1;
        } else {
            b.fail += 1;
        }
    } else {
        buckets.push(Bucket {
            hour,
            ok: u64::from(ok),
            fail: u64::from(!ok),
        });
    }
    buckets.retain(|b| b.hour + WINDOW_HOURS > hour);
}

/// Записать событие с атрибуцией выхода (чистая функция).
pub fn apply_probe_at(
    h: &mut History,
    ok: bool,
    err: &str,
    ts: u64,
    exit_group: &str,
    exit_node: &str,
) {
    if h.first_ts == 0 {
        h.first_ts = ts;
    }
    h.last_ts = ts;
    bump_buckets(&mut h.buckets, ok, ts);
    if ok {
        h.ok_total += 1;
        h.last_ok_ts = ts;
    } else {
        h.fail_total += 1;
        h.last_fail_ts = ts;
        h.last_error = err.to_string();
    }
    h.recent.push_back(ProbeSample {
        ts,
        ok,
        err: if ok { String::new() } else { err.to_string() },
        exit_group: exit_group.to_string(),
        exit_node: exit_node.to_string(),
    });
    while h.recent.len() > RECENT_LIMIT {
        h.recent.pop_front();
    }
    if !exit_group.is_empty() {
        bump_buckets(h.by_exit.entry(exit_group.to_string()).or_default(), ok, ts);
        while h.by_exit.len() > EXIT_KEYS_LIMIT {
            let victim = h
                .by_exit
                .iter()
                .min_by_key(|(_, bs)| {
                    bs.iter()
                        .map(|b| b.fail * 1_000_000 + b.ok)
                        .sum::<u64>()
                })
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    h.by_exit.remove(&k);
                }
                None => break,
            }
        }
    }
}

/// Записать одно событие без атрибуции выхода.
pub fn apply_probe(h: &mut History, ok: bool, err: &str, ts: u64) {
    apply_probe_at(h, ok, err, ts, "", "");
}

/// Суммы по окну 24ч: (ok, fail, непустых часов).
pub fn window_stats(h: &History, now: u64) -> (u64, u64, u64) {
    let hour = hour_of(now);
    let mut ok = 0;
    let mut fail = 0;
    let mut covered = 0;
    for b in &h.buckets {
        if b.hour + WINDOW_HOURS <= hour {
            continue;
        }
        ok += b.ok;
        fail += b.fail;
        covered += 1;
    }
    (ok, fail, covered)
}

/// Длина наблюдения ТОЛЬКО по бакетам внутри текущего 24ч-окна.
pub fn window_span(h: &History, now: u64) -> u64 {
    let hour = hour_of(now);
    let oldest = h
        .buckets
        .iter()
        .filter(|b| b.hour + WINDOW_HOURS > hour)
        .map(|b| b.hour)
        .min();
    match oldest {
        Some(oh) => h.last_ts.saturating_sub(oh * 3600),
        None => 0,
    }
}

/// Вердикт по окну: процент, достаточность, тир и ярлык (SSOT — metrics_contract).
pub fn verdict(ok: u64, fail: u64, covered_hours: u64, span_secs: u64) -> Value {
    let probes = ok + fail;
    let percent = if probes == 0 {
        0.0
    } else {
        (ok as f64) * 100.0 / (probes as f64)
    };
    let sufficient = probes >= CHANNEL_MIN_PROBES && span_secs >= CHANNEL_MIN_SPAN_SECS;
    let (tier, label) = crate::metrics_contract::channel_tier(percent, covered_hours, sufficient);
    json!({
        "percent": (percent * 10.0).round() / 10.0,
        "ok": ok,
        "fail": fail,
        "probes": probes,
        "window_hours": WINDOW_HOURS,
        "covered_hours": covered_hours,
        "sufficient": sufficient,
        "tier": tier,
        "label": label,
        "min_probes": CHANNEL_MIN_PROBES,
        "probe_url": CHANNEL_PROBE_URL,
        "probe_label": CHANNEL_PROBE_LABEL,
        "stable_covered_hours": CHANNEL_STABLE_COVERED_HOURS,
    })
}

/// Блок «сейчас»: последние 10 проб.
pub fn recent_view(h: Option<&History>) -> Value {
    let Some(h) = h else {
        return json!({
            "ok": 0, "fail": 0, "total": 0, "consec_fail": 0,
            "last_ts": 0, "last_ok": false, "last_error": "",
            "last_exit_group": "", "last_exit_node": ""
        });
    };
    let mut ok = 0u64;
    let mut fail = 0u64;
    for r in &h.recent {
        if r.ok {
            ok += 1;
        } else {
            fail += 1;
        }
    }
    let mut consec = 0u64;
    for r in h.recent.iter().rev() {
        if r.ok {
            break;
        }
        consec += 1;
    }
    let last = h.recent.back();
    json!({
        "ok": ok,
        "fail": fail,
        "total": ok + fail,
        "consec_fail": consec,
        "last_ts": last.map(|r| r.ts).unwrap_or(0),
        "last_ok": last.map(|r| r.ok).unwrap_or(false),
        "last_error": last.map(|r| r.err.clone()).unwrap_or_default(),
        "last_exit_group": last.map(|r| r.exit_group.clone()).unwrap_or_default(),
        "last_exit_node": last.map(|r| r.exit_node.clone()).unwrap_or_default(),
    })
}

/// Топ-5 выходов по числу сбоев за 24ч.
pub fn exit_breakdown(h: Option<&History>, now: u64) -> Vec<Value> {
    let Some(h) = h else { return Vec::new() };
    let hour = hour_of(now);
    let mut items: Vec<(u64, f64, Value)> = h
        .by_exit
        .iter()
        .filter_map(|(exit, buckets)| {
            let mut ok = 0u64;
            let mut fail = 0u64;
            for b in buckets {
                if b.hour + WINDOW_HOURS <= hour {
                    continue;
                }
                ok += b.ok;
                fail += b.fail;
            }
            if fail == 0 {
                return None;
            }
            let total = ok + fail;
            let rate = if total == 0 {
                0.0
            } else {
                fail as f64 * 100.0 / total as f64
            };
            Some((
                fail,
                rate,
                json!({
                    "exit": exit,
                    "ok": ok,
                    "fail": fail,
                    "fail_rate": (rate * 10.0).round() / 10.0,
                }),
            ))
        })
        .collect();
    items.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    items.into_iter().take(5).map(|(_, _, v)| v).collect()
}

/// Вердикт одной серии по истории (или пустой вердикт, если истории нет).
pub fn history_verdict(h: Option<&History>, now: u64) -> Value {
    let Some(h) = h else {
        let mut v = verdict(0, 0, 0, 0);
        v["last_error"] = json!("");
        v["last_fail_ts"] = json!(0);
        v["ok_total"] = json!(0);
        v["fail_total"] = json!(0);
        return v;
    };
    let (ok, fail, covered) = window_stats(h, now);
    let span = window_span(h, now);
    let mut v = verdict(ok, fail, covered, span);
    v["last_error"] = json!(h.last_error);
    v["last_fail_ts"] = json!(h.last_fail_ts);
    v["ok_total"] = json!(h.ok_total);
    v["fail_total"] = json!(h.fail_total);
    v
}

/// Источник событий по kind ячейки.
pub fn source_for_kind(kind: &str) -> &'static str {
    match kind {
        crate::channels::PAID | crate::channels::DPI | crate::channels::COMBO => "prober",
        crate::channels::WG
        | crate::channels::WARP
        | crate::channels::AWG
        | crate::channels::PAWG
        | crate::channels::PSIPHON => "guard",
        _ => "",
    }
}

// ===================== Персистентность =====================

pub fn histories_from_json(v: &Value) -> BTreeMap<String, History> {
    let mut out = BTreeMap::new();
    let Some(map) = v.get("instances").and_then(|x| x.as_object()) else {
        return out;
    };
    for (id, h) in map {
        let mut hist = History {
            ok_total: h.get("ok_total").and_then(|x| x.as_u64()).unwrap_or(0),
            fail_total: h.get("fail_total").and_then(|x| x.as_u64()).unwrap_or(0),
            last_ok_ts: h.get("last_ok_ts").and_then(|x| x.as_u64()).unwrap_or(0),
            last_fail_ts: h.get("last_fail_ts").and_then(|x| x.as_u64()).unwrap_or(0),
            last_error: h
                .get("last_error")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            config_epoch: h
                .get("config_epoch")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            first_ts: h.get("first_ts").and_then(|x| x.as_u64()).unwrap_or(0),
            last_ts: h.get("last_ts").and_then(|x| x.as_u64()).unwrap_or(0),
            ..Default::default()
        };
        if let Some(arr) = h.get("buckets").and_then(|x| x.as_array()) {
            for b in arr {
                hist.buckets.push(Bucket {
                    hour: b.get("hour").and_then(|x| x.as_u64()).unwrap_or(0),
                    ok: b.get("ok").and_then(|x| x.as_u64()).unwrap_or(0),
                    fail: b.get("fail").and_then(|x| x.as_u64()).unwrap_or(0),
                });
            }
        }
        hist.buckets.sort_by_key(|b| b.hour);
        if let Some(arr) = h.get("recent").and_then(|x| x.as_array()) {
            for r in arr {
                hist.recent.push_back(ProbeSample {
                    ts: r.get("ts").and_then(|x| x.as_u64()).unwrap_or(0),
                    ok: r.get("ok").and_then(|x| x.as_bool()).unwrap_or(false),
                    err: r.get("err").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    exit_group: r
                        .get("exit_group")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    exit_node: r
                        .get("exit_node")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                });
            }
        }
        if let Some(map) = h.get("by_exit").and_then(|x| x.as_object()) {
            for (exit, arr) in map {
                let mut bs = Vec::new();
                if let Some(arr) = arr.as_array() {
                    for b in arr {
                        bs.push(Bucket {
                            hour: b.get("hour").and_then(|x| x.as_u64()).unwrap_or(0),
                            ok: b.get("ok").and_then(|x| x.as_u64()).unwrap_or(0),
                            fail: b.get("fail").and_then(|x| x.as_u64()).unwrap_or(0),
                        });
                    }
                }
                bs.sort_by_key(|b| b.hour);
                hist.by_exit.insert(exit.clone(), bs);
            }
        }
        out.insert(id.clone(), hist);
    }
    out
}

pub fn histories_to_json(instances: &BTreeMap<String, History>) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    for (id, h) in instances {
        let buckets: Vec<Value> = h
            .buckets
            .iter()
            .map(|b| json!({ "hour": b.hour, "ok": b.ok, "fail": b.fail }))
            .collect();
        let recent: Vec<Value> = h
            .recent
            .iter()
            .map(|r| {
                json!({
                    "ts": r.ts, "ok": r.ok, "err": r.err,
                    "exit_group": r.exit_group, "exit_node": r.exit_node
                })
            })
            .collect();
        let mut by_exit = serde_json::Map::new();
        for (exit, bs) in &h.by_exit {
            let arr: Vec<Value> = bs
                .iter()
                .map(|b| json!({ "hour": b.hour, "ok": b.ok, "fail": b.fail }))
                .collect();
            by_exit.insert(exit.clone(), json!(arr));
        }
        map.insert(
            id.clone(),
            json!({
                "buckets": buckets,
                "ok_total": h.ok_total,
                "fail_total": h.fail_total,
                "last_ok_ts": h.last_ok_ts,
                "last_fail_ts": h.last_fail_ts,
                "last_error": h.last_error,
                "config_epoch": h.config_epoch,
                "first_ts": h.first_ts,
                "last_ts": h.last_ts,
                "recent": recent,
                "by_exit": by_exit,
            }),
        );
    }
    map
}

/// Загрузка файла: битый/отсутствующий — пусто (с честным warn на битом).
pub fn load_store_from(path: &Path) -> StabilityStore {
    let Ok(text) = std::fs::read_to_string(path) else {
        return StabilityStore::default();
    };
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            log::warn!(
                "[Стабильность] {} битый ({}), история сброшена",
                path.display(),
                e
            );
            return StabilityStore::default();
        }
    };
    let instances = histories_from_json(&v);
    let udp = v
        .get("udp")
        .map(|u| histories_from_json(&json!({ "instances": u })))
        .unwrap_or_default();
    StabilityStore { instances, udp }
}

/// Байты документа версии 3 (для `.bak`-установки в daemon).
pub fn store_to_bytes(store: &StabilityStore) -> Result<Vec<u8>, String> {
    let doc = json!({
        "version": 3,
        "instances": histories_to_json(&store.instances),
        "udp": histories_to_json(&store.udp),
    });
    let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    Ok(text.into_bytes())
}

/// Атомарная запись (tmp + rename) версии 3.
pub fn save_store_to(store: &StabilityStore, path: &Path) -> Result<(), String> {
    let bytes = store_to_bytes(store)?;
    let text = String::from_utf8_lossy(&bytes).to_string();
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("каталог стабильности {}: {}", dir.display(), e))?;
        }
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("запись {}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {}", path.display(), e))
}

impl StabilityStore {
    pub fn load(path: &Path) -> Self {
        load_store_from(path)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        save_store_to(self, path)
    }

    /// Одно событие пробы с атрибуцией выхода.
    pub fn record_probe_at(
        &mut self,
        id: &str,
        ok: bool,
        err: &str,
        ts: u64,
        exit_group: &str,
        exit_node: &str,
    ) {
        let h = self.instances.entry(id.to_string()).or_default();
        apply_probe_at(h, ok, err, ts, exit_group, exit_node);
    }

    pub fn record_probe(&mut self, id: &str, ok: bool, err: &str, ts: u64) {
        self.record_probe_at(id, ok, err, ts, "", "");
    }

    /// UDP-ряд DPI (STUN): отдельно от TCP, в вердикт TCP не подмешивается.
    pub fn record_probe_udp(&mut self, id: &str, ok: bool, err: &str, ts: u64) {
        let h = self.udp.entry(id.to_string()).or_default();
        apply_probe(h, ok, err, ts);
    }

    /// Снимок стабильности ячейки для `/api/state` / `/api/stability/:id`.
    /// `kind` — kind ячейки (dpi получает второй ряд `udp`).
    pub fn snapshot(&self, id: &str, kind: &str, now: u64) -> Value {
        let h = self.instances.get(id);
        let mut v = history_verdict(h, now);
        v["source"] = json!(source_for_kind(kind));
        v["recent"] = recent_view(h);
        v["exit_breakdown"] = json!(exit_breakdown(h, now));
        if kind == crate::channels::DPI {
            let mut u = history_verdict(self.udp.get(id), now);
            u["source"] = json!("prober");
            v["udp"] = u;
        }
        v
    }

    pub fn reset(&mut self, id: &str) -> bool {
        let a = self.instances.remove(id).is_some();
        let b = self.udp.remove(id).is_some();
        a || b
    }

    pub fn reset_all(&mut self) {
        self.instances.clear();
        self.udp.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_path(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "proxy_channels_stability_{}_{}_{}",
            std::process::id(),
            tag,
            n
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.join("stability.json")
    }

    #[test]
    fn classify_204_is_strict() {
        assert_eq!(classify_204(Some(204)), (true, String::new()));
        for code in [200u16, 301, 302, 403, 451, 500, 503] {
            let (ok, err) = classify_204(Some(code));
            assert!(!ok, "HTTP {} не может быть успехом нейтральной пробы", code);
            assert_eq!(err, format!("HTTP {}", code));
        }
        let (ok, err) = classify_204(None);
        assert!(!ok);
        assert_eq!(err, "нет ответа");
    }

    #[test]
    fn verdict_requires_data_and_full_day_for_stable() {
        let v = verdict(10, 0, 1, 600);
        assert_eq!(v["label"], "наблюдаем");
        assert_eq!(v["sufficient"], false);
        let v = verdict(20, 0, 1, 600);
        assert_eq!(v["label"], "наблюдаем");
        let v = verdict(996, 4, 20, 86_400);
        assert_eq!(v["label"], "стабилен (24ч)");
        assert_eq!(v["percent"], 99.6);
        let v = verdict(996, 4, 5, 18_000);
        assert_eq!(v["tier"], "accumulating_ok");
        assert_eq!(v["label"], "пока ок (5ч/24ч)");
        assert_eq!(verdict(98, 2, 24, 86_400)["label"], "редкие сбои");
        assert_eq!(verdict(95, 5, 24, 86_400)["label"], "сбои");
        assert_eq!(verdict(80, 20, 24, 86_400)["label"], "нестабилен");
        let v = verdict(0, 0, 0, 0);
        assert_eq!(v["percent"], 0.0);
        assert_eq!(v["label"], "наблюдаем");
    }

    #[test]
    fn buckets_evict_older_than_window() {
        let mut h = History::default();
        let hour = 500_000u64;
        let t0 = hour * 3600 + 10;
        apply_probe(&mut h, true, "", t0);
        apply_probe(&mut h, false, "HTTP 403", t0 + 5);
        assert_eq!(h.buckets.len(), 1);
        assert_eq!(h.buckets[0].ok, 1);
        assert_eq!(h.buckets[0].fail, 1);
        let t1 = (hour + 25) * 3600;
        apply_probe(&mut h, true, "", t1);
        assert_eq!(h.buckets.len(), 1, "старый бакет выкинут");
        assert_eq!(h.buckets[0].hour, hour + 25);
        let (ok, fail, covered) = window_stats(&h, t1);
        assert_eq!((ok, fail, covered), (1, 0, 1));
        assert_eq!((h.ok_total, h.fail_total), (2, 1));
        assert_eq!(h.last_error, "HTTP 403");
    }

    #[test]
    fn histories_are_isolated_per_instance() {
        let mut store = StabilityStore::default();
        let t = 600_000u64 * 3600;
        store.record_probe("a", true, "", t);
        store.record_probe("b", false, "нет ответа", t);
        assert_eq!(window_stats(&store.instances["a"], t), (1, 0, 1));
        assert_eq!(window_stats(&store.instances["b"], t), (0, 1, 1));
        assert_eq!(store.instances["a"].last_error, "");
        assert_eq!(store.instances["b"].last_error, "нет ответа");
    }

    #[test]
    fn persistence_roundtrip_and_broken_file() {
        let p = temp_path("roundtrip");
        let mut store = StabilityStore::default();
        store.record_probe("inst-a", true, "", 700_000 * 3600);
        store.record_probe("inst-a", false, "HTTP 451", 700_000 * 3600 + 60);
        store.record_probe_udp("inst-dpi", true, "", 700_000 * 3600);
        store.record_probe_udp("inst-dpi", false, "STUN timeout", 700_000 * 3600 + 60);
        store.save(&p).expect("save");
        let loaded = StabilityStore::load(&p);
        let h2 = loaded.instances.get("inst-a").expect("запись на месте");
        assert_eq!((h2.ok_total, h2.fail_total), (1, 1));
        assert_eq!(h2.buckets.len(), 1);
        assert_eq!(h2.last_error, "HTTP 451");
        assert_eq!(h2.first_ts, 700_000 * 3600);
        let u2 = loaded.udp.get("inst-dpi").expect("UDP-ряд на месте");
        assert_eq!((u2.ok_total, u2.fail_total), (1, 1));
        assert_eq!(u2.last_error, "STUN timeout");

        std::fs::write(&p, "{ это не json").expect("write garbage");
        let broken = StabilityStore::load(&p);
        assert!(broken.instances.is_empty() && broken.udp.is_empty());
        let missing = p.with_file_name("nope.json");
        let empty = StabilityStore::load(&missing);
        assert!(empty.instances.is_empty() && empty.udp.is_empty());
    }

    #[test]
    fn window_span_ignores_buckets_outside_window() {
        let now = 800_000 * 3600 + 120;
        let mut h = History::default();
        h.buckets.push(Bucket {
            hour: hour_of(now) - 30,
            ok: 50,
            fail: 0,
        });
        h.buckets.push(Bucket {
            hour: hour_of(now),
            ok: 20,
            fail: 0,
        });
        h.last_ts = now;
        let (ok, fail, covered) = window_stats(&h, now);
        assert_eq!((ok, fail, covered), (20, 0, 1));
        let span = window_span(&h, now);
        assert!(span < CHANNEL_MIN_SPAN_SECS, "старый бакет не должен давать span суток: {}", span);
        let v = history_verdict(Some(&h), now);
        assert_eq!(v["sufficient"], false);
    }

    #[test]
    fn recent_and_exit_breakdown_are_attributed() {
        let now = 900_000 * 3600 + 300;
        let mut h = History::default();
        for i in 0..12 {
            let ts = now - (12 - i) * 60;
            let (ok, g) = if i < 2 { (true, "EE ⭐️") } else { (false, "CZ 🚀") };
            apply_probe_at(&mut h, ok, if ok { "" } else { "HTTP 500" }, ts, g, "node-x");
        }
        let r = recent_view(Some(&h));
        assert_eq!(r["total"], 10, "храним только последние 10 проб");
        assert_eq!(r["fail"], 10);
        assert_eq!(r["consec_fail"], 10);
        assert_eq!(r["last_exit_group"], "CZ 🚀");
        let br = exit_breakdown(Some(&h), now);
        assert_eq!(br.len(), 1);
        assert_eq!(br[0]["exit"], "CZ 🚀");
        assert_eq!(br[0]["fail"], 10);
        assert_eq!(br[0]["ok"], 0);
    }

    #[test]
    fn load_v2_without_recent_or_by_exit_is_safe() {
        let v = json!({
            "version": 2,
            "instances": {
                "paid-1": {
                    "buckets": [{"hour": 100, "ok": 5, "fail": 1}],
                    "ok_total": 5, "fail_total": 1, "last_ok_ts": 100,
                    "last_fail_ts": 101, "last_error": "x", "config_epoch": "",
                    "first_ts": 100, "last_ts": 101
                }
            },
            "udp": {}
        });
        let loaded = StabilityStore {
            instances: histories_from_json(&v),
            udp: BTreeMap::new(),
        };
        let h = loaded.instances.get("paid-1").expect("loaded");
        assert_eq!(h.recent.len(), 0);
        assert!(h.by_exit.is_empty());
        assert_eq!(h.buckets.len(), 1);
    }

    #[test]
    fn snapshot_kind_source_and_udp_series() {
        let now = 1_000_000 * 3600 + 10;
        let mut store = StabilityStore::default();
        store.record_probe("dpi", true, "", now);
        store.record_probe_udp("dpi", false, "STUN timeout", now);
        let snap = store.snapshot("dpi", crate::channels::DPI, now);
        assert_eq!(snap["source"], "prober");
        assert_eq!(snap["udp"]["fail"], 1);
        let combo = store.snapshot("combo", crate::channels::COMBO, now);
        assert_eq!(combo["source"], "prober");
        assert!(combo.get("udp").is_none());
        let wg = store.snapshot("wg", crate::channels::WG, now);
        assert_eq!(wg["source"], "guard");
        let unknown = store.snapshot("x", "nope", now);
        assert_eq!(unknown["source"], "");
    }

    #[test]
    fn reset_clears_both_series() {
        let mut store = StabilityStore::default();
        store.record_probe("dpi", true, "", 1000);
        store.record_probe_udp("dpi", true, "", 1000);
        assert!(store.reset("dpi"));
        assert!(!store.reset("dpi"));
        assert!(store.instances.is_empty() && store.udp.is_empty());
    }
}
