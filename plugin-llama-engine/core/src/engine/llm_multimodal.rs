//! Мультимодальная генерация (изображения через mmproj llama-server).
//!
//! Движок запускается с `--mmproj` (см. LlamaEngine::new_with_mmproj), а
//! изображения передаются в `/v1/chat/completions` как image-части последнего
//! user-сообщения (OAI-совместимый формат content parts, см.
//! LlamaEngine::run_chat_completions). Промпт рендерит сам движок по GGUF
//! chat_template — маркеры вставки медиа в текст промпта не нужны.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use super::llm::LlamaEngine;
use super::llm_types::{
    build_base_grammar, ChatAttachment, GenerationResult, GrammarSpec, LlmMessage, PromptFormat,
};
use crate::engine::config::ModelParams;

impl LlamaEngine {
    /// `disable_reasoning` — тот же выключатель думателя, что у `generate_chat`
    /// (уходит в запрос как `chat_template_kwargs: {"enable_thinking": false}`).
    /// До 19.12.2026 здесь был жёсткий `false`: один и тот же агент без вложения
    /// шёл с выключенным thinking, а с изображением — с включённым (шаблон чата
    /// открывает think сам, и весь `n_predict` мог уйти в «думатель без ответа»).
    pub fn generate_chat_multimodal<F, L>(
        &self,
        messages: &[LlmMessage],
        attachments: &[ChatAttachment],
        max_tokens: usize,
        model_params: &ModelParams,
        _format_type: &str,
        disable_reasoning: bool,
        cancel_flag: Arc<AtomicBool>,
        ctx_label: &str,
        tool_choice: Option<&str>,
        progress_cb: F,
        log_cb: L,
    ) -> Result<GenerationResult, String>
    where
        F: FnMut(f32, &str),
        L: Fn(String),
    {
        let actual_format = PromptFormat::detect_from_gguf(&self.model_path);
        log_cb(format!(
            "🎯 Рендер промпта (мультимодальный): chat template из GGUF (движок llama.cpp, jinja), формат {:?}",
            actual_format
        ));
        log_cb(format!(
            "📐 Мультимодальный запрос: {} сообщений, {} вложений (image-части в user-сообщении)",
            messages.len(),
            attachments.len()
        ));

        let words = actual_format.get_stop_words();
        let stop_words = super::llm::merged_stop_words(&words);

        let pending = self.take_pending_grammar();
        let grammar = pending.or_else(|| {
            build_base_grammar(&actual_format).map(|gbnf| GrammarSpec {
                gbnf: Some(gbnf),
                json_schema: None,
            })
        });

        let tools = self.take_pending_tools();

        self.run_chat_completions_with_oom_retry(
            messages,
            Some(attachments),
            max_tokens,
            model_params,
            &stop_words,
            grammar,
            disable_reasoning,
            cancel_flag,
            ctx_label,
            tool_choice,
            tools,
            progress_cb,
            log_cb,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::time::Duration;

    const SSE_REPLY: &str =
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
        data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n\
        data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
        data: [DONE]\n\n";

    /// Один HTTP-запрос целиком: (заголовки в нижнем регистре, тело).
    fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            if let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&raw[..head_end])
                    .into_owned()
                    .to_ascii_lowercase();
                let content_length: usize = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .map(|value| value.trim().parse().unwrap_or(0))
                    .unwrap_or(0);
                if raw.len() >= head_end + 4 + content_length {
                    let body =
                        String::from_utf8_lossy(&raw[head_end + 4..head_end + 4 + content_length])
                            .into_owned();
                    return Some((head, body));
                }
            }
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
    }

    /// Стаб llama-server: тело каждого chat-запроса уходит в канал, ответ —
    /// минимальный SSE-стрим; служебные пути (/health, /tokenize, /props) — 200.
    fn spawn_stub_server() -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind стаб-сервера");
        let addr = listener
            .local_addr()
            .expect("адрес стаб-сервера")
            .to_string();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = match stream {
                    Ok(stream) => stream,
                    Err(_) => break,
                };
                let Some((head, body)) = read_request(&mut stream) else {
                    continue;
                };
                let is_chat = head.starts_with("post") && head.contains("/v1/chat/completions");
                let reply = if is_chat {
                    SSE_REPLY.to_string()
                } else {
                    let payload = if head.contains("/tokenize") {
                        "{\"tokens\":[1,2,3]}"
                    } else {
                        "{}"
                    };
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    )
                };
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
                if is_chat {
                    let _ = tx.send(body);
                }
            }
        });
        (addr, rx)
    }

    fn test_params() -> ModelParams {
        ModelParams {
            temperature: 0.0,
            top_k: 1,
            top_p: 1.0,
            min_p: 0.0,
            repetition_penalty: 1.0,
            presence_penalty: 0.0,
            dry_multiplier: 0.0,
            dry_base: 1.75,
            dry_allowed_length: 2,
            dry_penalty_last_n: 0,
            xtc_probability: 0.0,
            xtc_threshold: 0.1,
        }
    }

    /// Тело мультимодального chat-запроса, реально дошедшего до стаб-сервера.
    fn captured_multimodal_body(
        disable_reasoning: bool,
        reasoning_budget: u32,
    ) -> serde_json::Value {
        let (addr, rx) = spawn_stub_server();
        let engine = LlamaEngine::connect_external(
            &format!("http://{addr}"),
            None,
            "vision-model.gguf",
            Some("mmproj.gguf"),
            4096,
            reasoning_budget,
            |_| {},
            |_| {},
        )
        .expect("connect_external без живого сервера работает");
        let message = LlmMessage {
            role: "user".into(),
            content: "что на картинке?".into(),
            tool_calls: None,
            tool_call_id: None,
            pinned: false,
        };
        let attachment = ChatAttachment {
            file_name: "shot.png".into(),
            mime_type: "image/png".into(),
            data_base64: "AA==".into(),
            file_path: None,
            is_dir: None,
        };
        let result = engine.generate_chat_multimodal(
            &[message],
            &[attachment],
            256,
            &test_params(),
            "Auto",
            disable_reasoning,
            Arc::new(AtomicBool::new(false)),
            "vision",
            None,
            |_, _| {},
            |_| {},
        );
        let outcome = result.as_ref().map(|_| "Ok").map_err(|e| e.as_str());
        let body = rx.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| {
            panic!("мультимодальный запрос не дошёл до стаб-сервера; результат движка: {outcome:?}")
        });
        serde_json::from_str(&body).expect("тело запроса — JSON")
    }

    /// Мультимодальный запрос несёт тот же выключатель думателя, что текстовый:
    /// флаг обязан дойти до тела запроса (раньше был жёсткий `false`).
    #[test]
    fn multimodal_request_carries_the_thinking_switch() {
        // Внешнему подключению (connect_external) контекст спавна не нужен —
        // reasoning_budget() читается из него и равен 0, sentinel бюджета здесь
        // не активен никогда. Аргумент reasoning_budget конструктора сам по себе
        // переключатель thinking не заменяет.
        //
        // (disable_reasoning, reasoning_budget) → ожидается переключатель off
        let cases: [(bool, u32, bool); 3] = [
            // флаг выключает думатель при любом бюджете
            (true, 0, true),
            (true, 1500, true),
            // без флага переключатель не уходит — бюджет конструктора его не подменяет
            (false, 1500, false),
        ];
        for (disable_reasoning, reasoning_budget, want_off) in cases {
            let body = captured_multimodal_body(disable_reasoning, reasoning_budget);

            // запрос действительно мультимодальный: вложение ушло image-частью
            let last_message = body["messages"]
                .as_array()
                .expect("messages — массив")
                .last()
                .expect("в запросе есть сообщения")
                .clone();
            assert!(
                last_message["content"].to_string().contains("image_url"),
                "вложение обязано идти image-частью последнего user-сообщения"
            );

            let kwargs = &body["chat_template_kwargs"];
            if want_off {
                assert_eq!(
                    kwargs,
                    &serde_json::json!({"enable_thinking": false}),
                    "disable_reasoning=true: переключатель обязан уйти в запрос"
                );
            } else {
                assert!(
                    kwargs.is_null(),
                    "disable_reasoning=false: chat_template_kwargs не уходит, а ушло {kwargs}"
                );
            }
            assert!(
                body["reasoning_budget_message"].is_null(),
                "у внешнего подключения бюджет reasoning неактивен, а sentinel ушёл: {}",
                body["reasoning_budget_message"]
            );
        }
    }
}
