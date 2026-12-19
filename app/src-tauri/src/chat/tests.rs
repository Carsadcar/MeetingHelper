//! Port of tests/chat-auto.test.ts and tests/chat.test.ts: the answering code with a fake AI. Every call is
//! recorded with what it was asked, and answers when the test says.

use super::*;
use crate::llm::LlmResult;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

struct Call {
    heard: String,
    task: Task,
    cancel: Option<CancellationToken>,
    messages: Vec<Message>,
    tx: Option<oneshot::Sender<Result<LlmResult, LlmError>>>,
    on_chunk: Option<OnChunk>,
}

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<Call>>,
    seen: Mutex<Vec<(usize, String)>>,
    vision_fails: AtomicBool,
    vision_text: Mutex<String>,
}

#[async_trait::async_trait]
impl Chat for Fake {
    async fn chat(&self, messages: Vec<Message>, on_chunk: Option<OnChunk>, task: Task, cancel: Option<CancellationToken>) -> Result<LlmResult, LlmError> {
        static HEARD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?s)^Heard in the meeting: "(.*)"$"#).unwrap());
        let ask = messages.last().map(|m| m.content.clone()).unwrap_or_default();
        let heard = HEARD.captures(&ask).map(|c| c[1].to_string()).unwrap_or(ask);
        let (tx, rx) = oneshot::channel();
        self.calls.lock().unwrap().push(Call { heard, task, cancel, messages, tx: Some(tx), on_chunk });
        rx.await.unwrap_or_else(|_| Err(LlmError::message("dropped")))
    }
    async fn vision(&self, b: &[String], p: &str, _s: Option<&str>) -> Result<LlmResult, LlmError> {
        self.seen.lock().unwrap().push((b.len(), p.to_string()));
        if self.vision_fails.load(Ordering::SeqCst) {
            return Err(LlmError::message("down"));
        }
        Ok(LlmResult { text: self.vision_text.lock().unwrap().clone(), tokens: 10 })
    }
    fn language_instruction(&self, _code: Option<&str>) -> String {
        "Respond in English.".into()
    }
}

struct FakeSettings {
    mode: Mutex<String>,
    length: String,
    prompt: Prompt,
}

impl ChatSettings for FakeSettings {
    fn auto_answer(&self) -> String {
        self.mode.lock().unwrap().clone()
    }
    fn answer_length(&self) -> String {
        self.length.clone()
    }
    fn answer_style(&self) -> String {
        "points".into()
    }
    fn active_prompt(&self) -> Prompt {
        self.prompt.clone()
    }
}

#[derive(Default)]
struct FakeSession {
    last: Mutex<Option<Utterance>>,
}

impl SessionView for FakeSession {
    fn transcript_text(&self) -> String {
        String::new()
    }
    fn last_utterance(&self) -> Option<Utterance> {
        self.last.lock().unwrap().clone()
    }
}

struct H {
    chat: Arc<ChatService>,
    llm: Arc<Fake>,
    session: Arc<FakeSession>,
    shown: Arc<Mutex<Vec<ChatMessage>>>,
    allowed: Arc<AtomicBool>,
}

fn default_prompt() -> Prompt {
    serde_json::from_value(SHARED.default_prompt.clone()).unwrap()
}

fn setup(mode: &str) -> H {
    let llm = Arc::new(Fake::default());
    let session = Arc::new(FakeSession::default());
    let allowed = Arc::new(AtomicBool::new(true));
    let a = allowed.clone();
    let chat = ChatService::new(ChatDeps {
        settings: Arc::new(FakeSettings { mode: Mutex::new(mode.into()), length: "auto".into(), prompt: default_prompt() }),
        llm: llm.clone(),
        session: session.clone(),
        capture: Arc::new(|| Box::pin(async { Ok(Capture { base64: "x".into(), width: 10, height: 10 }) })),
        hide_for_capture: None,
        can_auto_answer: Some(Arc::new(move || a.load(Ordering::SeqCst))),
    });
    let shown = Arc::new(Mutex::new(vec![]));
    let sink = shown.clone();
    chat.events.on("message", move |m| sink.lock().unwrap().push(serde_json::from_value(m.clone()).unwrap()));
    H { chat, llm, session, shown, allowed }
}

