//! Chat and vision, straight to the user's own OpenAI-compatible endpoint. Streaming is server-sent events.

use crate::i18n::t;
use crate::own_key::{describe_own_key_error, reasoning_for};
use crate::settings::{OwnKey, SettingsStore};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Message {
    pub role: String,
    pub content: String,
}

impl Message {
    pub fn new(role: &str, content: impl Into<String>) -> Message {
        Message { role: role.into(), content: content.into() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Task {
    Answer,
    Auto,
    Suggest,
    Vision,
    Report,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LlmResult {
    pub text: String,
    pub tokens: u64,
}

#[derive(Debug, Clone, Default)]
pub struct LlmError {
    pub status: Option<u16>,
    pub message: String,
    /// Cancelled by the app (a superseded check).
    pub aborted: bool,
    /// Could not connect, or timed out.
    pub network: bool,
}

impl LlmError {
    pub fn message(msg: impl Into<String>) -> LlmError {
        LlmError { message: msg.into(), ..Default::default() }
    }
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Receives each streamed piece of the reply (spelled out: async_trait would otherwise pin the lifetime).
pub type OnChunk = Box<dyn for<'a> FnMut(&'a str) + Send>;

/// What `chat` needs from an AI client; the tests use a fake.
#[async_trait::async_trait]
pub trait Chat: Send + Sync {
    /// Streams through `on_chunk` when given. `cancel` stops the request .
    async fn chat(&self, messages: Vec<Message>, on_chunk: Option<OnChunk>, task: Task, cancel: Option<CancellationToken>) -> Result<LlmResult, LlmError>;
    async fn vision(&self, base64_jpeg: &str, prompt: &str, system: Option<&str>) -> Result<LlmResult, LlmError>;
    fn language_instruction(&self, code: Option<&str>) -> String;
}

struct Route {
    url: String,
    key: String,
    model: String,
    own: OwnKey,
}

pub struct Llm {
    settings: Arc<SettingsStore>,
    http: reqwest::Client,
}

impl Llm {
    pub fn new(settings: Arc<SettingsStore>) -> Llm {
        let http = reqwest::Client::builder().connect_timeout(Duration::from_secs(20)).build().expect("http client");
        Llm { settings, http }
    }

    /// Read per request: the own key can be set or removed at any time.
    fn route(&self) -> Result<Route, LlmError> {
        let Some(own) = self.settings.get().own_key else { return Err(LlmError::message(t("Add your own API key to get AI answers."))) };
        let key = if own.key.is_empty() { String::new() } else { crate::secret_box::open(&own.key).map_err(LlmError::message)? };
        Ok(Route {
            url: format!("{}/chat/completions", own.base_url.trim_end_matches('/')),
            key: if key.is_empty() { "none".into() } else { key },
            model: own.model.clone(),
            own,
        })
    }

    async fn send(&self, route: &Route, body: &Value, cancel: Option<&CancellationToken>) -> Result<reqwest::Response, LlmError> {
        // Like the OpenAI SDK with maxRetries 1: one retry for connection errors, 408/409/429/5xx, unless the server
        // says not to (x-should-retry: false).
        let mut attempt = 0;
        loop {
            let req = self.http.post(&route.url).bearer_auth(&route.key).timeout(Duration::from_secs(90)).json(body);
            let sent = async { req.send().await };
            let result = match cancel {
                Some(c) => tokio::select! {
                    _ = c.cancelled() => return Err(LlmError { aborted: true, message: "Request was aborted.".into(), ..Default::default() }),
                    r = sent => r,
                },
                None => sent.await,
            };
            let retry_allowed = |headers: Option<&reqwest::header::HeaderMap>| headers.and_then(|h| h.get("x-should-retry")).and_then(|v| v.to_str().ok()) != Some("false");
            match result {
                Ok(res) if res.status().is_success() => return Ok(res),
                Ok(res) => {
                    let status = res.status().as_u16();
                    let retryable = matches!(status, 408 | 409 | 429) || status >= 500;
                    if attempt == 0 && retryable && retry_allowed(Some(res.headers())) {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        continue;
                    }
                    let text = res.text().await.unwrap_or_default();
                    let message = format!("{status} {}", text.chars().take(200).collect::<String>());
                    return Err(LlmError { status: Some(status), message, ..Default::default() });
                }
                Err(e) => {
                    if attempt == 0 {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        continue;
                    }
                    return Err(LlmError { network: true, message: format!("Connection error: {e}"), ..Default::default() });
                }
            }
        }
    }

    fn own_error(route: &Route, err: LlmError) -> LlmError {
        if err.aborted {
            return err;
        }
        describe_own_key_error(err.status, &err.message, &route.own.base_url, &route.own.model)
    }
}

#[async_trait::async_trait]
impl Chat for Llm {
    fn language_instruction(&self, code: Option<&str>) -> String {
        let code = code.map(String::from).unwrap_or_else(|| self.settings.get().output_language);
        crate::shared::language(&code).instruction.clone()
    }

    async fn chat(&self, messages: Vec<Message>, mut on_chunk: Option<OnChunk>, _task: Task, cancel: Option<CancellationToken>) -> Result<LlmResult, LlmError> {
        let route = self.route()?;
        let mut body = json!({ "model": route.model, "messages": messages });
        if let Some(effort) = reasoning_for(&route.model) {
            body["reasoning_effort"] = json!(effort);
        }
        if on_chunk.is_some() {
            body["stream"] = json!(true);
            body["stream_options"] = json!({ "include_usage": true });
        }
        let res = self.send(&route, &body, cancel.as_ref()).await.map_err(|e| Self::own_error(&route, e))?;
        let Some(on_chunk) = on_chunk.as_mut() else {
            let v: Value = res.json().await.map_err(|e| Self::own_error(&route, LlmError { network: true, message: e.to_string(), ..Default::default() }))?;
            return Ok(LlmResult {
                text: v["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string(),
                tokens: v["usage"]["total_tokens"].as_u64().unwrap_or(0),
            });
        };
        let mut stream = res.bytes_stream();
        let mut buf = String::new();
        let mut out = LlmResult::default();
        loop {
            let next = match &cancel {
                Some(c) => tokio::select! {
                    _ = c.cancelled() => return Err(LlmError { aborted: true, message: "Request was aborted.".into(), ..Default::default() }),
                    n = stream.next() => n,
                },
                None => stream.next().await,
            };
            let Some(chunk) = next else { break };
            let chunk = chunk.map_err(|e| Self::own_error(&route, LlmError { network: true, message: e.to_string(), ..Default::default() }))?;
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(end) = buf.find('\n') {
                let line = buf[..end].trim().to_string();
                buf.drain(..=end);
                let Some(data) = line.strip_prefix("data:") else { continue };
                let data = data.trim();
                if data == "[DONE]" {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
                let delta = v["choices"][0]["delta"]["content"].as_str().unwrap_or("").to_string();
                if !delta.is_empty() {
                    out.text.push_str(&delta);
                    on_chunk(&delta);
                }
                if let Some(total) = v["usage"]["total_tokens"].as_u64() {
                    out.tokens = total;
                }
            }
        }
        Ok(out)
    }

    async fn vision(&self, base64_jpeg: &str, prompt: &str, system: Option<&str>) -> Result<LlmResult, LlmError> {
        let route = self.route()?;
        let mut messages = vec![];
        if let Some(s) = system {
            messages.push(json!({ "role": "system", "content": s }));
        }
        messages.push(json!({ "role": "user", "content": [
            { "type": "text", "text": prompt },
            { "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{base64_jpeg}") } }
        ]}));
        let mut body = json!({ "model": route.model, "messages": messages });
        if let Some(effort) = reasoning_for(&route.model) {
            body["reasoning_effort"] = json!(effort);
        }
        let res = self.send(&route, &body, None).await.map_err(|e| Self::own_error(&route, e))?;
        let v: Value = res.json().await.map_err(|e| LlmError { network: true, message: e.to_string(), ..Default::default() })?;
        Ok(LlmResult { text: v["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string(), tokens: v["usage"]["total_tokens"].as_u64().unwrap_or(0) })
    }
}
