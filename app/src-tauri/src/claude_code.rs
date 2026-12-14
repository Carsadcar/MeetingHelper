//! Answers through the user's own Claude Code, which is signed in with their Claude plan: the program is run once
//! per request with no tools, no hooks, no MCP servers and no skills (so it does not read the user's setup), and
//! the reply streams back as JSON lines. Meetingly never sees the sign-in; Claude Code does that itself.

use crate::i18n::t;
use crate::llm::{LlmError, LlmResult, Message, OnChunk};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Where Claude Code is: MEETINGLY_CLAUDE, the PATH, its usual install folder, or the copy that comes with the
/// VS Code extension. Only real programs (not .cmd shims, which cannot take a multi-line argument).
pub fn find() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "claude.exe" } else { "claude" };
    let mut candidates: Vec<PathBuf> = std::env::var_os("MEETINGLY_CLAUDE").map(PathBuf::from).into_iter().collect();
    candidates.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).map(|d| d.join(exe)));
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local").join("bin").join(exe));
        candidates.push(home.join(".claude").join("local").join(exe));
        if let Ok(dir) = std::fs::read_dir(home.join(".vscode").join("extensions")) {
            let mut bundled: Vec<PathBuf> = dir.flatten().map(|e| e.path()).filter(|p| p.file_name().map_or(false, |n| n.to_string_lossy().starts_with("anthropic.claude-code-"))).collect();
            bundled.sort();
            candidates.extend(bundled.into_iter().rev().map(|p| p.join("resources").join("native-binary").join(exe)));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn command(bin: &PathBuf) -> Command {
    let mut c = Command::new(bin);
    c.kill_on_drop(true);
    #[cfg(windows)]
    c.creation_flags(0x0800_0000); // no console window
    c
}

/// { installed, loggedIn }: whether Claude Code is there, and whether it is signed in.
pub async fn status() -> Value {
    let Some(bin) = find() else { return json!({ "installed": false, "loggedIn": false }) };
    let out = tokio::time::timeout(Duration::from_secs(20), command(&bin).args(["auth", "status"]).output()).await;
    let logged_in = out.ok().and_then(|o| o.ok()).and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok()).map_or(false, |v| v["loggedIn"] == true);
    json!({ "installed": true, "loggedIn": logged_in })
}