impl H {
    fn them(&self, text: &str) -> Utterance {
        let u = Utterance { text: text.into(), speaker: None, channel: Some(crate::transcription::Side::System.name().into()), timestamp: now_ms() };
        *self.session.last.lock().unwrap() = Some(u.clone());
        u
    }
    /// `void chat.autoAnswer(them(text))`
    fn hear(&self, text: &str) {
        tokio::spawn(self.chat.clone().auto_answer(self.them(text)));
    }
    fn answer_last(&self) -> JoinHandle<bool> {
        tokio::spawn(self.chat.clone().answer_last())
    }
    fn send(&self, text: &str) {
        tokio::spawn(self.chat.clone().send(text.into(), None));
    }
    fn calls(&self) -> usize {
        self.llm.calls.lock().unwrap().len()
    }
    fn heard(&self, i: usize) -> String {
        self.llm.calls.lock().unwrap()[i].heard.clone()
    }
    fn last_heard(&self) -> String {
        self.llm.calls.lock().unwrap().last().unwrap().heard.clone()
    }
    /// What this request told the model to do: the rule (a system message) and the newest message.
    fn ask(&self, i: usize) -> String {
        let messages = self.llm.calls.lock().unwrap()[i].messages.clone();
        messages[messages.len() - 2..].iter().map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n")
    }
    fn finish(&self, i: usize, reply: &str) {
        let (tx, chunk) = {
            let mut calls = self.llm.calls.lock().unwrap();
            let Some(c) = calls.get_mut(i) else { return };
            (c.tx.take(), c.on_chunk.take())
        };
        if let Some(mut f) = chunk {
            f(reply);
        }
        if let Some(tx) = tx {
            let _ = tx.send(Ok(LlmResult { text: reply.into(), tokens: 1 }));
        }
    }
    fn finish_last(&self, reply: &str) {
        self.finish(self.calls() - 1, reply);
    }
    fn fail(&self, i: usize, err: LlmError) {
        let tx = self.llm.calls.lock().unwrap()[i].tx.take();
        if let Some(tx) = tx {
            let _ = tx.send(Err(err));
        }
    }
    fn fail_last(&self, err: LlmError) {
        self.fail(self.calls() - 1, err);
    }
    fn answers(&self) -> Vec<ChatMessage> {
        self.shown.lock().unwrap().iter().filter(|m| m.role == "assistant" && m.kind != "error").cloned().collect()
    }
    fn errors(&self) -> Vec<ChatMessage> {
        self.shown.lock().unwrap().iter().filter(|m| m.kind == "error").cloned().collect()
    }
}

async fn tick() {
    tokio::time::sleep(Duration::from_millis(3)).await;
}

fn down() -> LlmError {
    LlmError { status: Some(503), message: "503".into(), ..Default::default() }
}

fn aborted() -> LlmError {
    LlmError { aborted: true, message: "Request was aborted.".into(), ..Default::default() }
}

#[tokio::test]
async fn a_question_the_speaker_pauses_inside_is_checked_again_as_one_with_its_rest() {
    let h = setup("questions");
    h.hear("So how would you design,");
    tick().await;
    assert_eq!(h.calls(), 1);
    h.hear("a rate limiter for a public API?");
    tick().await;
    assert_eq!(h.calls(), 1);
    h.finish(0, SKIP_TOKEN);
    tick().await;
    assert_eq!(h.calls(), 2);
    assert_eq!(h.heard(1), "So how would you design, a rate limiter for a public API?");
}

#[tokio::test]
async fn three_sentences_said_one_after_another_are_joined_while_the_first_is_answered() {
    let h = setup("questions");
    h.hear("Tell me about yourself.");
    tick().await;
    h.hear("What did you build at Acme?");
    tick().await;
    h.hear("And why did you leave?");
    tick().await;
    h.finish(0, "**I am a backend engineer.**");
    tick().await;
    assert_eq!(h.calls(), 2);
    assert_eq!(h.heard(1), "What did you build at Acme? And why did you leave?");
    h.finish(1, "**I built the billing service.**");
    tick().await;
    assert_eq!(h.answers().len(), 2);
}

