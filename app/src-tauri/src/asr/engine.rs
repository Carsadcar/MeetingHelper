//! The streaming model and its per-channel sessions (port of loadModel in electron/asr-worker.ts).

use super::ffi::{self, Lib, ParakeetStreamExt, RunParams, StreamParams, StreamText, StreamUpdate};
use regex::Regex;
use std::ffi::{c_void, CString};
use std::path::Path;
use std::rc::Rc;
use std::sync::OnceLock;

/// How far ahead the streaming encoder listens before it writes a word, in 80 ms frames.
///
/// The library accepts only 0, 3, 6 and 13 (tried 0 to 30, the rest fail with "invalid argument" when the stream
/// starts). The encoder works in steps of (right + 1) frames, so text moves forward in steps of:
///   0 -> 80 ms, 3 -> 320 ms, 6 -> 560 ms, 13 -> 1120 ms.
/// A smaller value means text changes more often and the last words come sooner, at the price of accuracy and CPU
/// (measured per 100 ms of audio: about 65 ms at 0, 28 ms at 3, 25 ms at 6). 6 = near-offline accuracy at live latency.
const ATT_CONTEXT_RIGHT: i32 = 6;

/// The meeting language "auto": the library takes no hint (NULL; it refuses the word itself) and detects the language.
pub const AUTO: &str = "auto";

/// Tags some model families leave in their text (<en-US>, <|zh|>, <|NEUTRAL|>…), and doubled spaces.
pub fn clean_text(text: &str) -> String {
    static TAGS: OnceLock<Regex> = OnceLock::new();
    static SPACES: OnceLock<Regex> = OnceLock::new();
    let tags = TAGS.get_or_init(|| Regex::new(r"<[a-z]{2}-[A-Z]{2}>|<\|[^|>]*\|>").unwrap());
    let spaces = SPACES.get_or_init(|| Regex::new(r"\s+").unwrap());
    spaces.replace_all(&tags.replace_all(text, ""), " ").trim().to_string()
}

pub trait Engine {
    fn feed(&mut self, pcm: &[f32]) -> Result<(), String>;
    fn finalize(&mut self) -> Result<String, String>;
    fn text(&mut self) -> Result<String, String>;
    fn begin(&mut self) -> Result<(), String>;
}

struct Shared {
    lib: Lib,
    model: *mut c_void,
    ext: Box<ParakeetStreamExt>,
    language: CString,
    sessions: std::cell::RefCell<Vec<*mut c_void>>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        unsafe {
            for s in self.sessions.borrow().iter() {
                (self.lib.session_free)(*s);
            }
            (self.lib.model_free)(self.model);
        }
    }
}

/// One loaded streaming model; calls into its sessions are sequential (one thread), as the library requires.
pub struct Model {
    shared: Rc<Shared>,
    threads: i32,
}

impl Model {
    pub fn load(lib_dir: &Path, model_path: &Path, language: &str, threads: i32, backend: i32) -> Result<Model, String> {
        let lib = Lib::load(lib_dir)?;
        let model = lib.load_model(model_path, backend)?;
        let ext = Box::new(ParakeetStreamExt {
            ext: ffi::Ext { size: std::mem::size_of::<ParakeetStreamExt>() as u64, kind: ffi::EXT_KIND_PARAKEET_STREAM },
            att_context_right: ATT_CONTEXT_RIGHT,
        });
        let language = CString::new(language).map_err(|e| e.to_string())?;
        Ok(Model { shared: Rc::new(Shared { lib, model, ext, language, sessions: Default::default() }), threads })
    }

    pub fn open_stream(&self) -> Result<Stream, String> {
        let session = self.shared.lib.session(self.shared.model, self.threads)?;
        self.shared.sessions.borrow_mut().push(session);
        let mut stream = Stream { shared: self.shared.clone(), session };
        stream.begin()?;
        Ok(stream)
    }
}

pub struct Stream {
    shared: Rc<Shared>,
    session: *mut c_void,
}

