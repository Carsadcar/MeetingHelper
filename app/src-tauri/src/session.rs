//! The one recording session (port of electron/services/session.ts): owns the transcript, the transcription engine,
//! reconnection and utterance detection. Events: "state", "transcript" (TranscriptEvent), "utterance" (Utterance).

use crate::asr_model::{AsrModel, RefineModels};
use crate::chat::{SessionView, Utterance};
use crate::events::Events;
use crate::i18n::{t, tv};
use crate::local_asr::LocalAsrSocket;
use crate::meetings::{now_ms, Meeting, MeetingStore, Segment};
use crate::reports::ReportGenerator;
use crate::settings::SettingsStore;
use crate::suggestions::TranscriptSource;
use crate::transcription::{Side, SocketEvent, SocketSink, TranscriptEvent, TranscriptionSocket};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

const MAX_RECONNECTS: u32 = 5;
/// Finished words go to the AI only after the speaker has been quiet this long, whether the engine called it a real end
/// of phrase or cut it on its own clock in the middle of speech (it cannot tell us which). The rest of the speech may
/// still be on its way from the engine, and should join it, not follow as a new utterance. A real end costs nothing
/// extra: the engine's own commit comes later than this.
const QUIET_AFTER_CUT_MS: f64 = 1000.0;
/// Words that come right after an utterance went out are most likely its stragglers or noise: when they total this many
/// or fewer and begin within the window below, they are kept in the transcript but not sent to the AI.
const TAIL_MAX_WORDS: usize = 2;
const TAIL_WINDOW_MS: f64 = 1500.0;

pub type CreateSocket = Arc<dyn Fn(String, SocketSink) -> Arc<dyn TranscriptionSocket> + Send + Sync>;

pub struct SessionDeps {
    pub settings: Arc<SettingsStore>,
    pub meetings: Arc<MeetingStore>,
    pub reports: Option<Arc<ReportGenerator>>,
    /// The on-device speech model.
    pub asr_model: Option<Arc<AsrModel>>,
    pub refine: Option<Arc<RefineModels>>,
    pub on_finished: Option<Arc<dyn Fn(&Meeting) + Send + Sync>>,
    /// Injectable for tests.
    pub create_socket: Option<CreateSocket>,
}

#[derive(Default)]
struct State {
    status: String,
    started_at: Option<f64>,
    notice: Option<String>,
    socket: Option<Arc<dyn TranscriptionSocket>>,
    /// Bumped for every engine opened: events from an older one are ignored.
    generation: u64,
    reconnects: u32,
    reconnect_pending: bool,
    segments: Vec<Segment>,
    pending: HashMap<String, Vec<Segment>>,
    /// When each side (microphone, system audio) last had sound.
    sound: [f64; 2],
    /// When each side's last utterance was sent, and when sound first came after that.
    sent_at: HashMap<String, f64>,
    new_since: HashMap<String, f64>,
    last_utterance: Option<Utterance>,
    engine_key: String,
    /// Why ElevenLabs was given up for this meeting; the on-device model listens instead.
    eleven_down: Option<String>,
    opening: bool,
    /// The id of this session's meeting once it was saved: saving again updates it instead of making another.
    meeting_id: Option<String>,
}

pub struct RecordingSession {
    deps: SessionDeps,
    state: Mutex<State>,
    me: Mutex<Weak<RecordingSession>>,
    pub events: Events,
}

/// Join segments, prefixing a speaker label (You / Them, or the diarized speaker) whenever it changes.
pub fn format_transcript(segments: &[Segment]) -> String {
    let labelled = segments.iter().any(|s| s.channel.is_some() || s.speaker.is_some());
    if !labelled {
        return segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ");
    }
    let mut lines: Vec<String> = vec![];
    let mut current: Option<String> = None;
    for s in segments {
        let label = match (s.channel.as_deref().and_then(Side::from_name), s.speaker) {
            (Some(Side::Mic), _) => "You".to_string(),
            (Some(Side::System), _) => "Them".to_string(),
            (_, Some(n)) => format!("Speaker {}", n + 1),
            _ => "Unknown".to_string(),
        };
        if current.as_ref() != Some(&label) {
            lines.push(format!("{label}: {}", s.text));
            current = Some(label);
        } else if let Some(last) = lines.last_mut() {
            last.push(' ');
            last.push_str(&s.text);
        }
    }
    lines.join("\n")
}

pub fn title_from_transcript(text: &str) -> String {
    let clean = text.trim();
    if clean.is_empty() {
        return t("Untitled meeting");
    }
    let first = clean.split(['.', '!', '?']).next().unwrap_or("").trim();
    let n = first.chars().count();
    if (6..=60).contains(&n) {
        return first.to_string();
    }
    if clean.chars().count() > 60 {
        format!("{}…", clean.chars().take(57).collect::<String>().trim_end())
    } else {
        clean.to_string()
    }
}

