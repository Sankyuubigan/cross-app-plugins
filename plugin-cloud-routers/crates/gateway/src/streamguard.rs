//! Защита от «пустого» ответа, в котором был только reasoning.
//!
//! ## Проблема
//!
//! Часть провайдеров (живой случай: sandbase `deepseek-v4.1-flash:free`)
//! отдаёт HTTP 200 и поток, в котором есть только reasoning-дельты, а текста и
//! tool_calls нет вовсе; `finish_reason=stop`. ZCode такой ответ считает
//! **завершённым** (пустой `stop` с usage — не ошибка) и показывает
//! пользователю пустой чат — «сообщение упало».
//!
//! ## Что делаем
//!
//! Обёртка потока считает, что реально пришло. Если к концу потока был только
//! reasoning (`finish=stop`, 0 content, 0 tool_calls), перед `[DONE]` клиенту
//! уходит SSE-кадр ошибки. Код `rate_limit_error` выбран намеренно: ZCode
//! знает его как ретраибельный (`retryable:true`), поэтому turn завершится
//! ошибкой и запрос можно повторить, вместо тихой пустоты.
//!
//! ## Границы
//!
//! - Только OpenAI-совместимый SSE (кадры `data: {...}`); бинарный EventStream
//!   Kiro не трогается — шлюз его и не оборачивает.
//! - Если был контент, tool_calls или ошибка апстрима — поток не меняется
//!   (байты кадров те же, меняются только границы чанков).
//! - `finish_reason=length` / `content_filter` с УЖЕ начатым контентом/tool_calls —
//!   не наш случай: обрезка начатого ответа не подменяется ошибкой. Но
//!   `length` при ПОЛНОСТЬЮ пустом payload (ни контента, ни reasoning, ни
//!   tool_calls) — бюджет выгорел до первого полезного токена (инцидент
//!   bookmarks 12.12.2026: 41/41 пустых ответов reasoning-модели): это тоже
//!   inject, иначе клиент получает тихий пустой Ok. Фолбэк внутри комбо при
//!   этом НЕ срабатывает (HTTP 200 уже ушёл) — ошибка уходит клиенту на
//!   ретрай/классификацию; реальный fallback до отдачи 200 — отдельная задача
//!   роутера (non-stream/буферизация первого токена).
//! - После отдачи байт шлюз не ретраит: клиент получает ошибку и решает сам.

use axum::body::Bytes;
use cloud_routers_core::stream_contract::EMPTY_COMPLETION_MARKER;
use futures_util::Stream;
use std::task::{Context, Poll};

/// Обёртка SSE-потока, добавляющая error-кадр в конец reasoning-only ответа.
pub struct ReasoningOnlyGuard<S> {
    inner: S,
    buf: Vec<u8>,
    scanned: usize,
    saw_content: bool,
    saw_tool_calls: bool,
    saw_reasoning: bool,
    saw_error: bool,
    finish_reason: Option<String>,
    done_seen: bool,
    /// Внутренний поток уже закончился и хвост отдан — дальше только `None`.
    finished: bool,
}

