//! Embedded-рантайм шлюза: сервер внутри процесса хоста (G2, PRP Android-gateway).
//!
//! ## Чем отличается от standalone
//!
//! | | Standalone (`main.rs`) | Embedded (этот модуль) |
//! |---|---|---|
//! | Адрес | `host:port` из конфига | `127.0.0.1:0` (эферный порт) |
//! | `server.json` | пишется (идентичность процесса) | **не пишется** |
//! | `CLOUD_ROUTERS_GATEWAY_DATA_DIR` | ставится для respawn | **не ставится** |
//! | Завершение | сигналы ОС / `/api/shutdown` | shutdown-канал, которым владеет хост |
//! | Порт в конфиге | источник правды | не трогается: занятость решает ОС |
//!
//! `server.json` в embedded не пишется намеренно: он означает «есть живой
//! отдельный процесс», и запись от in-process сервера заставила бы плагин
//! поверить в существование чужого процесса (а `stop` затем пытался бы его
//! убить). Это ровно тот класс лжи, который запрещён правилами проекта.
//!
//! ## Почему handle, а не «просто spawn»
//!
//! Хосту нужны три вещи: фактический порт (он эферный), возможность дождаться
//! готовности (иначе первый же запрос чата уйдёт в закрытый порт) и
//! возможность погасить сервер. `EmbeddedHandle` держит всё это: адрес известен
//! до возврата, `stop()` гасит graceful, `Drop` страхует от утечки задачи.

use std::net::SocketAddr;
use std::path::Path;

use crate::app::{AppState, ProcessMode};
use crate::server;

/// Живой embedded-шлюз.
pub struct EmbeddedHandle {
    base_url: String,
    port: u16,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl EmbeddedHandle {
    /// Базовый URL для клиентов (`http://127.0.0.1:<port>`).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Фактический порт (эферный, выбранный ОС).
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Погасить сервер и дождаться завершения задачи.
    pub async fn stop(mut self) {
        self.shutdown_inner().await;
    }

    async fn shutdown_inner(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            // Ждём завершения: после возврата из stop порт обязан быть свободен,
            // иначе следующий старт мог бы получить «адрес занят».
            let _ = task.await;
        }
    }
}

impl Drop for EmbeddedHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Поднять шлюз в текущем tokio-рантайме на `127.0.0.1:0`.
///
/// Возвращается только после успешного `bind`: порт в handle — фактический.
pub async fn serve_embedded(data_dir: &Path) -> Result<EmbeddedHandle, String> {
    let state = AppState::with_mode(data_dir, ProcessMode::Embedded)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("Не удалось занять локальный порт для шлюза: {}", e))?;
    let addr: SocketAddr = listener
        .local_addr()
        .map_err(|e| format!("Не удалось определить адрес шлюза: {}", e))?;
    let router = server::build(state.clone());
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let (refresh_tx, refresh_rx) = tokio::sync::oneshot::channel::<()>();
    let refresher_state = state;
    let task = tokio::spawn(async move {
        let shutdown = async move {
            let _ = rx.await;
        };
        let refresher =
            crate::tokenharbor_check::run_nearest_reset_refresher(refresher_state, refresh_rx);
        tokio::pin!(refresher);
        let serve = async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown)
                .await
        };
        tokio::pin!(serve);
        // Оба future живут в одной задаче: Drop/abort EmbeddedHandle отменяет
        // и сервер, и фоновый опрос (никаких сиротских задач).
        let serve_result = tokio::select! {
            res = &mut serve => {
                let _ = refresh_tx.send(());
                res
            }
            _ = &mut refresher => Ok(()),
        };
        if let Err(e) = serve_result {
            log::error!("embedded-шлюз остановился с ошибкой: {e}");
        }
    });
    log::info!("embedded-шлюз слушает http://{}", addr);
    Ok(EmbeddedHandle {
        base_url: format!("http://{}", addr),
        port: addr.port(),
        shutdown: Some(tx),
        task: Some(task),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cr_gw_runner_{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    async fn get(url: &str) -> (u16, String) {
        let client = reqwest::Client::new();
        let resp = client.get(url).send().await.expect("запрос");
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap_or_default();
        (status, body)
    }

    #[tokio::test]
    async fn health_answers_on_ephemeral_port_and_port_is_released_after_stop() {
        let dir = tmp("health");
        let handle = serve_embedded(&dir).await.expect("старт");
        let port = handle.port();
        assert!(port > 0);
        let (status, body) = get(&format!("{}/health", handle.base_url())).await;
        assert_eq!(status, 200);
        assert!(body.contains("\"status\":\"ok\""), "тело: {body}");

        handle.stop().await;
        // После stop порт обязан быть свободен: следующий старт не должен
        // получить «адрес занят» из-за недогашенной задачи.
        let rebind = std::net::TcpListener::bind(("127.0.0.1", port));
        assert!(rebind.is_ok(), "порт {port} не освобождён после stop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn embedded_does_not_write_server_record() {
        let dir = tmp("no_record");
        let handle = serve_embedded(&dir).await.expect("старт");
        // server.json означает «есть живой отдельный процесс». Embedded его
        // писать не вправе: плагин поверил бы в чужой процесс и пытался убить.
        let record = cloud_routers_core::store::server_record_path(&dir);
        assert!(
            !record.exists(),
            "embedded записал {} — плагин увидит фантомный процесс",
            record.display()
        );
        handle.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn embedded_refuses_process_exit_endpoints() {
        let dir = tmp("refuse_exit");
        let handle = serve_embedded(&dir).await.expect("старт");
        let client = reqwest::Client::new();
        for path in ["/api/shutdown", "/api/restart"] {
            let resp = client
                .post(format!("{}{}", handle.base_url(), path))
                .send()
                .await
                .expect("запрос");
            // 409 = «в этом режиме операция недоступна». 200 здесь означал бы,
            // что шлюз убил приложение-хост.
            assert_eq!(
                resp.status().as_u16(),
                409,
                "{path} обязан отказать в embedded"
            );
        }
        // Сервер жив после отказов — доказательство, что exit не выполнился.
        let (status, _) = get(&format!("{}/health", handle.base_url())).await;
        assert_eq!(status, 200);
        handle.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
