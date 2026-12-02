//! Переписывание поздних кадров-ошибок в уже отданном SSE-потоке.
//!
//! ## Зачем
//!
//! Проба [`crate::streamprobe`] решает только одну задачу: не отдать клиенту
//! ответ, если отказ пришёл **до** первого содержательного кадра. Но тот же
//! провайдер (100milionseek) умеет отказывать и после начала генерации:
//!
//! ```text
//! data: {"error":{"message":"The model failed mid-stream.","type":"server_error","code":"upstream_stream_error"}}
//! ```
//!
//! К моменту появления такого кадра заголовки `HTTP 200` уже ушли клиенту,
//! заменить их на `429` физически невозможно. Единственный доступный канал —
//! сам поток. Поэтому шлюз на лету меняет код отказа на `rate_limit_error`:
//! он уже известен ZCode как ретраибельный (`retryable:true`), а исходный код
//! остаётся в тексте сообщения для диагностики.
//!
//! ## Границы
//!
//! - Инспектируются только протоколы, где поток размечен кадрами SSE
//!   ([`VendorProtocol::stream_frames_are_inspectable`]); Kiro с бинарным
//!   EventStream не трогается.
//! - Переписываются только кадры, чей код входит в `BUSY_PROVIDER_CODES`
//!   (плюс пользовательские `busy_error_codes`). Все остальные ошибки идут
//!   клиенту как есть — поведение прежнее.
//! - Байты здоровых кадров не меняются: поток режется на кадры только для
//!   проверки, затем кадры склеиваются в том же порядке. Границы чанков могут
//!   слипнуться, но SSE от этого не ломается.
//! - Весь поток не буферизуется: в памяти живёт только текущий кадр.

use std::sync::Arc;

use axum::body::Bytes;
use cloud_routers_core::keys::busy_kind_for_codes;
use futures_util::Stream;
use std::task::{Context, Poll};

use crate::protocol::StreamError;

/// Обёртка потока, переписывающая поздние busy-кадры в ретраибельные.
pub struct StreamFrameRewriter<S> {
    inner: S,
    protocol: cloud_routers_core::protocol::VendorProtocol,
    busy_extra: Arc<[String]>,
    buf: Vec<u8>,
    scanned: usize,
}

impl<S> StreamFrameRewriter<S> {
    pub fn new(
        inner: S,
        protocol: cloud_routers_core::protocol::VendorProtocol,
        busy_extra: Arc<[String]>,
    ) -> Self {
        Self {
            inner,
            protocol,
            busy_extra,
            buf: Vec::new(),
            scanned: 0,
        }
    }

    /// Заменить кадр-ошибку на SSE-кадр с ретраибельным кодом.
    ///
    /// `rate_limit_error` выбран не случайно: в бандле ZCode он мапится в
    /// `{retryable:true, reason:rate_limited}`. Исходный код уходит в текст
    /// сообщения — диагностика в логах клиента не теряется.
    fn rewrite(&self, error: &StreamError) -> Option<Vec<u8>> {
        // Класс «занято» определяется парой обозначений: строковый код
        // (`upstream_busy`) или числовой/gRPC (`503`/`UNAVAILABLE`, Google).
        let kind = busy_kind_for_codes(
            error.code.as_deref(),
            error.status.as_deref(),
            &self.busy_extra,
        )?;
        let code = error
            .code
            .as_deref()
            .or(error.status.as_deref())
            .unwrap_or("busy");
        let body = serde_json::json!({
            "error": {
                "message": format!("[исходный код {code}] {}", error.message),
                "type": "rate_limit_error",
                "code": "rate_limit_error",
            }
        });
        debug_assert_eq!(
            kind,
            cloud_routers_core::keys::FailureKind::ProviderTransient
        );
        Some(format!("data: {body}\n\n").into_bytes())
    }

    /// Вынуть все полные кадры из буфера, верну байты для клиента.
    fn drain_frames(&mut self) -> Option<Vec<u8>> {
        let adapter = match crate::protocol::adapter_for(self.protocol) {
            Ok(adapter) => adapter,
            Err(_) => return None,
        };
        let mut out: Vec<u8> = Vec::new();
        while let Some(end) = crate::streamprobe::frame_end(&self.buf[self.scanned..]) {
            let frame = &self.buf[self.scanned..self.scanned + end];
            match adapter
                .classify_stream_frame(frame)
                .and_then(|error| self.rewrite(&error))
            {
                Some(replacement) => out.extend_from_slice(&replacement),
                None => out.extend_from_slice(frame),
            }
            self.scanned += end;
        }
        if self.scanned > 0 {
            self.buf.drain(..self.scanned);
            self.scanned = 0;
        }
        (!out.is_empty()).then_some(out)
    }
}

