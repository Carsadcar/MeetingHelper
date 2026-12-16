//! Utterance bookkeeping (port of Segmenter in electron/asr-worker.ts, without the second pass yet). A phrase opens at
//! the first block of sound (louder than QUIET_RMS) and ends when the sound stays below QUIET_RMS for 1 s, whatever the
//! model wrote (a long "hmm" is still the speaker thinking). While no phrase is open the model hears nothing; it is
//! given the last few blocks before the sound when a phrase opens, so a weak start of a word is not lost. A phrase
//! always ends with finalize, so a short word the model holds back comes out too. With `keep_audio`, each final
//! carries its utterance's audio for the second pass.

use super::engine::Engine;
use super::history::{utterance_window, AudioHistory};
use std::collections::VecDeque;

pub const SAMPLE_RATE: f64 = 16_000.0;
const BLOCK_SAMPLES: usize = 1600; // 100 ms per model call: the same size as the capture chunks, fed as they come
/// A phrase ends after this long without sound. The model's words trail the sound by about half a second, so by then
/// its text is complete.
const END_QUIET_MS: f64 = 1000.0;
/// The blocks before the first loud one that the model hears when a phrase opens (300 ms): the weak start of a word
/// ("m", "v", "r") is quieter than QUIET_RMS.
const PRE_ROLL_BLOCKS: usize = 3;
/// The default of the one loudness limit (each side has its own slider in Settings) for "is anyone speaking" (RMS of a 100 ms block, 0 to 1, about -42.5 dBFS): a block quieter
/// than this is quiet, a louder one is sound. It decides when a phrase ends (END_QUIET_MS of quiet), when the session
/// sends to the AI, and where a long phrase may be cut (SOFT_CUT_BLOCKS quiet blocks in a row). Measured on a reading with
/// word timings (the headset mutes the noise itself, so outside speech the level is exactly 0): at 0.005 only 43% of the
/// blocks between words count as quiet and 6% of the blocks inside words; at 0.0075 57% and 13%; at 0.01 64% and 23%.
/// Three quiet blocks in a row fell inside a word 0% of the time at 0.0075, 3-4% at 0.01.
pub const QUIET_RMS: f64 = 0.0075;
const MAX_UTTERANCE_MS: f64 = 30_000.0;
/// A phrase that runs on is cut at a pause from here on, not in the middle of a word at the limit.
const SOFT_CUT_FROM_MS: f64 = 25_000.0;
/// ... and only after this many quiet blocks in a row (300 ms). Measured on a reading with word timings: a single quiet
/// block falls inside a word in 48% of cases, two in a row in 17%, three in a row in 3% (and they come about every 1.4 s).
const SOFT_CUT_BLOCKS: u32 = 3;
/// Audio kept per channel for the second pass: the longest utterance plus room for its pre-roll.
const HISTORY_MS: usize = 40_000;

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Partial { channel: u8, text: String },
    Final { channel: u8, text: String, speech_final: bool, audio: Option<Vec<i16>> },
}

#[derive(Default, Debug, Clone, serde::Serialize)]
pub struct Stats {
    pub chunks: u64,
    pub feeds: u64,
    pub skipped: u64,
    pub utterances: u64,
}

pub struct Segmenter<E: Engine> {
    /// The loudness limit in use for this side.
    pub quiet: f64,
    /// When the last block louder than the limit ended.
    last_loud_ms: f64,
    asr: E,
    channel: u8,
    block: Vec<f32>,
    audio_ms: f64,
    text: String,
    /// A phrase is open: it began at the first loud block and the model is being fed.
    open: bool,
    /// The last few quiet blocks while no phrase is open, kept to run the model up when one opens.
    recent: VecDeque<Vec<f32>>,
    utterance_start_ms: f64,
    /// Quiet blocks in a row at the end of the open phrase.
    quiet_run: u32,
    history: Option<AudioHistory>,
    prev_end: usize,
    /// Where in the history the open phrase began (its first loud block).
    start_pos: Option<usize>,
    pub stats: Stats,
}

