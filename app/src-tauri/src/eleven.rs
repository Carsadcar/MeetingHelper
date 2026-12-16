//! ElevenLabs realtime speech-to-text instead of the on-device model (Settings), on the user's own key.
//! One websocket per side; the service decides where a phrase ends (its voice detection).
// ponytail: words not yet committed are lost on Stop; commit and wait for them if that is noticed.

use crate::i18n::{t, tv};
use crate::transcription::{Side, SocketEvent, SocketSink, TranscriptEvent, TranscriptionSocket};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

// The meeting language goes as language_code: left to guess, the service wrote Chinese for a short "mm-hm".
const URL: &str = "wss://api.elevenlabs.io/v1/speech-to-text/realtime?model_id=scribe_v2_realtime&audio_format=pcm_16000&commit_strategy=vad&vad_silence_threshold_secs=0.7";
/// 100 ms of one side: 16 kHz, 16-bit.
const CHUNK_BYTES: usize = 3200;

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Debug)]
struct Failure {
    /// Reconnecting cannot help: the key, the account or its credits.
    fatal: bool,
    message: String,
}

/// The service's error in words a person can act on.
fn describe(kind: &str, detail: &str) -> Failure {
    let (fatal, message) = match kind {
        "auth_error" => (true, t("ElevenLabs rejected the API key. Check it in Settings.")),
        "quota_exceeded" => (true, t("ElevenLabs is out of credits. Top up, or turn it off in Settings.")),
        "unaccepted_terms" => (true, t("ElevenLabs: accept its terms on elevenlabs.io first.")),
        _ => (false, tv("ElevenLabs error: {detail}", &[("detail", format!("{kind} {detail}"))])),
    };
    Failure { fatal, message }
}

fn unreachable(detail: String) -> String {
    tv("Cannot reach {host}: {detail}", &[("host", "ElevenLabs".into()), ("detail", detail)])
}

/// A session the service has accepted: connected and its first answer read, so a bad key or an empty balance is told here.
async fn dial(key: &str, language: &str) -> Result<Socket, String> {
    let url = if language.is_empty() { URL.to_string() } else { format!("{URL}&language_code={language}") };
    let mut request = url.as_str().into_client_request().map_err(|e| e.to_string())?;
    request.headers_mut().insert("xi-api-key", key.parse().map_err(|_| describe("auth_error", "").message)?);
    let attempt = async {
        let (mut ws, _) = tokio_tungstenite::connect_async(request).await.map_err(|e| unreachable(e.to_string()))?;
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => return read_message(&text, Side::Mic.name()).map(|_| ws).map_err(|f| f.message),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(unreachable(e.to_string())),
                None => return Err(unreachable("connection closed".into())),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), attempt).await.map_err(|_| unreachable("timeout".into()))?
}

/// Whether the key works now, and the credits left when the key may read them.
pub async fn check(key: &str) -> Result<String, String> {
    let mut ws = dial(key, "").await?;
    // A little silence: an account without credits may say so only once audio arrives.
    let chunk = json!({ "message_type": "input_audio_chunk", "audio_base_64": base64::engine::general_purpose::STANDARD.encode(vec![0u8; CHUNK_BYTES]), "commit": true, "sample_rate": 16000 });
    ws.send(Message::Text(chunk.to_string().into())).await.map_err(|e| unreachable(e.to_string()))?;
    let listen = async {
        while let Some(Ok(message)) = ws.next().await {
            if let Message::Text(text) = message {
                if let Err(f) = read_message(&text, Side::Mic.name()) {
                    if f.fatal {
                        return Err(f.message);
                    }
                }
            }
        }
        Ok(())
    };
    if let Ok(result) = tokio::time::timeout(Duration::from_secs(2), listen).await {
        result?;
    }
    let _ = ws.close(None).await;
    let account = reqwest::Client::new().get("https://api.elevenlabs.io/v1/user/subscription").header("xi-api-key", key).timeout(Duration::from_secs(10)).send().await;
    let body: Value = match account {
        Ok(res) if res.status().is_success() => res.json().await.unwrap_or_default(),
        _ => Value::Null,
    };
    match (body["character_limit"].as_i64(), body["character_count"].as_i64()) {
        (Some(limit), Some(used)) if limit <= used => Err(describe("quota_exceeded", "").message),
        (Some(limit), Some(used)) => Ok(tv("ElevenLabs works. Credits left: {left} of {limit}.", &[("left", (limit - used).to_string()), ("limit", limit.to_string())])),
        _ => Ok(t("ElevenLabs works. To see the credits left here, give the key the User: Read permission.")),
    }
}