impl<S> ReasoningOnlyGuard<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            scanned: 0,
            saw_content: false,
            saw_tool_calls: false,
            saw_reasoning: false,
            saw_error: false,
            finish_reason: None,
            done_seen: false,
            finished: false,
        }
    }

    /// Пора ли добавить error-кадр. Пустой исход = нет ни content, ни
    /// tool_calls (reasoning результатом НЕ является: пользователь получил
    /// ноль текста). Два случая:
    /// 1. reasoning-only со штатным концом (`stop`/без finish) — пусто по делу;
    /// 2. `length` без content/tool_calls — ВСЕГДА провал, был reasoning или
    ///    нет (Баг №2 спеца: reasoning+length раньше пропускался как
    ///    «обрезка начатого ответа», хотя ответа не было вовсе).
    /// `length` с уже начатым контентом/tool_calls — обрезка, НЕ inject.
    fn should_inject(&self) -> bool {
        if self.saw_content || self.saw_tool_calls || self.saw_error {
            return false;
        }
        if self.finish_reason.as_deref() == Some("length") {
            return true;
        }
        self.saw_reasoning && matches!(self.finish_reason.as_deref(), None | Some("stop"))
    }

    /// Разобрать кадр и обновить счётчики.
    fn inspect(&mut self, frame: &[u8]) {
        if is_done_frame(frame) {
            return;
        }
        let Some(payload) = crate::protocol::sse_payload(frame) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
            return;
        };
        if value.get("error").is_some() {
            self.saw_error = true;
            return;
        }
        let Some(choice) = value
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|c| c.first())
        else {
            return;
        };
        if let Some(finish) = choice.get("finish_reason").and_then(|v| v.as_str()) {
            self.finish_reason = Some(finish.to_string());
        }
        let Some(delta) = choice.get("delta").and_then(|d| d.as_object()) else {
            return;
        };
        if delta
            .get("content")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty())
        {
            self.saw_content = true;
        }
        if delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .is_some_and(|v| match v {
                serde_json::Value::String(s) => !s.is_empty(),
                serde_json::Value::Array(a) => !a.is_empty(),
                serde_json::Value::Object(o) => !o.is_empty(),
                _ => false,
            })
        {
            self.saw_reasoning = true;
        }
        if ["tool_calls", "function_call"].iter().any(|field| {
            delta.get(*field).is_some_and(|v| match v {
                serde_json::Value::Array(a) => !a.is_empty(),
                serde_json::Value::Object(o) => !o.is_empty(),
                _ => false,
            })
        }) {
            self.saw_tool_calls = true;
        }
    }

    /// Вынуть все полные кадры из буфера, вернуть байты для клиента.
    ///
    /// Кадр `[DONE]` — точка решения: к нему finish_reason уже известен, и
    /// можно либо вставить error-кадр перед ним, либо отдать поток как есть.
    fn drain_frames(&mut self) -> Option<Vec<u8>> {
        let mut out: Vec<u8> = Vec::new();
        while let Some(end) = crate::streamprobe::frame_end(&self.buf[self.scanned..]) {
            let frame = self.buf[self.scanned..self.scanned + end].to_vec();
            self.inspect(&frame);
            if is_done_frame(&frame) {
                self.done_seen = true;
                if self.should_inject() {
                    out.extend_from_slice(&error_frame());
                }
            }
            out.extend_from_slice(&frame);
            self.scanned += end;
        }
        if self.scanned > 0 {
            self.buf.drain(..self.scanned);
            self.scanned = 0;
        }
        (!out.is_empty()).then_some(out)
    }
}

/// SSE-кадр ошибки «пустой ответ» (ретраибельный для клиента код).
fn error_frame() -> Vec<u8> {
    // Токен маркера — из `cloud-routers-core`: клиент (хост) распознаёт по нему
    // ретраибельный `empty_completion`; правка текста не может разойтись.
    let body = serde_json::json!({
        "error": {
            "message": format!(
                "Провайдер вернул пустой ответ: только reasoning, без текста и вызовов инструментов ({EMPTY_COMPLETION_MARKER}). Запрос можно повторить."
            ),
            "type": "rate_limit_error",
            "code": "rate_limit_error",
        }
    });
    format!("data: {body}\n\n").into_bytes()
}

/// Кадр `data: [DONE]` (маркер конца SSE-потока).
fn is_done_frame(frame: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(frame) else {
        return false;
    };
    text.lines().any(|line| {
        line.trim_end_matches('\r')
            .strip_prefix("data:")
            .map(|rest| rest.trim() == "[DONE]")
            .unwrap_or(false)
    })
}