impl<E: Engine> Segmenter<E> {
    pub fn new(asr: E, channel: u8) -> Self {
        Self::with_audio(asr, channel, false)
    }

    pub fn with_audio(asr: E, channel: u8, keep_audio: bool) -> Self {
        Segmenter {
            quiet: QUIET_RMS,
            last_loud_ms: f64::NEG_INFINITY,
            asr,
            channel,
            block: Vec::with_capacity(BLOCK_SAMPLES * 2),
            audio_ms: 0.0,
            text: String::new(),
            open: false,
            recent: VecDeque::new(),
            utterance_start_ms: -1.0,
            quiet_run: 0,
            history: keep_audio.then(|| AudioHistory::new(HISTORY_MS * super::history::SAMPLE_RATE / 1000)),
            prev_end: 0,
            start_pos: None,
            stats: Stats::default(),
        }
    }

    pub fn push(&mut self, pcm16: &[i16], out: &mut Vec<Event>) -> Result<(), String> {
        self.stats.chunks += 1;
        self.block.extend(pcm16.iter().map(|&s| s as f32 / 32768.0));
        if self.block.len() >= BLOCK_SAMPLES {
            self.flush_block(out)?;
        }
        Ok(())
    }

    fn flush_block(&mut self, out: &mut Vec<Event>) -> Result<(), String> {
        let joined = std::mem::take(&mut self.block);
        let block_ms = joined.len() as f64 / SAMPLE_RATE * 1000.0;
        self.audio_ms += block_ms;
        if let Some(h) = self.history.as_mut() {
            h.push(&joined);
        }
        let rms = (joined.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>() / joined.len() as f64).sqrt();
        if rms >= self.quiet {
            self.last_loud_ms = self.audio_ms;
        }
        if !self.open {
            if rms < self.quiet {
                // Nobody is speaking: the model hears nothing, only the last few blocks are kept as a run-up.
                self.stats.skipped += 1;
                self.recent.push_back(joined);
                while self.recent.len() > PRE_ROLL_BLOCKS {
                    self.recent.pop_front();
                }
                return Ok(());
            }
            // The first loud block opens a phrase; the model first hears the blocks just before it.
            self.open = true;
            self.utterance_start_ms = self.audio_ms - block_ms;
            self.start_pos = self.history.as_ref().map(|h| h.total.saturating_sub(joined.len()));
            for b in std::mem::take(&mut self.recent) {
                self.asr.feed(&b)?;
                self.stats.feeds += 1;
            }
        }
        self.asr.feed(&joined)?;
        self.stats.feeds += 1;

        let text = self.asr.text()?;
        if text != self.text {
            self.text = text;
            if !self.text.is_empty() {
                out.push(Event::Partial { channel: self.channel, text: self.text.clone() });
            }
        }
        self.quiet_run = if rms < self.quiet { self.quiet_run + 1 } else { 0 };
        let len = self.audio_ms - self.utterance_start_ms;
        if self.audio_ms - self.last_loud_ms >= END_QUIET_MS {
            self.end_utterance(true, out)?;
        } else if len >= MAX_UTTERANCE_MS || (len >= SOFT_CUT_FROM_MS && self.quiet_run >= SOFT_CUT_BLOCKS) {
            self.end_utterance(false, out)?;
        }
        Ok(())
    }

