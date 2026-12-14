//! "Use your own API key" (port of electron/services/ownKey.ts): list the endpoint's models, check a choice with
//! one tiny request, save it sealed with the OS keychain. The key never reaches the renderer and never syncs.

use crate::i18n::{t, tv};
use crate::llm::LlmError;
use crate::settings::SettingsStore;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

/// The base URL as people paste it: with or without a trailing slash or /chat/completions.
pub fn normalize_base_url(url: &str) -> String {
    let u = url.trim().trim_end_matches('/');
    u.strip_suffix("/chat/completions").unwrap_or(u).to_string()
}

pub fn host_of(url: &str) -> String {
    reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(|h| match u.port() { Some(p) => format!("{h}:{p}"), None => h.to_string() })).unwrap_or_else(|| url.to_string())
}

/// Anthropic's own API (Messages), not an OpenAI-compatible one.
pub fn is_anthropic(base_url: &str) -> bool {
    host_of(base_url) == "api.anthropic.com"
}

/// Anthropic's answer when the key is fine but the account has no credits.
fn is_empty_balance(detail: &str) -> bool {
    detail.to_lowercase().contains("credit balance is too low")
}

pub fn anthropic_auth(req: reqwest::RequestBuilder, key: &str) -> reqwest::RequestBuilder {
    req.header("x-api-key", key).header("anthropic-version", "2023-06-01")
}

/// gpt-5.x and o-series models think before answering; low effort keeps answers fast. Other models reject it.
pub fn reasoning_for(model: &str) -> Option<&'static str> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(gpt-5|o[1-9])").unwrap());
    let name = model.rsplit('/').next().unwrap_or(model);
    RE.is_match(name).then_some("low")
}