#[tokio::test]
async fn answer_now_during_a_check_answers_once() {
    let h = setup("questions");
    h.hear("What is Kafka?");
    tick().await;
    assert_eq!(h.calls(), 1);
    let pressed = h.answer_last();
    tick().await;
    assert_eq!(h.calls(), 2);
    h.finish(0, "**Kafka is a log.**"); // the check would have answered too: it must stay invisible
    h.finish(1, "**Kafka is a distributed log.**");
    pressed.await.unwrap();
    tick().await;
    assert_eq!(h.answers().len(), 1);
    assert_eq!(h.calls(), 2);
}

#[tokio::test]
async fn an_utterance_heard_during_an_answer_then_answer_now_for_it_gives_one_answer() {
    let h = setup("questions");
    h.send("explain kafka");
    tick().await;
    h.hear("How do consumer groups rebalance?");
    tick().await;
    assert_eq!(h.calls(), 1);
    h.finish(0, "**Kafka is a log.**");
    tick().await;
    assert_eq!(h.calls(), 2);
    let pressed = h.answer_last();
    tick().await;
    h.finish(1, "**They rebalance on membership change.**");
    h.finish(2, "**Groups rebalance when members join or leave.**");
    pressed.await.unwrap();
    tick().await;
    assert_eq!(h.answers().iter().filter(|m| m.kind == "auto").count(), 1);
}

#[tokio::test]
async fn answer_now_twice_for_the_same_utterance_answers_twice() {
    let h = setup("off");
    h.them("What is Kafka?");
    let first = h.answer_last();
    tick().await;
    h.finish(0, "**Kafka is a log.**");
    first.await.unwrap();
    let second = h.answer_last();
    tick().await;
    assert_eq!(h.calls(), 2);
    h.finish(1, "**Kafka is a log.**");
    second.await.unwrap();
    assert_eq!(h.answers().len(), 2);
}

#[tokio::test]
async fn answer_now_for_an_utterance_already_auto_answered_answers_again() {
    let h = setup("questions");
    h.hear("What is Kafka?");
    tick().await;
    h.finish(0, "**Kafka is a log.**");
    tick().await;
    assert_eq!(h.answers().len(), 1);
    let pressed = h.answer_last();
    tick().await;
    assert_eq!(h.calls(), 2);
    h.finish(1, "**Kafka is a distributed log.**");
    pressed.await.unwrap();
    assert_eq!(h.answers().len(), 2);
}

#[tokio::test]
async fn answer_now_while_the_utterance_waits_in_the_queue() {
    let h = setup("questions");
    h.send("explain kafka");
    tick().await;
    h.hear("How do consumer groups rebalance?");
    tick().await;
    h.finish(0, "**Kafka is a log.**");
    tick().await;
    assert_eq!(h.calls(), 2);
    h.finish(1, SKIP_TOKEN);
    tick().await;
    h.send("and partitions?");
    tick().await;
    h.hear("What about exactly-once delivery?");
    tick().await;
    h.finish(2, "**Partitions split a topic.**");
    tick().await;
    let before = h.calls();
    let pressed = h.answer_last();
    tick().await;
    for i in (before - 1)..h.calls() {
        h.finish(i, "**Use idempotent producers and transactions.**");
    }
    pressed.await.unwrap();
    tick().await;
    assert_eq!(h.answers().iter().filter(|m| m.kind == "auto").count(), 1);
}

#[tokio::test]
async fn answer_now_for_an_utterance_waiting_behind_a_check_is_answered_once() {
    let h = setup("questions");
    h.hear("Let me think about the next one.");
    tick().await;
    assert_eq!(h.calls(), 1);
    h.hear("How do consumer groups rebalance?");
    tick().await;
    let pressed = h.answer_last();
    tick().await;
    assert_eq!(h.calls(), 2);
    h.finish(0, SKIP_TOKEN);
    h.finish(1, "**They rebalance when members join or leave.**");
    pressed.await.unwrap();
    tick().await;
    assert_eq!(h.answers().len(), 1);
    assert_eq!(h.calls(), 2);
}

