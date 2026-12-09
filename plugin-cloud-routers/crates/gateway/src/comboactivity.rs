//! «Кто сейчас работает в комбо» — живая память исполнения связок.
//!
//! metrics отвечают «как модель работала за 7 суток вообще», а здесь —
//! правда именно про эту пользовательскую связку: какой участник прямо
//! сейчас обрабатывает запрос и какой последним отдал ответ клиенту
//! (дашборд, вкладка «Комбо»).
//!
//! ## Границы (намеренно)
//!
//! - RAM-only, как карантины [`crate::app`]: перезапуск = «нет данных с
//!   запуска». История попыток уже лежит в `provider_series.json`.
//! - Read-only по отношению к маршрутизации: ни одно решение прокси отсюда
//!   не читается. Запись не может сломать запрос, пропуск записи не может
//!   изменить выбор участника.
//! - Пишется в двух точках прокси: старт попытки участника → [`ComboActivity::begin`]
//!   (гард в теле ответа снимает отметку на последнем байте или при обрыве),
//!   и воронка вердиктов связки (`Served`) → [`ComboActivity::note_served`].

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use crate::metrics::now_ms;

/// Участник связки в момент снимка: пара «провайдер + модель» + его номер
/// в цепочке на момент записи (индекс в конфиге связки может поменяться
/// правкой владельца — номер здесь исторический, как в журнале).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComboMemberRef {
    pub provider_id: String,
    pub model_id: String,
    /// Позиция в связке, счёт с единицы (как пишет журнал шлюза).
    pub position: usize,
}

/// Снимок одного комбо для `GET /api/metrics`.
#[derive(Debug, Clone, Default)]
pub struct ComboSnapshot {
    pub combo: String,
    /// Участники, чьи запросы прямо сейчас в работе (гард живёт в теле
    /// ответа). Параллельные запросы одного комбо могут обслуживаться
    /// разными позициями — поэтому список, а не одна строка.
    pub now: Vec<ComboMemberRef>,
    /// Участник, последним отдавшим ответ клиенту, и когда (мс эпохи).
    pub last_served: Option<(ComboMemberRef, u64)>,
}

#[derive(Default)]
struct ComboState {
    /// Токен попытки → участник. Токен — монотонный номер, выданный `begin`.
    inflight: HashMap<u64, ComboMemberRef>,
    last_served: Option<(ComboMemberRef, u64)>,
}

/// Живая память исполнения связок. `Arc` не нужен: лежит в `Inner` рядом с
/// остальными, гард держит клон `Arc<ComboActivity>` (как `Metrics`).
pub struct ComboActivity {
    state: Mutex<HashMap<String, ComboState>>,
    next_token: std::sync::atomic::AtomicU64,
}

impl Default for ComboActivity {
    fn default() -> Self {
        Self::new()
    }
}

impl ComboActivity {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
            next_token: std::sync::atomic::AtomicU64::new(1),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, ComboState>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Единственная точка записи «комбо обслужил участник Y»: воронка
    /// вердиктов связки, ветка `Served`. Синхронная, без await.
    pub fn note_served(&self, combo: &str, member: ComboMemberRef) {
        let mut map = self.lock();
        map.entry(combo.to_string()).or_default().last_served = Some((member, now_ms()));
    }

    /// Снимок по всем комбо, у которых есть что показать (идёт запрос или
    /// был обслуженный). Комбо без событий в снимок не попадают — как
    /// провайдеры без попыток в `/api/metrics`: отсутствие честнее нуля.
    pub fn snapshot(&self) -> Vec<ComboSnapshot> {
        let map = self.lock();
        let mut out: Vec<ComboSnapshot> = map
            .iter()
            .filter(|(_, s)| !s.inflight.is_empty() || s.last_served.is_some())
            .map(|(combo, s)| {
                let mut now: Vec<ComboMemberRef> = s.inflight.values().cloned().collect();
                now.sort_by_key(|m| m.position);
                ComboSnapshot {
                    combo: combo.clone(),
                    now,
                    last_served: s.last_served.clone(),
                }
            })
            .collect();
        out.sort_by(|a, b| a.combo.cmp(&b.combo));
        out
    }

    fn end(&self, combo: &str, token: u64) {
        let mut map = self.lock();
        if let Some(s) = map.get_mut(combo) {
            s.inflight.remove(&token);
            // Пустое состояние не держим: снимок начнётся заново со
            // следующего события (неактуальный last_served не воскрешаем).
            if s.inflight.is_empty() && s.last_served.is_none() {
                map.remove(combo);
            }
        }
    }
}

