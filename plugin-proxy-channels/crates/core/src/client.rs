//! Клиент локального демона `proxy-channels-daemon` (Bearer + loopback).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Публичные (без секретов) DTO состояния канала.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DaemonHealth {
    pub ok: bool,
    pub version: String,
    pub pid: u32,
    pub channels: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EndpointEntry {
    pub host: String,
    pub port: u16,
    pub channel: String,
    #[serde(default)]
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EndpointsResponse {
    pub version: u32,
    pub updated_at: u64,
    pub endpoints: Vec<EndpointEntry>,
}

#[derive(Debug, Clone)]
pub struct DaemonClient {
    base: String,
    token: String,
    http: reqwest::blocking::Client,
}

impl DaemonClient {
    pub fn new(port: u16, token: impl Into<String>) -> Result<Self, String> {
        let http = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|e| format!("daemon client: {}", e))?;
        Ok(Self {
            base: format!("http://127.0.0.1:{}", port),
            token: token.into(),
            http,
        })
    }

    fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T, String> {
        let url = format!("{}{}", self.base, path);
        let resp = self
            .http
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Host", format!("127.0.0.1:{}", self.base.rsplit(':').next().unwrap_or("")))
            .send()
            .map_err(|e| format!("GET {}: {}", path, e))?;
        let status = resp.status();
        let text = resp.text().map_err(|e| format!("GET {}: {}", path, e))?;
        if !status.is_success() {
            return Err(format!("GET {} -> HTTP {}: {}", path, status.as_u16(), truncate(&text, 300)));
        }
        serde_json::from_str(&text).map_err(|e| format!("GET {}: bad json: {}", path, e))
    }

    fn post_json<T: for<'de> Deserialize<'de>>(&self, path: &str, body: Option<Value>) -> Result<T, String> {
        let url = format!("{}{}", self.base, path);
        let mut req = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Host", format!("127.0.0.1:{}", self.base.rsplit(':').next().unwrap_or("")));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().map_err(|e| format!("POST {}: {}", path, e))?;
        let status = resp.status();
        let text = resp.text().map_err(|e| format!("POST {}: {}", path, e))?;
        if !status.is_success() {
            return Err(format!("POST {} -> HTTP {}: {}", path, status.as_u16(), truncate(&text, 300)));
        }
        serde_json::from_str(&text).map_err(|e| format!("POST {}: bad json: {}", path, e))
    }

    pub fn start_channel(&self, id: &str) -> Result<Value, String> {
        self.post_json(&format!("/api/channels/{}/start", id), None)
    }

    pub fn stop_channel(&self, id: &str) -> Result<Value, String> {
        self.post_json(&format!("/api/channels/{}/stop", id), None)
    }

    pub fn shutdown(&self) -> Result<Value, String> {
        self.post_json("/api/shutdown", None)
    }

    pub fn health(&self) -> Result<DaemonHealth, String> {
        self.get_json("/api/health")
    }

    pub fn endpoints(&self) -> Result<EndpointsResponse, String> {
        self.get_json("/api/endpoints")
    }

    pub fn state(&self) -> Result<Value, String> {
        self.get_json("/api/state")
    }
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_dto_parses() {
        let raw = r#"{"version":1,"updated_at":42,"endpoints":[{"host":"1.2.3.4","port":443,"channel":"paid","kind":"paid"}]}"#;
        let r: EndpointsResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(r.endpoints.len(), 1);
        assert_eq!(r.endpoints[0].host, "1.2.3.4");
    }
}