impl<S, E> Stream for StreamFrameRewriter<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    type Item = Result<Bytes, E>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        loop {
            if let Some(out) = this.drain_frames() {
                return Poll::Ready(Some(Ok(Bytes::from(out))));
            }
            match std::pin::Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => this.buf.extend_from_slice(&chunk),
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(e))),
                Poll::Ready(None) => {
                    if this.buf.is_empty() {
                        return Poll::Ready(None);
                    }
                    // Хвост без разделителя — неполный кадр, отдаём как есть.
                    let tail = std::mem::take(&mut this.buf);
                    return Poll::Ready(Some(Ok(Bytes::from(tail))));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{stream, StreamExt};

    fn rewriter<S, E>(input: S) -> StreamFrameRewriter<S>
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin,
        E: std::fmt::Debug,
    {
        StreamFrameRewriter::new(
            input,
            cloud_routers_core::protocol::VendorProtocol::Openai,
            Arc::from(Vec::<String>::new()),
        )
    }

    async fn collect<S, E>(input: S) -> Vec<u8>
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin,
        E: std::fmt::Debug,
    {
        rewriter(input)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|chunk| chunk.expect("chunk"))
            .flat_map(|chunk| chunk.to_vec())
            .collect()
    }

    #[tokio::test]
    async fn late_busy_frame_is_rewritten_to_retryable_code() {
        let frame = b"data: {\"error\":{\"message\":\"The model failed mid-stream.\",\"type\":\"server_error\",\"code\":\"upstream_stream_error\"}}\n\n";
        let content = b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n";
        let mut body = content.to_vec();
        body.extend_from_slice(frame);
        let input = stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from(body))]);

        let out = collect(input).await;
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("\"content\":\"ok\""),
            "контент сохранён: {text}"
        );
        assert!(text.contains("rate_limit_error"), "код переписан: {text}");
        assert!(
            !text.contains("\"code\":\"upstream_stream_error\""),
            "старый код больше не в поле code: {text}"
        );
        assert!(
            text.contains("исходный код upstream_stream_error"),
            "диагностика сохранена: {text}"
        );
    }

    #[tokio::test]
    async fn late_upstream_error_is_rewritten_too() {
        let body = b"data: {\"error\":{\"message\":\"The model failed to answer.\",\"type\":\"server_error\",\"code\":\"upstream_error\"}}\n\n";
        let input = stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from_static(body))]);

        let out = collect(input).await;
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("rate_limit_error"), "код переписан: {text}");
        assert!(
            !text.contains("\"code\":\"upstream_error\""),
            "старый код ушёл: {text}"
        );
    }

    #[tokio::test]
    async fn healthy_stream_is_byte_for_byte_unchanged() {
        let body = concat!(
            ": waiting for the model\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: [DONE]\n\n",
        )
        .as_bytes();
        // Дробим на чанки в середине JSON — кадр должен собраться заново.
        let mid = body.len() / 2;
        let input = stream::iter(vec![
            Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(&body[..mid])),
            Ok(Bytes::copy_from_slice(&body[mid..])),
        ]);

        let out = collect(input).await;
        assert_eq!(out, body, "здоровый поток не должен меняться");
    }

    #[tokio::test]
    async fn unknown_error_frame_is_passed_through() {
        let body = b"data: {\"error\":{\"message\":\"boom\",\"type\":\"server_error\",\"code\":\"some_unknown\"}}\n\n";
        let input = stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from_static(body))]);

        let out = collect(input).await;
        assert_eq!(out.as_slice(), body, "чужой код не трогаем");
    }

    #[tokio::test]
    async fn google_numeric_503_is_rewritten_to_retryable() {
        // Живая форма Google (01.12.2026): код числом, статус gRPC-именем.
        // Раньше кадр уходил клиенту как неизвестная ошибка — теперь это
        // ретраибельный rate_limit_error, как и строковый busy.
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: {\"error\":{\"code\":503,\"message\":\"This model is currently experiencing high demand.\",",
            "\"status\":\"UNAVAILABLE\"}}\n\n"
        )
        .as_bytes();
        let input = stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from_static(body))]);

        let out = collect(input).await;
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("\"content\":\"ok\""),
            "контент сохранён: {text}"
        );
        assert!(text.contains("rate_limit_error"), "код переписан: {text}");
        assert!(
            !text.contains("\"code\":503"),
            "числовой код больше не уходит клиенту: {text}"
        );
        assert!(
            text.contains("исходный код 503"),
            "диагностика сохранена: {text}"
        );
    }
}