#[tokio::test]
async fn the_same_words_heard_again_right_after_their_answer_are_not_sent_again() {
    let h = setup("questions");
    h.hear("Why should we hire you?");
    tick().await;
    h.finish(0, "**Because I ship.**");
    tick().await;
    h.hear("why should we hire you");
    tick().await;
    assert_eq!(h.calls(), 1);
    assert_eq!(h.answers().len(), 1);
    h.hear("Why should we promote you?");
    tick().await;
    assert_eq!(h.calls(), 2);
}

#[tokio::test]
async fn tells_the_ai_when_the_speaker_stopped_mid_sentence_and_only_then() {
    let h = setup("questions");
    h.hear("So how would you design,");
    tick().await;
    assert!(h.ask(0).contains("no punctuation at the end"));
    let messages = h.llm.calls.lock().unwrap()[0].messages.clone();
    assert!(messages.last().unwrap().content.starts_with("Heard in the meeting:") && !messages.last().unwrap().content.contains("Decide"), "only the heard words as the user's message");
    assert!(messages[messages.len() - 2].role == "system" && messages[messages.len() - 2].content.contains("Decide"));
    h.finish(0, SKIP_TOKEN);
    tick().await;
    h.hear("a rate limiter for a public API?");
    tick().await;
    assert_eq!(h.heard(1), "So how would you design, a rate limiter for a public API?");
    assert!(!h.ask(1).contains("no punctuation at the end"));
}

#[tokio::test]
async fn a_half_sentence_is_not_carried_on_after_it_was_answered_or_when_complete() {
    let h = setup("questions");
    h.hear("So how would you design,");
    tick().await;
    h.finish(0, "**I would start with the requirements.**");
    tick().await;
    h.hear("What is Kafka?");
    tick().await;
    assert_eq!(h.heard(1), "What is Kafka?");
    h.finish(1, SKIP_TOKEN);
    tick().await;
    h.hear("And what about Redis?");
    tick().await;
    assert_eq!(h.heard(2), "And what about Redis?");
}

#[tokio::test]
async fn a_short_rest_of_an_unfinished_sentence_is_checked_with_it() {
    let h = setup("questions");
    h.hear("UDP");
    tick().await;
    assert_eq!(h.calls(), 0);
    h.hear("explain the difference between TCP and");
    tick().await;
    h.finish(0, SKIP_TOKEN);
    tick().await;
    h.hear("UDP");
    tick().await;
    assert_eq!(h.calls(), 2);
    assert_eq!(h.heard(1), "explain the difference between TCP and UDP");
}

#[tokio::test]
async fn server_trouble_is_said_after_three_failures_in_a_row_and_a_working_check_resets_the_count() {
    let h = setup("questions");
    let steps = [("What is Kafka?", true), ("And what is a partition?", true), ("Nice weather today.", false), ("How do offsets work?", true), ("What is a consumer group?", true)];
    for (text, fail) in steps {
        h.hear(text);
        tick().await;
        if fail {
            h.fail_last(down());
        } else {
            h.finish_last(SKIP_TOKEN);
        }
        tick().await;
    }
    assert_eq!(h.errors().len(), 0);
    h.hear("And what is a broker?");
    tick().await;
    h.fail_last(down());
    tick().await;
    assert_eq!(h.errors().len(), 1);
    assert!(h.errors()[0].text.contains("Auto-answer is paused."));
}

#[tokio::test]
async fn the_short_rest_arriving_while_the_half_is_checked_is_not_lost() {
    let h = setup("questions");
    h.hear("explain the difference between TCP and");
    tick().await;
    h.hear("UDP");
    tick().await;
    assert_eq!(h.calls(), 1);
    h.finish(0, SKIP_TOKEN);
    tick().await;
    assert_eq!(h.calls(), 2);
    assert_eq!(h.heard(1), "explain the difference between TCP and UDP");
}