impl Engine for Stream {
    fn feed(&mut self, pcm: &[f32]) -> Result<(), String> {
        let lib = &self.shared.lib;
        unsafe {
            let mut u: StreamUpdate = std::mem::zeroed();
            (lib.stream_update_init)(&mut u);
            lib.check((lib.stream_feed)(self.session, pcm.as_ptr(), pcm.len() as i32, &mut u), "transcribing")
        }
    }

    fn finalize(&mut self) -> Result<String, String> {
        let shared = self.shared.clone();
        let lib = &shared.lib;
        unsafe {
            let mut u: StreamUpdate = std::mem::zeroed();
            (lib.stream_update_init)(&mut u);
            lib.check((lib.stream_finalize)(self.session, &mut u), "finishing the utterance")?;
        }
        let text = self.text()?;
        unsafe { (lib.stream_reset)(self.session) };
        Ok(text)
    }

    fn text(&mut self) -> Result<String, String> {
        let lib = &self.shared.lib;
        unsafe {
            let mut t: StreamText = std::mem::zeroed();
            (lib.stream_text_init)(&mut t);
            lib.check((lib.stream_get_text)(self.session, &mut t), "reading the transcript")?;
            // full_text is the model's whole hypothesis with its own spacing; gluing committed + tentative
            // dropped the space at the seam ("I'mI'm").
            let full = ffi::text_of(t.full_text, t.full_text_bytes);
            let text = if full.is_empty() {
                ffi::text_of(t.committed_text, t.committed_text_bytes) + &ffi::text_of(t.tentative_text, t.tentative_text_bytes)
            } else {
                full
            };
            Ok(clean_text(&text))
        }
    }

    fn begin(&mut self) -> Result<(), String> {
        let lib = &self.shared.lib;
        unsafe {
            let mut rp: RunParams = std::mem::zeroed();
            (lib.run_params_init)(&mut rp);
            rp.language = if self.shared.language.as_bytes() == AUTO.as_bytes() { std::ptr::null() } else { self.shared.language.as_ptr() };
            let mut sp: StreamParams = std::mem::zeroed();
            (lib.stream_params_init)(&mut sp);
            sp.family = &*self.shared.ext as *const ParakeetStreamExt as *mut c_void;
            lib.check((lib.stream_begin)(self.session, &mut rp, &mut sp), "starting the stream")
        }
    }
}

/// A whole-utterance model for the second pass: one session, one utterance at a time.
pub struct OfflineModel {
    lib: Lib,
    model: *mut c_void,
    session: *mut c_void,
}

impl OfflineModel {
    pub fn load(lib_dir: &Path, model_path: &Path, threads: i32, backend: i32) -> Result<OfflineModel, String> {
        let lib = Lib::load(lib_dir)?;
        let model = lib.load_model(model_path, backend)?;
        let session = lib.session(model, threads)?;
        Ok(OfflineModel { lib, model, session })
    }

    pub fn run(&mut self, pcm: &[f32], language: &str) -> Result<String, String> {
        let hint = CString::new(language).map_err(|e| e.to_string())?;
        unsafe {
            let mut rp: RunParams = std::mem::zeroed();
            (self.lib.run_params_init)(&mut rp);
            rp.language = if language == AUTO { std::ptr::null() } else { hint.as_ptr() };
            rp.timestamps = 0; // none: only the text is used
            self.lib.check((self.lib.run)(self.session, pcm.as_ptr(), pcm.len() as i32, &mut rp), "transcribing the utterance again")?;
            Ok(clean_text(&ffi::text_of((self.lib.full_text)(self.session), 0)))
        }
    }
}

impl Drop for OfflineModel {
    fn drop(&mut self) {
        unsafe {
            (self.lib.session_free)(self.session);
            (self.lib.model_free)(self.model);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::clean_text;

    #[test]
    fn strips_language_and_emotion_tags_and_doubled_spaces() {
        assert_eq!(clean_text("<en-US> Hello   there <|NEUTRAL|>"), "Hello there");
        assert_eq!(clean_text("<|zh|>你好"), "你好");
    }
}
