//! Playground mode (debug mode). While the Debug playground's text box has
//! focus, a finished dictation goes to the playground as a
//! [`DictationTrace`] event and is not pasted.
//!
//! Playground mode is a lease, not a switch. The frontend renews it every
//! few seconds while the box has focus. The lease ends when the frontend
//! turns it off, when the main window loses focus or closes, when debug
//! mode is turned off, or when nobody renews it for [`LEASE`]. The backend
//! grants a lease only while debug mode is on and the main window has
//! focus, whatever the frontend asks. So a frozen, hidden, or closed window
//! can never keep Handy from pasting. When the mode is off, the paste path
//! is the same as before: [`route`] returns [`Route::Paste`].

use crate::audio_toolkit::replacements::{AppliedSpan, ChangeKind};
use crate::settings::AppSettings;
use serde::Serialize;
use similar::{DiffTag, TextDiff};
use specta::Type;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use tauri_specta::Event;

/// How long one renewal keeps playground mode on.
pub const LEASE: Duration = Duration::from_secs(15);

/// When the current lease ends; `None` when playground mode is off.
pub struct PlaygroundMode {
    until: Mutex<Option<Instant>>,
}

impl PlaygroundMode {
    pub const fn new() -> Self {
        Self {
            until: Mutex::new(None),
        }
    }

    /// Turns the mode on for one [`LEASE`] from `now`, or off.
    pub fn set(&self, active: bool, now: Instant) {
        if let Ok(mut until) = self.until.lock() {
            *until = active.then(|| now + LEASE);
        }
    }

    /// True while a lease runs. A poisoned lock reads as off.
    pub fn is_active(&self, now: Instant) -> bool {
        self.until
            .lock()
            .map(|until| until.is_some_and(|end| now < end))
            .unwrap_or(false)
    }
}

impl Default for PlaygroundMode {
    fn default() -> Self {
        Self::new()
    }
}

static MODE: PlaygroundMode = PlaygroundMode::new();

/// Where a finished dictation goes.
#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    /// The normal paste path.
    Paste,
    /// The playground, as a [`DictationTrace`]; nothing is pasted.
    Playground,
}

/// Where `text` goes. Empty text always takes the normal path, so the
/// "nothing heard" handling stays the same.
pub fn route(mode: &PlaygroundMode, text: &str, now: Instant) -> Route {
    if !text.is_empty() && mode.is_active(now) {
        Route::Playground
    } else {
        Route::Paste
    }
}

/// Whether a dictation goes to History, given its route and whether its
/// WAV was saved. A playground dictation is a test, not a transcript: it
/// gets no History entry, and its WAV, written while it was transcribed,
/// is deleted. The paste path keeps History as before.
pub fn keep_for_history(route: &Route, wav_saved: bool, wav: &Path) -> bool {
    match route {
        Route::Paste => wav_saved,
        Route::Playground => {
            match std::fs::remove_file(wav) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => log::warn!("Failed to delete a playground recording: {err}"),
            }
            false
        }
    }
}

/// [`route`] for the app's playground mode, now.
pub fn current_route(text: &str) -> Route {
    route(&MODE, text, Instant::now())
}

/// Ends playground mode, e.g. when the main window loses focus.
pub fn clear() {
    MODE.set(false, Instant::now());
}

/// Debug mode is on. The Debug page's tools (the playground, the
/// Correction Lab) work only then.
pub fn debug_mode_on(app: &AppHandle) -> bool {
    crate::settings::get_settings(app).debug_mode
}

/// Refuses a debug-only command while debug mode is off.
pub fn require_debug_mode(app: &AppHandle) -> Result<(), String> {
    if debug_mode_on(app) {
        Ok(())
    } else {
        Err("debug mode is off".to_string())
    }
}

/// Whether a request to turn playground mode on is granted: only while
/// debug mode is on and the main window has focus. Turning it off is
/// always granted.
fn may_activate(active: bool, debug_mode: bool, main_focused: bool) -> bool {
    active && debug_mode && main_focused
}

/// Turns playground mode on (one lease) or off, and says whether it is on.
/// The playground calls it on focus, every few seconds while focused, and
/// with `false` on blur and unmount. A request to turn it on while debug
/// mode is off or the main window has no focus turns it off.
#[tauri::command]
#[specta::specta]
pub fn playground_set_active(app: AppHandle, active: bool) -> bool {
    // Check focus only when it matters: turning the mode off needs no
    // window call.
    let granted = active
        && may_activate(
            active,
            debug_mode_on(&app),
            app.get_webview_window("main")
                .and_then(|window| window.is_focused().ok())
                .unwrap_or(false),
        );
    MODE.set(granted, Instant::now());
    granted
}

