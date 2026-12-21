//! «Кто сейчас работает в связке» — живая память исполнения связок.
//!
//! metrics отвечают «как модель работала за 7 суток вообще», а здесь —
//! правда именно про эту пользовательскую связку: какой участник прямо
//! сейчас обрабатывает запрос и какой последним отдал ответ клиенту.
//!
//! Один трекер обслуживает оба вида связок (SSOT):
//! - комбо моделей — участник [`ComboMemberRef`] (провайдер + модель);
//! - комбо релеев — шаг [`RelaySlotRef`] (слот релея).
//!
//! ## Границы (намеренно)
//!
//! - RAM-only, как карантины [`crate::app`]: перезапуск = «нет данных с
//!   запуска». История попыток уже лежит в `provider_series.json`.
//! - Read-only по отношению к маршрутизации: ни одно решение прокси отсюда
//!   не читается. Запись не может сломать запрос, пропуск записи не может
//!   изменить выбор участника.
//! - Пишется в двух точках прокси: старт попытки участника → [`Activity::begin_arc`]
//!   (гард в теле ответа снимает отметку на последнем байте или при обрыве),
//!   и воронка вердиктов связки (`Served`) → [`Activity::note_served`].

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use crate::metrics::now_ms;

/// Участник связки, у которого есть номер позиции в цепочке.
pub trait ActivityMember: Clone + PartialEq + Eq {
    /// Позиция в связке, счёт с единицы (как пишет журнал шлюза).
    fn position(&self) -> usize;
}

/// Участник комбо моделей в момент снимка: пара «провайдер + модель» + его
/// номер в цепочке на момент записи (индекс в конфиге связки может поменяться
/// правкой владельца — номер здесь исторический, как в журнале).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComboMemberRef {
    pub provider_id: String,
    pub model_id: String,
    /// Позиция в связке, счёт с единицы (как пишет журнал шлюза).
    pub position: usize,
}

impl ActivityMember for ComboMemberRef {
    fn position(&self) -> usize {
        self.position
    }
}

/// Шаг комбо релеев в момент снимка: id слота + его номер в цепочке.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelaySlotRef {
    pub slot_id: String,
    /// Позиция в цепочке, счёт с единицы.
    pub position: usize,
}

impl ActivityMember for RelaySlotRef {
    fn position(&self) -> usize {
        self.position
    }
}

/// Снимок одной связки для `GET /api/metrics` / `/api/relay/slots`.
#[derive(Debug, Clone, Default)]
pub struct ActivitySnapshot<M> {
    pub combo: String,
    /// Участники, чьи запросы прямо сейчас в работе (гард живёт в теле
    /// ответа). Параллельные запросы одной связки могут обслуживаться
    /// разными позициями — поэтому список, а не одна строка.
    pub now: Vec<M>,
    /// Участник, последним отдавшим ответ клиенту, и когда (мс эпохи).
    pub last_served: Option<(M, u64)>,
}

struct ActivityState<M> {
    /// Токен попытки → участник. Токен — монотонный номер, выданный `begin`.
    inflight: HashMap<u64, M>,
    last_served: Option<(M, u64)>,
}

impl<M> Default for ActivityState<M> {
    fn default() -> Self {
        Self {
            inflight: HashMap::new(),
            last_served: None,
        }
    }
}

/// Живая память исполнения связок. `Arc` не нужен: лежит в `Inner` рядом с
/// остальными, гард держит клон `Arc<Activity<M>>` (как `Metrics`).
pub struct Activity<M> {
    state: Mutex<HashMap<String, ActivityState<M>>>,
    next_token: std::sync::atomic::AtomicU64,
}

impl<M> Default for Activity<M> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M> Activity<M> {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
            next_token: std::sync::atomic::AtomicU64::new(1),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, ActivityState<M>>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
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

impl<M: ActivityMember> Activity<M> {
    /// Единственная точка записи «связка обслужила участник Y»: воронка
    /// вердиктов связки, ветка `Served`. Синхронная, без await.
    pub fn note_served(&self, combo: &str, member: M) {
        let mut map = self.lock();
        map.entry(combo.to_string()).or_default().last_served = Some((member, now_ms()));
    }

    /// Снимок по всем связкам, у которых есть что показать (идёт запрос или
    /// был обслуженный). Связки без событий в снимок не попадают — как
    /// провайдеры без попыток в `/api/metrics`: отсутствие честнее нуля.
    pub fn snapshot(&self) -> Vec<ActivitySnapshot<M>> {
        let map = self.lock();
        let mut out: Vec<ActivitySnapshot<M>> = map
            .iter()
            .filter(|(_, s)| !s.inflight.is_empty() || s.last_served.is_some())
            .map(|(combo, s)| {
                let mut now: Vec<M> = s.inflight.values().cloned().collect();
                now.sort_by_key(|m| m.position());
                ActivitySnapshot {
                    combo: combo.clone(),
                    now,
                    last_served: s.last_served.clone(),
                }
            })
            .collect();
        out.sort_by(|a, b| a.combo.cmp(&b.combo));
        out
    }