impl RecordingSession {
    pub fn new(deps: SessionDeps) -> Arc<RecordingSession> {
        let s = Arc::new(RecordingSession { deps, state: Mutex::new(State { status: "idle".into(), ..Default::default() }), me: Mutex::new(Weak::new()), events: Events::default() });
        *s.me.lock().unwrap() = Arc::downgrade(&s);
        s
    }

    fn arc(&self) -> Option<Arc<RecordingSession>> {
        self.me.lock().unwrap().upgrade()
    }

    pub fn status(&self) -> String {
        self.state.lock().unwrap().status.clone()
    }

    pub fn state(&self) -> Value {
        let s = self.deps.settings.get();
        let st = self.state.lock().unwrap();
        json!({
            "status": st.status, "startedAt": st.started_at, "notice": st.notice,
            "connected": st.socket.as_ref().map_or(false, |x| x.is_open()),
            "audioSource": s.audio_source, "audioDeviceId": s.audio_device_id
        })
    }

    pub fn transcript(&self) -> String {
        format_transcript(&self.state.lock().unwrap().segments)
    }

    pub fn last(&self) -> Option<Utterance> {
        self.state.lock().unwrap().last_utterance.clone()
    }

    /// Starts listening, or goes on listening after a stop: what was said before stays, the session is the same.
    pub async fn start(&self) -> Result<Value, String> {
        let started = self.state.lock().unwrap().started_at.unwrap_or_else(now_ms);
        self.open(started, None).await
    }

    /// An interrupted session back, not listening: what was said and when it began. Nothing is sent anywhere.
    pub fn restore(&self, started_at: f64, segments: Vec<Segment>, meeting_id: Option<String>) {
        let mut st = self.state.lock().unwrap();
        st.segments = segments;
        st.started_at = Some(started_at);
        st.meeting_id = meeting_id;
        st.pending.clear();
        st.sent_at.clear();
        st.new_since.clear();
        st.last_utterance = None;
    }

    /// The id of the meeting this session was saved as, if it was.
    pub fn meeting_id(&self) -> Option<String> {
        self.state.lock().unwrap().meeting_id.clone()
    }

    pub fn segments(&self) -> Vec<Segment> {
        self.state.lock().unwrap().segments.clone()
    }

    pub fn started_at(&self) -> Option<f64> {
        self.state.lock().unwrap().started_at
    }

