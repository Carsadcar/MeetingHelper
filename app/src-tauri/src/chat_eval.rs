//! Plays scripted interviews through the real ChatService and the real model (the user's Claude Code), one utterance at
//! a time, and checks every decision (answered or silent) against what the mode should do. Dev tool only, built with
//! `--features eval`; real transcripts go through scripts/eval/run.mjs (docs/prompt-testing.md).
//!   chat-eval <scenarios.json> [results.json]
//! Scenarios: {"scenarios":[{"name":"..","steps":[{"who":"them"|"you"|"button","text":"..","cat":"tech"}]}]}
//! Categories: tech, about, new (answered in every mode), org, talk, motivation (not in "technical"), monologue,
//! connection, cut (silent in the question modes, either way in "always"), repeat (never). No category: not judged.
//! Env: SIM_MODE technical|questions|always (default technical), SIM_LENGTH short|medium|auto (auto), SIM_STYLE
//! points|spoken|both (spoken), SIM_DOCS real|none|resume|vacancy (which of the saved ones are given; real),
//! SIM_MODEL (sonnet), SIM_LANG (auto), SIM_ONLY (one scenario name), SIM_PARALLEL (3), SIM_SETTINGS (settings.json).

use crate::chat::{Capture, ChatDeps, ChatService, ChatSettings, SessionView, Utterance};
use crate::llm::{Chat, LlmError, LlmResult, Message, OnChunk, Task};
use crate::meetings::now_ms;
use crate::settings::Prompt;
use crate::shared::SHARED;
use crate::transcription::Side;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

struct Cfg {
    mode: String,
    length: String,
    style: String,
    model: String,
    lang: String,
    prompt: Prompt,
}

struct Llm {
    model: String,
    lang: String,
    calls: AtomicU64,
    tokens: AtomicU64,
    /// Requests that failed (a limit that ran out, a time-out): not the same as the model keeping silent.
    errors: AtomicU64,
    last_error: Mutex<String>,
}

#[async_trait::async_trait]
impl Chat for Llm {
    async fn chat(&self, messages: Vec<Message>, on_chunk: Option<OnChunk>, _task: Task, cancel: Option<CancellationToken>) -> Result<LlmResult, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match crate::claude_code::run(&self.model, &messages, &[], on_chunk, cancel).await {
            Ok(out) => {
                self.tokens.fetch_add(out.tokens, Ordering::SeqCst);
                Ok(out)
            }
            Err(e) => {
                if !e.aborted {
                    self.errors.fetch_add(1, Ordering::SeqCst);
                    *self.last_error.lock().unwrap() = e.message.chars().take(200).collect();
                }
                Err(e)
            }
        }
    }
    async fn vision(&self, _b: &[String], _p: &str, _s: Option<&str>) -> Result<LlmResult, LlmError> {
        Err(LlmError::message("no pictures here"))
    }
    fn language_instruction(&self, _code: Option<&str>) -> String {
        if self.lang == "auto" {
            crate::llm::AUTO_LANGUAGE.into()
        } else {
            crate::shared::language(&self.lang).instruction.clone()
        }
    }
}

struct Settings {
    mode: String,
    length: String,
    style: String,
    prompt: Prompt,
}
impl ChatSettings for Settings {
    fn auto_answer(&self) -> String {
        self.mode.clone()
    }
    fn answer_length(&self) -> String {
        self.length.clone()
    }
    fn answer_style(&self) -> String {
        self.style.clone()
    }
    fn active_prompt(&self) -> Prompt {
        self.prompt.clone()
    }
}

#[derive(Default)]
struct Session {
    lines: Mutex<Vec<(bool, String)>>,
    last: Mutex<Option<Utterance>>,
}
impl SessionView for Session {
    fn transcript_text(&self) -> String {
        let mut out: Vec<String> = vec![];
        let mut current: Option<bool> = None;
        for (them, text) in self.lines.lock().unwrap().iter() {
            if current == Some(*them) {
                let last = out.last_mut().unwrap();
                last.push(' ');
                last.push_str(text);
            } else {
                out.push(format!("{}: {text}", if *them { "Them" } else { "You" }));
                current = Some(*them);
            }
        }
        out.join("\n")
    }
    fn last_utterance(&self) -> Option<Utterance> {
        self.last.lock().unwrap().clone()
    }
}

/// Whether a step of this category should be answered in this mode. None: not judged.
fn expected(cat: &str, mode: &str) -> Option<bool> {
    Some(match cat {
        "tech" | "about" | "new" => true,
        "org" | "talk" | "motivation" => mode != "technical",
        "monologue" => mode == "always",
        // Thanks, a connection check, a cut sentence: "always" may answer or stay silent, both are fine.
        "connection" | "cut" => {
            if mode == "always" {
                return None;
            }
            false
        }
        "repeat" => false,
        _ => return None,
    })
}

