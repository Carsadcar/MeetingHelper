//! Every session is also a plain text file (Documents/Meetingly), readable without an account and without any AI
//! (port of electron/services/transcriptFiles.ts). Saved every minute while listening; a crash loses at most a minute.

use crate::i18n::{t, tv};
use crate::meetings::Meeting;
use crate::session::format_transcript;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

/// "2026-10-15 14-05 Weekly sync.txt" (local time; characters no file system accepts are removed).
pub fn transcript_file_name(start_time: f64, title: &str) -> String {
    static BAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[<>:"/\\|?*\x00-\x1f]"#).unwrap());
    let stamp = chrono::DateTime::from_timestamp_millis(start_time as i64).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H-%M").to_string()).unwrap_or_default();
    let cleaned = BAD.replace_all(title, " ");
    let squashed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = squashed.trim_end_matches(['.', ' ']);
    let title: String = trimmed.chars().take(60).collect();
    if title.is_empty() {
        format!("{stamp}.txt")
    } else {
        format!("{stamp} {title}.txt")
    }
}

/// Title, date and length, then the transcript with You / Them on each turn. Windows line endings open everywhere.
pub fn transcript_text(m: &Meeting) -> String {
    let minutes = ((m.duration / 60_000.0).round() as i64).max(1);
    let when = chrono::DateTime::from_timestamp_millis(m.start_time as i64).map(|d| d.with_timezone(&chrono::Local).format("%B %-d, %Y at %-I:%M %p").to_string()).unwrap_or_default();
    let body = if m.transcript.is_empty() { m.full_transcript_text.clone() } else { format_transcript(&m.transcript) };
    let head = format!("{}\n{when} · {}\n", m.title, tv("{minutes} min", &[("minutes", minutes.to_string())]));
    let text = [head, report_text(m), body, String::new()].join("\n");
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// The AI's report on the meeting, above the transcript; empty until there is one.
fn report_text(m: &Meeting) -> String {
    let Some(s) = &m.summary else { return String::new() };
    let mut out = format!("== {} ==\n{}\n", t("Summary"), s["overview"].as_str().unwrap_or(""));
    let lists = [("keyPoints", t("Key points")), ("decisions", t("Decisions")), ("actionItems", t("Action items")), ("nextSteps", t("Next steps")), ("followUpQuestions", t("Follow-up questions")), ("topics", t("Topics"))];
    for (key, label) in lists {
        let items: Vec<&str> = s[key].as_array().into_iter().flatten().filter_map(|v| v.as_str()).collect();
        if !items.is_empty() {
            out += &format!("\n{label}:\n- {}\n", items.join("\n- "));
        }
    }
    out + "\n== == ==\n"
}

/// "Name.txt" itself or a numbered copy of it ("Name (2).txt").
fn is_name_or_copy(file: &Path, name: &str) -> bool {
    let own = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if own == name {
        return true;
    }
    let base = name.strip_suffix(".txt").unwrap_or(name);
    own.strip_prefix(&format!("{base} (")).and_then(|r| r.strip_suffix(").txt")).map_or(false, |n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let base = name.strip_suffix(".txt").unwrap_or(name);
    let mut candidate = dir.join(name);
    let mut i = 2;
    while candidate.exists() {
        candidate = dir.join(format!("{base} ({i}).txt"));
        i += 1;
    }
    candidate
}

/// Writes the meeting's file. `previous` (this session's own file) is rewritten or renamed; others are never touched.
pub fn write_transcript_file(dir: &Path, m: &Meeting, previous: Option<&Path>) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let name = transcript_file_name(m.start_time, &m.title);
    let file = match previous {
        Some(p) if is_name_or_copy(p, &name) => p.to_path_buf(),
        _ => unique_path(dir, &name),
    };
    std::fs::write(&file, transcript_text(m))?;
    // The new file is complete before the old one goes, so a crash in between leaves a copy rather than nothing.
    if let Some(p) = previous {
        if p != file {
            let _ = std::fs::remove_file(p);
        }
    }
    Ok(file)
}

/// "2026-12-15 14-01 Chat.txt": a file that goes with a session's transcript. Named by the time only, so a new title
/// (the report gives one later) does not separate them.
pub fn side_file_name(start_time: f64, what: &str) -> String {
    let stamp = chrono::DateTime::from_timestamp_millis(start_time as i64).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H-%M").to_string()).unwrap_or_default();
    format!("{stamp} {what}.txt")
}

/// What was heard and answered, in order, as plain text.
pub fn chat_text(chat: &[crate::chat::ChatMessage]) -> String {
    let parts: Vec<String> = chat
        .iter()
        .filter(|m| m.kind != "error")
        .map(|m| match (m.role.as_str(), m.kind.as_str()) {
            ("user", "auto") => format!("{}: {}", t("Heard"), m.text),
            ("user", _) => format!("{}: {}", t("You"), m.text),
            _ => m.text.clone(),
        })
        .collect();
    format!("{}\n", parts.join("\n\n")).replace("\r\n", "\n").replace('\n', "\r\n")
}

/// The chat and the working copies of the resume and the vacancy, next to the transcript. Nothing is written for what is empty.
pub fn write_side_files(dir: &Path, start_time: f64, chat: &[crate::chat::ChatMessage], resume: Option<&str>, vacancy: Option<&str>) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let crlf = |s: &str| s.replace("\r\n", "\n").replace('\n', "\r\n");
    if chat.iter().any(|m| m.kind != "error") {
        std::fs::write(dir.join(side_file_name(start_time, &t("Chat"))), chat_text(chat))?;
    }
    for (what, text) in [(t("Resume copy"), resume), (t("Job description copy"), vacancy)] {
        if let Some(text) = text.map(str::trim).filter(|x| !x.is_empty()) {
            std::fs::write(dir.join(side_file_name(start_time, &what)), crlf(text) + "\r\n")?;
        }
    }
    Ok(())
}

type Draft = Arc<dyn Fn() -> Option<Meeting> + Send + Sync>;

pub struct TranscriptAutosave {
    pub dir: PathBuf,
    draft: Mutex<Option<Draft>>,
    state: Mutex<(Option<PathBuf>, usize)>,
}

impl TranscriptAutosave {
    pub fn new(dir: PathBuf) -> Arc<TranscriptAutosave> {
        Arc::new(TranscriptAutosave { dir, draft: Mutex::new(None), state: Mutex::new((None, 0)) })
    }

    pub fn set_draft(&self, f: Draft) {
        *self.draft.lock().unwrap() = Some(f);
    }

    /// Writes the transcript so far, when something was heard since the last write.
    pub fn save(&self) -> std::io::Result<()> {
        let draft = self.draft.lock().unwrap().clone();
        let Some(m) = draft.and_then(|d| d()) else { return Ok(()) };
        let mut st = self.state.lock().unwrap();
        if m.transcript.len() == st.1 {
            return Ok(());
        }
        st.0 = Some(write_transcript_file(&self.dir, &m, st.0.as_deref())?);
        st.1 = m.transcript.len();
        Ok(())
    }

    /// The finished session's file, named after its final title.
    pub fn finish(&self, m: &Meeting) -> std::io::Result<PathBuf> {
        let mut st = self.state.lock().unwrap();
        let result = write_transcript_file(&self.dir, m, st.0.as_deref());
        // The file stays this session’s: saving again rewrites it instead of making a second.
        if let Ok(path) = &result {
            *st = (Some(path.clone()), m.transcript.len());
        }
        result
    }

    /// The file an interrupted meeting already has: it goes on in that one instead of starting a second.
    pub fn adopt(&self, m: &Meeting) {
        let file = self.dir.join(transcript_file_name(m.start_time, &m.title));
        if file.exists() {
            *self.state.lock().unwrap() = (Some(file), 0);
        }
    }

    /// A new session: the next file is a new one.
    pub fn reset(&self) {
        *self.state.lock().unwrap() = (None, 0);
    }

    pub fn discard(&self) {
        let mut st = self.state.lock().unwrap();
        if let Some(f) = st.0.take() {
            let _ = std::fs::remove_file(f);
        }
        st.1 = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_drop_characters_no_file_system_accepts() {
        let name = transcript_file_name(1_796_390_220_000.0, "Q3: plan / budget?  ...");
        assert!(name.ends_with(" Q3 plan budget.txt"), "{name}");
        assert!(name.starts_with("2026-12-"));
    }

    #[test]
    fn rewrites_its_own_file_and_never_overwrites_others() {
        let dir = std::env::temp_dir().join(format!("meetingly-tx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut m = Meeting { title: "Weekly sync".into(), start_time: 0.0, duration: 60_000.0, full_transcript_text: "Them: hi".into(), ..Default::default() };
        let first = write_transcript_file(&dir, &m, None).unwrap();
        let other = write_transcript_file(&dir, &m, None).unwrap();
        assert!(other.to_string_lossy().ends_with("Weekly sync (2).txt"));
        let again = write_transcript_file(&dir, &m, Some(&first)).unwrap();
        assert_eq!(again, first);
        m.title = "Renamed".into();
        let renamed = write_transcript_file(&dir, &m, Some(&first)).unwrap();
        assert!(!first.exists() && renamed.exists() && other.exists());
        let text = std::fs::read_to_string(&renamed).unwrap();
        assert!(text.starts_with("Renamed\r\n") && text.contains("Them: hi\r\n"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
