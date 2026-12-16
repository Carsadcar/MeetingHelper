//! The meeting in progress, on disk as it happens: <userData>/session-draft.jsonl, one JSON object per line, appended
//! and flushed at once, so a power cut loses at most the words being said. Removed when the meeting is finished or
//! discarded; a file found at startup is a meeting that was interrupted.

use crate::chat::ChatMessage;
use crate::meetings::Segment;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Line {
    Started(f64),
    Segment(Segment),
    Chat(ChatMessage),
    /// The chat was cleared.
    Cleared,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Saved {
    pub started_at: f64,
    pub segments: Vec<Segment>,
    pub chat: Vec<ChatMessage>,
}

pub struct Draft {
    path: PathBuf,
    /// Open while a meeting is being recorded.
    file: Mutex<Option<File>>,
}

fn line(l: &Line) -> String {
    serde_json::to_string(l).unwrap_or_default() + "\n"
}

impl Draft {
    pub fn new(path: PathBuf) -> Draft {
        Draft { path, file: Mutex::new(None) }
    }

    pub fn is_open(&self) -> bool {
        self.file.lock().unwrap().is_some()
    }

    /// A meeting starts (or goes on after an interruption): everything known so far is written first, to a new
    /// file that replaces the old one only when complete.
    pub fn begin(&self, started_at: f64, segments: &[Segment], chat: &[ChatMessage]) -> std::io::Result<()> {
        let mut text = line(&Line::Started(started_at));
        segments.iter().for_each(|s| text += &line(&Line::Segment(s.clone())));
        chat.iter().for_each(|m| text += &line(&Line::Chat(m.clone())));
        let tmp = self.path.with_extension("tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &self.path)?;
        *self.file.lock().unwrap() = Some(std::fs::OpenOptions::new().append(true).open(&self.path)?);
        Ok(())
    }

    /// Appends while a meeting is open; does nothing otherwise.
    fn append(&self, l: Line) {
        if let Some(file) = self.file.lock().unwrap().as_mut() {
            if let Err(e) = file.write_all(line(&l).as_bytes()).and_then(|_| file.sync_data()) {
                crate::warn!("draft", "could not save: {e}");
            }
        }
    }

    pub fn segment(&self, s: Segment) {
        self.append(Line::Segment(s));
    }

    pub fn chat(&self, m: ChatMessage) {
        self.append(Line::Chat(m));
    }

    pub fn cleared(&self) {
        self.append(Line::Cleared);
    }

    /// The meeting was finished or discarded.
    pub fn end(&self) {
        self.file.lock().unwrap().take();
        let _ = std::fs::remove_file(&self.path);
    }

    /// The interrupted meeting, if there is one. A line cut off by the crash is skipped.
    pub fn load(&self) -> Option<Saved> {
        let text = String::from_utf8_lossy(&std::fs::read(&self.path).ok()?).into_owned();
        let mut saved = Saved::default();
        for l in text.lines().filter_map(|l| serde_json::from_str::<Line>(l).ok()) {
            match l {
                Line::Started(at) => saved.started_at = at,
                Line::Segment(s) => saved.segments.push(s),
                Line::Chat(m) => saved.chat.push(m),
                Line::Cleared => saved.chat.clear(),
            }
        }
        (!saved.segments.is_empty() || !saved.chat.is_empty()).then_some(saved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_said_survives_a_crash_and_a_finished_meeting_leaves_nothing() {
        let path = std::env::temp_dir().join(format!("meetingly-draft-{}.jsonl", uuid::Uuid::new_v4().simple()));
        let said = |text: &str| Segment { text: text.into(), channel: Some(crate::transcription::Side::System.name().into()), ..Default::default() };
        let msg = ChatMessage { id: "1".into(), role: "user".into(), kind: "text".into(), text: "hi".into(), timestamp: 1.0 };
        let draft = Draft::new(path.clone());
        draft.segment(said("before the meeting"));
        assert!(draft.load().is_none(), "nothing is written outside a meeting");
        draft.begin(5.0, &[said("one")], &[]).unwrap();
        draft.segment(said("two"));
        draft.chat(msg.clone());
        // The power goes in the middle of a line.
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\"segment\":{\"te").unwrap();
        let saved = Draft::new(path.clone()).load().unwrap();
        assert_eq!(saved, Saved { started_at: 5.0, segments: vec![said("one"), said("two")], chat: vec![msg] });
        draft.end();
        assert!(!path.exists() && draft.load().is_none());
    }
}