#[derive(Default)]
struct Connection {
    tx: Option<mpsc::UnboundedSender<Vec<u8>>>,
    buffer: Vec<u8>,
}

pub struct ElevenSocket {
    key: String,
    /// The meeting language as the service wants it ("uk", "ru", ...); empty for "auto", and the service detects it.
    language: String,
    sink: SocketSink,
    /// Microphone ("you"), system audio ("them").
    sides: Mutex<[Connection; 2]>,
    open: Arc<AtomicBool>,
    closed_by_us: Arc<AtomicBool>,
}

impl ElevenSocket {
    pub fn new(key: String, language: String, sink: SocketSink) -> Arc<ElevenSocket> {
        Arc::new(ElevenSocket { key, language, sink, sides: Default::default(), open: Default::default(), closed_by_us: Default::default() })
    }
}

/// The transcript event of one server message, if it carries words.
fn read_message(text: &str, channel: &str) -> Result<Option<TranscriptEvent>, Failure> {
    let v: Value = serde_json::from_str(text).map_err(|e| describe("error", &e.to_string()))?;
    let kind = v["message_type"].as_str().unwrap_or("");
    if let Some(error) = v["error"].as_str() {
        return Err(describe(kind, error));
    }
    let is_final = match kind {
        "partial_transcript" => false,
        "committed_transcript" => true,
        _ => return Ok(None),
    };
    let text = v["text"].as_str().unwrap_or("").trim().to_string();
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(TranscriptEvent { text, is_final, speech_final: is_final, confidence: 1.0, speaker: None, channel: Some(channel.to_string()) }))
}

#[async_trait::async_trait]
impl TranscriptionSocket for Arc<ElevenSocket> {
    fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    async fn connect(&self) -> Result<(), String> {
        for side in Side::ALL {
            let (index, channel) = (side as usize, side.name());
            let (mut write, mut read) = dial(&self.key, &self.language).await?.split();
            let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
            self.sides.lock().unwrap()[index].tx = Some(tx);
            tokio::spawn(async move {
                while let Some(pcm) = rx.recv().await {
                    let chunk = json!({ "message_type": "input_audio_chunk", "audio_base_64": base64::engine::general_purpose::STANDARD.encode(pcm), "commit": false, "sample_rate": 16000 });
                    if write.send(Message::Text(chunk.to_string().into())).await.is_err() {
                        break;
                    }
                }
                let _ = write.close().await;
            });
            let me = self.clone();
            tokio::spawn(async move {
                while let Some(Ok(message)) = read.next().await {
                    let Message::Text(text) = message else { continue };
                    match read_message(&text, channel) {
                        Ok(Some(event)) => (me.sink)(SocketEvent::Transcript(event)),
                        Ok(None) => {}
                        Err(f) => {
                            crate::warn!("asr", "{}", f.message);
                            (me.sink)(if f.fatal { SocketEvent::Fatal(f.message) } else { SocketEvent::Error(f.message) });
                        }
                    }
                }
                // Both sides share the flag: one Close however many sockets end.
                if me.open.swap(false, Ordering::SeqCst) || (side == Side::Mic && me.closed_by_us.load(Ordering::SeqCst)) {
                    (me.sink)(SocketEvent::Close { code: 1000, reason: "ElevenLabs connection closed".into(), by_us: me.closed_by_us.load(Ordering::SeqCst) });
                }
            });
        }
        self.open.store(true, Ordering::SeqCst);
        crate::info!("asr", "ElevenLabs realtime connected, both sides");
        Ok(())
    }