/// Гард одной попытки участника: создаётся [`ComboActivity::begin_arc`],
/// живёт в теле ответа до последнего байта; `Drop` снимает отметку
/// «в работе» — в том числе при обрыве соединения клиентом.
pub struct ComboAttemptGuard {
    activity: std::sync::Arc<ComboActivity>,
    combo: String,
    token: u64,
}

impl ComboAttemptGuard {
    /// Удержать гард до конца тела ответа: обёртка потока ровно как
    /// `attach_permits`/`attach_inflight` — байты не меняются и не
    /// задерживаются, при пустом гарде ответ возвращается как есть.
    pub fn attach_to(self, response: axum::response::Response) -> axum::response::Response {
        let (parts, body) = response.into_parts();
        let stream = ComboGuardStream {
            inner: body.into_data_stream(),
            _guard: self,
        };
        axum::response::Response::from_parts(parts, axum::body::Body::from_stream(stream))
    }
}

impl Drop for ComboAttemptGuard {
    fn drop(&mut self) {
        self.activity.end(&self.combo, self.token);
    }
}

/// Поток, владеющий гардом попытки: отпускает отметку при завершении/обрыве.
struct ComboGuardStream<S> {
    inner: S,
    _guard: ComboAttemptGuard,
}

impl<S, E> futures_util::Stream for ComboGuardStream<S>
where
    S: futures_util::Stream<Item = Result<axum::body::Bytes, E>> + Unpin,
{
    type Item = Result<axum::body::Bytes, E>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_next(cx)
    }
}

impl ComboActivity {
    /// Отметить начало обработки запроса участником. Возвращаемый гард
    /// ОБЯЗАН жить в теле ответа (или до конца попытки при отказе):
    /// `Drop` снимает отметку — в том числе при обрыве клиентом. Гард
    /// держит тот же `Arc`, что и `Inner`, поэтому переживает хендлер.
    pub fn begin_arc(
        self: &std::sync::Arc<Self>,
        combo: &str,
        member: ComboMemberRef,
    ) -> ComboAttemptGuard {
        let token = self
            .next_token
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.lock()
            .entry(combo.to_string())
            .or_default()
            .inflight
            .insert(token, member);
        ComboAttemptGuard {
            activity: std::sync::Arc::clone(self),
            combo: combo.to_string(),
            token,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(pos: usize) -> ComboMemberRef {
        ComboMemberRef {
            provider_id: format!("p{pos}"),
            model_id: format!("m{pos}"),
            position: pos,
        }
    }

    #[test]
    fn begin_marks_now_and_drop_clears_it() {
        let act = std::sync::Arc::new(ComboActivity::new());
        let snap0 = act.snapshot();
        assert!(snap0.is_empty(), "пустая память — пустой снимок");

        let guard = act.begin_arc("c1", member(2));
        let snap = act.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].combo, "c1");
        assert_eq!(snap[0].now, vec![member(2)], "позиция 2 в работе");
        assert_eq!(snap[0].last_served, None);

        drop(guard);
        assert!(
            act.snapshot().is_empty(),
            "гард снял отметку — комбо снова в снимке нет"
        );
    }

    #[test]
    fn note_served_is_remembered_after_guard_drop() {
        let act = std::sync::Arc::new(ComboActivity::new());
        let before = now_ms();
        act.note_served("c1", member(1));
        let snap = act.snapshot();
        assert_eq!(snap.len(), 1);
        let (m, at_ms) = snap[0].last_served.clone().expect("served записан");
        assert_eq!(m, member(1));
        assert!(at_ms >= before && at_ms <= now_ms(), "at_ms={at_ms}");
        assert!(snap[0].now.is_empty());
    }

    #[test]
    fn parallel_attempts_of_one_combo_are_all_listed_sorted_by_position() {
        let act = std::sync::Arc::new(ComboActivity::new());
        let _g2 = act.begin_arc("c1", member(2));
        let _g1 = act.begin_arc("c1", member(1));
        let _g_other = act.begin_arc("c2", member(3));
        let snap = act.snapshot();
        assert_eq!(snap.len(), 2);
        let c1 = snap.iter().find(|s| s.combo == "c1").expect("c1");
        assert_eq!(c1.now, vec![member(1), member(2)], "сортировка по позиции");
    }

    #[test]
    fn guard_drop_after_client_abort_does_not_leave_stale_now() {
        // Сценарий обрыва: гард умирал вместе с телом — отметка снята,
        // «сейчас работает» не залипает навсегда.
        let act = std::sync::Arc::new(ComboActivity::new());
        {
            let _guard = act.begin_arc("c1", member(1));
            assert_eq!(act.snapshot()[0].now.len(), 1);
        }
        assert!(act.snapshot().is_empty());
    }
}