/// Opens Claude Code's own sign-in in the browser and waits for it to finish.
pub async fn login() -> Result<Value, String> {
    let bin = find().ok_or_else(|| t("Claude Code is not installed."))?;
    let mut child = command(&bin).args(["auth", "login"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
    let _ = tokio::time::timeout(LOGIN_TIMEOUT, child.wait()).await;
    Ok(status().await)
}

/// The instruction (with the user's resume) as a file: the command line, capped by Windows at about 32,000
/// characters, would cut a long resume. Removed once the request is over.
struct PromptFile(PathBuf);

impl PromptFile {
    fn new(text: &str) -> std::io::Result<PromptFile> {
        let path = std::env::temp_dir().join(format!("meetingly-prompt-{}.txt", uuid::Uuid::new_v4().simple()));
        std::fs::write(&path, text)?;
        Ok(PromptFile(path))
    }
}

impl Drop for PromptFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The conversation as one message: Claude Code takes a single prompt, so earlier turns go in as labelled text.
fn prompt_text(turns: &[&Message]) -> String {
    match turns {
        [only] => only.content.clone(),
        _ => {
            let history: Vec<String> = turns[..turns.len().saturating_sub(1)].iter().map(|m| format!("{}: {}", if m.role == "assistant" { "Assistant" } else { "User" }, m.content)).collect();
            format!("Conversation so far:\n{}\n\nReply to this last message from the user:\n{}", history.join("\n"), turns.last().map_or("", |m| m.content.as_str()))
        }
    }
}

/// The JSON line Claude Code reads on its input: the prompt, after the attachments (screenshots, a PDF).
fn input_line(text: &str, attachments: &[Value]) -> String {
    let mut content = attachments.to_vec();
    content.push(json!({ "type": "text", "text": text }));
    json!({ "type": "user", "message": { "role": "user", "content": content } }).to_string()
}

pub async fn run(model: &str, messages: &[Message], attachments: &[Value], mut on_chunk: Option<OnChunk>, cancel: Option<CancellationToken>) -> Result<LlmResult, LlmError> {
    let bin = find().ok_or_else(|| LlmError::message(t("Claude Code is not installed.")))?;
    let system: Vec<&str> = messages.iter().filter(|m| m.role == "system").map(|m| m.content.as_str()).collect();
    let turns: Vec<&Message> = messages.iter().filter(|m| m.role != "system").collect();
    let instruction = PromptFile::new(&system.join("\n\n")).map_err(|e| LlmError::message(e.to_string()))?;
    // Low effort keeps spoken answers quick; a screenshot (a task, some code) is worth a little more thought.
    let effort = if attachments.iter().any(|a| a["type"] == "image") { "medium" } else { "low" };
    let mut child = command(&bin)
        .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--include-partial-messages"])
        .args(["--tools", "", "--no-session-persistence", "--setting-sources", "", "--strict-mcp-config", "--disable-slash-commands"])
        .args(["--model", model, "--effort", effort, "--system-prompt-file"])
        .arg(&instruction.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| LlmError::message(e.to_string()))?;
    let mut stdin = child.stdin.take().ok_or_else(|| LlmError::message("no input"))?;
    let line = input_line(&prompt_text(&turns), attachments);
    stdin.write_all(line.as_bytes()).await.map_err(|e| LlmError::message(e.to_string()))?;
    stdin.write_all(b"\n").await.map_err(|e| LlmError::message(e.to_string()))?;
    drop(stdin); // the end of the input tells it to answer and exit
    let mut lines = BufReader::new(child.stdout.take().ok_or_else(|| LlmError::message("no output"))?).lines();
    let mut out = LlmResult::default();
    let read = async {
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            match v["type"].as_str() {
                Some("stream_event") if v["event"]["delta"]["type"] == "text_delta" => {
                    let piece = v["event"]["delta"]["text"].as_str().unwrap_or("");
                    out.text.push_str(piece);
                    if let Some(f) = on_chunk.as_mut() {
                        f(piece);
                    }
                }
                Some("result") => {
                    let result = v["result"].as_str().unwrap_or("");
                    if v["is_error"] == true {
                        let signed_out = result.to_lowercase().contains("login") || result.to_lowercase().contains("logged in");
                        return Err(LlmError::message(if signed_out { t("Claude Code is not signed in: press Sign in in the key form.") } else { result.to_string() }));
                    }
                    if out.text.is_empty() {
                        out.text = result.to_string();
                    }
                    out.tokens = v["usage"]["input_tokens"].as_u64().unwrap_or(0) + v["usage"]["output_tokens"].as_u64().unwrap_or(0);
                    return Ok(());
                }
                _ => {}
            }
        }
        Err(LlmError::message(t("Claude Code stopped without an answer.")))
    };
    let result = match &cancel {
        Some(c) => tokio::select! {
            _ = c.cancelled() => return Err(LlmError { aborted: true, message: "Request was aborted.".into(), ..Default::default() }),
            r = tokio::time::timeout(REQUEST_TIMEOUT, read) => r,
        },
        None => tokio::time::timeout(REQUEST_TIMEOUT, read).await,
    };
    result.map_err(|_| LlmError { network: true, message: t("Claude Code did not answer in time."), ..Default::default() })??;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_message_goes_as_it_is_and_a_conversation_as_labelled_text() {
        let (a, b, c) = (Message::new("user", "hi"), Message::new("assistant", "hello"), Message::new("user", "and now?"));
        assert_eq!(prompt_text(&[&a]), "hi");
        let text = prompt_text(&[&a, &b, &c]);
        assert!(text.contains("User: hi\nAssistant: hello") && text.ends_with("and now?"));
    }

    #[test]
    fn the_instruction_file_takes_a_long_text_and_goes_away() {
        let text = "резюме ".repeat(10_000);
        let file = PromptFile::new(&text).unwrap();
        let path = file.0.clone();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        drop(file);
        assert!(!path.exists());
    }

    #[test]
    fn the_input_line_carries_the_screenshot_before_the_text() {
        let v: Value = serde_json::from_str(&input_line("what is this", &[json!({ "source": { "data": "AAAA" } }), json!({ "source": { "data": "BBBB" } })])).unwrap();
        assert_eq!(v["message"]["content"][0]["source"]["data"], "AAAA");
        assert_eq!(v["message"]["content"][1]["source"]["data"], "BBBB");
        assert_eq!(v["message"]["content"][2]["text"], "what is this");
        let v: Value = serde_json::from_str(&input_line("hi", &[])).unwrap();
        assert_eq!(v["message"]["content"].as_array().unwrap().len(), 1);
    }
}