impl<S, E> Stream for ReasoningOnlyGuard<S>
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
                    // Конец внутреннего потока наступает один раз: после отдачи
                    // хвоста дальше только `None`, иначе error-кадр на EOF
                    // будет инжектиться на каждом следующем poll.
                    if this.finished {
                        return Poll::Ready(None);
                    }
                    this.finished = true;
                    let mut out: Vec<u8> = Vec::new();
                    // Поток кончился без `[DONE]`: решение принимаем здесь.
                    if !this.done_seen && this.should_inject() {
                        out.extend_from_slice(&error_frame());
                    }
                    // Хвост без разделителя — неполный кадр, отдаём как есть.
                    out.extend_from_slice(&std::mem::take(&mut this.buf));
                    if out.is_empty() {
                        return Poll::Ready(None);
                    }
                    return Poll::Ready(Some(Ok(Bytes::from(out))));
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

    async fn collect<S, E>(input: S) -> String
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin,
        E: std::fmt::Debug,
    {
        let bytes = ReasoningOnlyGuard::new(input)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|chunk| chunk.expect("chunk"))
            .flat_map(|chunk| chunk.to_vec())
            .collect::<Vec<u8>>();
        String::from_utf8(bytes).expect("поток обязан остаться валидным UTF-8")
    }

    fn stream_of(body: &'static str) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Unpin {
        stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from_static(
            body.as_bytes(),
        ))])
    }

    #[tokio::test]
    async fn reasoning_only_stop_gets_error_frame_before_done() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"думаю\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let out = collect(stream_of(body)).await;
        assert!(
            out.contains("empty_completion"),
            "error-кадр обязан появиться: {out}"
        );
        assert!(out.contains("\"code\":\"rate_limit_error\""), "{out}");
        let err_at = out.find("empty_completion").expect("error");
        let done_at = out.find("data: [DONE]").expect("done");
        assert!(err_at < done_at, "ошибка обязана идти ДО [DONE]: {out}");
        assert!(
            out.contains("думаю"),
            "reasoning клиенту сохраняется: {out}"
        );
    }

    #[tokio::test]
    async fn normal_stream_is_byte_for_byte_unchanged() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"привет\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let out = collect(stream_of(body)).await;
        assert_eq!(out, body, "здоровый поток не должен меняться");
    }

    #[tokio::test]
    async fn tool_calls_only_are_not_touched() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"1\"}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let out = collect(stream_of(body)).await;
        assert_eq!(out, body);
    }

    #[tokio::test]
    async fn reasoning_plus_content_is_not_touched() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"думаю\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ответ\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let out = collect(stream_of(body)).await;
        assert_eq!(out, body);
    }

    /// Баг №2 спеца: reasoning + `length` без content/tool_calls — провал
    /// (бюджет сожжён, текста нет). Error-кадр инжектится ДО [DONE];
    /// `length` с уже начатым контентом — другой тест ниже, не трогается.
    #[tokio::test]
    async fn reasoning_plus_length_gets_error_frame_before_done() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"думаю\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let out = collect(stream_of(body)).await;
        assert!(
            out.contains("empty_completion"),
            "error-кадр обязан появиться: {out}"
        );
        let err_at = out.find("empty_completion").expect("error");
        let done_at = out.find("data: [DONE]").expect("done");
        assert!(err_at < done_at, "ошибка обязана идти ДО [DONE]: {out}");
        assert!(
            out.contains("думаю"),
            "reasoning клиенту сохраняется: {out}"
        );
    }

    /// Полностью пустой `length` (бюджет выгорел до первого полезного токена;
    /// инцидент bookmarks 12.12.2026) — error-кадр инжектится: тихий пустой
    /// успех запрещён.
    #[tokio::test]
    async fn empty_length_without_any_payload_gets_error_frame() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let out = collect(stream_of(body)).await;
        assert!(out.contains("empty_completion"), "{out}");
        assert!(
            out.contains("data: [DONE]"),
            "исходные кадры сохранены: {out}"
        );
    }

    /// `length` с уже начатым контентом — обрезка, поток байт-в-байт.
    #[tokio::test]
    async fn length_after_content_is_not_touched() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"начало\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let out = collect(stream_of(body)).await;
        assert_eq!(out, body);
    }

    #[tokio::test]
    async fn reasoning_only_without_done_gets_error_at_eof() {
        let body = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"думаю\"}}]}\n\n";
        let out = collect(stream_of(body)).await;
        assert!(out.contains("empty_completion"), "{out}");
        assert!(
            out.ends_with("\n\n"),
            "кадр ошибки обязан быть полным SSE-кадром: {out:?}"
        );
    }

    #[tokio::test]
    async fn existing_error_frame_suppresses_injection() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"думаю\"}}]}\n\n",
            "data: {\"error\":{\"message\":\"boom\",\"code\":\"upstream_busy\"}}\n\n",
            "data: [DONE]\n\n",
        );
        let out = collect(stream_of(body)).await;
        assert!(
            !out.contains("empty_completion"),
            "уже есть ошибка апстрима — вторую не добавляем: {out}"
        );
    }

    #[tokio::test]
    async fn chunks_split_mid_json_are_reassembled() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"ду",
            "маю\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        );
        let mid = body.len() / 2;
        let bytes = body.as_bytes();
        let input = stream::iter(vec![
            Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(&bytes[..mid])),
            Ok(Bytes::copy_from_slice(&bytes[mid..])),
        ]);
        let out = collect(input).await;
        assert!(out.contains("empty_completion"), "{out}");
        assert!(out.contains("думаю"), "{out}");
    }
}