    pub fn end_utterance(&mut self, speech_final: bool, out: &mut Vec<Event>) -> Result<(), String> {
        if !self.block.is_empty() && self.open {
            let rest = std::mem::take(&mut self.block);
            if let Some(h) = self.history.as_mut() {
                h.push(&rest);
            }
            self.asr.feed(&rest)?;
        }
        // Always: the model may hold a short word back until the phrase is closed, even when no text showed.
        let text = self.asr.finalize()?;
        self.asr.begin()?;
        self.text.clear();
        self.open = false;
        self.recent.clear();
        self.quiet_run = 0;
        self.utterance_start_ms = -1.0;
        let mut audio = None;
        if let Some(h) = &self.history {
            let (start, end) = utterance_window(h.total, self.prev_end, self.start_pos);
            if !text.is_empty() {
                audio = Some(h.slice16(start, end));
            }
            self.prev_end = end;
        }
        self.start_pos = None;
        if !text.is_empty() {
            self.stats.utterances += 1;
            out.push(Event::Final { channel: self.channel, text, speech_final, audio });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake model that "hears" a scripted text growing word by word while audio is loud.
    struct Fake {
        words: Vec<&'static str>,
        heard: usize,
        feeds_per_word: usize,
        feeds: usize,
    }

    impl Engine for Fake {
        fn feed(&mut self, _pcm: &[f32]) -> Result<(), String> {
            self.feeds += 1;
            if self.feeds % self.feeds_per_word == 0 && self.heard < self.words.len() {
                self.heard += 1;
            }
            Ok(())
        }
        fn finalize(&mut self) -> Result<String, String> {
            let t = self.text()?;
            self.words.drain(..self.heard);
            self.heard = 0;
            Ok(t)
        }
        fn text(&mut self) -> Result<String, String> {
            Ok(self.words[..self.heard].join(" "))
        }
        fn begin(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    fn block(loud: bool) -> Vec<i16> {
        vec![if loud { 3000 } else { 0 }; BLOCK_SAMPLES]
    }

    #[test]
    fn a_phrase_ends_after_1_s_without_sound() {
        let mut s = Segmenter::new(Fake { words: vec!["How", "are", "you"], heard: 0, feeds_per_word: 1, feeds: 0 }, 1);
        let mut out = vec![];
        for _ in 0..3 {
            s.push(&block(true), &mut out).unwrap();
        }
        // 100 ms blocks of silence: 9 blocks = 900 ms is not yet enough, the 10th makes 1 s.
        for _ in 0..9 {
            s.push(&block(false), &mut out).unwrap();
        }
        assert!(!out.iter().any(|e| matches!(e, Event::Final { .. })), "ended too early: {out:?}");
        s.push(&block(false), &mut out).unwrap();
        assert_eq!(out.last(), Some(&Event::Final { channel: 1, text: "How are you".into(), speech_final: true, audio: None }));
    }

    #[test]
    fn a_long_phrase_is_cut_at_the_third_quiet_block_in_a_row_after_25_s() {
        let mut s = Segmenter::new(Fake { words: vec!["w"; 400], heard: 0, feeds_per_word: 1, feeds: 0 }, 1);
        let mut out = vec![];
        for i in 0..255 {
            // three quiet blocks at 8 s: too early to cut there
            s.push(&block(!(80..83).contains(&i)), &mut out).unwrap();
        }
        // one quiet block, speech, two quiet blocks: not three in a row
        for loud in [false, true, false, false] {
            s.push(&block(loud), &mut out).unwrap();
        }
        assert!(!out.iter().any(|e| matches!(e, Event::Final { .. })), "cut too early or in speech: {out:?}");
        s.push(&block(false), &mut out).unwrap();
        assert!(matches!(out.last(), Some(Event::Final { speech_final: false, .. })), "{:?}", out.last());
    }

    /// A model that keeps a short word to itself: text() stays empty, only finalize() brings it out.
    struct Holder(Option<&'static str>);
    impl Engine for Holder {
        fn feed(&mut self, _pcm: &[f32]) -> Result<(), String> {
            Ok(())
        }
        fn finalize(&mut self) -> Result<String, String> {
            Ok(self.0.take().unwrap_or("").to_string())
        }
        fn text(&mut self) -> Result<String, String> {
            Ok(String::new())
        }
        fn begin(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn a_burst_of_sound_the_model_kept_to_itself_is_flushed_after_a_pause() {
        let mut s = Segmenter::new(Holder(Some("yes")), 1);
        let mut out = vec![];
        for _ in 0..3 {
            s.push(&block(true), &mut out).unwrap();
        }
        for _ in 0..9 {
            s.push(&block(false), &mut out).unwrap();
        }
        assert!(out.is_empty(), "flushed too early: {out:?}");
        s.push(&block(false), &mut out).unwrap();
        assert!(matches!(out.last(), Some(Event::Final { text, .. }) if text == "yes"), "{out:?}");
    }

    #[test]
    fn sound_without_new_words_does_not_end_a_phrase() {
        let mut s = Segmenter::new(Fake { words: vec!["so", "how", "would"], heard: 0, feeds_per_word: 1, feeds: 0 }, 1);
        let mut out = vec![];
        for _ in 0..30 {
            s.push(&block(true), &mut out).unwrap(); // "hmmmm": loud, but no new words for 4 s
        }
        assert!(!out.iter().any(|e| matches!(e, Event::Final { .. })), "{out:?}");
    }

    #[test]
    fn silence_right_after_speech_still_reaches_the_model_until_the_phrase_closes() {
        // The model holds its last word back until it has heard more.
        let mut s = Segmenter::new(Fake { words: vec!["tell", "me", "about", "yourself"], heard: 0, feeds_per_word: 1, feeds: 0 }, 1);
        let mut out = vec![];
        for _ in 0..3 {
            s.push(&block(true), &mut out).unwrap();
        }
        s.push(&block(false), &mut out).unwrap();
        assert_eq!(s.stats.feeds, 4, "the trailing silence went in");
        assert!(out.iter().any(|e| matches!(e, Event::Partial { text, .. } if text.ends_with("yourself"))), "{out:?}");
    }

    #[test]
    fn a_phrase_opens_at_the_first_loud_block_and_the_model_gets_the_300_ms_before_it() {
        let mut s = Segmenter::new(Fake { words: vec!["yes"], heard: 0, feeds_per_word: 1, feeds: 0 }, 1);
        let mut out = vec![];
        for _ in 0..8 {
            s.push(&block(false), &mut out).unwrap();
        }
        assert_eq!(s.stats.feeds, 0, "the model heard something while nobody was speaking");
        s.push(&block(true), &mut out).unwrap();
        assert_eq!(s.stats.feeds, 4, "three blocks of run-up and the loud one");
        assert_eq!(s.stats.skipped, 8);
    }

    #[test]
    fn digital_silence_is_not_fed_to_the_model() {
        let mut s = Segmenter::new(Fake { words: vec![], heard: 0, feeds_per_word: 1, feeds: 0 }, 0);
        let mut out = vec![];
        for _ in 0..5 {
            s.push(&block(false), &mut out).unwrap();
        }
        assert_eq!(s.stats.feeds, 0);
        assert_eq!(s.stats.skipped, 5);
        assert!(out.is_empty());
    }
}

#[cfg(test)]
mod audio_tests {
    use super::*;

    struct Echo(String);
    impl Engine for Echo {
        fn feed(&mut self, _pcm: &[f32]) -> Result<(), String> {
            self.0 = "Hello there.".into();
            Ok(())
        }
        fn finalize(&mut self) -> Result<String, String> {
            Ok(std::mem::take(&mut self.0))
        }
        fn text(&mut self) -> Result<String, String> {
            Ok(self.0.clone())
        }
        fn begin(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn with_keep_audio_a_final_carries_its_utterance_audio() {
        let mut s = Segmenter::with_audio(Echo(String::new()), 1, true);
        let mut out = vec![];
        s.push(&vec![1000i16; BLOCK_SAMPLES], &mut out).unwrap();
        for _ in 0..10 {
            s.push(&vec![0i16; BLOCK_SAMPLES], &mut out).unwrap();
        }
        match out.last() {
            Some(Event::Final { audio: Some(a), text, .. }) => {
                assert_eq!(text, "Hello there.");
                assert_eq!(a.len(), 11 * BLOCK_SAMPLES, "from the start (within the 2 s pre-roll) to the end");
            }
            other => panic!("{other:?}"),
        }
    }
}