    fn send_audio(&self, pcm16: &[u8], _quiet: [f64; 2]) {
        if !self.is_open() {
            return;
        }
        let mut sides = self.sides.lock().unwrap();
        for frame in pcm16.chunks_exact(4) {
            for (connection, sample) in sides.iter_mut().zip(frame.chunks_exact(2)) {
                connection.buffer.extend_from_slice(sample);
            }
        }
        for side in sides.iter_mut() {
            if side.buffer.len() >= CHUNK_BYTES {
                let chunk = std::mem::take(&mut side.buffer);
                if let Some(tx) = &side.tx {
                    let _ = tx.send(chunk);
                }
            }
        }
    }

    fn close(&self) {
        self.closed_by_us.store(true, Ordering::SeqCst);
        self.open.store(false, Ordering::SeqCst);
        for side in self.sides.lock().unwrap().iter_mut() {
            side.tx = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_words_and_errors() {
        let e = read_message(r#"{"message_type":"committed_transcript","text":" Привет "}"#, Side::System.name()).unwrap().unwrap();
        assert!(e.is_final && e.text == "Привет" && e.channel.as_deref() == Some(Side::System.name()));
        assert!(!read_message(r#"{"message_type":"partial_transcript","text":"При"}"#, Side::Mic.name()).unwrap().unwrap().is_final);
        assert!(read_message(r#"{"message_type":"session_started"}"#, Side::Mic.name()).unwrap().is_none());
        assert!(read_message(r#"{"message_type":"quota_exceeded","error":"no"}"#, Side::Mic.name()).unwrap_err().fatal);
        assert!(!read_message(r#"{"message_type":"transcriber_error","error":"no"}"#, Side::Mic.name()).unwrap_err().fatal);
    }

    /// The Check button against the real service: the key from the environment, then a wrong one.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn eleven_check() {
        println!("real key: {:?}", check(&std::env::var("MEETINGLY_ELEVENLABS_KEY").unwrap()).await);
        println!("wrong key: {:?}", check("sk_wrong").await);
    }

    /// Plays a 16 kHz mono wav as "them" at real speed against the real service (paid) and prints what arrives when.
    /// MEETINGLY_ELEVENLABS_KEY=… MEETINGLY_TEST_WAV=… cargo test --lib eleven_live -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn eleven_live() {
        let wav = std::fs::read(std::env::var("MEETINGLY_TEST_WAV").unwrap()).unwrap();
        let data = wav.windows(4).position(|w| w == b"data").unwrap() + 8;
        let mut pcm = wav[data..].to_vec();
        let speech_ms = pcm.len() / 32;
        pcm.resize(pcm.len() + 32_000 * 4, 0);
        let start = std::time::Instant::now();
        let sink: SocketSink = Arc::new(move |event| {
            let at = start.elapsed().as_millis();
            match event {
                SocketEvent::Transcript(e) => println!("{at:>6} ms {} {}", if e.is_final { "FINAL  " } else { "partial" }, e.text),
                SocketEvent::Error(e) => println!("{at:>6} ms error {e}"),
                _ => {}
            }
        });
        let socket = ElevenSocket::new(std::env::var("MEETINGLY_ELEVENLABS_KEY").unwrap(), "ru".into(), sink);
        socket.connect().await.unwrap();
        println!("connected in {} ms; speech lasts {speech_ms} ms", start.elapsed().as_millis());
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(100));
        for chunk in pcm.chunks(CHUNK_BYTES) {
            tick.tick().await;
            let stereo: Vec<u8> = chunk.chunks_exact(2).flat_map(|s| crate::transcription::stereo_frame(0, i16::from_le_bytes([s[0], s[1]]))).collect();
            socket.send_audio(&stereo, [crate::asr::segmenter::QUIET_RMS; 2]);
        }
        socket.close();
    }
}