    /// `restored`: segments to show again (a session that came back); None keeps what is there.
    async fn open(&self, started_at: f64, restored: Option<Vec<Segment>>) -> Result<Value, String> {
        {
            let mut st = self.state.lock().unwrap();
            if st.status != "idle" {
                drop(st);
                return Ok(self.state());
            }
            if let Some(r) = &restored {
                st.segments = r.clone();
            }
            st.pending.clear();
            st.sent_at.clear();
            st.new_since.clear();
            st.last_utterance = None;
            st.reconnects = 0;
            st.eleven_down = None;
            st.started_at = Some(started_at);
        }
        self.set_status("connecting", None);
        for s in restored.unwrap_or_default() {
            let event = TranscriptEvent { text: s.text, is_final: true, speech_final: true, confidence: s.confidence, speaker: s.speaker, channel: s.channel };
            self.events.emit("transcript", &serde_json::to_value(&event).unwrap_or_default());
        }
        match self.open_socket().await {
            Ok(()) => {
                self.listening();
                // The meeting language may have changed while the engine started (the model downloads on first use).
                self.sync_engine();
                Ok(self.state())
            }
            Err(e) => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.socket = None;
                    if st.segments.is_empty() {
                        st.started_at = None;
                    }
                }
                self.set_status("idle", Some(e.clone()));
                Err(e)
            }
        }
    }

    pub fn pause(&self) -> Value {
        if self.status() == "recording" {
            self.set_status("paused", None);
        }
        self.state()
    }

    pub fn resume(&self) -> Value {
        if self.status() != "paused" {
            return self.state();
        }
        let open = self.state.lock().unwrap().socket.as_ref().map_or(false, |s| s.is_open());
        if open {
            self.set_status("recording", None);
        } else {
            self.set_status("connecting", None);
            if let Some(me) = self.arc() {
                tokio::spawn(async move {
                    match me.open_socket().await {
                        Ok(()) => {
                            me.listening();
                            me.sync_engine();
                        }
                        // Stay paused: what was said is kept, and resume can be tried again.
                        Err(e) => me.set_status("paused", Some(e)),
                    }
                });
            }
        }
        self.state()
    }

    /// Capture delivers 16 kHz stereo PCM16: left = microphone (you), right = system audio (them).
    pub fn send_audio(&self, pcm16: &[u8]) {
        let levels = stereo_levels(pcm16);
        let settings = self.deps.settings.get();
        let rms = |db: f64| 10f64.powf(db / 20.0);
        let mut quiet = [0.0; 2];
        quiet[Side::Mic as usize] = rms(settings.mic_gate_db);
        quiet[Side::System as usize] = rms(settings.system_gate_db);
        let socket = {
            let mut st = self.state.lock().unwrap();
            if st.status != "recording" {
                return;
            }
            let now = now_ms();
            for side in Side::ALL {
                let i = side as usize;
                if levels[i] >= quiet[i] {
                    st.sound[i] = now;
                    let key = side.name();
                    if st.sent_at.contains_key(key) {
                        st.new_since.entry(key.to_string()).or_insert(now);
                    }
                }
            }
            st.socket.clone()
        };
        if let Some(s) = socket {
            s.send_audio(pcm16, quiet);
        }
    }

    /// Stops listening. The session stays as it is: what was said, the chat, the copies. It goes on with Start.
    pub fn stop(&self) -> Value {
        if self.status() == "idle" {
            return self.state();
        }
        let socket = self.state.lock().unwrap().socket.clone();
        if let Some(s) = socket {
            s.flush();
        }
        let started = self.state.lock().unwrap().started_at;
        self.teardown();
        self.state.lock().unwrap().started_at = started;
        self.set_status("idle", None);
        self.state()
    }

    /// Saves the session as a meeting (and its text file). Saving again updates the same meeting. None when nothing was
    /// transcribed. The report goes to the AI on the user's key, only when asked for.
    pub async fn save(&self, report: bool) -> Option<Meeting> {
        let mut meeting = self.to_meeting(now_ms())?;
        self.state.lock().unwrap().meeting_id = Some(meeting.id.clone());
        // An earlier report stays until a new one is made.
        if let Some(previous) = self.deps.meetings.get(&meeting.id) {
            meeting.summary = previous.summary;
            meeting.created_at = previous.created_at;
        }
        let reports = self.deps.reports.clone().filter(|_| report && self.deps.settings.get().own_key.is_some());
        meeting.status = if reports.is_some() { "processing".into() } else { "completed".into() };
        self.deps.meetings.save(meeting.clone(), false);
        if let Some(f) = &self.deps.on_finished {
            f(&meeting);
        }
        // In the background, after the text file is written: the report is added to it.
        if let Some(reports) = reports {
            let id = meeting.id.clone();
            tokio::spawn(async move {
                reports.generate(&id).await;
            });
        }
        Some(meeting)
    }

    /// The session so far, saved nowhere (the transcript file is written from it every minute while listening).
    pub fn draft(&self) -> Option<Meeting> {
        if self.status() == "idle" {
            None
        } else {
            self.to_meeting(now_ms())
        }
    }

    /// The session as a meeting, whether it is listening or not. None when nothing was transcribed.
    pub fn current_meeting(&self) -> Option<Meeting> {
        self.to_meeting(now_ms())
    }

    /// A new session: listening stops and what was said is forgotten. Saving what was there is up to the caller.
    pub fn new_session(&self) {
        self.stop();
        {
            let mut st = self.state.lock().unwrap();
            st.segments.clear();
            st.pending.clear();
            st.sent_at.clear();
            st.new_since.clear();
            st.last_utterance = None;
            st.started_at = None;
            st.meeting_id = None;
        }
        self.emit_state();
    }

    /// Settings changed: when the meeting language (or the engine) differs from the running engine's, it reopens.
    pub fn sync_engine(&self) {
        // Read before the lock below: it looks into the state too.
        let wanted = self.engine_key();
        {
            let st = self.state.lock().unwrap();
            if st.status != "recording" && st.status != "paused" {
                return;
            }
            if st.opening || st.reconnect_pending || wanted == st.engine_key {
                return;
            }
        }
        // Words heard in the old language don't start an utterance together with the new ones.
        self.state.lock().unwrap().pending.clear();
        let Some(me) = self.arc() else { return };
        tokio::spawn(async move {
            let generation_before = me.state.lock().unwrap().generation;
            match me.open_socket().await {
                Ok(()) => me.sync_engine(),
                Err(e) => {
                    let st = me.state.lock().unwrap();
                    // Stopped, or replaced by another start in the meantime: nothing to recover.
                    if st.status == "idle" || st.generation != generation_before + 1 {
                        return;
                    }
                    drop(st);
                    crate::warn!("session", "could not switch the speech engine: {e}");
                    me.schedule_reconnect();
                }
            }
        });
    }

    fn to_meeting(&self, end: f64) -> Option<Meeting> {
        let st = self.state.lock().unwrap();
        if st.segments.is_empty() {
            return None;
        }
        let start = st.started_at.unwrap_or(end);
        let segments = st.segments.clone();
        let text = segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ");
        Some(Meeting {
            id: st.meeting_id.clone().unwrap_or_else(|| format!("meeting_{}_{}", start as u64, &crate::chat::new_id()[..6].to_lowercase())),
            title: title_from_transcript(&text),
            start_time: start,
            end_time: end,
            duration: end - start,
            full_transcript_text: format_transcript(&segments),
            transcript: segments,
            language: self.deps.settings.get().audio_language,
            status: "completed".into(),
            created_at: end,
            updated_at: end,
            ..Default::default()
        })
    }

    /// The speech model's locale for the meeting language set now, and that language's code.
    fn engine_choice(&self) -> (String, String) {
        let set = self.deps.settings.get().audio_language;
        if set == crate::asr::engine::AUTO {
            return (set.clone(), set);
        }
        let language = crate::shared::language(&set);
        (language.asr.clone(), language.code.clone())
    }

    /// The key of the on-device engine as set now: the language, and whether the second pass is off.
    fn local_key(&self) -> String {
        let code = self.engine_choice().1;
        if self.deps.settings.get().second_pass {
            code
        } else {
            format!("{code} live-only")
        }
    }

    /// What the running engine was opened with: the language, and which engine with which key.
    fn engine_key(&self) -> String {
        let settings = self.deps.settings.get();
        if settings.use_eleven_labs && !settings.eleven_key.is_empty() && self.state.lock().unwrap().eleven_down.is_none() {
            format!("{} elevenlabs {}", self.engine_choice().1, settings.eleven_key)
        } else {
            self.local_key()
        }
    }

    /// Listening, still saying so when it is not the engine the user chose.
    fn listening(&self) {
        let notice = self.state.lock().unwrap().eleven_down.clone();
        self.set_status("recording", notice);
    }

    fn give_up_eleven(&self, reason: &str) {
        crate::warn!("session", "ElevenLabs given up, using the on-device model: {reason}");
        self.state.lock().unwrap().eleven_down = Some(tv("ElevenLabs failed, now listening on this computer. {reason}", &[("reason", reason.to_string())]));
    }

    /// Opens the chosen engine; when that is ElevenLabs and it does not come up, the on-device one, so listening goes on.
    async fn open_socket(&self) -> Result<(), String> {
        let Err(reason) = self.open_engine().await else { return Ok(()) };
        if self.engine_key() == self.local_key() || self.status() == "idle" {
            return Err(reason);
        }
        self.give_up_eleven(&reason);
        self.open_engine().await
    }

    async fn open_engine(&self) -> Result<(), String> {
        let Some(me) = self.arc() else { return Err("gone".into()) };
        let (language, code) = self.engine_choice();
        let key = self.engine_key();
        let settings = self.deps.settings.get();
        let generation = {
            let mut st = self.state.lock().unwrap();
            if let Some(old) = st.socket.take() {
                old.close();
            }
            st.generation += 1;
            st.generation
        };
        let weak = Arc::downgrade(&me);
        let sink: SocketSink = Arc::new(move |event| {
            if let Some(me) = weak.upgrade() {
                me.on_socket_event(generation, event);
            }
        });
        let socket: Arc<dyn TranscriptionSocket> = match &self.deps.create_socket {
            Some(create) => create(language, sink),
            None if key != self.local_key() => Arc::new(crate::eleven::ElevenSocket::new(crate::secret_box::open(&settings.eleven_key)?, if code == crate::asr::engine::AUTO { String::new() } else { code }, sink)),
            None => Arc::new(LocalAsrSocket::new(language, self.deps.asr_model.clone().ok_or("no speech model")?, self.deps.refine.as_ref().filter(|_| settings.second_pass).and_then(|r| r.for_language(&code)), sink)),
        };
        {
            let mut st = self.state.lock().unwrap();
            st.socket = Some(socket.clone());
            st.engine_key = key;
            st.opening = true;
        }
        let result = socket.connect().await;
        {
            let mut st = self.state.lock().unwrap();
            if st.generation == generation {
                st.opening = false;
            }
        }
        result?;
        {
            let mut st = self.state.lock().unwrap();
            st.reconnects = 0;
            st.notice = st.eleven_down.clone();
        }
        self.emit_state();
        Ok(())
    }

    fn on_socket_event(&self, generation: u64, event: SocketEvent) {
        if self.state.lock().unwrap().generation != generation {
            return;
        }
        match event {
            SocketEvent::Transcript(e) => self.on_transcript(e),
            SocketEvent::Error(e) => crate::warn!("asr", "{e}"),
            SocketEvent::Fatal(message) => {
                // While starting, connect() returns the same and open_socket falls back; both sides may report it.
                if self.status() == "connecting" || self.state.lock().unwrap().eleven_down.is_some() {
                    return;
                }
                self.give_up_eleven(&message);
                let Some(me) = self.arc() else { return };
                tokio::spawn(async move {
                    if let Err(e) = me.open_socket().await {
                        me.set_status("paused", Some(e));
                    }
                });
            }
            SocketEvent::Progress(p) => {
                self.state.lock().unwrap().notice = Some(tv("Downloading the speech model, {percent}%. This happens once.", &[("percent", p.to_string())]));
                self.emit_state();
            }
            SocketEvent::Close { by_us, .. } => {
                if by_us || self.status() == "idle" {
                    return;
                }
                self.emit_state();
                self.schedule_reconnect();
            }
        }
    }

    fn schedule_reconnect(&self) {
        let delay = {
            let mut st = self.state.lock().unwrap();
            if st.reconnect_pending {
                return;
            }
            if st.reconnects >= MAX_RECONNECTS {
                drop(st);
                return self.set_status("paused", Some(t("Connection lost. Press resume to reconnect.")));
            }
            st.reconnects += 1;
            st.reconnect_pending = true;
            st.notice = Some(tv("Connection lost, reconnecting ({n}/{max})…", &[("n", st.reconnects.to_string()), ("max", MAX_RECONNECTS.to_string())]));
            Duration::from_millis((1000u64 << (st.reconnects - 1)).min(30_000))
        };
        self.emit_state();
        let Some(me) = self.arc() else { return };
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            me.state.lock().unwrap().reconnect_pending = false;
            if me.status() == "idle" {
                return;
            }
            match me.open_socket().await {
                Ok(()) => me.sync_engine(),
                Err(e) => {
                    crate::warn!("session", "reconnect failed: {e}");
                    me.schedule_reconnect();
                }
            }
        });
    }

    fn on_transcript(&self, event: TranscriptEvent) {
        self.events.emit("transcript", &serde_json::to_value(&event).unwrap_or_default());
        if !event.is_final {
            return;
        }
        let segment = Segment { text: event.text.clone(), timestamp: now_ms(), confidence: event.confidence, speaker: event.speaker, channel: event.channel.clone() };
        let key = segment.channel.clone().unwrap_or_else(|| "all".into());
        {
            let mut st = self.state.lock().unwrap();
            st.segments.push(segment.clone());
            st.pending.entry(key.clone()).or_default().push(segment);
        }
        // The lock is released before the listeners run: saving the text file reads the session again.
        let added = self.state.lock().unwrap().segments.last().cloned();
        self.events.emit("segment", &serde_json::to_value(added).unwrap_or_default());
        self.settle(&key);
    }

    /// Milliseconds since the side last had sound.
    fn quiet_ms(&self, key: &str) -> f64 {
        let st = self.state.lock().unwrap();
        let last_sound = match Side::from_name(key) {
            Some(side) => st.sound[side as usize],
            None => st.sound[0].max(st.sound[1]),
        };
        now_ms() - last_sound
    }

    /// Whether a side's pending words may go out as one utterance: it has been quiet for `need` ms and the engine has
    /// no more words of that side in the works.
    fn quiet_enough(&self, key: &str, need: f64) -> bool {
        if self.pending_len(key) == 0 {
            return false;
        }
        self.quiet_ms(key) >= need && !self.busy(key)
    }

    /// The engine still has words of this side in the works (they will arrive later): not the time to send.
    fn busy(&self, key: &str) -> bool {
        let socket = self.state.lock().unwrap().socket.clone();
        socket.map_or(false, |s| s.busy(key))
    }

    fn pending_len(&self, key: &str) -> usize {
        self.state.lock().unwrap().pending.get(key).map_or(0, |p| p.len())
    }

    /// A finished piece of speech arrived: out at once if its speaker has really paused, else when they do.
    fn settle(&self, key: &str) {
        // Its words already went out with an utterance that closed a moment ago: nothing left to wait for.
        if self.pending_len(key) == 0 {
            return;
        }
        let need = QUIET_AFTER_CUT_MS;
        // The speaker has already been quiet long enough: out at once, last word included.
        if self.quiet_enough(key, need) {
            return self.close_utterance(key);
        }
        // Otherwise more words may be coming: wait for them, or for the silence.
        let Some(me) = self.arc() else { return };
        let (key, seen) = (key.to_string(), self.pending_len(key));
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if me.status() == "idle" {
                    return;
                }
                // More words came (they have a watcher of their own).
                if me.pending_len(&key) != seen {
                    return;
                }
                if me.quiet_enough(&key, need) {
                    me.close_utterance(&key);
                    return;
                }
            }
        });
    }

    fn close_utterance(&self, key: &str) {
        let utterance = {
            let mut st = self.state.lock().unwrap();
            let Some(pending) = st.pending.remove(key).filter(|p| !p.is_empty()) else { return };
            let last = pending.last().unwrap();
            // A short scrap right after the last send (a straggler word, a "mm-hm"): the AI has the question already.
            let words: usize = pending.iter().map(|s| s.text.split_whitespace().count()).sum();
            let now = now_ms();
            let started = st.new_since.remove(key);
            if let Some(sent) = st.sent_at.get(key).copied() {
                if words <= TAIL_MAX_WORDS && started.map_or(now - sent <= TAIL_WINDOW_MS, |t| t - sent <= TAIL_WINDOW_MS) {
                    return;
                }
            }
            st.sent_at.insert(key.to_string(), now);
            let u = Utterance { text: pending.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" "), speaker: last.speaker, channel: last.channel.clone(), timestamp: now_ms() };
            // The Answer button and the line above the chat are about what the other side said, not about the user's own words.
            if last.channel.as_deref() != Some(Side::Mic.name()) {
                st.last_utterance = Some(u.clone());
            }
            u
        };
        self.events.emit("utterance", &serde_json::to_value(&utterance).unwrap_or_default());
    }

    fn teardown(&self) {
        let socket = {
            let mut st = self.state.lock().unwrap();
            st.generation += 1;
            st.reconnect_pending = false;
            st.started_at = None;
            st.notice = None;
            st.socket.take()
        };
        if let Some(s) = socket {
            s.close();
        }
    }

    fn set_status(&self, status: &str, notice: Option<String>) {
        {
            let mut st = self.state.lock().unwrap();
            st.status = status.into();
            st.notice = notice;
        }
        self.emit_state();
    }

    fn emit_state(&self) {
        self.events.emit("state", &self.state());
    }
}

