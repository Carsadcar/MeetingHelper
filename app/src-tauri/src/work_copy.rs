//! The meeting's working copies of the resume and the job description. The answers read the copies (lines numbered),
//! and the model ends an answer with notes after a marker: "insert this text after line N". The originals in the
//! settings are never changed.

use serde_json::Value;

/// Where the notes start in the model's reply. Not shown to the user.
pub const MARKER: &str = "<<notes>>";

/// The reply without its notes, and the notes (the text after the marker), if there are any.
pub fn split_tail(text: &str) -> (String, Option<String>) {
    match text.find(MARKER) {
        Some(i) => (text[..i].trim_end().to_string(), Some(text[i + MARKER.len()..].trim().to_string())),
        None => (text.to_string(), None),
    }
}

/// Feeds a streamed reply to the screen without the marker and what follows it: the end of the text so far that could
/// be the start of the marker is held back until it is clear.
#[derive(Default)]
pub struct TailFilter {
    full: String,
    sent: usize,
}

impl TailFilter {
    /// The part of the stream that is safe to show now.
    pub fn feed(&mut self, delta: &str) -> String {
        self.full.push_str(delta);
        // Spaces and line breaks at the end are held too: the marker comes after them.
        let end = match self.full.find(MARKER) {
            Some(i) => self.full[..i].trim_end().len(),
            None => {
                let text = self.full.trim_end();
                let hold = (1..MARKER.len()).rev().find(|&k| text.ends_with(&MARKER[..k])).unwrap_or(0);
                text[..text.len() - hold].trim_end().len()
            }
        };
        if end <= self.sent {
            return String::new();
        }
        let out = self.full[self.sent..end].to_string();
        self.sent = end;
        out
    }
}

/// "1| first line\n2| second line": what the model reads, so that it can name a line.
pub fn numbered(doc: &str) -> String {
    doc.lines().enumerate().map(|(i, l)| format!("{}| {l}", i + 1)).collect::<Vec<_>>().join("\n")
}

/// Puts each text after its line (0 = at the top, past the end = at the end). The biggest line number goes first, so
/// the numbers above it do not move; texts for the same line keep their order.
pub fn insert_lines(doc: &str, inserts: &[(usize, String)]) -> String {
    let mut lines: Vec<String> = doc.lines().map(String::from).collect();
    let mut order: Vec<usize> = (0..inserts.len()).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(inserts[i].0), std::cmp::Reverse(i)));
    for i in order {
        let at = inserts[i].0.min(lines.len());
        lines.insert(at, inserts[i].1.clone());
    }
    lines.join("\n")
}

#[derive(Debug, Default, PartialEq)]
pub struct Notes {
    pub resume: Vec<(usize, String)>,
    pub job: Vec<(usize, String)>,
}

fn list(v: &Value) -> Vec<(usize, String)> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| {
            let line = x["line"].as_u64().or_else(|| x["line"].as_str().and_then(|s| s.trim().parse().ok()))? as usize;
            let text = x["text"].as_str()?.split_whitespace().collect::<Vec<_>>().join(" ");
            (!text.is_empty()).then_some((line, text))
        })
        .collect()
}

/// The notes of a reply. None when they are not readable: the answer itself is not affected.
pub fn parse_notes(raw: &str) -> Option<Notes> {
    let (start, end) = (raw.find('{')?, raw.rfind('}')?);
    if end <= start {
        return None;
    }
    let v: Value = serde_json::from_str(&raw[start..=end]).ok()?;
    Some(Notes { resume: list(&v["resume"]), job: list(&v["job"]) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notes_are_cut_off_the_reply() {
        let (text, notes) = split_tail("Yes, I did.\n\n<<notes>>{\"resume\":[]}");
        assert_eq!(text, "Yes, I did.");
        assert_eq!(notes.as_deref(), Some("{\"resume\":[]}"));
        assert_eq!(split_tail("Plain answer."), ("Plain answer.".to_string(), None));
    }

    #[test]
    fn the_stream_never_shows_the_marker_even_when_it_arrives_in_pieces() {
        let mut f = TailFilter::default();
        let mut shown = String::new();
        for piece in ["Hello ", "wor", "ld.\n", "<<no", "tes>>{\"res", "ume\":[]}"] {
            shown += &f.feed(piece);
        }
        assert_eq!(shown, "Hello world.");
        // A "<" that turns out to be text is shown once it is clear.
        let mut f = TailFilter::default();
        let shown = f.feed("a <<b") + &f.feed(" c");
        assert_eq!(shown, "a <<b c");
    }

    #[test]
    fn lines_are_numbered_and_inserted_from_the_bottom_up() {
        assert_eq!(numbered("a\nb"), "1| a\n2| b");
        let doc = "SKILLS\nC++\nPROJECTS\nPoker";
        let out = insert_lines(doc, &[(2, "Rust".into()), (4, "Poker: tables".into()), (4, "Poker: payouts".into()), (0, "TITLE".into())]);
        assert_eq!(out, "TITLE\nSKILLS\nC++\nRust\nPROJECTS\nPoker\nPoker: tables\nPoker: payouts");
        assert_eq!(insert_lines("", &[(0, "5 years as a C++ developer".into())]), "5 years as a C++ developer");
        assert_eq!(insert_lines("a", &[(99, "end".into())]), "a\nend");
    }

    #[test]
    fn notes_are_read_leniently_and_garbage_is_ignored() {
        let n = parse_notes("{\"resume\":[{\"line\":3,\"text\":\"  a\\nb \"},{\"line\":\"5\",\"text\":\"x\"},{\"line\":1,\"text\":\"\"},{\"text\":\"no line\"}],\"job\":[{\"line\":0,\"text\":\"Go\"}]}").unwrap();
        assert_eq!(n, Notes { resume: vec![(3, "a b".into()), (5, "x".into())], job: vec![(0, "Go".into())] });
        assert!(parse_notes("not json").is_none());
        assert_eq!(parse_notes("{}").unwrap(), Notes::default());
    }
}
