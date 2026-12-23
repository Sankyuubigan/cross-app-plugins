//! Здоровье МАРШРУТА (транспорт до апстрима): прокси/релей/direct-канал.
//!
//! ## Зачем
//!
//! Инцидент SOCKS-eof (14.12.2026): массовый `tls handshake eof` через общий
//! SOCKS5 валил каждый участник связки в `ProviderTransient` → каскадный
//! карантин до 300 с, хотя транспорт уже ожил. Прямой (Sole) путь при этом
//! работал, потому что [`MemberHealth`] не смотрит. Маршрутный сбой — это
//! факт про канал, а не про участника: его нельзя размазывать карантином по
//! участникам.
//!
//! ## Механика (ТЗ спеца 11-ответ.md §A)
//!
//! - Маршрут Healthy: помним транспортные отказы разных провайдеров за окно
//!   30 с. ОДИН провайдер по транспорту ≠ Degraded (это его проблема, а не
//!   канала): участник получает только короткий `MemberFailure::Transport`.
//! - ≥2 РАЗНЫХ провайдера подряд по транспорту на маршруте за 30 с без
//!   HTTP-ответов → Degraded на 15 с (потолок backoff 15→20→30 с при
//!   повторных пробах). В Degraded участники НЕ накручивают MemberHealth —
//!   их пропускают без записи, маршрут либо пропускает ровно одну
//!   half-open пробу, либо отдаёт быстрый 503.
//! - ЛЮБОЙ HTTP-ответ (200/4xx/5xx) на маршруте: fails сброшены,
//!   Degraded→Healthy, host_info «маршрут ожил», транспортные карантины
//!   затронутых провайдеров сняты (`clear_transport_for`).
//!
//! Состояние RAM-only, как карантины: переживать перезапуск маршруту не нужно.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Окно, за которое ≥2 разных провайдера по транспорту означают болезнь маршрута.
const WINDOW: Duration = Duration::from_secs(30);
/// Порог разных провайдеров за окно для Degraded.
const DEGRADE_PROVIDERS: usize = 2;
/// Базовая пауза Degraded; повторные провальные пробы удлиняют до потолка.
const BASE_BACKOFF: Duration = Duration::from_secs(15);
/// Потолок backoff Degraded (15→20→30).
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Что разрешено вызывающему перед запросом на маршруте.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbePermit {
    /// Маршрут здоров — идти штатно.
    Allowed,
    /// Маршрут Degraded и пауза ещё не истекла: ждать до этого момента.
    WaitUntil(Instant),
    /// Маршрут Degraded, но проба уже идёт у другого запроса.
    Probing,
}

/// Запись о деградации маршрута (Degraded).
struct Degraded {
    until: Instant,
    streak: u32,
    last_reason: String,
    probing: bool,
    providers_on_route: HashSet<String>,
    /// Деградация вызвана отказом платформы релея (RelayDown), а не
    /// транспортным отказом: пауза 60/120 с, снимается любым HTTP-ответом
    /// с живым воркером.
    relay_platform: bool,
}

/// Состояние одного маршрута.
#[derive(Default)]
struct RouteState {
    /// Транспортные отказы провайдеров в окне (provider_id → момент).
    recent_transport_fails: HashMap<String, Instant>,
    degraded: Option<Degraded>,
}

/// RAM-only здоровье маршрутов. Ключ маршрута — единый с TokenHarborPacer:
/// `proxy:<url>` | `relay:<id>` | `direct` (см. [`route_key_for`]).
#[derive(Default)]
pub struct RouteHealth {
    routes: Mutex<HashMap<String, RouteState>>,
}

/// RAII half-open проба: если запрос пробы не завершился вызовом
/// `note_success`/`note_transport_error` (обрыв, отмена, паника пути),
/// Drop обязан сбросить `probing`, иначе маршрут завис бы в Probing навсегда.
pub struct ProbeGuard {
    health: Arc<RouteHealth>,
    route: String,
    settled: bool,
}

impl ProbeGuard {
    /// Ключ маршрута пробы (для лога/отметок вызывающего).
    pub fn route(&self) -> &str {
        &self.route
    }