/// One change in a dictation's text, in UTF-16 code units of that text, as
/// JavaScript strings count.
#[derive(Serialize, Debug, Clone, PartialEq, Eq, Type)]
pub struct TraceChange {
    pub start: u32,
    pub end: u32,
    pub heard: String,
    /// Empty when the words were removed.
    pub wrote: String,
    /// "word" (a Custom Word), "form" (a sounds-like form of a Custom
    /// Word), "rule" (another replacement), "sound" (sounds like a Custom
    /// Word, from the sound tier), "fuzzy", or "ai".
    pub why: String,
}

/// A finished dictation that went to the playground instead of the paste.
#[derive(Serialize, Debug, Clone, Type, Event)]
pub struct DictationTrace {
    /// The model's text, before any correction.
    pub heard: String,
    /// The text the real pipeline would have pasted.
    pub text: String,
    /// The spoken language, when known.
    pub language: Option<String>,
    /// What changed `heard` into `text`, as spans of `text`.
    pub changes: Vec<TraceChange>,
    /// LLM post-processing rewrote the text.
    pub ai: bool,
}

/// A change in byte offsets, before conversion for the frontend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByteChange {
    pub start: usize,
    pub end: usize,
    pub heard: String,
    pub wrote: String,
    pub why: &'static str,
}

impl ByteChange {
    pub fn from_span(span: AppliedSpan) -> Self {
        Self {
            start: span.start,
            end: span.end,
            heard: span.heard,
            wrote: span.wrote,
            why: match span.kind {
                ChangeKind::Word => "word",
                ChangeKind::Form => "form",
                ChangeKind::Rule => "rule",
                ChangeKind::Sound => "sound",
            },
        }
    }
}

/// UTF-16 offset of byte offset `byte` in `text`.
fn utf16_at(text: &str, byte: usize) -> u32 {
    text[..byte].encode_utf16().count() as u32
}

/// `changes` as the frontend reads them, in UTF-16 offsets of `text`.
pub fn for_frontend(text: &str, changes: Vec<ByteChange>) -> Vec<TraceChange> {
    changes
        .into_iter()
        .map(|change| TraceChange {
            start: utf16_at(text, change.start),
            end: utf16_at(text, change.end),
            heard: change.heard,
            wrote: change.wrote,
            why: change.why.to_string(),
        })
        .collect()
}

/// Carries `changes` (spans of `from`) over to `to`, a later version of the
/// same text. A change keeps its place when its words are the same in both;
/// one whose words changed again is dropped. With `other`, every region that
/// differs between the two becomes a change of that kind, word by word.
pub fn carry(
    from: &str,
    to: &str,
    changes: Vec<ByteChange>,
    other: Option<&'static str>,
) -> Vec<ByteChange> {
    if from == to {
        return changes;
    }
    let diff = TextDiff::from_words(from, to);
    let offsets = |tokens: &[&str]| {
        let mut at = 0;
        let mut out = Vec::with_capacity(tokens.len() + 1);
        out.push(0);
        for token in tokens {
            at += token.len();
            out.push(at);
        }
        out
    };
    let old = offsets(diff.old_slices());
    let new = offsets(diff.new_slices());
    let mut out = Vec::new();
    let mut carried = vec![false; changes.len()];
    for op in diff.ops() {
        let (tag, a, b) = op.as_tag_tuple();
        let (a0, a1) = (old[a.start], old[a.end]);
        let (b0, b1) = (new[b.start], new[b.end]);
        if tag == DiffTag::Equal {
            for (change, done) in changes.iter().zip(carried.iter_mut()) {
                // An empty span (a deletion) may sit on the region's edge.
                if !*done && a0 <= change.start && change.end <= a1 {
                    *done = true;
                    out.push(ByteChange {
                        start: change.start - a0 + b0,
                        end: change.end - a0 + b0,
                        ..change.clone()
                    });
                }
            }
            continue;
        }
        let Some(why) = other else { continue };
        let heard = from[a0..a1].trim();
        let wrote_raw = &to[b0..b1];
        let wrote = wrote_raw.trim();
        if heard.is_empty() && wrote.is_empty() {
            continue;
        }
        let lead = wrote_raw.len() - wrote_raw.trim_start().len();
        let start = b0 + lead;
        out.push(ByteChange {
            start,
            end: start + wrote.len(),
            heard: heard.to_string(),
            wrote: wrote.to_string(),
            why,
        });
    }
    out.sort_by_key(|change| (change.start, change.end));
    out.dedup();
    out
}

/// The trace of one real dictation: `heard` is the model's text, `text`
/// what the pipeline made of it, `ai` whether an LLM rewrote it. What the
/// exact tier did is traced exactly. Any other difference is marked "ai"
/// when an LLM ran, or "fuzzy" when fuzzy correction could act; otherwise
/// it is not marked.
pub fn trace(
    settings: &AppSettings,
    heard: String,
    text: String,
    language: Option<String>,
    ai: bool,
) -> DictationTrace {
    let (traced, changes) =
        crate::managers::transcription::trace_text(&heard, settings, language.as_deref(), None);
    let other = if ai {
        Some("ai")
    } else if !settings.experimental_enabled && !settings.custom_words.is_empty() {
        Some("fuzzy")
    } else {
        None
    };
    let changes = for_frontend(&text, carry(&traced, &text, changes, other));
    DictationTrace {
        heard,
        text,
        language,
        changes,
        ai,
    }
}

