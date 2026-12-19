//! Chat and vision, straight to the user's own OpenAI-compatible endpoint. Streaming is server-sent events.

use crate::i18n::t;
use crate::own_key::{describe_own_key_error, reasoning_for};
use crate::settings::{OwnKey, SettingsStore};
use futures_util::StreamExt;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, LazyLock};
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

const MAX_TOKENS: u32 = 4096;

/// Sets output_config.effort on the models that take it (Haiku 4.5, Sonnet 4.5 and older answer it with an error).
/// Low keeps spoken answers quick; the same levels as through Claude Code (claude_code.rs).
fn set_effort(body: &mut Value, model: &str, effort: &str) {
    static TAKES_IT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^claude-(fable|mythos|opus-(4-[5-9]|[5-9])|sonnet-(4-[6-9]|[5-9])|haiku-[5-9])").unwrap());
    if TAKES_IT.is_match(model) {
        body["output_config"] = json!({ "effort": effort });
    }
}

/// A chat in Anthropic's Messages format: the system messages go in one top-level field and the conversation
/// must open with the user (the history can open with a screen analysis, which is the assistant's).
pub fn anthropic_body(model: &str, messages: &[Message]) -> Value {
    let system: Vec<&str> = messages.iter().filter(|m| m.role == "system").map(|m| m.content.as_str()).collect();
    let mut turns: Vec<Value> = messages.iter().filter(|m| m.role != "system").map(|m| json!({ "role": m.role, "content": m.content })).collect();
    if turns.first().map_or(true, |m| m["role"] != "user") {
        turns.insert(0, json!({ "role": "user", "content": "(start)" }));
    }
    let mut body = json!({ "model": model, "max_tokens": MAX_TOKENS, "messages": turns });
    if !system.is_empty() {
        body["system"] = json!(system.join("

"));
    }
    body
}

/// A whole (not streamed) Messages reply.
fn anthropic_result(v: &Value) -> LlmResult {
    let text = v["content"].as_array().map(|blocks| blocks.iter().filter_map(|b| b["text"].as_str()).collect::<String>()).unwrap_or_default();
    LlmResult { text, tokens: v["usage"]["input_tokens"].as_u64().unwrap_or(0) + v["usage"]["output_tokens"].as_u64().unwrap_or(0) }
}

/// One streamed event: the new text, and tokens to add (the input count opens the stream, the output count closes it).
fn anthropic_event(v: &Value) -> (String, Option<u64>) {
    match v["type"].as_str() {
        Some("content_block_delta") => (v["delta"]["text"].as_str().unwrap_or("").to_string(), None),
        Some("message_start") => (String::new(), v["message"]["usage"]["input_tokens"].as_u64()),
        Some("message_delta") => (String::new(), v["usage"]["output_tokens"].as_u64()),
        _ => (String::new(), None),
    }
}

/// Receives each streamed piece of the reply (spelled out: async_trait would otherwise pin the lifetime).
pub type OnChunk = Box<dyn for<'a> FnMut(&'a str) + Send>;

/// What `chat` needs from an AI client; the tests use a fake.
#[async_trait::async_trait]
pub trait Chat: Send + Sync {
    /// Streams through `on_chunk` when given. `cancel` stops the request .
    async fn chat(&self, messages: Vec<Message>, on_chunk: Option<OnChunk>, task: Task, cancel: Option<CancellationToken>) -> Result<LlmResult, LlmError>;
    /// One or more screenshots (base64 JPEG), in the order taken, with one question about them.
    async fn vision(&self, jpegs: &[String], prompt: &str, system: Option<&str>) -> Result<LlmResult, LlmError>;
    fn language_instruction(&self, code: Option<&str>) -> String;
}

struct Route {
    url: String,
    key: String,
    model: String,
    own: OwnKey,
    /// api.anthropic.com speaks its own Messages API, not the OpenAI one.
    anthropic: bool,
    /// Through the user's Claude Code (claude_code.rs), not over HTTP.
    claude: bool,
}

pub struct Llm {
    settings: Arc<SettingsStore>,
    http: reqwest::Client,
}

/// The answer language "auto".
pub const AUTO_LANGUAGE: &str = "Respond in the same language as the question you are answering, whatever language these instructions and the background notes are in. When the request itself is from the app (a quick action, a screenshot), use the language the conversation has been in.";

const RESUME_PROMPT: &str = "Turn this resume into clean plain text. Keep every fact: roles, companies, dates, projects, technologies, education. Keep its language. Section headings on their own lines, '- ' for bullets. Do not summarise and do not add anything. Output only the text.";

/// A screenshot as Anthropic's API (and Claude Code) takes it.
fn image_block(data: &str) -> Value {
    json!({ "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": data } })
}