    /// Освободить пробу БЕЗ settle: Drop-семантика (probing=false), но явно и
    /// по владению — вызывающий wrapper отдаёт guard сюда, когда исход не
    /// относится к маршруту (нет обращения к апстриму). Обычный Drop того же
    /// guard'а после этого молчит (`settled=true`).
    pub fn release(mut self) {
        self.settled = true;
        let mut routes = self.health.routes.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(state) = routes.get_mut(&self.route) {
            if let Some(d) = state.degraded.as_mut() {
                d.probing = false;
            }
        }
    }

    /// Проба завершена HTTP-ответом: маршрут ожил. Возвращает исход —
    /// вызывающий обязан залогировать оживление и снять Transport-карантины.
    pub fn settle_success(mut self) -> Option<RouteRecovered> {
        self.settled = true;
        // Непосредственно очищаем вместо Drop-пути: Drop видит settled и молчит.
        self.health.note_success_inner(&self.route, None)
    }

    /// Проба завершена транспортным отказом: пауза продлевается.
    pub fn settle_transport_error(mut self, provider_id: &str, reason: &str) {
        self.settled = true;
        self.health
            .note_transport_error_inner(&self.route, provider_id, reason, true);
    }
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut routes = self.health.routes.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(state) = routes.get_mut(&self.route) {
            if let Some(d) = state.degraded.as_mut() {
                if d.probing {
                    d.probing = false;
                }
            }
        }
    }
}

/// Исход `note_success`: вызывающему нужно залогировать и снять карантины.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteRecovered {
    /// Маршрут был Degraded и только что ожил.
    pub was_degraded: bool,
    /// Провайдеры, чьи транспортные записи на маршруте сняты (для лога).
    pub affected_providers: Vec<String>,
}

impl RouteHealth {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Прунинг окна: записи старше WINDOW не считаются.
    fn prune(state: &mut RouteState, now: Instant) {
        state
            .recent_transport_fails
            .retain(|_, at| now.saturating_duration_since(*at) <= WINDOW);
    }

    /// Длина паузы Degraded по streak провальных проб (15→20→30, потолок MAX).
    fn backoff(streak: u32) -> Duration {
        let secs = match streak {
            0 | 1 => BASE_BACKOFF.as_secs(),
            2 => 20,
            _ => MAX_BACKOFF.as_secs(),
        };
        Duration::from_secs(secs).min(MAX_BACKOFF)
    }

    /// Пауза Degraded по отказу платформы релея: первый отказ — 60 с,
    /// повторные провальные пробы — 120 с.
    fn relay_backoff(streak: u32) -> Duration {
        if streak <= 1 {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(120)
        }
    }

    /// Разрешение перед запросом на маршруте.
    pub fn probe_permit(&self, route: &str) -> ProbePermit {
        let now = Instant::now();
        let routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        let Some(state) = routes.get(route) else {
            return ProbePermit::Allowed;
        };
        match &state.degraded {
            None => ProbePermit::Allowed,
            Some(d) => {
                if now < d.until {
                    ProbePermit::WaitUntil(d.until)
                } else if d.probing {
                    ProbePermit::Probing
                } else {
                    ProbePermit::Allowed
                }
            }
        }
    }

    /// Захватить единственную half-open пробу. `Some(guard)` — проба ваша;
    /// `None` — маршрут здоров (проба не нужна), деградирован с живой пробой
    /// или пауза ещё идёт. Guard обязан жить до конца запроса пробы.
    pub fn try_acquire_probe(self: &Arc<Self>, route: &str) -> Option<ProbeGuard> {
        let now = Instant::now();
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        let state = routes.entry(route.to_string()).or_default();
        let d = state.degraded.as_mut()?;
        if now < d.until || d.probing {
            return None;
        }
        d.probing = true;
        Some(ProbeGuard {
            health: Arc::clone(self),
            route: route.to_string(),
            settled: false,
        })
    }

    /// Любой HTTP-ответ на маршруте: маршрут жив.
    ///
    /// Возвращает `RouteRecovered`, если маршрут был Degraded (для host_info
    /// «маршрут ожил»); в Healthy — сброс окна без события.
    pub fn note_success(&self, route: &str) -> Option<RouteRecovered> {
        self.note_success_inner(route, None)
    }

