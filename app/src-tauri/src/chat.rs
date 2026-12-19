//! Conversation state and answering (port of electron/services/chat.ts, the 1.3.3 behaviour). One state lock,
//! never held across an await, keeps the JavaScript semantics: everything between two awaits happens at once.
//!
//! Events: "message" (ChatMessage), "chunk" ({id,text}), "busy" (bool), "cleared", "auto-answer" (ChatMessage)

use crate::events::Events;
use crate::i18n::t;
use crate::llm::{Chat, LlmError, Message, OnChunk, Task};
use crate::meetings::now_ms;
use crate::rules;
use crate::settings::{Prompt, SettingsStore};
use crate::shared::SHARED;
use crate::work_copy::{self, TailFilter};
use futures_util::future::BoxFuture;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use tokio_util::sync::CancellationToken;

const MAX_HISTORY: usize = 40;
const HISTORY_IN_PROMPT: usize = 12;
const TRANSCRIPT_IN_PROMPT: usize = 4000;
/// Utterances shorter than this (letters and digits) are never sent: "ok", "да", "yeah".
const AUTO_ANSWER_MIN_LETTERS: usize = 4;
/// The same words heard again within this time of their answer are not answered a second time.
const REPEAT_WINDOW_MS: f64 = 120_000.0;
/// A half-sentence waits this long for its rest; after that the next utterance is a new one.
const FRAGMENT_JOIN_MS: f64 = 20_000.0;
const FRAGMENT_MAX_PARTS: usize = 4;
const FRAGMENT_MAX_CHARS: usize = 600;
/// Only a short scrap is held as a half-sentence: a long piece of someone's talk is not a question cut in two.
const FRAGMENT_HOLD_MAX_CHARS: usize = 200;
const PROBE_FAILURE_REPEAT_MS: f64 = 5.0 * 60_000.0;
const PROBE_FAILURES_BEFORE_NOTICE: u32 = 3;
/// What the model replies, alone, when what it heard needs no answer.
pub const SKIP_TOKEN: &str = "[no-answer]";