#[tokio::test]
async fn a_short_utterance_during_a_check_that_answers_is_dropped() {
    let h = setup("questions");
    h.hear("so what is Kafka");
    tick().await;
    h.hear("Hm.");
    tick().await;
    h.finish(0, "**Kafka is a log.**");
    tick().await;
    assert_eq!(h.calls(), 1);
    assert_eq!(h.answers().len(), 1);
}

#[tokio::test]
async fn clearing_the_chat_forgets_what_was_just_answered() {
    let h = setup("questions");
    h.hear("What is Kafka?");
    tick().await;
    h.finish(0, "**Kafka is a log.**");
    tick().await;
    h.chat.clear();
    h.hear("What is Kafka?");
    tick().await;
    assert_eq!(h.calls(), 2);
}

#[tokio::test]
async fn a_half_sentence_answered_with_answer_now_is_not_glued_onto_the_next() {
    let h = setup("questions");
    h.hear("so how would you design a rate limiter");
    tick().await;
    let pressed = h.answer_last();
    tick().await;
    h.fail(0, aborted());
    h.finish(1, "**A token bucket in Redis.**");
    pressed.await.unwrap();
    tick().await;
    h.hear("What is Kafka?");
    tick().await;
    assert_eq!(h.last_heard(), "What is Kafka?");
}

#[tokio::test]
async fn a_cancelled_check_ending_quietly_with_half_a_reply_shows_and_holds_nothing() {
    let h = setup("questions");
    h.hear("so how would you design a rate limiter");
    tick().await;
    let pressed = h.answer_last();
    tick().await;
    h.finish(0, "[no-");
    h.finish(1, "**A token bucket in Redis.**");
    pressed.await.unwrap();
    tick().await;
    let texts: Vec<String> = h.chat.history().into_iter().filter(|m| m.role == "assistant").map(|m| m.text).collect();
    assert_eq!(texts, vec!["**A token bucket in Redis.**".to_string()]);
    h.hear("What is Kafka?");
    tick().await;
    assert_eq!(h.last_heard(), "What is Kafka?");
}

#[tokio::test]
async fn a_half_sentence_whose_check_failed_is_not_held() {
    let h = setup("questions");
    h.hear("so how would you design");
    tick().await;
    h.fail(0, down());
    tick().await;
    h.hear("What is Kafka?");
    tick().await;
    assert_eq!(h.last_heard(), "What is Kafka?");
}

#[tokio::test]
async fn a_check_overridden_by_answer_now_is_cancelled_not_left_running() {
    let h = setup("questions");
    h.hear("What is Kafka?");
    tick().await;
    let cancel0 = h.llm.calls.lock().unwrap()[0].cancel.clone().expect("a check can be cancelled");
    assert!(!cancel0.is_cancelled());
    let pressed = h.answer_last();
    tick().await;
    assert!(cancel0.is_cancelled());
    let cancel1 = h.llm.calls.lock().unwrap()[1].cancel.clone().expect("a visible answer can be stopped when the meeting ends");
    assert!(!cancel1.is_cancelled(), "the visible answer is not cancelled by the check it replaced");
    assert_eq!(h.llm.calls.lock().unwrap()[1].task, Task::Answer);
    h.fail(0, aborted());
    h.finish(1, "**Kafka is a log.**");
    pressed.await.unwrap();
    tick().await;
    assert_eq!(h.answers().len(), 1);
    assert_eq!(h.errors().len(), 0);
}

#[tokio::test]
async fn always_mode_answers_every_utterance_fragments_included() {
    let h = setup("always");
    h.hear("Okay, so.");
    tick().await;
    h.finish(0, "**Sure.**");
    tick().await;
    h.hear("Let's talk about Kafka.");
    tick().await;
    h.finish(1, "**Kafka is a log.**");
    tick().await;
    assert_eq!(h.answers().len(), 2);
}