/// Counts the automatic answers as they appear (the chat itself keeps only its last 40 messages), and keeps the last one.
fn count_answers(chat: &ChatService) -> Arc<Mutex<(usize, String, usize)>> {
    let seen: Arc<Mutex<(usize, String, usize)>> = Arc::default();
    let d = seen.clone();
    chat.events.on("dropped", move |_| d.lock().unwrap().2 += 1);
    let s = seen.clone();
    chat.events.on("message", move |m| {
        if m["role"] == "assistant" && m["kind"] == "auto" {
            let mut g = s.lock().unwrap();
            g.0 += 1;
            g.1 = m["text"].as_str().unwrap_or("").to_string();
        }
    });
    seen
}

async fn play(sc: &Value, cfg: &Cfg) -> (Vec<Value>, u64, u64) {
    let llm = Arc::new(Llm { model: cfg.model.clone(), lang: cfg.lang.clone(), calls: AtomicU64::new(0), tokens: AtomicU64::new(0), errors: AtomicU64::new(0), last_error: Mutex::default() });
    let session = Arc::new(Session::default());
    let chat = ChatService::new(ChatDeps {
        settings: Arc::new(Settings { mode: cfg.mode.clone(), length: cfg.length.clone(), style: cfg.style.clone(), prompt: cfg.prompt.clone() }),
        llm: llm.clone(),
        session: session.clone(),
        capture: Arc::new(|| Box::pin(async { Ok(Capture { base64: String::new(), width: 0, height: 0 }) })),
        hide_for_capture: None,
        can_auto_answer: None,
    });
    let seen = count_answers(&chat);
    let name = sc["name"].as_str().unwrap_or("").to_string();
    let mut results = vec![];
    for (i, step) in sc["steps"].as_array().cloned().unwrap_or_default().iter().enumerate() {
        let who = step["who"].as_str().unwrap_or("them");
        let text = step["text"].as_str().unwrap_or("").to_string();
        let cat = step["cat"].as_str().unwrap_or("").to_string();
        let before = seen.lock().unwrap().0;
        let dropped_before = seen.lock().unwrap().2;
        match who {
            "you" => session.lines.lock().unwrap().push((false, text.clone())),
            "button" => {
                chat.clone().answer_last().await;
            }
            _ => {
                session.lines.lock().unwrap().push((true, text.clone()));
                let u = Utterance { text: text.clone(), speaker: None, channel: Some(Side::System.name().into()), timestamp: now_ms() };
                *session.last.lock().unwrap() = Some(u.clone());
                chat.clone().auto_answer(u).await;
            }
        }
        let got = seen.lock().unwrap().0 > before;
        let answer = if got { seen.lock().unwrap().1.clone() } else { String::new() };
        let want = if who == "them" { expected(&cat, &cfg.mode) } else { None };
        results.push(json!({ "scenario": name, "n": i, "who": who, "cat": cat, "text": text, "want": want, "got": got, "ok": want.map(|w| w == got), "answer": answer, "t": step["t"], "dropped": seen.lock().unwrap().2 > dropped_before }));
    }
    // What the notes added to the working copies, compared with the saved ones.
    let (resume, vacancy) = chat.work_copies();
    let added = |copy: Option<String>, original: &Option<String>| -> Vec<String> {
        let original: Vec<String> = original.clone().unwrap_or_default().lines().map(|l| l.trim().to_string()).collect();
        copy.unwrap_or_default().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty() && !original.contains(l)).collect()
    };
    results.push(json!({ "scenario": name, "copies": { "resumeAdded": added(resume, &cfg.prompt.resume), "vacancyAdded": added(vacancy, &cfg.prompt.vacancy) }, "errors": llm.errors.load(Ordering::SeqCst), "lastError": llm.last_error.lock().unwrap().clone() }));
    (results, llm.calls.load(Ordering::SeqCst), llm.tokens.load(Ordering::SeqCst))
}