/// Sends `trace` to the playground.
pub fn deliver(app: &AppHandle, trace: DictationTrace) {
    if let Err(err) = trace.emit(app) {
        log::warn!("Failed to send the dictation to the playground: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inactive_mode_keeps_the_paste_path() {
        let mode = PlaygroundMode::new();
        let now = Instant::now();
        assert_eq!(route(&mode, "hello", now), Route::Paste);
        mode.set(true, now);
        mode.set(false, now);
        assert_eq!(route(&mode, "hello", now), Route::Paste);
    }

    #[test]
    fn only_debug_mode_and_a_focused_main_window_turn_the_mode_on() {
        assert!(may_activate(true, true, true));
        assert!(!may_activate(true, false, true), "debug mode is off");
        assert!(!may_activate(true, true, false), "the window has no focus");
        assert!(!may_activate(false, true, true), "asked to turn off");
    }

    #[test]
    fn active_mode_takes_the_text_to_the_playground() {
        let mode = PlaygroundMode::new();
        let now = Instant::now();
        mode.set(true, now);
        assert_eq!(route(&mode, "hello", now), Route::Playground);
        // Empty text keeps the normal "nothing heard" path.
        assert_eq!(route(&mode, "", now), Route::Paste);
    }

    #[test]
    fn a_lease_nobody_renews_runs_out() {
        let mode = PlaygroundMode::new();
        let now = Instant::now();
        mode.set(true, now);
        assert!(mode.is_active(now + LEASE - Duration::from_millis(1)));
        assert_eq!(route(&mode, "hello", now + LEASE), Route::Paste);
        // A renewal starts a new lease.
        mode.set(true, now + LEASE);
        assert!(mode.is_active(now + LEASE + Duration::from_secs(1)));
    }

    #[test]
    fn playground_dictations_stay_out_of_history() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("handy-1.wav");
        std::fs::write(&wav, b"RIFF").unwrap();
        let mode = PlaygroundMode::new();
        let now = Instant::now();
        mode.set(true, now);
        let to_playground = route(&mode, "hello", now);
        assert!(!keep_for_history(&to_playground, true, &wav));
        assert!(!wav.exists(), "the playground's recording is deleted");
        // A missing file (the WAV save failed) is no error.
        assert!(!keep_for_history(&to_playground, false, &wav));
    }

    #[test]
    fn pasted_dictations_keep_history_and_their_recording() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("handy-2.wav");
        std::fs::write(&wav, b"RIFF").unwrap();
        let to_paste = route(&PlaygroundMode::new(), "hello", Instant::now());
        assert!(keep_for_history(&to_paste, true, &wav));
        assert!(wav.exists());
        assert!(
            !keep_for_history(&to_paste, false, &wav),
            "no WAV, no entry"
        );
    }

    fn change(text: &str, word: &str, heard: &str, why: &'static str) -> ByteChange {
        let start = text.find(word).expect("word in text");
        ByteChange {
            start,
            end: start + word.len(),
            heard: heard.into(),
            wrote: word.into(),
            why,
        }
    }

    #[test]
    fn carry_keeps_changes_whose_words_survive() {
        let from = "um the Katapult team  shipped";
        let to = "The Katapult team shipped";
        let changes = vec![change(from, "Katapult", "catapult", "form")];
        let carried = carry(from, to, changes, None);
        assert_eq!(carried.len(), 1);
        assert_eq!(&to[carried[0].start..carried[0].end], "Katapult");
    }

    #[test]
    fn carry_marks_what_differs_with_the_other_kind() {
        let from = "the Katapult team shiped it";
        let to = "The Katapult team shipped it.";
        let changes = vec![change(from, "Katapult", "catapult", "form")];
        let carried = carry(from, to, changes, Some("ai"));
        let words: Vec<_> = carried
            .iter()
            .map(|c| (&to[c.start..c.end], c.why))
            .collect();
        assert!(words.contains(&("Katapult", "form")), "{words:?}");
        assert!(words.contains(&("shipped", "ai")), "{words:?}");
        assert!(words.contains(&("The", "ai")), "{words:?}");
    }

    #[test]
    fn utf16_offsets_count_like_javascript() {
        let text = "café 🎉 Medellín";
        let changes = vec![change(text, "Medellín", "medellin", "word")];
        let out = for_frontend(text, changes);
        // "café " is 5 units, the emoji 2, the space 1.
        assert_eq!(out[0].start, 8);
        assert_eq!(out[0].end, 16);
    }
}