    fn note_success_inner(
        &self,
        route: &str,
        only_provider: Option<&str>,
    ) -> Option<RouteRecovered> {
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        let state = routes.entry(route.to_string()).or_default();
        let affected: Vec<String> = state.recent_transport_fails.keys().cloned().collect();
        state.recent_transport_fails.clear();
        let _ = only_provider;
        match state.degraded.take() {
            Some(d) => {
                // Снимаем транспортные карантины ВСЕМ, кто «сидел» на маршруте:
                // и недавно упавшим (окно), и тем, кто деградировал маршрут
                // раньше. Без объединения провайдер, давший первый отказ в
                // cascade-инциденте, своё Transport-запись не снимет.
                let mut all: Vec<String> = affected;
                for p in d.providers_on_route {
                    if !all.contains(&p) {
                        all.push(p);
                    }
                }
                Some(RouteRecovered {
                    was_degraded: true,
                    affected_providers: all,
                })
            }
            None => None,
        }
    }

    /// Транспортный отказ до HTTP на маршруте от провайдера.
    ///
    /// Возвращает `true`, если маршрут этим отказом ушёл в Degraded (или уже
    /// был): вызывающий НЕ ставит участнику MemberHealth-эскалацию.
    pub fn note_transport_error(&self, route: &str, provider_id: &str, reason: &str) -> bool {
        self.note_transport_error_inner(route, provider_id, reason, false)
    }

    fn note_transport_error_inner(
        &self,
        route: &str,
        provider_id: &str,
        reason: &str,
        from_probe: bool,
    ) -> bool {
        let now = Instant::now();
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        let state = routes.entry(route.to_string()).or_default();
        Self::prune(state, now);
        state
            .recent_transport_fails
            .insert(provider_id.to_string(), now);

        if let Some(d) = state.degraded.as_mut() {
            d.last_reason = reason.to_string();
            // Уже Degraded: пробный отказ удлиняет паузу; обычный отказ в
            // паузу не вмешивается (пробу ведёт другой запрос).
            if from_probe {
                d.probing = false;
                d.streak = d.streak.saturating_add(1);
                d.until = now
                    + if d.relay_platform {
                        Self::relay_backoff(d.streak)
                    } else {
                        Self::backoff(d.streak)
                    };
                d.providers_on_route.insert(provider_id.to_string());
            }
            return true;
        }

        if from_probe {
            // Проба без Degraded-записи (успешный settle уже снял её и другой
            // probe взял guard): трактуем как обычный отказ ниже.
        }

        if state.recent_transport_fails.len() >= DEGRADE_PROVIDERS {
            let providers: HashSet<String> = state.recent_transport_fails.keys().cloned().collect();
            state.degraded = Some(Degraded {
                until: now + Self::backoff(1),
                streak: 1,
                last_reason: reason.to_string(),
                probing: false,
                providers_on_route: providers,
                relay_platform: false,
            });
            state.recent_transport_fails.clear();
            return true;
        }
        false
    }

    /// Отказ самой платформы релея (RelayDown): одного факта достаточно для
    /// немедленной Degraded-паузы маршрута-слота — 60 с, при повторной пробе
    /// 120 с. Другие ключи/провайдеры через тот же слот не долбятся в мёртвую
    /// платформу; healthy-слоты комбо продолжают работать.
    pub fn note_relay_platform_down(&self, route: &str, provider_id: &str, reason: &str) {
        let now = Instant::now();
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        let state = routes.entry(route.to_string()).or_default();
        state
            .recent_transport_fails
            .insert(provider_id.to_string(), now);
        if let Some(d) = state.degraded.as_mut() {
            d.last_reason = reason.to_string();
            d.streak = d.streak.saturating_add(1);
            d.until = now + Self::relay_backoff(d.streak);
            d.providers_on_route.insert(provider_id.to_string());
            d.relay_platform = true;
            d.probing = false;
            return;
        }
        let mut providers = HashSet::new();
        providers.insert(provider_id.to_string());
        state.degraded = Some(Degraded {
            until: now + Self::relay_backoff(1),
            streak: 1,
            last_reason: reason.to_string(),
            probing: false,
            providers_on_route: providers,
            relay_platform: true,
        });
        state.recent_transport_fails.clear();
    }