fn config() -> Result<Cfg, String> {
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let path = std::env::var("SIM_SETTINGS").unwrap_or_else(|_| format!("{}/Meetingly/settings.json", std::env::var("APPDATA").unwrap_or_default()));
    let saved: Value = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
    let active = saved["activePromptId"].as_str().unwrap_or("default");
    let p = saved["prompts"].as_array().and_then(|l| l.iter().find(|p| p["id"] == active).or_else(|| l.first())).cloned().unwrap_or(Value::Null);
    let docs = env("SIM_DOCS", "real");
    let pick = |key: &str, keep: bool| if keep { p[key].as_str().map(String::from) } else { None };
    let (resume, vacancy) = match docs.as_str() {
        "real" => (pick("resume", true), pick("vacancy", true)),
        "resume" => (pick("resume", true), None),
        "vacancy" => (None, pick("vacancy", true)),
        "none" => (None, None),
        other => return Err(format!("SIM_DOCS {other}?")),
    };
    let prompt = Prompt { id: "default".into(), title: String::new(), content: SHARED.default_system_prompt.clone(), resume, vacancy, notes: None };
    Ok(Cfg { mode: env("SIM_MODE", "technical"), length: env("SIM_LENGTH", "auto"), style: env("SIM_STYLE", "spoken"), model: env("SIM_MODEL", "sonnet"), lang: env("SIM_LANG", "auto"), prompt })
}

pub fn run(args: &[String]) -> Result<(), String> {
    let file = args.first().ok_or("scenarios.json?")?;
    let all: Value = serde_json::from_str(&std::fs::read_to_string(file).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let only = std::env::var("SIM_ONLY").ok();
    let scenarios: Vec<Value> = all["scenarios"].as_array().cloned().unwrap_or_default().into_iter().filter(|s| only.as_deref().map_or(true, |o| s["name"] == o)).collect();
    let cfg = Arc::new(config()?);
    let parallel: usize = std::env::var("SIM_PARALLEL").ok().and_then(|s| s.parse().ok()).unwrap_or(3);
    println!("mode {} | length {} | style {} | docs {} | {} scenario(s)", cfg.mode, cfg.length, cfg.style, std::env::var("SIM_DOCS").unwrap_or("real".into()), scenarios.len());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
    let out = rt.block_on(async {
        let jobs = Arc::new(Mutex::new(scenarios.into_iter()));
        let done: Arc<Mutex<Vec<(Vec<Value>, u64, u64)>>> = Arc::default();
        let mut workers = vec![];
        for _ in 0..parallel {
            let (jobs, done, cfg) = (jobs.clone(), done.clone(), cfg.clone());
            workers.push(tokio::spawn(async move {
                loop {
                    let Some(sc) = jobs.lock().unwrap().next() else { break };
                    let r = play(&sc, &cfg).await;
                    let bad = r.0.iter().filter(|x| x["ok"] == false).count();
                    let errors = r.0.last().and_then(|x| x["errors"].as_u64()).unwrap_or(0);
                    println!("{} {}: {} steps judged, {} wrong, {} answered, {} request errors", if bad == 0 && errors == 0 { "OK  " } else { "FAIL" }, sc["name"].as_str().unwrap_or(""), r.0.iter().filter(|x| x["ok"].is_boolean()).count(), bad, r.0.iter().filter(|x| x["got"] == true).count(), errors);
                    for x in r.0.iter().filter(|x| x["ok"] == false) {
                        let t: String = x["text"].as_str().unwrap_or("").chars().take(90).collect();
                        println!("   #{} [{}] want {} got {}: {t}", x["n"], x["cat"].as_str().unwrap_or(""), if x["want"] == true { "answer" } else { "silence" }, if x["got"] == true { "answer" } else { "silence" });
                    }
                    done.lock().unwrap().push(r);
                }
            }));
        }
        for w in workers {
            let _ = w.await;
        }
        let d = done.lock().unwrap();
        d.iter().map(|x| (x.0.clone(), x.1, x.2)).collect::<Vec<_>>()
    });
    let (mut judged, mut wrong, mut calls, mut tokens) = (0, 0, 0, 0);
    let mut by_cat: std::collections::BTreeMap<String, (usize, usize)> = Default::default();
    let mut rows = vec![];
    for (rs, c, t) in &out {
        calls += c;
        tokens += t;
        for x in rs {
            if let Some(ok) = x["ok"].as_bool() {
                judged += 1;
                let e = by_cat.entry(x["cat"].as_str().unwrap_or("").to_string()).or_default();
                e.0 += 1;
                if !ok {
                    wrong += 1;
                    e.1 += 1;
                }
            }
            rows.push(x.clone());
        }
    }
    for (cat, (n, bad)) in &by_cat {
        println!("  {cat:<11} {}/{n}", n - bad);
    }
    println!("TOTAL {} of {judged} right; {calls} AI calls, {tokens} tokens", judged - wrong);
    if let Some(path) = args.get(1) {
        std::fs::write(path, serde_json::to_string_pretty(&rows).unwrap_or_default()).map_err(|e| e.to_string())?;
    }
    Ok(())
}
