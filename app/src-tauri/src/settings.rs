//! Persistent JSON settings (port of electron/services/settings.ts). The same file the Electron app writes
//! (<userData>/settings.json, "__v": 3), read and normalised the same way, so an install keeps everything.

use crate::shared::{self, SHARED};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

const SETTINGS_VERSION: i64 = 3;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Prompt {
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub content: String,
    /// The user's resume as plain text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    /// The job the user is interviewing for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vacancy: Option<String>,
    /// Anything else the answers should take into account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OwnKey {
    pub base_url: String,
    pub model: String,
    /// "enc:<base64>" sealed with the OS keychain, or empty for local endpoints without keys.
    pub key: String,
    /// Answer through the user's own Claude Code (their Claude plan) instead of an API key.
    #[serde(default)]
    pub subscription: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub device_id: String,
    pub output_language: String,
    pub audio_language: String,
    pub audio_source: String,
    pub audio_device_id: String,
    pub auto_answer: String,
    pub answer_length: String,
    /// "points", "spoken" or "both".
    pub answer_style: String,
    pub suggestions: bool,
    pub stealth: bool,
    pub auto_launch: bool,
    /// The pointer stays a plain arrow over the app: no hand or text cursor gives it away on a shared screen.
    pub arrow_cursor: bool,
    pub prompts: Vec<Prompt>,
    pub active_prompt_id: Option<String>,
    pub shortcuts: std::collections::BTreeMap<String, String>,
    pub own_key: Option<OwnKey>,
    /// On this computer, a second model writes each finished phrase again, more accurately.
    pub second_pass: bool,
    /// Speech recognition by ElevenLabs on the user's key instead of on this computer.
    pub use_eleven_labs: bool,
    /// Sealed like the AI key; empty when none.
    pub eleven_key: String,
    /// Sound quieter than this (dBFS) counts as silence: the microphone, and system audio.
    pub mic_gate_db: f64,
    pub system_gate_db: f64,
    /// Anything else in the file is kept as it was.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_prompt() -> Prompt {
    serde_json::from_value(SHARED.default_prompt.clone()).expect("default prompt")
}