impl Llm {
    /// The text of a resume PDF, written out by the model (a local model without PDF support answers with its error).
    pub async fn read_pdf(&self, pdf_base64: &str) -> Result<String, LlmError> {
        let route = self.route()?;
        let document = json!({ "type": "document", "source": { "type": "base64", "media_type": "application/pdf", "data": pdf_base64 } });
        let text = if route.claude {
            crate::claude_code::run(&route.model, &[Message::new("user", RESUME_PROMPT)], &[document], None, None).await?.text
        } else {
            let mut body = if route.anthropic {
                json!({ "model": route.model, "max_tokens": 16000, "messages": [{ "role": "user", "content": [document, { "type": "text", "text": RESUME_PROMPT }] }] })
            } else {
                json!({ "model": route.model, "messages": [{ "role": "user", "content": [
                    { "type": "text", "text": RESUME_PROMPT },
                    { "type": "file", "file": { "filename": "resume.pdf", "file_data": format!("data:application/pdf;base64,{pdf_base64}") } }
                ] }] })
            };
            if route.anthropic {
                set_effort(&mut body, &route.model, "low");
            } else if let Some(effort) = reasoning_for(&route.model) {
                body["reasoning_effort"] = json!(effort);
            }
            let res = self.send(&route, &body, None).await.map_err(|e| Self::own_error(&route, e))?;
            let v: Value = res.json().await.map_err(|e| LlmError { network: true, message: e.to_string(), ..Default::default() })?;
            if route.anthropic { anthropic_result(&v).text } else { v["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string() }
        };
        match text.trim() {
            "" => Err(LlmError::message(t("(empty reply)"))),
            text => Ok(text.to_string()),
        }
    }

    pub fn new(settings: Arc<SettingsStore>) -> Llm {
        let http = reqwest::Client::builder().connect_timeout(Duration::from_secs(20)).build().expect("http client");
        Llm { settings, http }
    }

    /// Read per request: the own key can be set or removed at any time.
    fn route(&self) -> Result<Route, LlmError> {
        let Some(own) = self.settings.get().own_key else { return Err(LlmError::message(t("Add your own API key to get AI answers."))) };
        if own.subscription {
            return Ok(Route { url: String::new(), key: String::new(), model: own.model.clone(), anthropic: false, claude: true, own });
        }
        let key = if own.key.is_empty() { String::new() } else { crate::secret_box::open(&own.key).map_err(LlmError::message)? };
        Ok(Route {
            key: if key.is_empty() { "none".into() } else { key },
            model: own.model.clone(),
            anthropic: crate::own_key::is_anthropic(&own.base_url),
            claude: false,
            url: if crate::own_key::is_anthropic(&own.base_url) { format!("{}/messages", own.base_url.trim_end_matches('/')) } else { format!("{}/chat/completions", own.base_url.trim_end_matches('/')) },
            own,
        })
    }

    async fn send(&self, route: &Route, body: &Value, cancel: Option<&CancellationToken>) -> Result<reqwest::Response, LlmError> {
        // Like the OpenAI SDK with maxRetries 1: one retry for connection errors, 408/409/429/5xx, unless the server
        // says not to (x-should-retry: false).
        let mut attempt = 0;
        loop {
            let req = self.http.post(&route.url).timeout(Duration::from_secs(90)).json(body);
            let req = if route.anthropic { crate::own_key::anthropic_auth(req, &route.key) } else { req.bearer_auth(&route.key) };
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
        if code == crate::asr::engine::AUTO {
            return AUTO_LANGUAGE.into();
        }
        crate::shared::language(&code).instruction.clone()
    }

    async fn chat(&self, messages: Vec<Message>, mut on_chunk: Option<OnChunk>, _task: Task, cancel: Option<CancellationToken>) -> Result<LlmResult, LlmError> {
        let route = self.route()?;
        if route.claude {
            return crate::claude_code::run(&route.model, &messages, &[], on_chunk, cancel).await;
        }
        let mut body = if route.anthropic { anthropic_body(&route.model, &messages) } else { json!({ "model": route.model, "messages": messages }) };
        if route.anthropic {
            set_effort(&mut body, &route.model, "low");
        }
        if let (false, Some(effort)) = (route.anthropic, reasoning_for(&route.model)) {
            body["reasoning_effort"] = json!(effort);
        }
        if on_chunk.is_some() {
            body["stream"] = json!(true);
            if !route.anthropic {
                body["stream_options"] = json!({ "include_usage": true });
            }
        }
        let res = self.send(&route, &body, cancel.as_ref()).await.map_err(|e| Self::own_error(&route, e))?;
        let Some(on_chunk) = on_chunk.as_mut() else {
            let v: Value = res.json().await.map_err(|e| Self::own_error(&route, LlmError { network: true, message: e.to_string(), ..Default::default() }))?;
            return Ok(if route.anthropic { anthropic_result(&v) } else { LlmResult { text: v["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string(), tokens: v["usage"]["total_tokens"].as_u64().unwrap_or(0) } });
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
                let (delta, tokens) = if route.anthropic { anthropic_event(&v) } else { (v["choices"][0]["delta"]["content"].as_str().unwrap_or("").to_string(), v["usage"]["total_tokens"].as_u64().map(|total| total.saturating_sub(out.tokens))) };
                if !delta.is_empty() {
                    out.text.push_str(&delta);
                    on_chunk(&delta);
                }
                out.tokens += tokens.unwrap_or(0);
            }
        }
        Ok(out)
    }

    async fn vision(&self, jpegs: &[String], prompt: &str, system: Option<&str>) -> Result<LlmResult, LlmError> {
        let route = self.route()?;
        if route.claude {
            let asked: Vec<Message> = system.map(|s| Message::new("system", s)).into_iter().chain([Message::new("user", prompt)]).collect();
            let images: Vec<Value> = jpegs.iter().map(|data| image_block(data)).collect();
            return crate::claude_code::run(&route.model, &asked, &images, None, None).await;
        }
        if route.anthropic {
            let mut content: Vec<Value> = jpegs.iter().map(|data| image_block(data)).collect();
            content.push(json!({ "type": "text", "text": prompt }));
            let mut body = json!({ "model": route.model, "max_tokens": MAX_TOKENS, "messages": [{ "role": "user", "content": content }] });
            set_effort(&mut body, &route.model, "medium");
            if let Some(s) = system {
                body["system"] = json!(s);
            }
            let res = self.send(&route, &body, None).await.map_err(|e| Self::own_error(&route, e))?;
            let v: Value = res.json().await.map_err(|e| LlmError { network: true, message: e.to_string(), ..Default::default() })?;
            return Ok(anthropic_result(&v));
        }
        let mut messages = vec![];
        if let Some(s) = system {
            messages.push(json!({ "role": "system", "content": s }));
        }
        let mut content = vec![json!({ "type": "text", "text": prompt })];
        content.extend(jpegs.iter().map(|data| json!({ "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{data}") } })));
        messages.push(json!({ "role": "user", "content": content }));
        let mut body = json!({ "model": route.model, "messages": messages });
        if let Some(effort) = reasoning_for(&route.model) {
            body["reasoning_effort"] = json!(effort);
        }
        let res = self.send(&route, &body, None).await.map_err(|e| Self::own_error(&route, e))?;
        let v: Value = res.json().await.map_err(|e| LlmError { network: true, message: e.to_string(), ..Default::default() })?;
        Ok(LlmResult { text: v["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string(), tokens: v["usage"]["total_tokens"].as_u64().unwrap_or(0) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_anthropic_chat_has_one_system_field_and_opens_with_the_user() {
        let body = anthropic_body("claude-x", &[Message::new("system", "A"), Message::new("system", "B"), Message::new("assistant", "seen"), Message::new("user", "hi")]);
        assert_eq!(body["system"], "A\n\nB");
        assert_eq!(body["messages"], json!([{ "role": "user", "content": "(start)" }, { "role": "assistant", "content": "seen" }, { "role": "user", "content": "hi" }]));
        assert!(body.get("stream").is_none() && body["max_tokens"] == 4096);
    }

    #[test]
    fn effort_goes_only_to_models_that_take_it() {
        for (model, takes) in [("claude-sonnet-5-5", true), ("claude-opus-5-5", true), ("claude-haiku-5-5", true), ("claude-fable-5-2", true), ("claude-sonnet-4-6", true), ("claude-haiku-4-5", false), ("claude-sonnet-4-5", false), ("claude-opus-4-1", false)] {
            let mut body = json!({});
            set_effort(&mut body, model, "low");
            assert_eq!(body["output_config"]["effort"] == "low", takes, "{model}");
        }
    }

    #[test]
    fn anthropic_replies_and_stream_events() {
        let r = anthropic_result(&json!({ "content": [{ "type": "text", "text": "Hel" }, { "type": "text", "text": "lo" }], "usage": { "input_tokens": 10, "output_tokens": 3 } }));
        assert_eq!((r.text.as_str(), r.tokens), ("Hello", 13));
        assert_eq!(anthropic_event(&json!({ "type": "content_block_delta", "delta": { "type": "text_delta", "text": "Hi" } })), ("Hi".to_string(), None));
        assert_eq!(anthropic_event(&json!({ "type": "message_start", "message": { "usage": { "input_tokens": 10 } } })).1, Some(10));
        assert_eq!(anthropic_event(&json!({ "type": "message_delta", "usage": { "output_tokens": 3 } })).1, Some(3));
        assert_eq!(anthropic_event(&json!({ "type": "ping" })), (String::new(), None));
    }
}