#[tokio::test]
async fn a_screen_analysis_is_not_blocked_by_a_check_still_deciding() {
    let h = setup("questions");
    *h.llm.vision_text.lock().unwrap() = "A code editor with a failing test.".into();
    h.hear("We moved the standup to Thursday.");
    tick().await;
    let shot = h.chat.clone().screenshot(None).await.unwrap();
    assert!(shot["text"].as_str().unwrap().contains("code editor"));
    h.finish(0, SKIP_TOKEN);
    tick().await;
    let kinds: Vec<String> = h.chat.history().into_iter().map(|m| m.kind).collect();
    assert_eq!(kinds, vec!["screenshot".to_string()]);
}

#[tokio::test]
async fn never_auto_answers_the_users_own_microphone() {
    let h = setup("always");
    let u = Utterance { text: "What is Kafka, I would say it is a log".into(), speaker: None, channel: Some(crate::transcription::Side::Mic.name().into()), timestamp: now_ms() };
    h.chat.clone().auto_answer(u).await;
    assert_eq!(h.calls(), 0);
}

#[tokio::test]
async fn asks_nothing_when_the_plan_has_no_auto_answer() {
    let h = setup("questions");
    h.allowed.store(false, Ordering::SeqCst);
    h.hear("So, what is Kafka used for?");
    tick().await;
    assert_eq!(h.calls(), 0);
    h.allowed.store(true, Ordering::SeqCst);
    h.hear("So, what is Kafka used for?");
    tick().await;
    assert_eq!(h.calls(), 1);
}

#[tokio::test]
async fn a_set_of_screenshots_goes_as_one_request_and_is_kept_when_it_fails() {
    let h = setup("off");
    h.chat.set_collecting(true);
    for _ in 0..12 {
        h.chat.clone().screenshot(None).await.unwrap();
    }
    assert!(h.llm.seen.lock().unwrap().is_empty(), "collected, not sent");
    h.llm.vision_fails.store(true, Ordering::SeqCst);
    assert!(h.chat.clone().send_shots("solve it".into()).await.is_err());
    assert_eq!(h.chat.shot_count(), 12, "kept for another try");
    h.llm.vision_fails.store(false, Ordering::SeqCst);
    h.chat.clone().send_shots("solve it".into()).await.unwrap();
    assert_eq!(h.chat.shot_count(), 0);
    assert!(!h.chat.collecting(), "set mode ends with the send");
    let seen = h.llm.seen.lock().unwrap().clone();
    assert_eq!(seen.last().unwrap().0, 12, "no limit on the set");
    assert!(seen.last().unwrap().1.ends_with("solve it"));
    assert!(h.chat.clone().send_shots(String::new()).await.is_err(), "nothing to send");
    h.chat.set_collecting(true);
    h.chat.clone().screenshot(None).await.unwrap();
    h.chat.set_collecting(false);
    assert_eq!(h.chat.shot_count(), 0, "leaving set mode drops the set");
}

#[tokio::test]
async fn an_added_picture_waits_for_send_and_goes_with_what_was_typed() {
    let h = setup("off");
    h.chat.attach("AAAA".into());
    assert!(h.llm.seen.lock().unwrap().is_empty() && h.chat.shot_count() == 1, "attached, not sent");
    h.chat.clone().send_shots("fix this".into()).await.unwrap();
    let seen = h.llm.seen.lock().unwrap().clone();
    assert!(seen.len() == 1 && seen[0].0 == 1 && seen[0].1.ends_with("fix this"));
    assert_eq!(h.chat.shot_count(), 0);
}

fn msg(role: &str, text: &str, kind: &str) -> ChatMessage {
    ChatMessage { id: new_id(), role: role.into(), kind: kind.into(), text: text.into(), timestamp: 0.0 }
}