    /// Полностью забыть маршрут (удаление слота/прокси из конфига): снимает
    /// Degraded и окно отказов, чтобы ключ удалённого слота не воскрес.
    pub fn clear_route(&self, route: &str) {
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        routes.remove(route);
    }

    /// Тестовый хук: сделать паузу Degraded истёкшей, не ожидая реальные
    /// 15–120 секунд. Нужен интеграционным тестам half-open пробы.
    #[cfg(test)]
    pub(crate) fn expire_degraded_for_test(&self, route: &str) {
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(d) = routes.get_mut(route).and_then(|s| s.degraded.as_mut()) {
            d.until = Instant::now() - Duration::from_secs(1);
            d.probing = false;
        }
    }

    /// Снять транспортные записи конкретных провайдеров на маршруте (при
    /// удалении/отвязке провайдера). Сама Degraded-запись остаётся: маршрут
    /// всё ещё может быть болен для остальных.
    pub fn clear_providers(&self, route: &str, providers: &[String]) {
        if providers.is_empty() {
            return;
        }
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(state) = routes.get_mut(route) {
            for p in providers {
                state.recent_transport_fails.remove(p);
                if let Some(d) = state.degraded.as_mut() {
                    d.providers_on_route.remove(p);
                }
            }
        }
    }

    /// Снимок всех Degraded-маршрутов из заданного списка ключей: (ключ,
    /// остаток паузы, причина). Для UI/metrics — какие слоты сейчас мертвы.
    pub fn snapshot_degraded_for_keys(&self, keys: &[String]) -> Vec<(String, Duration, String)> {
        let now = Instant::now();
        let routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        keys.iter()
            .filter_map(|key| {
                let d = routes.get(key)?.degraded.as_ref()?;
                Some((
                    key.clone(),
                    d.until.saturating_duration_since(now),
                    d.last_reason.clone(),
                ))
            })
            .collect()
    }

    /// Текущая деградация маршрута: (остаток паузы, последняя причина).
    pub fn degraded_info(&self, route: &str) -> Option<(Duration, String)> {
        let now = Instant::now();
        let routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        let d = routes.get(route)?.degraded.as_ref()?;
        Some((
            d.until.saturating_duration_since(now),
            d.last_reason.clone(),
        ))
    }

    /// Маршрут прямо сейчас Degraded (пауза или проба).
    pub fn is_degraded(&self, route: &str) -> bool {
        let routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        routes
            .get(route)
            .and_then(|s| s.degraded.as_ref())
            .is_some()
    }

    /// Захватить маршрут перед попыткой по единому правилу: Healthy →
    /// `Ready(None)`, Degraded в паузе/чужой пробе → `Degraded` с остатком,
    /// истёкшая пауза → `Ready(Some(guard))` (half-open проба).
    pub fn try_acquire_route(self: &Arc<Self>, route: &str) -> RoutePick {
        let now = Instant::now();
        let mut routes = self.routes.lock().unwrap_or_else(|p| p.into_inner());
        let state = routes.entry(route.to_string()).or_default();
        let Some(d) = state.degraded.as_mut() else {
            return RoutePick::Ready(None);
        };
        if now < d.until {
            return RoutePick::Degraded {
                remaining: d.until.saturating_duration_since(now),
                reason: d.last_reason.clone(),
            };
        }
        if d.probing {
            return RoutePick::Degraded {
                remaining: Duration::ZERO,
                reason: d.last_reason.clone(),
            };
        }
        d.probing = true;
        RoutePick::Ready(Some(ProbeGuard {
            health: Arc::clone(self),
            route: route.to_string(),
            settled: false,
        }))
    }
}

/// Итог [`RouteHealth::try_acquire_route`].
pub enum RoutePick {
    /// Маршрут здоров (guard=None) или это half-open проба (guard=Some).
    Ready(Option<ProbeGuard>),
    /// Маршрут Degraded: идти сейчас нельзя, остаток паузы и причина.
    Degraded { remaining: Duration, reason: String },
}