    /// Отметить начало обработки запроса участником. Возвращаемый гард
    /// ОБЯЗАН жить в теле ответа (или до конца попытки при отказе):
    /// `Drop` снимает отметку — в том числе при обрыве клиентом. Гард
    /// держит тот же `Arc`, что и `Inner`, поэтому переживает хендлер.
    pub fn begin_arc(self: &std::sync::Arc<Self>, combo: &str, member: M) -> ActivityAttemptGuard<M> {
        let token = self
            .next_token
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.lock()
            .entry(combo.to_string())
            .or_default()
            .inflight
            .insert(token, member);
        ActivityAttemptGuard {
            activity: std::sync::Arc::clone(self),
            combo: combo.to_string(),
            token,
        }
    }
}

/// Гард одной попытки участника: создаётся [`Activity::begin_arc`],
/// живёт в теле ответа до последнего байта; `Drop` снимает отметку
/// «в работе» — в том числе при обрыве соединения клиентом.
pub struct ActivityAttemptGuard<M> {
    activity: std::sync::Arc<Activity<M>>,
    combo: String,
    token: u64,
}

impl<M: Send + 'static> ActivityAttemptGuard<M> {
    /// Удержать гард до конца тела ответа: обёртка потока ровно как
    /// `attach_permits`/`attach_inflight` — байты не меняются и не
    /// задерживаются, при пустом гарде ответ возвращается как есть.
    pub fn attach_to(self, response: axum::response::Response) -> axum::response::Response {
        let (parts, body) = response.into_parts();
        let stream = ActivityGuardStream {
            inner: body.into_data_stream(),
            _guard: self,
        };
        axum::response::Response::from_parts(parts, axum::body::Body::from_stream(stream))
    }
}

impl<M> Drop for ActivityAttemptGuard<M> {
    fn drop(&mut self) {
        self.activity.end(&self.combo, self.token);
    }
}

/// Поток, владеющий гардом попытки: отпускает отметку при завершении/обрыве.
struct ActivityGuardStream<S, M> {
    inner: S,
    _guard: ActivityAttemptGuard<M>,
}

impl<S, E, M> futures_util::Stream for ActivityGuardStream<S, M>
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

/// Комбо моделей: участник — пара «провайдер + модель».
pub type ComboActivity = Activity<ComboMemberRef>;
pub type ComboSnapshot = ActivitySnapshot<ComboMemberRef>;
pub type ComboAttemptGuard = ActivityAttemptGuard<ComboMemberRef>;

/// Комбо релеев: участник — слот релея.
pub type RelayActivity = Activity<RelaySlotRef>;
pub type RelaySnapshot = ActivitySnapshot<RelaySlotRef>;
pub type RelayAttemptGuard = ActivityAttemptGuard<RelaySlotRef>;

impl Activity<RelaySlotRef> {
    /// Забыть слот во всех комбо: удаление/переименование слота делает его
    /// id мёртвым, и старая отметка «сейчас работает» не должна воскресать
    /// под прежним именем. Гард живой попытки после этого просто снимет
    /// уже отсутствующий токен.
    pub fn forget_slot(&self, slot_id: &str) {
        let mut map = self.lock();
        map.retain(|_, state| {
            state.inflight.retain(|_, m| m.slot_id != slot_id);
            if state
                .last_served
                .as_ref()
                .is_some_and(|(m, _)| m.slot_id == slot_id)
            {
                state.last_served = None;
            }
            !state.inflight.is_empty() || state.last_served.is_some()
        });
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

    fn slot(pos: usize) -> RelaySlotRef {
        RelaySlotRef {
            slot_id: format!("s{pos}"),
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

    #[test]
    fn relay_activity_tracks_slot_positions_independently() {
        let act = std::sync::Arc::new(RelayActivity::new());
        let guard = act.begin_arc("chain", slot(2));
        let snap = act.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].combo, "chain");
        assert_eq!(snap[0].now, vec![slot(2)]);
        act.note_served("chain", slot(2));
        let snap = act.snapshot();
        assert_eq!(snap[0].last_served.clone().expect("served").0, slot(2));
        drop(guard);
        // last_served остаётся, «в работе» пусто.
        let snap = act.snapshot();
        assert!(snap[0].now.is_empty());
        assert!(snap[0].last_served.is_some());
    }
}