#[test]
fn build_messages_orders_system_transcript_history_and_labels_turns() {
    let out = build_messages("SYS", &[msg("user", "hi", "text"), msg("assistant", "hello", "text")], "we talked about kafka");
    assert_eq!(out[0], Message::new("system", "SYS"));
    assert!(out[1].content.contains("we talked about kafka"));
    assert_eq!(out[2..], [Message::new("user", "hi"), Message::new("assistant", "hello")]);
    let out = build_messages("SYS", &[msg("assistant", "boom", "error"), msg("assistant", "seen", "screenshot"), msg("user", "what is kafka", "auto")], "   ");
    assert_eq!(out.len(), 3);
    assert_eq!(out[1].content, "[Screenshot analysis]\nseen");
    assert_eq!(out[2].content, "[Heard in the meeting] what is kafka");
    let history: Vec<ChatMessage> = (0..30).map(|i| msg(if i % 2 == 1 { "assistant" } else { "user" }, &format!("m{i}"), "text")).collect();
    let out = build_messages("S", &history, &"x".repeat(10_000));
    assert_eq!(out.iter().filter(|m| m.role != "system").count(), 12);
    assert_eq!(out.last().unwrap().content, "m29");
    assert!(out[1].content.len() < 4200);
}

#[test]
fn compose_system_prompt_adds_notes_layout_length_and_language() {
    let spoken = compose_system_prompt(&default_prompt(), "short", "spoken", "L");
    assert!(spoken.contains("reads aloud word for word") && spoken.contains("2 or 3 sentences") && !spoken.contains("Stop after the catch points"));
    let both = compose_system_prompt(&default_prompt(), "auto", "both", "L");
    assert!(both.contains("at a glance") && both.contains("a line with only ---"));

    let mut p = default_prompt();
    p.notes = Some("I am a data engineer at Acme.".into());
    p.resume = Some("Ten years of Rust.".into());
    p.vacancy = Some("Firmware engineer.".into());
    let out = compose_system_prompt(&p, "short", "points", "Respond in English.");
    assert!(out.starts_with(&default_prompt().content));
    // The resume and the vacancy go in as the meeting's copies, with numbered lines.
    assert!(out.contains("1| Ten years of Rust.") && out.contains("1| Firmware engineer.") && out.contains("I am a data engineer at Acme."));
    assert!(out.contains(&SHARED.answer_format));
    assert!(out.contains("Stop after the catch points."));
    assert!(out.ends_with("Respond in English."));
    assert!(!compose_system_prompt(&default_prompt(), "auto", "points", "L").contains("Background notes about the user"));
}

#[test]
fn gate_decision_waits_skips_and_answers() {
    for s in ["", "  ", "[", "[no-ans", "**", "**[no-"] {
        assert_eq!(gate_decision(s), Gate::Wait, "{s:?}");
    }
    for s in [SKIP_TOKEN, " [no-answer]\n", "**[no-answer]**", "_[no-answer]_"] {
        assert_eq!(gate_decision(s), Gate::Skip, "{s:?}");
    }
    for s in ["Kafka is a distributed log", "Kafka — это распределённый лог", "[1] first point", "**Kafka is a distributed log.**"] {
        assert_eq!(gate_decision(s), Gate::Answer, "{s:?}");
    }
}

#[tokio::test]
async fn a_reply_that_explains_itself_before_the_skip_marker_is_taken_back() {
    let h = setup("questions");
    let dropped = Arc::new(AtomicBool::new(false));
    let d = dropped.clone();
    h.chat.events.on("dropped", move |_| d.store(true, Ordering::SeqCst));
    h.hear("You mean functor.");
    tick().await;
    h.finish_last("This only confirms the answer. [no-answer]");
    tick().await;
    assert!(dropped.load(Ordering::SeqCst));
    assert!(h.answers().is_empty());
}

#[tokio::test]
async fn each_mode_sends_its_own_rule() {
    for (mode, phrase) in [("technical", "takes professional substance to answer"), ("questions", "write an answer only when all three are true"), ("always", "the user wants something to say to it")] {
        let h = setup(mode);
        h.hear("Tell me about the system you built.");
        tick().await;
        assert!(h.ask(0).contains(phrase), "{mode}: {}", h.ask(0));
    }
}

#[tokio::test]
async fn every_pause_can_stay_silent_when_an_earlier_answer_covers_it() {
    let h = setup("always");
    h.hear("So how would you isolate a process?");
    tick().await;
    h.finish(0, SKIP_TOKEN);
    tick().await;
    assert!(h.answers().is_empty());
}