const SET_PROMPT: &str = "These are the pictures the user added (screenshots or images), in order. Read them together as one thing.";
const IMAGE_PROMPT: &str = "Describe what matters and help with it: if it shows a question or a task, answer or solve it directly; if it shows code, explain or fix it; otherwise summarize it briefly.";
const SCREENSHOT_PROMPT: &str = "This is the user's current screen. Describe what matters and help with it: if it shows a question or a task, answer or solve it directly; if it shows code, explain or fix it; otherwise summarize what is on screen briefly.";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ChatMessage {
    pub id: String,
    pub role: String,
    pub kind: String,
    pub text: String,
    pub timestamp: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Utterance {
    pub text: String,
    pub speaker: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    pub timestamp: f64,
}

pub struct Capture {
    pub base64: String,
    pub width: u32,
    pub height: u32,
}

/// What chat reads from the recording session.
pub trait SessionView: Send + Sync {
    fn transcript_text(&self) -> String;
    fn last_utterance(&self) -> Option<Utterance>;
}

/// What chat reads from the settings.
pub trait ChatSettings: Send + Sync {
    fn auto_answer(&self) -> String;
    fn answer_length(&self) -> String;
    fn answer_style(&self) -> String;
    fn active_prompt(&self) -> Prompt;
}

impl ChatSettings for SettingsStore {
    fn auto_answer(&self) -> String {
        self.get().auto_answer
    }
    fn answer_length(&self) -> String {
        self.get().answer_length
    }
    fn answer_style(&self) -> String {
        self.get().answer_style
    }
    fn active_prompt(&self) -> Prompt {
        SettingsStore::active_prompt(self)
    }
}

pub type CaptureFn = Arc<dyn Fn() -> BoxFuture<'static, Result<Capture, String>> + Send + Sync>;
/// Hides the app's windows for a capture when they are not content-protected; returns how to restore them.
pub type HideFn = Arc<dyn Fn() -> Box<dyn FnOnce() + Send> + Send + Sync>;

pub struct ChatDeps {
    pub settings: Arc<dyn ChatSettings>,
    pub llm: Arc<dyn Chat>,
    pub session: Arc<dyn SessionView>,
    pub capture: CaptureFn,
    pub hide_for_capture: Option<HideFn>,
    /// Whether hands-free answering is available now (an API key is set); always, when not given.
    pub can_auto_answer: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// A visible reply as it stands: what is on screen so far, and how to stop it.
#[derive(Clone)]
struct Live {
    id: String,
    kind: String,
    text: String,
    cancel: CancellationToken,
}

/// The state of one streamed reply: what the gate decided, whether it is on screen, and what is held back.
struct Local {
    gate: Gate,
    committed: bool,
    head: String,
    tail: TailFilter,
}

struct Probe {
    superseded: AtomicBool,
    cancel: CancellationToken,
}

struct Fragment {
    text: String,
    at: f64,
    parts: usize,
}

#[derive(Default)]
struct State {
    history: Vec<ChatMessage>,
    /// Set mode: screenshots are collected instead of sent at once (base64 JPEG, in memory only).
    collecting: bool,
    shots: Vec<String>,
    /// A visible reply or screen analysis is in flight.
    busy: bool,
    /// An auto-answer check still deciding whether to answer. Invisible; a user action cancels it.
    probe: Option<Arc<Probe>>,
    draining: bool,
    queued: Option<String>,
    answered: Option<(String, f64)>,
    fragment: Option<Fragment>,
    parts: usize,
    model_skipped: bool,
    probe_failure: Option<(String, f64)>,
    probe_failures: u32,
    checking_unfinished: bool,
    /// The meeting's working copies of the resume and the job description (None until first used).
    work_resume: Option<String>,
    work_vacancy: Option<String>,
    /// The meeting's generation: changes when a meeting begins, ends or is restored. A reply started in an earlier one is
    /// frozen and puts nothing anywhere.
    epoch: u64,
    /// The visible reply that is being written now, as far as it has got.
    live: Option<Live>,
}

pub struct ChatService {
    deps: ChatDeps,
    state: Mutex<State>,
    pub events: Events,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Gate {
    Wait,
    Skip,
    Answer,
}

/// Gate on the start of a streamed reply: still undecided, the skip marker, or a real answer.
/// Answers open with a bold sentence, so leading markdown is ignored: "**[no-answer]**" is a skip too.
pub fn gate_decision(so_far: &str) -> Gate {
    let t = so_far.trim_start_matches(|c: char| c.is_whitespace() || c == '*' || c == '_' || c == '`');
    if t.is_empty() {
        Gate::Wait
    } else if t.starts_with(SKIP_TOKEN) {
        Gate::Skip
    } else if SKIP_TOKEN.starts_with(t) {
        Gate::Wait
    } else {
        Gate::Answer
    }
}

fn letter_count(text: &str) -> usize {
    text.chars().filter(|c| c.is_alphanumeric()).count()
}

/// The letters and digits of a text, lower-cased: equal for the same words whatever the punctuation or spacing.
fn words_of(text: &str) -> String {
    text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

fn sentence_end(text: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[.?!…。？！]["'»”’)\]]*$"#).unwrap());
    RE.is_match(text)
}

pub fn new_id() -> String {
    use rand::Rng;
    let ms = now_ms() as u64;
    let mut base = String::new();
    let mut n = ms;
    while n > 0 {
        base.insert(0, std::char::from_digit((n % 36) as u32, 36).unwrap());
        n /= 36;
    }
    let mut rng = rand::thread_rng();
    let tail: String = (0..5).map(|_| std::char::from_digit(rng.gen_range(0..36), 36).unwrap()).collect();
    base + &tail
}

fn tail_chars(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        s.chars().skip(n - max).collect()
    }
}

/// The resume, the vacancy and the notes, each under its own heading (the default prompt calls them "background notes").
pub fn about_user(prompt: &Prompt) -> Vec<String> {
    [("Background notes about the user: their resume. Use it whenever relevant", &prompt.resume), ("The job the user is interviewing for. Fit the answers, and any made-up example, to what it asks for", &prompt.vacancy), ("The user's own notes for the answers, follow them", &prompt.notes)]
        .into_iter()
        .filter_map(|(heading, text)| text.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(|t| format!("{heading}:\n{t}")))
        .collect()
}

/// The resume, the vacancy and the notes for an answer: the working copies with numbered lines, and a line for each that is empty.
/// A prompt of the user's own (not the default) gets the plain texts as before.
pub fn about_user_work(prompt: &Prompt, resume: &str, vacancy: &str) -> Vec<String> {
    if !prompt.content.contains("WHERE THE EXAMPLES COME FROM") {
        return about_user(prompt);
    }
    let (resume, vacancy) = (resume.trim(), vacancy.trim());
    let mut out = vec![];
    out.push(if resume.is_empty() { rules::NO_RESUME.to_string() } else { format!("{}:\n{}", rules::RESUME_HEADING, work_copy::numbered(resume)) });
    out.push(if vacancy.is_empty() { rules::NO_VACANCY.to_string() } else { format!("{}:\n{}", rules::VACANCY_HEADING, work_copy::numbered(vacancy)) });
    if resume.is_empty() && vacancy.is_empty() {
        out.push(rules::NO_BOTH.to_string());
    }
    if let Some(n) = prompt.notes.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        out.push(format!("The user's own notes for the answers, follow them:\n{n}"));
    }
    out
}

/// The active prompt plus the user's resume, the vacancy and notes, the answer layout and length, and the language.
pub fn compose_system_prompt(prompt: &Prompt, answer_length: &str, answer_style: &str, language_instruction: &str) -> String {
    compose_with_work(prompt, prompt.resume.as_deref().unwrap_or(""), prompt.vacancy.as_deref().unwrap_or(""), answer_length, answer_style, language_instruction)
}

/// The same, with the meeting's working copies of the resume and the vacancy instead of the saved ones.
pub fn compose_with_work(prompt: &Prompt, resume: &str, vacancy: &str, answer_length: &str, answer_style: &str, language_instruction: &str) -> String {
    let mut parts = vec![prompt.content.trim().to_string()];
    parts.extend(about_user_work(prompt, resume, vacancy));
    parts.push(SHARED.answer_styles.get(answer_style).map_or_else(|| SHARED.answer_format.clone(), |s| s.format.clone()));
    // Text read aloud has its own lengths: the usual ones speak of catch points.
    let length = if answer_style == "spoken" || answer_style == "both" {
        SHARED.spoken_lengths.get(answer_length).or_else(|| SHARED.spoken_lengths.get("auto")).cloned().unwrap_or_default()
    } else {
        SHARED.answer_lengths.get(answer_length).or_else(|| SHARED.answer_lengths.get("auto")).map(|l| l.instruction.clone()).unwrap_or_default()
    };
    parts.push(length);
    parts.push(SHARED.diagram_hint.clone());
    parts.push(language_instruction.to_string());
    parts.join("\n\n")
}

/// The LLM message list: system prompt, live-meeting context, recent history.
pub fn build_messages(system: &str, history: &[ChatMessage], transcript: &str) -> Vec<Message> {
    let mut messages = vec![Message::new("system", system)];
    let transcript = transcript.trim();
    if !transcript.is_empty() {
        messages.push(Message::new(
            "system",
            format!("Live transcript of the meeting the user is in right now (most recent last). Use it as context when relevant:\n{}", tail_chars(transcript, TRANSCRIPT_IN_PROMPT)),
        ));
    }
    let start = history.len().saturating_sub(HISTORY_IN_PROMPT);
    for m in &history[start..] {
        if m.kind == "error" {
            continue;
        }
        let content = match (m.kind.as_str(), m.role.as_str()) {
            ("screenshot", _) => format!("[Screenshot analysis]\n{}", m.text),
            ("auto", "user") => format!("[Heard in the meeting] {}", m.text),
            _ => m.text.clone(),
        };
        messages.push(Message::new(&m.role, content));
    }
    messages
}

/// How a heard utterance is answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reply {
    /// The user pressed Answer: always answered.
    Forced,
    /// Only technical and professional questions.
    Technical,
    /// Any question, whatever the topic.
    All,
    /// Everything, except what an earlier answer already covers.
    Pause,
}

impl Reply {
    fn from_mode(mode: &str) -> Reply {
        match mode {
            "technical" => Reply::Technical,
            "always" => Reply::Pause,
            _ => Reply::All,
        }
    }
}

impl ChatService {
    pub fn new(deps: ChatDeps) -> Arc<ChatService> {
        Arc::new(ChatService { deps, state: Mutex::new(State { parts: 1, ..Default::default() }), events: Events::default() })
    }

    pub fn is_busy(&self) -> bool {
        self.state.lock().unwrap().busy
    }

    pub fn history(&self) -> Vec<ChatMessage> {
        self.state.lock().unwrap().history.clone()
    }

    /// The chat of an interrupted meeting, back on screen.
    pub fn restore(&self, history: Vec<ChatMessage>) {
        self.state.lock().unwrap().history = history.clone();
        self.events.emit("cleared", &Value::Null);
        for m in history {
            self.events.emit("message", &serde_json::to_value(&m).unwrap_or_default());
        }
    }

    pub fn clear(&self) {
        {
            let mut st = self.state.lock().unwrap();
            st.history.clear();
            st.shots.clear();
            st.collecting = false;
            Self::reset_heard_locked(&mut st);
        }
        self.events.emit("cleared", &Value::Null);
        self.emit_shots();
    }

    /// `prompt`, when given, is what the model gets while chat shows `text` (quick actions).
    pub async fn send(self: Arc<Self>, text: String, prompt: Option<String>) {
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() || !self.try_claim() {
            return;
        }
        self.supersede_probe();
        self.push(None, "user", "text", trimmed.clone());
        let content = prompt.map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).unwrap_or(trimmed);
        self.clone().reply(content, None, "text", None, false).await;
        self.drain_soon();
    }

    /// Hands-free answering, for every finished utterance while listening. "questions": the model decides whether it
    /// calls for an answer and answers in the same call. "always" answers every utterance. The user's own speech
    /// (microphone channel) is context only.
    pub async fn auto_answer(self: Arc<Self>, utterance: Utterance) {
        if self.deps.settings.auto_answer() == "off" || !self.can_auto_answer() {
            return;
        }
        if utterance.channel.as_deref() == Some(crate::transcription::Side::Mic.name()) {
            return;
        }
        let text = utterance.text.trim().to_string();
        {
            let mut st = self.state.lock().unwrap();
            // A very short utterance only counts as the rest of a half-sentence (held, or being checked now).
            if text.is_empty() || (letter_count(&text) < AUTO_ANSWER_MIN_LETTERS && Self::held_fragment(&st).is_none() && !st.checking_unfinished) {
                return;
            }
            if Self::just_answered(&st, &text) {
                return;
            }
            st.queued = Some(match st.queued.take() {
                Some(q) => format!("{q} {text}"),
                None => text,
            });
        }
        self.drain().await;
    }

    fn can_auto_answer(&self) -> bool {
        self.deps.can_auto_answer.as_ref().map_or(true, |f| f())
    }

    fn just_answered(st: &State, text: &str) -> bool {
        matches!(&st.answered, Some((words, at)) if *words == words_of(text) && now_ms() - at < REPEAT_WINDOW_MS)
    }

    fn held_fragment(st: &State) -> Option<String> {
        st.fragment.as_ref().filter(|f| now_ms() - f.at < FRAGMENT_JOIN_MS).map(|f| f.text.clone())
    }

    /// "Answer now": the last thing heard, always answered.
    pub async fn answer_last(self: Arc<Self>) -> bool {
        let Some(last) = self.deps.session.last_utterance() else { return false };
        if !self.try_claim() {
            return false;
        }
        self.supersede_probe();
        {
            // What waits to be checked is this utterance or older: answering it now covers it.
            let mut st = self.state.lock().unwrap();
            st.queued = None;
            st.fragment = None;
        }
        self.clone().answer_utterance(last.text.trim().to_string(), Reply::Forced).await;
        self.drain_soon();
        true
    }

    pub fn shot_count(&self) -> usize {
        self.state.lock().unwrap().shots.len()
    }

    /// { on, count }: whether set mode is on, and how many screenshots are in the set.
    pub fn shots_state(&self) -> Value {
        let st = self.state.lock().unwrap();
        json!({ "on": st.collecting, "count": st.shots.len() })
    }

    fn emit_shots(&self) {
        self.events.emit("shots", &self.shots_state());
    }

    pub fn collecting(&self) -> bool {
        self.state.lock().unwrap().collecting
    }

    /// Turning set mode off drops what was collected.
    pub fn set_collecting(&self, on: bool) {
        {
            let mut st = self.state.lock().unwrap();
            st.collecting = on;
            if !on {
                st.shots.clear();
            }
        }
        self.emit_shots();
    }

    /// Takes a screenshot into the set.
    async fn add_shot(self: Arc<Self>) -> Result<(), String> {
        let restore = self.deps.hide_for_capture.as_ref().map(|h| h());
        let shot = (self.deps.capture)().await;
        if let Some(r) = restore {
            r();
        }
        let shot = shot?;
        self.state.lock().unwrap().shots.push(shot.base64);
        self.emit_shots();
        Ok(())
    }

    pub fn clear_shots(&self) {
        self.state.lock().unwrap().shots.clear();
        self.emit_shots();
    }

    /// Sends the whole set as one request, with what the user typed. A failed request keeps the set.
    pub async fn send_shots(self: Arc<Self>, text: String) -> Result<Value, String> {
        if !self.try_claim() {
            return Err(t("Wait for the current answer to finish."));
        }
        let shots = std::mem::take(&mut self.state.lock().unwrap().shots);
        if shots.is_empty() {
            self.set_busy(false);
            return Err(t("The set is empty."));
        }
        self.emit_shots();
        let typed = text.trim();
        let ask = if typed.is_empty() { format!("{SET_PROMPT} {IMAGE_PROMPT}") } else { format!("{SET_PROMPT} {typed}") };
        let result = self.ask_about(&shots, &ask, typed).await;
        match &result {
            Ok(_) => self.set_collecting(false),
            Err(_) => {
                let mut st = self.state.lock().unwrap();
                let added = std::mem::replace(&mut st.shots, shots);
                st.shots.extend(added);
                drop(st);
                self.emit_shots();
            }
        }
        result
    }

    /// A picture the user picked or pasted (base64 JPEG): attached until they press send, set mode or not.
    pub fn attach(&self, jpeg: String) {
        self.state.lock().unwrap().shots.push(jpeg);
        self.emit_shots();
    }

    /// One question about pictures: what the user typed and the answer (or the error) go into the chat.
    async fn ask_about(self: &Arc<Self>, pictures: &[String], ask: &str, typed: &str) -> Result<Value, String> {
        self.supersede_probe();
        if !typed.is_empty() {
            self.push(None, "user", "text", typed.to_string());
        }
        let (system, version) = self.system_prompt();
        let outcome = self.deps.llm.vision(pictures, ask, Some(&system)).await;
        if self.state.lock().unwrap().epoch != version {
            return Err(String::new());
        }
        let result = match outcome {
            Ok(res) => {
                let shown = self.take_notes(&res.text, version);
                let answer = if shown.is_empty() { t("(no description)") } else { shown };
                self.push(None, "assistant", "screenshot", answer);
                Ok(json!({ "text": res.text, "tokens": res.tokens }))
            }
            Err(e) => {
                self.push(None, "assistant", "error", e.message.clone());
                Err(e.message)
            }
        };
        self.set_busy(false);
        self.drain_soon();
        result
    }

    /// The camera, the area selection and the shortcut all come here: sent at once, or collected in set mode.
    pub async fn screenshot(self: Arc<Self>, prompt: Option<String>) -> Result<Value, String> {
        if self.collecting() {
            if let Err(e) = self.clone().add_shot().await {
                self.push(None, "assistant", "error", e.clone());
                return Err(e);
            }
            return Ok(Value::Null);
        }
        if !self.try_claim() {
            return Err(t("Wait for the current answer to finish."));
        }
        self.supersede_probe();
        let restore = self.deps.hide_for_capture.as_ref().map(|h| h());
        let (system, version) = self.system_prompt();
        let result: Result<Value, String> = async {
            let shot = (self.deps.capture)().await;
            if let Some(r) = restore {
                r();
            }
            let shot = shot?;
            let p = prompt.map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).unwrap_or_else(|| SCREENSHOT_PROMPT.to_string());
            let res = self.deps.llm.vision(std::slice::from_ref(&shot.base64), &p, Some(&system)).await.map_err(|e| e.message.clone())?;
            if self.state.lock().unwrap().epoch != version {
                return Ok(Value::Null);
            }
            let shown = self.take_notes(&res.text, version);
            let text = if shown.is_empty() { t("(no description)") } else { shown };
            self.push(None, "assistant", "screenshot", text);
            Ok(json!({ "text": res.text, "tokens": res.tokens, "dimensions": format!("{}x{}", shot.width, shot.height) }))
        }
        .await;
        if self.state.lock().unwrap().epoch != version {
            return result.map(|_| Value::Null);
        }
        if let Err(e) = &result {
            self.push(None, "assistant", "error", e.clone());
        }
        self.set_busy(false);
        self.drain_soon();
        result
    }

    /// Checks queued utterances one at a time; pauses while a visible reply runs.
    async fn drain(self: Arc<Self>) {
        {
            let mut st = self.state.lock().unwrap();
            if st.draining {
                return;
            }
            st.draining = true;
        }
        loop {
            let next = {
                let mut st = self.state.lock().unwrap();
                if st.queued.is_none() || st.busy {
                    break;
                }
                // A half-sentence left unanswered just before is checked together with what followed it.
                let held = Self::held_fragment(&st);
                st.parts = if held.is_some() { st.fragment.as_ref().map_or(1, |f| f.parts) + 1 } else { 1 };
                let queued = st.queued.take().unwrap_or_default();
                let next = match &held {
                    Some(h) => tail_chars(&format!("{h} {queued}"), FRAGMENT_MAX_CHARS),
                    None => queued,
                };
                st.fragment = None;
                let mode = self.deps.settings.auto_answer();
                if mode == "off" || !self.can_auto_answer() {
                    break;
                }
                // Answered while it waited in the queue; or a short leftover with no half-sentence to complete.
                if Self::just_answered(&st, &next) || (held.is_none() && letter_count(&next) < AUTO_ANSWER_MIN_LETTERS) {
                    continue;
                }
                (next, Reply::from_mode(&mode))
            };
            self.clone().answer_utterance(next.0, next.1).await;
        }
        self.state.lock().unwrap().draining = false;
    }

    fn drain_soon(self: &Arc<Self>) {
        if self.state.lock().unwrap().queued.is_some() {
            tokio::spawn(self.clone().drain());
        }
    }

    /// A user action wins over an undecided auto-answer check: cancelled. The request was already read (its input tokens are spent), but the rest of the reply is never written.
    fn supersede_probe(&self) {
        if let Some(p) = self.state.lock().unwrap().probe.take() {
            p.superseded.store(true, Ordering::SeqCst);
            p.cancel.cancel();
        }
    }

    async fn answer_utterance(self: Arc<Self>, text: String, how: Reply) {
        let may_decline = how != Reply::Forced;
        // About a third of real utterances end without punctuation: some cut mid-sentence by a pause, most complete.
        let unfinished = matches!(how, Reply::Technical | Reply::All) && !sentence_end(&text);
        let rule = match how {
            Reply::Forced => "The user did not type the last message: it was just heard in the meeting. The user wants an answer to it: answer it directly: give the answer itself, ready to say out loud, never advice about how to answer.".to_string(),
            Reply::Technical | Reply::All => {
                let base = if how == Reply::Technical { rules::TECHNICAL } else { rules::ALL_QUESTIONS };
                let base = format!("{base}\n\n{}", rules::SCREEN);
                if unfinished { format!("{base}\n\n{}", rules::UNFINISHED) } else { base }
            }
            Reply::Pause => rules::EVERY_PAUSE.to_string(),
        };
        let ask = format!("Heard in the meeting: \"{text}\"");
        self.state.lock().unwrap().checking_unfinished = unfinished;
        let message = self.clone().reply(ask, Some(rule), "auto", Some(text.clone()), may_decline).await;
        let mut st = self.state.lock().unwrap();
        st.checking_unfinished = false;
        // Left unanswered and unfinished by the AI itself: held, to be checked again with whatever is heard next.
        // Not when the user overrode the check or it failed, not a long piece of talk, and not for ever.
        st.fragment = if unfinished && st.model_skipped && st.parts < FRAGMENT_MAX_PARTS && text.chars().count() <= FRAGMENT_HOLD_MAX_CHARS {
            Some(Fragment { text: text.clone(), at: now_ms(), parts: st.parts })
        } else {
            None
        };
        if let Some(m) = message {
            st.answered = Some((words_of(&text), now_ms()));
            drop(st);
            self.events.emit("auto-answer", &serde_json::to_value(&m).unwrap_or_default());
        }
    }

    /// Takes the one place for a visible reply; false when another one is on its way. The check and the taking are one
    /// step, so two requests starting together cannot both get it.
    fn try_claim(&self) -> bool {
        {
            let mut st = self.state.lock().unwrap();
            if st.busy {
                return false;
            }
            st.busy = true;
        }
        self.events.emit("busy", &json!(true));
        true
    }

    /// Become visible: show what was heard and mark chat busy. Refused if a user action took over, or if a reply is
    /// already on its way (the check and the taking are one step).
    fn commit(&self, probe: &Option<Arc<Probe>>, heard: &Option<String>, live: &Live) -> bool {
        {
            let mut st = self.state.lock().unwrap();
            if let Some(p) = probe {
                if p.superseded.load(Ordering::SeqCst) || st.busy {
                    return false;
                }
                st.probe = None;
            }
            st.busy = true;
            st.live = Some(live.clone());
        }
        if let Some(h) = heard {
            self.push(None, "user", "auto", h.clone());
        }
        self.events.emit("busy", &json!(true));
        true
    }

    /// One LLM turn. For an auto-answer, `heard` is shown only once the reply commits to answering; with `gate`, the
    /// start of the stream is held back until it is clear whether the model answered or skipped.
    async fn reply(self: Arc<Self>, user_content: String, rule: Option<String>, kind: &str, heard: Option<String>, gate: bool) -> Option<ChatMessage> {
        // Made before the state is locked: it reads the working copies, which live in the same state.
        let (system, version) = self.system_prompt();
        let (messages, probe) = {
            let mut st = self.state.lock().unwrap();
            // send() has already shown the user's message; an auto-answer has not shown anything yet.
            let history = if heard.is_none() && !st.history.is_empty() { &st.history[..st.history.len() - 1] } else { &st.history[..] };
            let mut messages = build_messages(&system, history, &self.deps.session.transcript_text());
            // What to do with this one request (an auto-answer's rule) is a rule, so it travels as one.
            messages.extend(rule.map(|r| Message::new("system", r)));
            messages.push(Message::new("user", user_content));
            st.model_skipped = false;
            let probe = gate.then(|| Arc::new(Probe { superseded: AtomicBool::new(false), cancel: CancellationToken::new() }));
            if let Some(p) = &probe {
                st.probe = Some(p.clone());
            }
            (messages, probe)
        };
        let id = new_id();
        let cancel = probe.as_ref().map(|p| p.cancel.clone()).unwrap_or_default();
        let live = Live { id: id.clone(), kind: kind.to_string(), text: String::new(), cancel: cancel.clone() };
        // Per-reply stream state.
        let local = Arc::new(Mutex::new(Local { gate: if probe.is_some() { Gate::Wait } else { Gate::Answer }, committed: false, head: String::new(), tail: TailFilter::default() }));
        if probe.is_none() && self.commit(&probe, &heard, &live) {
            local.lock().unwrap().committed = true;
        }
        let on_chunk: OnChunk = {
            let me = self.clone();
            let local = local.clone();
            let probe = probe.clone();
            let heard = heard.clone();
            let id = id.clone();
            let live = live.clone();
            Box::new(move |delta: &str| {
                let mut l = local.lock().unwrap();
                match l.gate {
                    Gate::Skip => {}
                    Gate::Wait => {
                        l.head.push_str(delta);
                        let decision = gate_decision(&l.head);
                        if decision == Gate::Wait {
                            return;
                        }
                        let committed = decision == Gate::Answer && me.commit(&probe, &heard, &live);
                        l.gate = if committed { Gate::Answer } else { Gate::Skip };
                        if committed {
                            l.committed = true;
                            let head = l.head.clone();
                            let shown = l.tail.feed(&head);
                            if !shown.is_empty() {
                                me.show_chunk(version, &id, &shown);
                            }
                        }
                    }
                    Gate::Answer => {
                        let shown = l.tail.feed(delta);
                        if !shown.is_empty() {
                            me.show_chunk(version, &id, &shown);
                        }
                    }
                }
            })
        };
        let task = if probe.is_some() { Task::Auto } else { Task::Answer };
        let result = self.deps.llm.chat(messages, Some(on_chunk), task, Some(cancel)).await;
        // The meeting ended (or a new one began) while this was being written: it was frozen as it stood.
        if self.state.lock().unwrap().epoch != version {
            return None;
        }
        let superseded = probe.as_ref().map_or(false, |p| p.superseded.load(Ordering::SeqCst));
        let out = match result {
            Ok(res) => {
                let outcome = local.lock().unwrap().gate;
                let mut shown = true;
                if outcome != Gate::Answer {
                    let committed_now = outcome != Gate::Skip && gate_decision(&res.text) == Gate::Answer && self.commit(&probe, &heard, &live);
                    if committed_now {
                        local.lock().unwrap().committed = true;
                    } else {
                        shown = false;
                    }
                }
                if !shown {
                    let mut st = self.state.lock().unwrap();
                    if !superseded {
                        crate::info!("auto-answer", "no answer needed: {}", heard.as_deref().unwrap_or("").chars().take(120).collect::<String>());
                        st.model_skipped = true;
                    }
                    st.probe_failures = 0;
                    None
                } else if probe.is_some() && res.text.contains(SKIP_TOKEN) {
                    // It explained itself and only then asked to keep silent: what was streamed is taken back.
                    crate::info!("auto-answer", "dropped a reply that ended with the skip marker");
                    {
                        let mut st = self.state.lock().unwrap();
                        st.model_skipped = !superseded;
                        st.probe_failures = 0;
                    }
                    self.events.emit("dropped", &json!({ "id": id }));
                    None
                } else {
                    if probe.is_some() {
                        self.state.lock().unwrap().probe_failures = 0;
                    }
                    let shown = self.take_notes(&res.text, version);
                    let text = if shown.is_empty() { t("(empty reply)") } else { shown };
                    Some(self.push(Some(id.clone()), "assistant", kind, text))
                }
            }
            Err(err) => {
                if local.lock().unwrap().committed {
                    self.push(Some(id.clone()), "assistant", "error", err.message.clone());
                } else {
                    crate::warn!("auto-answer", "failed: {}", err.message.clone());
                    if !superseded {
                        self.note_probe_failure(&err);
                    }
                }
                None
            }
        };
        {
            let mut st = self.state.lock().unwrap();
            if let (Some(p), Some(current)) = (&probe, &st.probe) {
                if Arc::ptr_eq(p, current) {
                    st.probe = None;
                }
            }
        }
        if local.lock().unwrap().committed {
            self.state.lock().unwrap().live = None;
            self.set_busy(false);
        }
        out
    }

    /// A hands-free check failed: said after three in a row. Each reason once, again only if it still fails minutes later.
    fn note_probe_failure(&self, err: &LlmError) {
        let reason = err.message.clone();
        {
            let mut st = self.state.lock().unwrap();
            st.probe_failures += 1;
            if st.probe_failures < PROBE_FAILURES_BEFORE_NOTICE {
                return;
            }
            if let Some((text, at)) = &st.probe_failure {
                if *text == reason && now_ms() - at < PROBE_FAILURE_REPEAT_MS {
                    return;
                }
            }
            st.probe_failure = Some((reason.clone(), now_ms()));
        }
        let text = format!("{} {reason}", t("Auto-answer is paused."));
        self.push(None, "assistant", "error", text);
    }

    fn reset_heard_locked(st: &mut State) {
        st.queued = None;
        st.fragment = None;
        st.answered = None;
        st.probe_failure = None;
        st.probe_failures = 0;
    }

    /// A new session, or the chat was cleared: nothing heard before counts any more.
    pub fn reset_heard(&self) {
        Self::reset_heard_locked(&mut self.state.lock().unwrap());
    }

    /// The system prompt, and the version of the copies it was made from.
    fn system_prompt(&self) -> (String, u64) {
        let prompt = self.deps.settings.active_prompt();
        let (resume, vacancy, version) = self.work_texts(&prompt);
        let text = compose_with_work(&prompt, &resume, &vacancy, &self.deps.settings.answer_length(), &self.deps.settings.answer_style(), &self.deps.llm.language_instruction(None));
        (text, version)
    }

    /// The meeting's copies of the resume and the vacancy; made from the saved ones the first time they are needed.
    fn work_texts(&self, prompt: &Prompt) -> (String, String, u64) {
        let mut st = self.state.lock().unwrap();
        let resume = st.work_resume.get_or_insert_with(|| prompt.resume.clone().unwrap_or_default().trim().to_string()).clone();
        let vacancy = st.work_vacancy.get_or_insert_with(|| prompt.vacancy.clone().unwrap_or_default().trim().to_string()).clone();
        (resume, vacancy, st.epoch)
    }

    /// A reply without the notes at its end; what the notes say goes into the working copies. The copies are read, changed
    /// and put back in one go under the lock, so two replies finishing together cannot lose each other's lines.
    /// `version` is the version of the copies the reply was made from: notes written against other copies are dropped,
    /// their line numbers would point at the wrong lines.
    fn take_notes(&self, reply: &str, version: u64) -> String {
        let (shown, raw) = work_copy::split_tail(reply);
        let Some(notes) = raw.as_deref().and_then(work_copy::parse_notes) else { return shown };
        if notes.resume.is_empty() && notes.job.is_empty() {
            return shown;
        }
        let prompt = self.deps.settings.active_prompt();
        let (resume, vacancy) = {
            let mut st = self.state.lock().unwrap();
            if st.epoch != version {
                crate::info!("chat", "notes dropped: the copies changed while the reply was written");
                return shown;
            }
            let resume = st.work_resume.take().unwrap_or_else(|| prompt.resume.clone().unwrap_or_default().trim().to_string());
            let vacancy = st.work_vacancy.take().unwrap_or_else(|| prompt.vacancy.clone().unwrap_or_default().trim().to_string());
            let resume = if notes.resume.is_empty() { resume } else { work_copy::insert_lines(&resume, &notes.resume) };
            let vacancy = if notes.job.is_empty() { vacancy } else { work_copy::insert_lines(&vacancy, &notes.job) };
            st.work_resume = Some(resume.clone());
            st.work_vacancy = Some(vacancy.clone());
            (resume, vacancy)
        };
        crate::info!("chat", "notes: {} lines into the resume, {} into the vacancy", notes.resume.len(), notes.job.len());
        self.events.emit("work", &json!({ "resume": resume, "vacancy": vacancy }));
        shown
    }

    /// The copies of an interrupted meeting, back.
    pub fn restore_work(&self, resume: Option<String>, vacancy: Option<String>) {
        let mut st = self.state.lock().unwrap();
        st.work_resume = resume;
        st.work_vacancy = vacancy;
        st.epoch += 1;
    }

    /// A new session: whatever is being written is stopped, and the chat and the copies of the resume and the vacancy
    /// start again from nothing.
    pub fn new_session(&self) {
        self.freeze();
        {
            let mut st = self.state.lock().unwrap();
            st.work_resume = None;
            st.work_vacancy = None;
            st.epoch += 1;
        }
        self.clear();
    }

    /// What is being written stops where it is and stays as it stood. Nothing is added to it, and nothing it says goes
    /// into the copies.
    pub fn freeze(&self) {
        self.supersede_probe();
        let live = {
            let mut st = self.state.lock().unwrap();
            st.epoch += 1;
            st.live.take()
        };
        if let Some(l) = live {
            l.cancel.cancel();
            if !l.text.is_empty() {
                self.push(Some(l.id), "assistant", &l.kind, l.text);
            }
        }
        self.set_busy(false);
    }

    /// A piece of the reply that is being written, to the screen and into what is on screen so far.
    fn show_chunk(&self, epoch: u64, id: &str, text: &str) {
        {
            let mut st = self.state.lock().unwrap();
            if st.epoch != epoch {
                return;
            }
            if let Some(l) = st.live.as_mut() {
                l.text.push_str(text);
            }
        }
        self.events.emit("chunk", &json!({ "id": id, "text": text }));
    }

    /// The copies as they are now: None when they were never needed.
    pub fn work_copies(&self) -> (Option<String>, Option<String>) {
        let st = self.state.lock().unwrap();
        (st.work_resume.clone(), st.work_vacancy.clone())
    }

    fn push(&self, id: Option<String>, role: &str, kind: &str, text: String) -> ChatMessage {
        let message = ChatMessage { id: id.unwrap_or_else(new_id), role: role.into(), kind: kind.into(), text, timestamp: now_ms() };
        {
            let mut st = self.state.lock().unwrap();
            st.history.push(message.clone());
            if st.history.len() > MAX_HISTORY {
                let cut = st.history.len() - MAX_HISTORY;
                st.history.drain(..cut);
            }
        }
        self.events.emit("message", &serde_json::to_value(&message).unwrap_or_default());
        message
    }

    fn set_busy(&self, value: bool) {
        self.state.lock().unwrap().busy = value;
        self.events.emit("busy", &json!(value));
    }
}

#[cfg(test)]
mod tests;
