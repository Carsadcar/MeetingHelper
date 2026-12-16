//! What the recording session needs from a transcription engine (on-device), and the event it gets back.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptEvent {
    pub text: String,
    pub is_final: bool,
    /// The engine detected the end of an utterance (a pause).
    pub speech_final: bool,
    pub confidence: f64,
    pub speaker: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
}

pub enum SocketEvent {
    Transcript(TranscriptEvent),
    Error(String),
    /// The engine cannot go on and reconnecting would not help: listening pauses with this message.
    Fatal(String),
    /// Percent of the speech model downloaded (first use only).
    Progress(u8),
    Close { code: i32, reason: String, by_us: bool },
}

pub type SocketSink = Arc<dyn Fn(SocketEvent) + Send + Sync>;

#[async_trait::async_trait]
pub trait TranscriptionSocket: Send + Sync {
    fn is_open(&self) -> bool;
    async fn connect(&self) -> Result<(), String>;
    /// Takes the capture's stereo stream (left = microphone, right = system audio) and transcribes each side.
    /// `quiet`: the loudness limit (RMS) of the microphone and of system audio; anything quieter is silence.
    fn send_audio(&self, pcm16: &[u8], quiet: [f64; 2]);
    /// Hands on at once anything finished but still being worked on (on-device: utterances in their second pass).
    fn flush(&self) {}
    /// Whether a side ("you" / "them") still has words in the works that will arrive as a final text later
    /// (on-device: live words not yet closed, or utterances in their second pass).
    fn busy(&self, _side: &str) -> bool {
        false
    }
    fn close(&self);
}