fn squash(t: &str) -> String {
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn string_or(v: &Value, key: &str, fallback: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or(fallback).to_string()
}

/// Same rules as normalize() in settings.ts, applied to whatever JSON was saved or sent.
pub fn normalize(s: &Value) -> Settings {
    static DEVICE_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_-]{8,64}$").unwrap());
    static HTTP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://").unwrap());
    let defaults = &SHARED.default_settings;

    let saved: Vec<Value> = match s.get("prompts").and_then(Value::as_array) {
        Some(list) if !list.is_empty() => list
            .iter()
            .filter(|p| p.get("id").map_or(false, Value::is_string) && p.get("content").map_or(false, Value::is_string))
            .cloned()
            .collect(),
        _ => vec![SHARED.default_prompt.clone()],
    };
    let legacy: Vec<String> = SHARED.legacy_default_system_prompts.iter().map(|p| squash(p)).collect();
    let mut prompts: Vec<Prompt> = saved
        .into_iter()
        .filter_map(|p| {
            let mut p: Prompt = serde_json::from_value(json!({
                "id": p["id"], "title": p.get("title").and_then(Value::as_str).unwrap_or(""),
                "content": p["content"], "notes": p.get("notes").and_then(Value::as_str), "resume": p.get("resume").and_then(Value::as_str), "vacancy": p.get("vacancy").and_then(Value::as_str)
            }))
            .ok()?;
            // A prompt still on an earlier default follows the current one; edited prompts stay as they are.
            if legacy.contains(&squash(&p.content)) {
                p.content = SHARED.default_system_prompt.clone();
            }
            Some(p)
        })
        .collect();
    if prompts.is_empty() {
        prompts.push(default_prompt());
    }
    let wanted = s.get("activePromptId").and_then(Value::as_str);
    let active_prompt_id = match wanted {
        Some(id) if prompts.iter().any(|p| p.id == id) => id.to_string(),
        _ => prompts[0].id.clone(),
    };

    let mut shortcuts = SHARED.default_shortcuts.clone();
    for (key, default) in SHARED.default_shortcuts.iter() {
        if let Some(v) = s.get("shortcuts").and_then(|x| x.get(key)).and_then(Value::as_str) {
            let v = v.trim();
            // A shortcut still on an earlier default (Ctrl+Alt chords, Ctrl+C for chat) follows the current one.
            if Some(&v.to_string()) != SHARED.legacy_default_shortcuts.get(key) && Some(&v.to_string()) != SHARED.retired_default_shortcuts.get(key) {
                shortcuts.insert(key.clone(), v.to_string());
            } else {
                shortcuts.insert(key.clone(), default.clone());
            }
        }
    }

    let device_id = s.get("deviceId").and_then(Value::as_str).filter(|d| DEVICE_ID.is_match(d)).unwrap_or("").to_string();
    let own_key = s.get("ownKey").and_then(|k| {
        let base = k.get("baseUrl")?.as_str()?;
        let model = k.get("model")?.as_str()?;
        if !HTTP.is_match(base) || model.is_empty() {
            return None;
        }
        Some(OwnKey { base_url: base.into(), model: model.into(), key: k.get("key").and_then(Value::as_str).unwrap_or("").into(), subscription: k.get("subscription") == Some(&Value::Bool(true)) })
    });
    let lang = |key: &str| {
        let v = string_or(s, key, "en");
        if shared::is_language(&v) || v == crate::asr::engine::AUTO {
            v
        } else {
            "en".into()
        }
    };

    // -42.5 dBFS is segmenter::QUIET_RMS.
    let gate = |key: &str| s.get(key).and_then(Value::as_f64).unwrap_or(-42.5).clamp(-60.0, -12.0);

    let known = [
        "deviceId", "outputLanguage", "audioLanguage", "audioSource", "audioDeviceId", "autoAnswer", "answerLength", "answerStyle",
        "suggestions", "stealth", "autoLaunch", "arrowCursor", "prompts", "activePromptId", "shortcuts", "cloud", "ownKey", "secondPass", "useElevenLabs", "elevenKey", "micGateDb", "systemGateDb", "__v", "transcriptionEngine", "keepMeetingsLocal",
    ];
    // "cloud" (the old account and its token), "transcriptionEngine" and "keepMeetingsLocal" are dropped from old files.
    let extra = s.as_object().map(|o| o.iter().filter(|(k, _)| !known.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default();

    Settings {
        device_id,
        output_language: lang("outputLanguage"),
        audio_language: lang("audioLanguage"),
        audio_source: string_or(s, "audioSource", defaults["audioSource"].as_str().unwrap_or("both")),
        audio_device_id: string_or(s, "audioDeviceId", ""),
        auto_answer: string_or(s, "autoAnswer", "off"),
        answer_length: string_or(s, "answerLength", "auto"),
        answer_style: string_or(s, "answerStyle", "points"),
        suggestions: !matches!(s.get("suggestions"), Some(Value::Bool(false))),
        stealth: !matches!(s.get("stealth"), Some(Value::Bool(false))),
        auto_launch: matches!(s.get("autoLaunch"), Some(Value::Bool(true))),
        arrow_cursor: matches!(s.get("arrowCursor"), Some(Value::Bool(true))),
        prompts,
        active_prompt_id: Some(active_prompt_id),
        shortcuts,
        own_key,
        second_pass: !matches!(s.get("secondPass"), Some(Value::Bool(false))),
        use_eleven_labs: matches!(s.get("useElevenLabs"), Some(Value::Bool(true))),
        eleven_key: string_or(s, "elevenKey", ""),
        mic_gate_db: gate("micGateDb"),
        system_gate_db: gate("systemGateDb"),
        extra,
    }
}

/// `{ ...a, ...b }` for two JSON objects.
pub fn merge(a: &Value, b: &Value) -> Value {
    let mut out = a.as_object().cloned().unwrap_or_default();
    if let Some(b) = b.as_object() {
        for (k, v) in b {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

pub struct Meta {
    pub version: String,
    pub platform: String,
    /// The system language (e.g. "en-US").
    pub locale: String,
}

type Listener = Arc<dyn Fn(&Settings) + Send + Sync>;

pub struct SettingsStore {
    file: PathBuf,
    meta: Meta,
    data: Mutex<Settings>,
    conflicts: Mutex<Vec<String>>,
    listeners: Mutex<Vec<Listener>>,
}

impl SettingsStore {
    pub fn new(file: PathBuf, meta: Meta) -> SettingsStore {
        let store = SettingsStore { file, meta, data: Mutex::new(normalize(&SHARED.default_settings)), conflicts: Default::default(), listeners: Default::default() };
        let mut data = store.load();
        let fresh = data.device_id.is_empty();
        if fresh {
            data.device_id = uuid::Uuid::new_v4().simple().to_string();
        }
        *store.data.lock().unwrap() = data;
        if fresh {
            store.persist();
        }
        store
    }

    pub fn get(&self) -> Settings {
        self.data.lock().unwrap().clone()
    }

    /// Applies a partial update (the renderer's JSON patch, or one built here).
    pub fn update(&self, patch: &Value) -> Settings {
        let next = {
            let mut data = self.data.lock().unwrap();
            let current = serde_json::to_value(&*data).unwrap_or_default();
            *data = normalize(&merge(&current, patch));
            data.clone()
        };
        self.persist();
        let listeners: Vec<Listener> = self.listeners.lock().unwrap().clone();
        for l in listeners {
            l(&next);
        }
        next
    }

    pub fn on_change(&self, listener: impl Fn(&Settings) + Send + Sync + 'static) {
        self.listeners.lock().unwrap().push(Arc::new(listener));
    }

    pub fn device_id(&self) -> String {
        self.data.lock().unwrap().device_id.clone()
    }

    pub fn ui_locale(&self) -> String {
        crate::i18n::resolve_locale("auto", &self.meta.locale)
    }

    pub fn active_prompt(&self) -> Prompt {
        let data = self.data.lock().unwrap();
        data.prompts
            .iter()
            .find(|p| Some(&p.id) == data.active_prompt_id.as_ref())
            .or_else(|| data.prompts.first())
            .cloned()
            .unwrap_or_else(default_prompt)
    }

    pub fn set_shortcut_conflicts(&self, actions: Vec<String>) {
        *self.conflicts.lock().unwrap() = actions;
    }

    /// What the renderer sees: never the API key.
    pub fn view(&self) -> Value {
        let s = self.get();
        let mut v = serde_json::to_value(&s).unwrap_or_default();
        v["ownKey"] = match &s.own_key {
            Some(k) => json!({ "baseUrl": k.base_url, "model": k.model, "hasKey": !k.key.is_empty(), "subscription": k.subscription }),
            None => Value::Null,
        };
        v["hasElevenKey"] = json!(!s.eleven_key.is_empty());
        if let Some(o) = v.as_object_mut() {
            o.remove("elevenKey");
        }
        v["version"] = json!(self.meta.version);
        v["platform"] = json!(self.meta.platform);
        v["uiLocale"] = json!(self.ui_locale());
        v["shortcutConflicts"] = json!(*self.conflicts.lock().unwrap());
        v
    }

    fn load(&self) -> Settings {
        if self.file.exists() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.file, std::fs::Permissions::from_mode(0o600));
                if let Some(dir) = self.file.parent() {
                    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                }
            }
            match std::fs::read_to_string(&self.file).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string())) {
                Ok(mut raw) if raw.is_object() => {
                    let v = raw.get("__v").and_then(Value::as_i64).unwrap_or(1);
                    // v2: "microphone" used to be the silent default; nobody chose it. Move to mic + system.
                    if v < 2 && raw.get("audioSource").and_then(Value::as_str) == Some("microphone") {
                        raw["audioSource"] = json!("both");
                    }
                    // v3 (1.2.5): auto-answer became a paid feature, off until turned on.
                    if v < 3 {
                        raw["autoAnswer"] = json!("off");
                    }
                    return normalize(&merge(&SHARED.default_settings, &raw));
                }
                Ok(_) => crate::error!("settings", "settings file is not an object, using defaults"),
                Err(e) => crate::error!("settings", "failed to read settings, using defaults: {e}"),
            }
        }
        // A new install transcribes the system language, like the interface.
        normalize(&merge(&SHARED.default_settings, &json!({ "audioLanguage": self.ui_locale() })))
    }

    fn persist(&self) {
        let mut v = serde_json::to_value(&*self.data.lock().unwrap()).unwrap_or_default();
        v["__v"] = json!(SETTINGS_VERSION);
        let result = (|| -> std::io::Result<()> {
            if let Some(dir) = self.file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = self.file.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_string_pretty(&v).unwrap_or_default())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
            }
            std::fs::rename(&tmp, &self.file)
        })();
        if let Err(e) = result {
            crate::error!("settings", "failed to write settings: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meetingly-settings-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("settings.json")
    }

    fn meta() -> Meta {
        Meta { version: "9.9.9".into(), platform: "win32".into(), locale: "ru-RU".into() }
    }

    #[test]
    fn starts_from_defaults_persists_updates_and_creates_a_stable_device_id() {
        let file = tmp("defaults");
        let store = SettingsStore::new(file.clone(), meta());
        let id = store.device_id();
        assert_eq!(id.len(), 32);
        assert_eq!(store.get().audio_language, "ru", "a new install transcribes the system language");
        assert_eq!(store.get().auto_answer, "off");
        assert!(!store.get().suggestions);
        store.update(&json!({ "answerLength": "short" }));
        let again = SettingsStore::new(file.clone(), meta());
        assert_eq!(again.device_id(), id);
        assert_eq!(again.get().answer_length, "short");
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(raw["__v"], 3);
    }

    #[test]
    fn survives_a_corrupt_file_and_malformed_prompts() {
        let file = tmp("corrupt");
        std::fs::write(&file, "{not json").unwrap();
        assert_eq!(SettingsStore::new(file.clone(), meta()).get().prompts.len(), 1);
        std::fs::write(&file, r#"{"__v":3,"prompts":[{"id":1},{"title":"x"}],"activePromptId":"gone"}"#).unwrap();
        let s = SettingsStore::new(file, meta()).get();
        assert_eq!(s.prompts[0].id, "default");
        assert_eq!(s.active_prompt_id.as_deref(), Some("default"));
    }

    #[test]
    fn upgrades_any_earlier_default_prompt_even_with_crlf_and_keeps_custom_ones() {
        for old in &SHARED.legacy_default_system_prompts {
            let s = normalize(&json!({
                "prompts": [
                    { "id": "default", "title": "Meeting assistant", "content": old.replace('\n', "\r\n"), "notes": "My CV", "resume": "Engineer", "vacancy": "Rust developer" },
                    { "id": "mine", "title": "Mine", "content": "Answer like a pirate." }
                ],
                "activePromptId": "mine"
            }));
            assert_eq!(s.prompts[0].content, SHARED.default_system_prompt);
            assert_eq!(s.prompts[0].notes.as_deref(), Some("My CV"));
            assert_eq!(s.prompts[0].resume.as_deref(), Some("Engineer"));
            assert_eq!(s.prompts[0].vacancy.as_deref(), Some("Rust developer"));
            assert_eq!(s.prompts[1].content, "Answer like a pirate.");
            assert_eq!(s.active_prompt_id.as_deref(), Some("mine"));
        }
    }

    #[test]
    fn shortcuts_fill_from_defaults_and_old_defaults_move_to_the_current_ones() {
        let s = normalize(&json!({ "shortcuts": { "listen": "CommandOrControl+Alt+L", "chat": "CommandOrControl+C", "toggleAll": " F9 " } }));
        assert_eq!(s.shortcuts["listen"], "CommandOrControl+L");
        assert_eq!(s.shortcuts["chat"], "CommandOrControl+Shift+C");
        assert_eq!(s.shortcuts["toggleAll"], "F9");
    }

    #[test]
    fn older_files_get_auto_answer_off_once_and_microphone_moves_to_both() {
        let file = tmp("migrate");
        std::fs::write(&file, r#"{"autoAnswer":"always","audioSource":"microphone"}"#).unwrap();
        let s = SettingsStore::new(file.clone(), meta()).get();
        assert_eq!(s.auto_answer, "off");
        assert_eq!(s.audio_source, "both");
        let store = SettingsStore::new(file.clone(), meta());
        store.update(&json!({ "autoAnswer": "questions" }));
        assert_eq!(SettingsStore::new(file, meta()).get().auto_answer, "questions", "the user's later choice stays");
    }

    #[test]
    fn view_hides_the_api_key_and_an_old_account_token_is_dropped() {
        let s = SettingsStore::new(tmp("view"), meta());
        s.update(&json!({ "cloud": { "token": "secret" }, "ownKey": { "baseUrl": "https://x/v1", "model": "m", "key": "enc:abc" } }));
        let v = s.view();
        assert!(v.get("cloud").is_none());
        assert_eq!(v["ownKey"], json!({ "baseUrl": "https://x/v1", "model": "m", "hasKey": true, "subscription": false }));
        assert_eq!(v["uiLocale"], "ru");
        assert!(!v.to_string().contains("secret") && !v.to_string().contains("enc:abc"));
    }

    #[test]
    fn notifies_listeners() {
        let s = SettingsStore::new(tmp("listen"), meta());
        let seen = Arc::new(Mutex::new(vec![]));
        let sink = seen.clone();
        s.on_change(move |st| sink.lock().unwrap().push(st.answer_length.clone()));
        s.update(&json!({ "answerLength": "medium" }));
        assert_eq!(*seen.lock().unwrap(), vec!["medium".to_string()]);
    }

    #[test]
    fn booleans_follow_the_typescript_rules() {
        let s = normalize(&json!({ "suggestions": "yes", "stealth": 0, "autoLaunch": 1 }));
        assert!(s.suggestions && s.stealth && !s.auto_launch);
        assert!(s.second_pass && !normalize(&json!({ "secondPass": false })).second_pass);
        let g = normalize(&json!({ "micGateDb": -30, "systemGateDb": -999 }));
        assert_eq!((s.mic_gate_db, g.mic_gate_db, g.system_gate_db), (-42.5, -30.0, -60.0));
    }
}
