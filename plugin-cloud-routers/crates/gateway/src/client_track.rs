//! Учёт ВХОДЯЩИХ запросов по источнику (`UsageDay.clients`).
//!
//! ## Почему отдельная обёртка над телом ответа
//!
//! Входящий запрос — это один вызов `/v1/chat/completions`, а не попытка
//! апстрима: ретраи и перебор участников комбо не должны раздувать счётчик
//! источника. Единственная точка счёта — [`crate::proxy::chat_completions`].
//! Ответ бывает трёх видов:
//!
//! - ранний отказ (400/404/…), не-success HTTP — сразу `failed`;
//! - буферизованный 200 — исход тела известен до возврата из обработчика
//!   ([`ClientStreamFlag`] взводится наблюдателем при провальном теле);
//! - поток SSE, уходящий клиенту после возврата из обработчика — `TrackedBody`
//!   доводит исход до конца потока: EOF → `ok`, ошибка/обрыв/отмена → `failed`.
//!
//! `ClientRequestGuard` — RAII: если обработчик отменили (клиент закрыл
//! соединение), Drop без явной записи засчитывает `failed`. Так ни один
//! запрос не теряется и не учитывается дважды.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::response::Response;
use http_body::Frame;

use crate::usage_store::UsageStore;

/// Флаг «доставленный клиенту поток/тело закончились провалом».
///
/// Создаётся на входе запроса, клонируется (дёшево, `Arc`) в цепочку
/// маршрутизации и в наблюдатель только того ответа, который реально ушёл
/// клиенту. Взводится наблюдателем при провальном исходе (`error_frame`,
/// обрыв, отмена). Ретраи, не дошедшие до клиента, флаг НЕ трогают.
#[derive(Clone, Default)]
pub struct ClientStreamFlag(Arc<AtomicBool>);

impl ClientStreamFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark_failed(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_failed(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// RAII-учёт входящего запроса: Drop без [`record`](Self::record) = `failed`.
pub struct ClientRequestGuard {
    usage: Arc<UsageStore>,
    client_uid: String,
    recorded: bool,
}

impl ClientRequestGuard {
    pub fn new(usage: Arc<UsageStore>, client_uid: impl Into<String>) -> Self {
        Self {
            usage,
            client_uid: client_uid.into(),
            recorded: false,
        }
    }

    /// Записать исход ровно один раз.
    pub fn record(mut self, ok: bool) {
        if !self.recorded {
            self.recorded = true;
            self.usage.record_client(&self.client_uid, ok);
        }
        // self дропается с recorded=true — повторной записи нет.
    }
}

impl Drop for ClientRequestGuard {
    fn drop(&mut self) {
        if !self.recorded {
            self.recorded = true;
            self.usage.record_client(&self.client_uid, false);
        }
    }
}

/// Тело ответа с доведением учёта входящего запроса до конца потока.
pub struct TrackedBody {
    inner: Body,
    flag: ClientStreamFlag,
    guard: Option<ClientRequestGuard>,
}

impl TrackedBody {
    pub fn new(inner: Body, flag: ClientStreamFlag, guard: ClientRequestGuard) -> Self {
        Self {
            inner,
            flag,
            guard: Some(guard),
        }
    }

    fn finish(&mut self, ok: bool) {
        if let Some(guard) = self.guard.take() {
            guard.record(ok);
        }
    }
}

impl http_body::Body for TrackedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_frame(cx);
        match &polled {
            Poll::Ready(Some(Ok(_))) => {
                // Одночанковый sync-ответ (Body::from(bytes)): `is_end_stream`
                // уже true после первого кадра — гипер второго poll не сделает,
                // поэтому фиксируем исход здесь.
                if this.inner.is_end_stream() {
                    let ok = !this.flag.is_failed();
                    this.finish(ok);
                }
            }
            Poll::Ready(Some(Err(_))) => this.finish(false),
            Poll::Ready(None) => {
                let ok = !this.flag.is_failed();
                this.finish(ok);
            }
            Poll::Pending => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for TrackedBody {
    fn drop(&mut self) {
        // Тело выбросили до EOF: клиент оборвал соединение или гипер снял
        // задачу. Незаписанный guard сам засчитает failed.
        self.finish(false);
    }
}

/// Достроить исход входящего запроса по ответу маршрутизатора.
///
/// Не-success HTTP или уже взведённый флаг провала → `failed` сразу; иначе
/// тело оборачивается в [`TrackedBody`], который запишет исход на EOF.
pub fn finish_response(
    response: Response,
    flag: ClientStreamFlag,
    guard: ClientRequestGuard,
) -> Response {
    if !response.status().is_success() || flag.is_failed() {
        guard.record(false);
        return response;
    }
    response.map(move |body| Body::new(TrackedBody::new(body, flag, guard)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    fn tmp_usage(tag: &str) -> (std::path::PathBuf, Arc<UsageStore>) {
        let dir = std::env::temp_dir().join(format!(
            "cr-client-track-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("tmp");
        (dir.clone(), UsageStore::load(&dir))
    }

    fn totals_for(store: &Arc<UsageStore>, uid: &str) -> (u64, u64) {
        let snap = store.snapshot();
        let day = crate::usage_store::today_utc();
        let t = snap
            .days
            .get(&day)
            .and_then(|d| d.clients.get(uid))
            .cloned()
            .unwrap_or_default();
        (t.ok, t.failed)
    }

    #[test]
    fn guard_drop_without_record_counts_failed() {
        let (dir, store) = tmp_usage("drop");
        {
            let _guard = ClientRequestGuard::new(store.clone(), "cli_x");
        }
        assert_eq!(totals_for(&store, "cli_x"), (0, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guard_records_once() {
        let (dir, store) = tmp_usage("once");
        ClientRequestGuard::new(store.clone(), "cli_x").record(true);
        assert_eq!(totals_for(&store, "cli_x"), (1, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_flag_marks_success_status_as_failed() {
        let (dir, store) = tmp_usage("flag");
        let flag = ClientStreamFlag::new();
        flag.mark_failed();
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from("{}"))
            .expect("ответ");
        let _ = finish_response(
            response,
            flag,
            ClientRequestGuard::new(store.clone(), "cli_x"),
        );
        assert_eq!(totals_for(&store, "cli_x"), (0, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_status_counts_failed_without_body() {
        let (dir, store) = tmp_usage("status");
        let response = Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Body::from("{}"))
            .expect("ответ");
        let _ = finish_response(
            response,
            ClientStreamFlag::new(),
            ClientRequestGuard::new(store.clone(), "cli_x"),
        );
        assert_eq!(totals_for(&store, "cli_x"), (0, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_tracked_body_counts_failed() {
        let (dir, store) = tmp_usage("bodydrop");
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from("hello"))
            .expect("ответ");
        let wrapped = finish_response(
            response,
            ClientStreamFlag::new(),
            ClientRequestGuard::new(store.clone(), "cli_x"),
        );
        // Даже без чтения тела (отмена до первого кадра) Drop = failed.
        drop(wrapped);
        assert_eq!(totals_for(&store, "cli_x"), (0, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