/// A provider error in words a person can act on.
pub fn describe_own_key_error(status: Option<u16>, raw: &str, base_url: &str, model: &str) -> LlmError {
    let host = host_of(base_url);
    let detail: String = raw.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
    let message = match status {
        Some(401) | Some(403) => tv("{host} rejected the API key. Check the key and try again.", &[("host", host)]),
        Some(404) => tv("{host} answered 404: check the API address and the model name ({model}).", &[("host", host), ("model", model.into())]),
        Some(429) => tv("{host} says you are over your rate limit or out of credits.", &[("host", host)]),
        Some(s) => tv("{host} answered with an error ({status}): {detail}", &[("host", host), ("status", s.to_string()), ("detail", detail)]),
        None => tv("Cannot reach {host}: {detail}", &[("host", host), ("detail", detail)]),
    };
    LlmError { status, message, ..Default::default() }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnKeyInput {
    pub base_url: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub model: Option<String>,
    /// Through the user's Claude Code (their Claude plan): no key.
    #[serde(default)]
    pub subscription: bool,
}

pub struct OwnKeyService {
    settings: Arc<SettingsStore>,
    http: reqwest::Client,
}

impl OwnKeyService {
    pub fn new(settings: Arc<SettingsStore>) -> OwnKeyService {
        OwnKeyService { settings, http: reqwest::Client::new() }
    }

    /// The key to use: the one typed now, else the saved one when the endpoint is unchanged.
    fn key_for(&self, input: &OwnKeyInput) -> Result<String, String> {
        if !input.key.trim().is_empty() {
            return Ok(input.key.trim().to_string());
        }
        match self.settings.get().own_key {
            Some(saved) if !saved.key.is_empty() && normalize_base_url(&saved.base_url) == normalize_base_url(&input.base_url) => crate::secret_box::open(&saved.key),
            _ => Ok(String::new()),
        }
    }

    pub async fn models(&self, input: OwnKeyInput) -> Result<Vec<String>, String> {
        let base = normalize_base_url(&input.base_url);
        let key = self.key_for(&input)?;
        let mut req = self.http.get(format!("{base}/models")).timeout(Duration::from_secs(15));
        if is_anthropic(&base) {
            req = anthropic_auth(req, &key);
        } else if !key.is_empty() {
            req = req.bearer_auth(&key);
        }
        let res = req.send().await.map_err(|e| describe_own_key_error(None, &e.to_string(), &base, "").message)?;
        if !res.status().is_success() {
            let status = res.status().as_u16();
            let text = res.text().await.unwrap_or_default();
            return Err(describe_own_key_error(Some(status), &text, &base, "").message);
        }
        let body: Value = res.json().await.map_err(|e| e.to_string())?;
        let mut ids: Vec<String> = body["data"].as_array().map(|a| a.iter().filter_map(|m| m["id"].as_str().map(String::from)).collect()).unwrap_or_default();
        ids.sort();
        Ok(ids)
    }

    /// Checks the address, key and model with a one-word request, then saves them.
    pub async fn save(&self, input: OwnKeyInput) -> Result<(), String> {
        static ADDRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://[^/]+").unwrap());
        let base_url = normalize_base_url(&input.base_url);
        if !ADDRESS.is_match(&base_url) {
            return Err(t("Enter the API address, starting with https://"));
        }
        let model = input.model.clone().unwrap_or_default().trim().to_string();
        if model.is_empty() {
            return Err(t("Choose a model."));
        }
        if input.subscription {
            return self.save_subscription(base_url, model).await;
        }
        let key = self.key_for(&input)?;
        // Seal before the billable check: an unavailable keychain must not leave the secret in plain text.
        let stored = if key.is_empty() { String::new() } else { crate::secret_box::seal(&key)? };
        let anthropic = is_anthropic(&base_url);
        let ask = [crate::llm::Message::new("user", "Reply with the word OK.")];
        let mut body = if anthropic { crate::llm::anthropic_body(&model, &ask) } else { json!({ "model": model, "messages": ask }) };
        if anthropic {
            body["max_tokens"] = json!(16);
        } else if let Some(effort) = reasoning_for(&model) {
            body["reasoning_effort"] = json!(effort);
        }
        let req = self.http.post(format!("{base_url}/{}", if anthropic { "messages" } else { "chat/completions" }));
        let req = if anthropic { anthropic_auth(req, &key) } else { req.bearer_auth(if key.is_empty() { "none" } else { &key }) };
        let res = req
            .timeout(Duration::from_secs(30))
            .json(&body)
            .send()
            .await
            .map_err(|e| describe_own_key_error(None, &e.to_string(), &base_url, &model).message)?;
        if !res.status().is_success() {
            let status = res.status().as_u16();
            let text = res.text().await.unwrap_or_default();
            let detail = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["error"]["message"].as_str().map(String::from)).unwrap_or(text);
            // An empty balance still proves the key was accepted: save it, answers work once credits are added.
            if !(anthropic && is_empty_balance(&detail)) {
                return Err(describe_own_key_error(Some(status), &detail, &base_url, &model).message);
            }
            crate::warn!("own-key", "saved without a working check: {detail}");
        }
        self.settings.update(&json!({ "ownKey": { "baseUrl": base_url, "model": model, "key": stored } }));
        Ok(())
    }

    /// Claude Code must be there and signed in; one tiny request then checks the model name.
    async fn save_subscription(&self, base_url: String, model: String) -> Result<(), String> {
        let status = crate::claude_code::status().await;
        if status["installed"] != true {
            return Err(t("Claude Code is not installed."));
        }
        if status["loggedIn"] != true {
            return Err(t("Claude Code is not signed in: press Sign in in the key form."));
        }
        crate::claude_code::run(&model, &[crate::llm::Message::new("user", "Reply with the word OK.")], None, None, None).await.map_err(|e| e.message)?;
        self.settings.update(&json!({ "ownKey": { "baseUrl": base_url, "model": model, "key": "", "subscription": true } }));
        Ok(())
    }

    pub fn clear(&self) {
        self.settings.update(&json!({ "ownKey": null }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_urls_as_people_paste_them() {
        assert_eq!(normalize_base_url(" https://api.openai.com/v1/chat/completions/ "), "https://api.openai.com/v1");
        assert_eq!(host_of("http://localhost:11434/v1"), "localhost:11434");
    }

    #[test]
    fn an_empty_balance_is_told_from_a_bad_key() {
        assert!(is_empty_balance("Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing"));
        assert!(!is_empty_balance("invalid x-api-key"));
    }

    #[test]
    fn anthropic_is_told_by_its_address() {
        assert!(is_anthropic("https://api.anthropic.com/v1"));
        assert!(!is_anthropic("https://openrouter.ai/api/v1") && !is_anthropic("http://localhost:11434/v1"));
    }

    #[test]
    fn reasoning_effort_only_for_reasoning_models() {
        assert_eq!(reasoning_for("openai/gpt-5.5"), Some("low"));
        assert_eq!(reasoning_for("o3-mini"), Some("low"));
        assert_eq!(reasoning_for("llama3.1"), None);
    }

    #[test]
    fn provider_errors_in_plain_words() {
        let e = describe_own_key_error(Some(404), "nope", "https://openrouter.ai/api/v1", "x/y");
        assert_eq!(e.message, "openrouter.ai answered 404: check the API address and the model name (x/y).");
    }
}
