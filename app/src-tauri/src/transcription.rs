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

/// The two sides of the captured audio. The number is the side's place in a stereo frame, its index in per-side
/// arrays and its "channel" in the speech worker's messages.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Side {
    Mic = 0,
    System = 1,
}

impl Side {
    pub const ALL: [Side; 2] = [Side::Mic, Side::System];

    pub fn from_name(name: &str) -> Option<Side> {
        Side::ALL.into_iter().find(|s| s.name() == name)
    }

    /// The name the transcript and the interface know it by.
    pub fn name(self) -> &'static str {
        match self {
            Side::Mic => "you",
            Side::System => "them",
        }
    }
}

/// One frame of 16-bit stereo PCM, each side at its place.
pub fn stereo_frame(mic: i16, system: i16) -> [u8; 4] {
    let mut samples = [0i16; 2];
    samples[Side::Mic as usize] = mic;
    samples[Side::System as usize] = system;
    let ([a, b], [c, d]) = (samples[0].to_le_bytes(), samples[1].to_le_bytes());
    [a, b, c, d]
}