#[tokio::test]
async fn the_notes_after_an_answer_go_into_the_copies_and_not_onto_the_screen() {
    let h = setup("questions");
    h.hear("Tell me about yourself.");
    tick().await;
    h.hear("What did you build at your last job?");
    tick().await;
    h.finish(0, "**I am a C++ engineer.**\n\n<<notes>>{\"resume\":[{\"line\":0,\"text\":\"5 years of C++\"}]}");
    tick().await;
    assert_eq!(h.answers()[0].text, "**I am a C++ engineer.**");
    assert_eq!(h.chat.work_copies().0.as_deref(), Some("5 years of C++"));
    // The next request reads the copy, with its lines numbered.
    assert_eq!(h.calls(), 2);
    assert!(h.llm.calls.lock().unwrap()[1].messages[0].content.contains("1| 5 years of C++"));
    // A new meeting starts again from the saved resume.
    h.chat.new_session();
    assert_eq!(h.chat.work_copies(), (None, None));
}

#[tokio::test]
async fn a_long_piece_of_talk_left_unanswered_is_not_held_as_half_a_question() {
    let h = setup("questions");
    h.hear(&"and then the team will grow ".repeat(12));
    tick().await;
    h.finish(0, SKIP_TOKEN);
    tick().await;
    h.hear("Do you know Rust well?");
    tick().await;
    assert_eq!(h.calls(), 2);
    assert_eq!(h.heard(1), "Do you know Rust well?");
}

#[tokio::test]
async fn an_answer_still_being_written_when_the_meeting_ends_is_frozen_where_it_stands() {
    let h = setup("questions");
    h.hear("Tell me about yourself.");
    tick().await;
    // Part of the answer is on screen, then the meeting ends.
    let mut f = h.llm.calls.lock().unwrap()[0].on_chunk.take().unwrap();
    f("**I am a C++ engineer.** I built a");
    h.chat.freeze();
    tick().await;
    let kept = h.answers();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].text, "**I am a C++ engineer.** I built a");
    assert!(!h.chat.is_busy());
    assert!(h.llm.calls.lock().unwrap()[0].cancel.as_ref().unwrap().is_cancelled(), "the model is told to stop");
    // What still arrives is not added, and its notes go nowhere.
    h.finish(0, "**I am a C++ engineer.** I built a whole platform.\n\n<<notes>>{\"resume\":[{\"line\":0,\"text\":\"5 years of C++\"}]}");
    tick().await;
    assert_eq!(h.answers().len(), 1);
    assert_eq!(h.chat.work_copies(), (Some(String::new()), Some(String::new())), "the copies stay as they were");
}

#[tokio::test]
async fn a_check_that_has_not_decided_is_cancelled_when_the_meeting_ends() {
    let h = setup("questions");
    h.hear("So how would you design a cache?");
    tick().await;
    h.chat.freeze();
    h.finish(0, "**A write-through cache.**");
    tick().await;
    assert!(h.answers().is_empty(), "nothing appears after the meeting");
}

#[tokio::test]
async fn a_new_session_starts_with_an_empty_chat_and_stops_what_is_being_written() {
    let h = setup("questions");
    h.hear("Tell me about yourself.");
    tick().await;
    h.finish(0, "**I am an engineer.**");
    tick().await;
    assert_eq!(h.chat.history().len(), 2);
    h.hear("What did you build?");
    tick().await;
    let mut f = h.llm.calls.lock().unwrap()[1].on_chunk.take().unwrap();
    f("**I built a");
    h.chat.new_session();
    assert!(h.chat.history().is_empty());
    assert!(!h.chat.is_busy());
    h.finish(1, "**I built a platform.**");
    tick().await;
    assert!(h.chat.history().is_empty(), "what was still coming is not added to the new session");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_one_request_can_start_at_a_time() {
    let h = setup("off");
    for i in 0..8 {
        let chat = h.chat.clone();
        tokio::spawn(async move { chat.send(format!("question {i}"), None).await });
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(h.calls(), 1, "the others wait for the first to finish");
}