/// Единый ключ маршрута: прокси-спека → `proxy:<describe>`, релей →
/// `relay:<id>`, иначе `direct`. Тот же смысл, что у TokenHarborPacer.
pub fn route_key_for(proxy: Option<&crate::upstream::ProxySpec>, relay_id: Option<&str>) -> String {
    if let Some(p) = proxy {
        return format!("proxy:{}", p.describe());
    }
    if let Some(id) = relay_id {
        if !id.trim().is_empty() {
            return format!("relay:{id}");
        }
    }
    "direct".to_string()
}

/// Ключи маршрутов провайдера по конфигу: по одному на каждый кандидат
/// (слот комбо или одиночный слот; direct для непривязанного). Ошибка резолва
/// (битая ссылка) не роняет запрос — тогда остаётся один `relay:<id>`/direct,
/// чтобы ошибка конфигурации всё равно попала в журнал.
pub fn route_keys_for_provider(
    provider: &cloud_routers_core::config::ProviderConfig,
    config: &cloud_routers_core::config::GatewayConfig,
) -> Vec<String> {
    match crate::upstream::provider_relay_slots(provider, config) {
        Ok(Some((slots, _combo))) => slots.iter().map(|s| route_key_for_slot(s)).collect(),
        Ok(None) => vec!["direct".to_string()],
        Err(_) => {
            if let Some(id) = provider.relay_id.as_deref() {
                vec![format!("relay:{id}")]
            } else {
                vec!["direct".to_string()]
            }
        }
    }
}

/// Ключ маршрута одного слота: proxy-слот → `proxy:<describe>`, воркер →
/// `relay:<slot.id>`. Тот же формат, что у [`route_key_for`].
pub fn route_key_for_slot(slot: &cloud_routers_core::config::RelaySlot) -> String {
    if slot.kind == cloud_routers_core::config::RELAY_KIND_PROXY {
        if let Ok(spec) = crate::upstream::proxy_spec_from_slot(slot) {
            return format!("proxy:{}", spec.describe());
        }
    }
    format!("relay:{}", slot.id)
}