/// The sound level of each side of the capture's 16 kHz stereo PCM16, 0 to 1, indexed by Side.
fn stereo_levels(pcm16: &[u8]) -> [f64; 2] {
    let (mut sum, mut frames) = ([0f64; 2], 0f64);
    for frame in pcm16.chunks_exact(4) {
        for side in 0..2 {
            let s = i16::from_le_bytes([frame[2 * side], frame[2 * side + 1]]) as f64 / 32768.0;
            sum[side] += s * s;
        }
        frames += 1.0;
    }
    if frames == 0.0 {
        return [0.0; 2];
    }
    [(sum[0] / frames).sqrt(), (sum[1] / frames).sqrt()]
}

impl SessionView for RecordingSession {
    fn transcript_text(&self) -> String {
        self.transcript()
    }
    fn last_utterance(&self) -> Option<Utterance> {
        self.last()
    }
}

impl TranscriptSource for RecordingSession {
    fn transcript_text(&self) -> String {
        self.transcript()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Meta;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FakeSocket {
        sink: SocketSink,
        open: AtomicBool,
        audio: Mutex<usize>,
        busy: AtomicBool,
    }

    #[async_trait::async_trait]
    impl TranscriptionSocket for FakeSocket {
        fn is_open(&self) -> bool {
            self.open.load(Ordering::SeqCst)
        }
        async fn connect(&self) -> Result<(), String> {
            self.open.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn send_audio(&self, pcm16: &[u8], _quiet: [f64; 2]) {
            *self.audio.lock().unwrap() += pcm16.len();
        }
        fn close(&self) {
            self.open.store(false, Ordering::SeqCst);
        }
        fn busy(&self, _side: &str) -> bool {
            self.busy.load(Ordering::SeqCst)
        }
    }

    fn setup() -> (Arc<RecordingSession>, Arc<Mutex<Option<Arc<FakeSocket>>>>, Arc<MeetingStore>) {
        let dir = std::env::temp_dir().join(format!("meetingly-session-{}-{}", std::process::id(), crate::chat::new_id()));
        let settings = Arc::new(SettingsStore::new(dir.join("settings.json"), Meta { version: "1".into(), platform: "win32".into(), locale: "en".into() }));
        let meetings = Arc::new(MeetingStore::new(dir.join("meetings.json")));
        let last: Arc<Mutex<Option<Arc<FakeSocket>>>> = Arc::new(Mutex::new(None));
        let l = last.clone();
        let session = RecordingSession::new(SessionDeps {
            settings,
            meetings: meetings.clone(),
            reports: None,
            asr_model: None,
            refine: None,
            on_finished: None,
            create_socket: Some(Arc::new(move |_language, sink| {
                let s = Arc::new(FakeSocket { sink, open: AtomicBool::new(false), audio: Mutex::new(0), busy: AtomicBool::new(false) });
                *l.lock().unwrap() = Some(s.clone());
                s as Arc<dyn TranscriptionSocket>
            })),
        });
        (session, last, meetings)
    }

    fn said(socket: &FakeSocket, text: &str, side: Side, speech_final: bool) {
        (socket.sink)(SocketEvent::Transcript(TranscriptEvent { text: text.into(), is_final: true, speech_final, confidence: 1.0, speaker: None, channel: Some(side.name().into()) }));
    }

    #[tokio::test]
    async fn utterances_close_per_channel_and_finish_saves_the_meeting() {
        let (session, socket, meetings) = setup();
        let heard = Arc::new(Mutex::new(vec![]));
        let h = heard.clone();
        session.events.on("utterance", move |u| h.lock().unwrap().push(u["text"].as_str().unwrap().to_string()));
        session.start().await.unwrap();
        assert_eq!(session.status(), "recording");
        let s = socket.lock().unwrap().clone().unwrap();
        session.send_audio(&loud_them()); // the other side is speaking
        said(&s, "So how would you design", Side::System, false);
        said(&s, "Hm", Side::Mic, true);
        said(&s, "a rate limiter?", Side::System, true);
        tokio::time::sleep(Duration::from_millis(1300)).await; // a second of quiet, then the whole question goes out
        assert_eq!(*heard.lock().unwrap(), vec!["Hm".to_string(), "So how would you design a rate limiter?".to_string()]);
        assert_eq!(session.last().unwrap().channel.as_deref(), Some(Side::System.name()));
        assert_eq!(session.transcript(), "Them: So how would you design\nYou: Hm\nThem: a rate limiter?");
        session.send_audio(&[0u8; 8]);
        assert_eq!(*s.audio.lock().unwrap(), 6408);
        // Stopping only stops the listening: what was said stays, and nothing is saved until asked.
        session.stop();
        assert_eq!(session.status(), "idle");
        assert!(!s.is_open());
        assert!(session.transcript().contains("a rate limiter?"));
        assert_eq!(meetings.list().len(), 0);
        let m = session.save(false).await.unwrap();
        assert_eq!(m.title, "So how would you design Hm a rate limiter");
        assert_eq!(meetings.list().len(), 1);
    }

    #[tokio::test]
    async fn each_side_is_compared_with_its_own_loudness_limit() {
        let (session, _socket, _m) = setup();
        session.start().await.unwrap();
        // The same sound on both sides, about -21 dB.
        let both = pcm(3000, 3000);
        let (mic, system) = (Side::Mic as usize, Side::System as usize);
        session.deps.settings.update(&json!({ "micGateDb": -12, "systemGateDb": -42.5 }));
        session.send_audio(&both);
        let sound = session.state.lock().unwrap().sound;
        assert!(sound[mic] == 0.0 && sound[system] > 0.0, "incoming only: {sound:?}");
        session.state.lock().unwrap().sound = [0.0; 2];
        session.deps.settings.update(&json!({ "micGateDb": -42.5, "systemGateDb": -12 }));
        session.send_audio(&both);
        let sound = session.state.lock().unwrap().sound;
        assert!(sound[mic] > 0.0 && sound[system] == 0.0, "outgoing only: {sound:?}");
    }

    #[tokio::test]
    async fn elevenlabs_that_fails_is_replaced_and_said_so() {
        let (session, socket, _m) = setup();
        session.deps.settings.update(&json!({ "useElevenLabs": true, "elevenKey": "k" }));
        session.start().await.unwrap();
        let first = socket.lock().unwrap().clone().unwrap();
        (first.sink)(SocketEvent::Fatal("out of credits".into()));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let second = socket.lock().unwrap().clone().unwrap();
        assert!(!first.is_open() && second.is_open());
        assert_eq!(session.status(), "recording");
        assert!(session.state()["notice"].as_str().unwrap().contains("out of credits"));
        // A later state change keeps saying so.
        session.pause();
        session.resume();
        assert!(!session.engine_key().contains("elevenlabs"));
    }

    /// 100 ms with a constant level on each side.
    fn pcm(mic: i16, system: i16) -> Vec<u8> {
        crate::transcription::stereo_frame(mic, system).repeat(1600)
    }

    fn loud_them() -> Vec<u8> {
        pcm(0, 3000)
    }

    #[tokio::test]
    async fn nothing_goes_out_while_the_engine_still_has_words_of_that_side_in_the_works() {
        let (session, socket, _m) = setup();
        let heard = Arc::new(Mutex::new(vec![]));
        let h = heard.clone();
        session.events.on("utterance", move |u| h.lock().unwrap().push(u["text"].as_str().unwrap().to_string()));
        session.start().await.unwrap();
        let s = socket.lock().unwrap().clone().unwrap();
        s.busy.store(true, Ordering::SeqCst); // the last phrase is in the second pass
        said(&s, "Tell me about your last project", Side::System, true);
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(heard.lock().unwrap().is_empty(), "sent while the engine was still working");
        said(&s, "and how it ended.", Side::System, true);
        s.busy.store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(*heard.lock().unwrap(), vec!["Tell me about your last project and how it ended.".to_string()]);
    }

    #[tokio::test]
    async fn a_scrap_of_two_words_right_after_a_send_is_kept_but_not_sent_and_a_longer_phrase_is() {
        let (session, socket, _m) = setup();
        let heard = Arc::new(Mutex::new(vec![]));
        let h = heard.clone();
        session.events.on("utterance", move |u| h.lock().unwrap().push(u["text"].as_str().unwrap().to_string()));
        session.start().await.unwrap();
        let s = socket.lock().unwrap().clone().unwrap();
        said(&s, "Tell me about Rust.", Side::System, true);
        said(&s, "so yeah", Side::System, true); // a straggler right after the send
        assert_eq!(*heard.lock().unwrap(), vec!["Tell me about Rust.".to_string()]);
        assert!(session.transcript().contains("so yeah"), "the scrap stays in the transcript");
        said(&s, "and what about Chromium", Side::System, true);
        assert_eq!(heard.lock().unwrap().len(), 2, "three or more words are a new question");
    }

    #[tokio::test]
    async fn a_phrase_cut_by_the_engine_while_the_speaker_goes_on_waits_for_the_pause() {
        let (session, socket, _m) = setup();
        let heard = Arc::new(Mutex::new(vec![]));
        let h = heard.clone();
        session.events.on("utterance", move |u| h.lock().unwrap().push(u["text"].as_str().unwrap().to_string()));
        session.start().await.unwrap();
        let s = socket.lock().unwrap().clone().unwrap();
        session.send_audio(&loud_them());
        said(&s, "So tell me about", Side::System, true); // cut on the engine's clock, the speaker is still talking
        assert!(heard.lock().unwrap().is_empty(), "sent in the middle of the speech");
        // The speaker stops; the engine's own pause passes and the rest of the words arrive 0.7 s later.
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(heard.lock().unwrap().is_empty(), "the held piece went out before its last words came");
        said(&s, "your last project.", Side::System, true);
        assert!(heard.lock().unwrap().is_empty(), "sent before a full second of silence");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(*heard.lock().unwrap(), vec!["So tell me about your last project.".to_string()]);
    }

    #[tokio::test]
    async fn listeners_can_read_the_session_while_a_phrase_arrives() {
        let (session, socket, _m) = setup();
        let free = Arc::new(AtomicBool::new(true));
        for event in ["transcript", "segment", "utterance", "state"] {
            let (s, f) = (Arc::downgrade(&session), free.clone());
            session.events.on(event, move |_| {
                // Held here, the lock would freeze the app as soon as a listener asked the session anything.
                if s.upgrade().map_or(false, |s| s.state.try_lock().is_err()) {
                    f.store(false, Ordering::SeqCst);
                }
            });
        }
        session.start().await.unwrap();
        let socket = socket.lock().unwrap().clone().unwrap();
        said(&socket, "hello", Side::System, true);
        assert!(free.load(Ordering::SeqCst), "a session event was sent with the state still locked");
    }

    #[tokio::test]
    async fn a_session_that_came_back_goes_on_where_it_stopped() {
        let (session, socket, _m) = setup();
        let before = Segment { text: "tell me about yourself".into(), channel: Some(Side::System.name().into()), ..Default::default() };
        session.restore(1000.0, vec![before], None);
        assert_eq!((session.status().as_str(), session.started_at()), ("idle", Some(1000.0)), "back, but not listening");
        assert_eq!(session.transcript(), "Them: tell me about yourself");
        session.start().await.unwrap();
        assert_eq!((session.status().as_str(), session.started_at()), ("recording", Some(1000.0)));
        let socket = socket.lock().unwrap().clone().unwrap();
        said(&socket, "I am an engineer", Side::Mic, true);
        assert_eq!(session.transcript(), "Them: tell me about yourself\nYou: I am an engineer");
    }

    #[tokio::test]
    async fn listening_again_after_a_stop_is_the_same_session_and_saving_again_updates_the_same_meeting() {
        let (session, socket, meetings) = setup();
        session.start().await.unwrap();
        said(&socket.lock().unwrap().clone().unwrap(), "first part", Side::System, true);
        session.stop();
        let first = session.save(false).await.unwrap();
        session.start().await.unwrap();
        said(&socket.lock().unwrap().clone().unwrap(), "second part", Side::System, true);
        session.stop();
        let second = session.save(false).await.unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(meetings.list().len(), 1);
        assert_eq!(meetings.get(&first.id).unwrap().full_transcript_text, "Them: first part second part");
    }

    #[tokio::test]
    async fn a_new_session_forgets_what_was_said_and_saves_nothing() {
        let (session, socket, meetings) = setup();
        session.start().await.unwrap();
        said(&socket.lock().unwrap().clone().unwrap(), "something", Side::System, true);
        session.new_session();
        assert_eq!(session.status(), "idle");
        assert!(session.segments().is_empty() && session.started_at().is_none() && session.meeting_id().is_none());
        assert!(meetings.list().is_empty());
        assert!(session.save(false).await.is_none(), "nothing to save");
    }

    #[tokio::test]
    async fn an_engine_that_closes_on_its_own_is_reconnected() {
        let (session, socket, _m) = setup();
        session.start().await.unwrap();
        let first = socket.lock().unwrap().clone().unwrap();
        (first.sink)(SocketEvent::Close { code: 1006, reason: "gone".into(), by_us: false });
        assert!(session.state()["notice"].as_str().unwrap().contains("reconnecting (1/5)"));
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let second = socket.lock().unwrap().clone().unwrap();
        assert!(!Arc::ptr_eq(&first, &second) && second.is_open());
        assert_eq!(session.state()["notice"], Value::Null);
    }

    #[test]
    fn titles() {
        assert_eq!(title_from_transcript("Hi. Let's talk about the roadmap for Q3"), "Let's talk about the roadmap for Q3".chars().take(0).collect::<String>() + "Hi. Let's talk about the roadmap for Q3");
        assert_eq!(title_from_transcript("Weekly sync with the data team. Then more"), "Weekly sync with the data team");
    }
}