/// Ключ маршрута провайдера по конфигу (прокси-слот через relay_id).
/// Для комбо возвращает ключ ПЕРВОГО слота — для перечня всех кандидатов
/// используй [`route_keys_for_provider`].
pub fn route_key_for_provider(
    provider: &cloud_routers_core::config::ProviderConfig,
    config: &cloud_routers_core::config::GatewayConfig,
) -> String {
    match crate::upstream::provider_relay_slots(provider, config) {
        Ok(Some((slots, _combo))) => slots
            .first()
            .map(|s| route_key_for_slot(s))
            .unwrap_or_else(|| "direct".to_string()),
        Ok(None) => "direct".to_string(),
        Err(_) => {
            if let Some(id) = provider.relay_id.as_deref() {
                format!("relay:{id}")
            } else {
                "direct".to_string()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_provider_does_not_degrade_route() {
        let h = RouteHealth::default();
        assert!(!h.note_transport_error("proxy:socks5://h:1", "p1", "tls eof"));
        assert!(!h.note_transport_error("proxy:socks5://h:1", "p1", "tls eof"));
        assert!(!h.is_degraded("proxy:socks5://h:1"));
        assert_eq!(h.probe_permit("proxy:socks5://h:1"), ProbePermit::Allowed);
    }

    #[test]
    fn two_distinct_providers_degrade_route() {
        let h = RouteHealth::default();
        assert!(!h.note_transport_error("r", "p1", "eof"));
        assert!(
            h.note_transport_error("r", "p2", "eof"),
            "второй РАЗНЫЙ провайдер за окно → Degraded"
        );
        assert!(h.is_degraded("r"));
        let (remaining, reason) = h.degraded_info("r").expect("info");
        assert!(remaining <= Duration::from_secs(15) && remaining > Duration::ZERO);
        assert_eq!(reason, "eof");
        match h.probe_permit("r") {
            ProbePermit::WaitUntil(_) => {}
            other => panic!("ожидали WaitUntil, получили {other:?}"),
        }
    }

    #[test]
    fn http_success_recovers_and_clears_window() {
        let h = RouteHealth::default();
        h.note_transport_error("r", "p1", "eof");
        h.note_transport_error("r", "p2", "eof");
        assert!(h.is_degraded("r"));
        let rec = h.note_success("r").expect("восстановление Degraded");
        assert!(rec.was_degraded);
        assert!(!h.is_degraded("r"));
        assert_eq!(h.probe_permit("r"), ProbePermit::Allowed);
        // Окно сброшено: одиночный отказ снова не деградирует.
        assert!(!h.note_transport_error("r", "p1", "eof"));
    }

    #[test]
    fn only_one_half_open_probe_at_a_time() {
        let h = Arc::new(RouteHealth::default());
        h.note_transport_error("r", "p1", "eof");
        h.note_transport_error("r", "p2", "eof");
        // Пауза ещё идёт — пробы нет.
        assert!(h.try_acquire_probe("r").is_none());
        // Истекаем паузу вручную: success-путь не нужен, правим состояние.
        {
            let mut routes = h.routes.lock().unwrap();
            if let Some(d) = routes.get_mut("r").and_then(|s| s.degraded.as_mut()) {
                d.until = Instant::now() - Duration::from_secs(1);
            }
        }
        let g1 = h.try_acquire_probe("r").expect("первая проба");
        assert!(h.try_acquire_probe("r").is_none(), "вторая проба запрещена");
        assert_eq!(h.probe_permit("r"), ProbePermit::Probing);
        // Drop без settle обязан освободить пробу.
        drop(g1);
        let g2 = h.try_acquire_probe("r").expect("проба после Drop");
        g2.settle_success();
        assert!(!h.is_degraded("r"));
    }

    #[test]
    fn failed_probe_extends_backoff() {
        let h = Arc::new(RouteHealth::default());
        h.note_transport_error("r", "p1", "eof");
        h.note_transport_error("r", "p2", "eof");
        {
            let mut routes = h.routes.lock().unwrap();
            if let Some(d) = routes.get_mut("r").and_then(|s| s.degraded.as_mut()) {
                d.until = Instant::now() - Duration::from_secs(1);
            }
        }
        let g = h.try_acquire_probe("r").expect("проба");
        g.settle_transport_error("p1", "eof again");
        let (remaining, _) = h.degraded_info("r").expect("всё ещё Degraded");
        assert!(
            remaining > Duration::from_secs(15) && remaining <= Duration::from_secs(30),
            "повторная проба удлинила паузу: {remaining:?}"
        );
    }

    #[test]
    fn relay_platform_down_degrades_once_heals_and_clears() {
        let h = Arc::new(RouteHealth::default());
        assert!(!h.is_degraded("relay:s1"));
        h.note_relay_platform_down("relay:s1", "p1", "platform 403");
        assert!(h.is_degraded("relay:s1"));
        let (remaining, reason) = h.degraded_info("relay:s1").expect("info");
        assert!(
            remaining > Duration::from_secs(55) && remaining <= Duration::from_secs(60),
            "первый отказ деградирует на 60 с: {remaining:?}"
        );
        assert_eq!(reason, "platform 403");
        assert!(matches!(
            h.try_acquire_route("relay:s1"),
            RoutePick::Degraded { .. }
        ));

        let rec = h.note_success("relay:s1").expect("оживление");
        assert!(rec.was_degraded);
        assert!(!h.is_degraded("relay:s1"));
        assert!(matches!(
            h.try_acquire_route("relay:s1"),
            RoutePick::Ready(None)
        ));

        h.note_relay_platform_down("relay:s2", "p1", "dead");
        assert!(h.is_degraded("relay:s2"));
        h.clear_route("relay:s2");
        assert!(!h.is_degraded("relay:s2"));
        assert!(h.degraded_info("relay:s2").is_none());
    }

    #[test]
    fn route_key_shapes() {
        let spec = crate::upstream::ProxySpec {
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: 7897,
            user: None,
            password: None,
        };
        assert_eq!(
            route_key_for(Some(&spec), Some("r1")),
            "proxy:socks5://127.0.0.1:7897"
        );
        assert_eq!(route_key_for(None, Some("r1")), "relay:r1");
        assert_eq!(route_key_for(None, None), "direct");
        assert_eq!(route_key_for(None, Some("  ")), "direct");
    }
}
