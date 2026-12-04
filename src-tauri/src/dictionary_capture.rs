//! In-place dictionary capture (macOS). Handy learns corrections from edits
//! the user makes to pasted text in the target application.
//!
//! This implements `docs/DICTIONARY_DESIGN.md` sections 7.3 and 16.3, with
//! the observation rules of the learning review (section 3.5):
//!
//! - **Snapshot**, just before the paste. Read the focused AX element and the
//!   caret position. This runs on a dedicated AX thread with a 100 ms budget.
//!   The paste never waits longer. On timeout, capture skips this dictation.
//!   The snapshot never reads field content.
//! - **Reads**, later. Read a bounded window around the anchor with
//!   `AXStringForRange`, or a truncated `AXValue` read when the application
//!   does not support it, and the caret. Conservatively align the edited
//!   paste inside that window. Each new aligned text is kept in memory as a
//!   snapshot (time, text, caret), at most 32 per anchor. Snapshots never
//!   reach disk or the log.
//! - **Triggers**: `AXValueChanged` notifications on the anchored element
//!   read the field once the burst settles, and at least every 400 ms while
//!   it goes on, so typing leaves intermediate states. Applications that do
//!   not expose that notification get an anchor-scoped bounded fallback
//!   read.
//! - **Judging** happens when the anchor closes: the next dictation, or the
//!   text standing still for 30 s. Both are final reads. The field emptied
//!   after the text settled (read standing twice) is a sent message, also
//!   final. Any other clear, or the anchor expiring (180 s), judges as not
//!   final. No close is judged before a read has shown the paste. Focus
//!   leaving the field reads once and keeps the anchor. The learner gets the
//!   snapshots and the close, and its Final, Still typing, In progress,
//!   Bulk, and Scope rules decide (`dictionary::judge`). The anchor stays
//!   after a judgement, so a second fix in the same paste is seen too.
//!
//! Every AX call happens on the dedicated thread with per-element messaging
//! timeouts. An unresponsive target application can never stall dictation.
//! All other platforms get a no-op manager.

// The manager's methods are called only from macOS-gated code paths, so the
// other platforms see them as dead code.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::dictionary::{Caret, Close, Snapshot, Trajectory, STABLE_CLOSE_MS};
use std::cell::RefCell;
use tauri::AppHandle;

thread_local! {
    /// The language of the text this thread pastes next. `clipboard::paste`
    /// snapshots on the calling thread, so the pasting code sets this just
    /// before it calls `paste`, and the snapshot takes it.
    static PASTE_LANGUAGE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Set the language of the next paste on this thread (`None` when unknown).
/// Entries learned from an edit to that paste apply only to this language.
pub fn set_paste_language(language: Option<String>) {
    PASTE_LANGUAGE.with(|cell| *cell.borrow_mut() = language);
}

const SNAPSHOT_BUDGET_MS: u64 = 100;
const ANCHOR_TTL_SECS: u64 = 180;
/// Wait for a burst of AX value notifications to settle before reading. The
/// observer callback itself never reads field text.
const EDIT_DEBOUNCE_MS: u64 = 250;
/// While notifications keep coming, read at least this often, so a typed
/// word leaves intermediate states and a paste does not (the Bulk rule).
const SAMPLE_MAX_WAIT_MS: u64 = 400;
/// While an edit waits to be judged, check this often whether focus left
/// the field.
const FOCUS_CHECK_MS: u64 = 500;
/// Only applications without AX value notifications use this active-anchor
/// fallback. It stops with the anchor and never runs while capture is idle.
const FALLBACK_CHECK_MS: u64 = 750;
/// Right after the paste, and for a while after the text last changed, the
/// fallback reads this often instead. A chat application (WhatsApp) sends
/// and clears the field a moment after the last fix; at 750 ms the fix was
/// often never read.
const FALLBACK_FAST_MS: u64 = 200;
/// How long after the paste the fallback reads fast.
const FALLBACK_FAST_AFTER_PASTE_MS: u64 = 20_000;
/// How long after a change the fallback reads fast.
const FALLBACK_FAST_AFTER_CHANGE_MS: u64 = 10_000;
/// Snapshots kept per anchor; older ones are dropped first.
const MAX_SNAPSHOTS: usize = 32;
/// The channel cannot wake a CFRunLoop directly. Short run-loop slices keep
/// the pre-paste snapshot response well inside its 100 ms caller budget.
const RUN_LOOP_SLICE_MS: u64 = 50;
/// UTF-16 units read before the anchor and slack after the pasted length,
/// bounding how much target text is ever read on the AXStringForRange path.
const PRE_MARGIN: usize = 8;
const POST_MARGIN: usize = 96;
/// Fallback full-value reads are truncated to this many UTF-16 units around
/// the anchor before anything else looks at them (design doc section 16.4).
const FALLBACK_WINDOW: usize = 16 * 1024;
/// Bound the fallback edit alignment. Larger inputs need an unchanged suffix
/// anchor or capture skips them rather than doing quadratic work.
const ALIGNMENT_CELL_BUDGET: usize = 64 * 1024;
const ALIGNMENT_SUFFIX_CHARS: usize = 24;
const MAX_ALIGNMENT_EDIT_RATIO: f64 = 0.6;
/// How far past the best match the end of a fixed last word may lie.
const MAX_END_EXTENSION_CHARS: usize = 48;

#[derive(Debug, PartialEq, Eq)]
enum SettledObservation {
    Unchanged,
    /// The aligned, trimmed span and where the caret stands in it.
    Edited {
        text: String,
        caret: Caret,
    },
    Cleared,
    Unresolved,
    Unavailable,
}

#[derive(Debug, PartialEq, Eq)]
enum TemporalAction {
    Read,
    /// See whether focus is still on the anchored field.
    CheckFocus,
    /// Hand the snapshots to the learner. With `then_drop`, the anchor ends.
    Judge {
        close: Close,
        then_drop: bool,
    },
    Drop,
}

/// Pure timing/state model for one capture anchor. `Instant`s are supplied by
/// the caller, so notification coalescing and closing are unit-testable
/// without Accessibility or wall-clock sleeps.
/// A field emptied within this long of the last read counts as a sent
/// message: that read showed what was sent.
const SENT_FRESH_MS: u64 = 1_500;
/// With notifications, a read comes only when the text changes. This long
/// after a read that showed new text, read once more, so text that stands
/// still is read twice: settled, which a send needs (see [`Close::Sent`]).
const SETTLE_CONFIRM_MS: u64 = 300;
/// Until a read shows the paste, an empty field is the paste not landed
/// yet, not a field cleared. After this long, it is: the anchor drops.
const PASTE_LANDS_WITHIN_MS: u64 = 2_000;

struct CaptureTemporalState {
    observer_supported: bool,
    /// When the paste happened; snapshot times count from here.
    start: std::time::Instant,
    /// The pasted text, trimmed: a read showing it again is no edit.
    pasted: String,
    next_read: Option<std::time::Instant>,
    /// The first notification not yet read.
    burst_start: Option<std::time::Instant>,
    /// When the text will have stood still for [`STABLE_CLOSE_MS`].
    stable_at: Option<std::time::Instant>,
    focus_check_at: Option<std::time::Instant>,
    snapshots: Vec<Snapshot>,
    /// No snapshot was dropped: the first one follows the paste.
    from_paste: bool,
    /// The newest read could not be aligned: the last snapshot may not be
    /// what the field holds now.
    unresolved: bool,
    /// The text of the last judgement, so the same text is not judged twice.
    judged: Option<String>,
    /// Until then, fallback reads come every [`FALLBACK_FAST_MS`].
    fast_until: std::time::Instant,
    /// When the field was last read, to tell a sent message from a field
    /// emptied long after the last look.
    last_read: Option<std::time::Instant>,
    /// A read has shown the paste, as pasted or edited. Before that, no
    /// close is judged and an empty field does not end the anchor: the
    /// first read can come before the paste lands.
    seen_paste: bool,
    /// Reads in a row that showed the last snapshot's text. Two or more:
    /// the text settled. Only a clear of settled text is a send.
    stand_reads: u32,
}

impl CaptureTemporalState {
    fn new(now: std::time::Instant, observer_supported: bool, pasted: &str) -> Self {
        Self {
            observer_supported,
            start: now,
            pasted: pasted.trim().to_string(),
            next_read: (!observer_supported)
                .then_some(now + std::time::Duration::from_millis(FALLBACK_FAST_MS)),
            burst_start: None,
            stable_at: None,
            focus_check_at: None,
            snapshots: Vec::new(),
            from_paste: true,
            unresolved: false,
            judged: None,
            fast_until: now + std::time::Duration::from_millis(FALLBACK_FAST_AFTER_PASTE_MS),
            last_read: None,
            seen_paste: false,
            stand_reads: 0,
        }
    }

    /// When the next fallback read is due after a read at `now`.
    fn fallback_after(&self, now: std::time::Instant) -> std::time::Instant {
        let interval = if now < self.fast_until {
            FALLBACK_FAST_MS
        } else {
            FALLBACK_CHECK_MS
        };
        now + std::time::Duration::from_millis(interval)
    }

    fn value_changed(&mut self, now: std::time::Instant) {
        // Registration success is not enough: some apps accept the observer
        // but never deliver value notifications. The first callback confirms
        // the event path and turns off repeated fallback reads.
        self.observer_supported = true;
        let burst = *self.burst_start.get_or_insert(now);
        let settled = now + std::time::Duration::from_millis(EDIT_DEBOUNCE_MS);
        let sampled = burst + std::time::Duration::from_millis(SAMPLE_MAX_WAIT_MS);
        self.next_read = Some(settled.min(sampled));
    }

    fn next_deadline(&self) -> Option<std::time::Instant> {
        [self.next_read, self.stable_at, self.focus_check_at]
            .into_iter()
            .flatten()
            .min()
    }

    /// The last snapshot, when it holds an edit not judged yet.
    fn pending(&self) -> Option<&Snapshot> {
        self.snapshots
            .last()
            .filter(|snap| snap.text != self.pasted)
            .filter(|snap| self.judged.as_deref() != Some(snap.text.as_str()))
    }

    fn due_action(&mut self, now: std::time::Instant) -> Option<TemporalAction> {
        if self.next_read.is_some_and(|deadline| deadline <= now) {
            self.next_read = None;
            self.burst_start = None;
            return Some(TemporalAction::Read);
        }
        if self.stable_at.is_some_and(|deadline| deadline <= now) {
            self.stable_at = None;
            self.focus_check_at = None;
            if self.pending().is_some() && !self.unresolved {
                return Some(TemporalAction::Judge {
                    close: Close::Stable,
                    then_drop: false,
                });
            }
            return None;
        }
        if self.focus_check_at.is_some_and(|deadline| deadline <= now) {
            self.focus_check_at = None;
            return self.pending().map(|_| TemporalAction::CheckFocus);
        }
        None
    }

    /// Focus is still on the field: check again later while an edit waits.
    fn focus_unchanged(&mut self, now: std::time::Instant) {
        if self.pending().is_some() {
            self.focus_check_at = Some(now + std::time::Duration::from_millis(FOCUS_CHECK_MS));
        }
    }

    /// Focus left the field and the caller read it once: keep the anchor
    /// and its snapshots, and stop checking focus until the text changes.
    fn focus_left(&mut self) {
        self.focus_check_at = None;
    }

    fn push(&mut self, now: std::time::Instant, text: String, caret: Caret) {
        if self.snapshots.len() == MAX_SNAPSHOTS {
            self.snapshots.remove(0);
            self.from_paste = false;
        }
        self.snapshots.push(Snapshot {
            at_ms: now.saturating_duration_since(self.start).as_millis() as u64,
            text,
            caret,
        });
    }

    fn observed(
        &mut self,
        now: std::time::Instant,
        observation: SettledObservation,
    ) -> Option<TemporalAction> {
        let previous_read = self.last_read.replace(now);
        // New text: the person is at work in the field, read it closely.
        let new_text = match &observation {
            SettledObservation::Edited { text, .. } => {
                self.snapshots.last().map(|snap| &snap.text) != Some(text)
            }
            _ => false,
        };
        if new_text {
            let fast = now + std::time::Duration::from_millis(FALLBACK_FAST_AFTER_CHANGE_MS);
            self.fast_until = self.fast_until.max(fast);
        }
        if !self.observer_supported {
            self.next_read = Some(self.fallback_after(now));
        }
        if matches!(
            observation,
            SettledObservation::Unchanged | SettledObservation::Edited { .. }
        ) {
            self.seen_paste = true;
        }
        match observation {
            SettledObservation::Unchanged => {
                // The person put the paste back, or this is the paste's own
                // notification: nothing waits to be judged.
                self.unresolved = false;
                self.stand_reads = 0;
                if self.snapshots.last().is_some_and(|s| s.text != self.pasted) {
                    let pasted = self.pasted.clone();
                    self.push(now, pasted, Caret::Unknown);
                }
                self.stable_at = None;
                self.focus_check_at = None;
                None
            }
            SettledObservation::Edited { text, caret } => {
                self.unresolved = false;
                match self.snapshots.last_mut() {
                    // The same text: only the caret may have moved.
                    Some(last) if last.text == text => {
                        last.caret = caret;
                        self.stand_reads += 1;
                    }
                    _ => {
                        self.push(now, text, caret);
                        self.stand_reads = 1;
                        if self.observer_supported && self.next_read.is_none() {
                            self.next_read =
                                Some(now + std::time::Duration::from_millis(SETTLE_CONFIRM_MS));
                        }
                        self.stable_at =
                            Some(now + std::time::Duration::from_millis(STABLE_CLOSE_MS));
                        self.focus_check_at =
                            Some(now + std::time::Duration::from_millis(FOCUS_CHECK_MS));
                    }
                }
                if self.stable_at.is_none() && self.pending().is_some() {
                    // A read after an unaligned one shows the text again.
                    self.stable_at = Some(now + std::time::Duration::from_millis(STABLE_CLOSE_MS));
                }
                None
            }
            // The paste has not landed yet: keep the anchor and read again.
            SettledObservation::Cleared
                if !self.seen_paste
                    && now.saturating_duration_since(self.start)
                        < std::time::Duration::from_millis(PASTE_LANDS_WITHIN_MS) =>
            {
                None
            }
            SettledObservation::Cleared => match self.pending() {
                // The field was emptied after the edit settled: a message
                // sent. That is the person saying the text is done. Text read
                // only once may be half-typed (Enter right after a key), or
                // the person wiped the field (select-all and delete, a cut):
                // not final. An older read may not be what was sent either.
                Some(_) if !self.unresolved => {
                    // With notifications, any change since the last read
                    // would have been read; without, the last poll must be
                    // recent.
                    let fresh = self.observer_supported
                        || previous_read.is_some_and(|read| {
                            now.saturating_duration_since(read)
                                <= std::time::Duration::from_millis(SENT_FRESH_MS)
                        });
                    let settled = self.stand_reads >= 2;
                    Some(TemporalAction::Judge {
                        close: if fresh && settled {
                            Close::Sent
                        } else {
                            Close::Unknown
                        },
                        then_drop: true,
                    })
                }
                _ => Some(TemporalAction::Drop),
            },
            SettledObservation::Unresolved => {
                // Do not judge after a newer value that cannot be aligned:
                // the last snapshot may not be what the field holds.
                self.unresolved = true;
                self.stand_reads = 0;
                self.stable_at = None;
                None
            }
            SettledObservation::Unavailable => Some(TemporalAction::Drop),
        }
    }

    /// The anchor closes now, after one last read: judge the edit that
    /// waits, if any. A close right after a read that could not be aligned
    /// is not final.
    fn close_now(&mut self, close: Close, then_drop: bool) -> Option<TemporalAction> {
        self.stable_at = None;
        self.focus_check_at = None;
        if !self.seen_paste {
            return None;
        }
        self.pending()?;
        Some(TemporalAction::Judge {
            close: if self.unresolved {
                Close::Unknown
            } else {
                close
            },
            then_drop,
        })
    }

    /// What the learner gets: the snapshots and when the anchor closed.
    fn trajectory(&self, now: std::time::Instant) -> Trajectory<'_> {
        Trajectory {
            snapshots: &self.snapshots,
            close_at_ms: now.saturating_duration_since(self.start).as_millis() as u64,
            from_paste: self.from_paste,
        }
    }

    /// The pending text was judged.
    fn mark_judged(&mut self) {
        self.judged = self.snapshots.last().map(|snap| snap.text.clone());
    }

    fn cancel(&mut self) {
        self.next_read = None;
        self.burst_start = None;
        self.stable_at = None;
        self.focus_check_at = None;
        self.snapshots.clear();
    }
}

/// The per-application name of a coverage counter: `skip_no_element@net.whatsapp.WhatsApp`.
/// Only a bundle identifier is ever recorded, never a window title or text.
/// An identifier with other characters, or none, counts as `unknown`.
fn app_counter_name(name: &str, bundle_id: Option<&str>) -> String {
    let app = bundle_id
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .filter(|id| {
            id.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        })
        .unwrap_or("unknown");
    format!("{name}@{app}")
}

/// Convert a UTF-16 offset, as reported by AX, into a Rust character index.
/// An offset in the middle of a surrogate pair is invalid.
fn utf16_offset_to_char_index(text: &str, offset: usize) -> Option<usize> {
    let mut units = 0;
    for (index, ch) in text.chars().enumerate() {
        if units == offset {
            return Some(index);
        }
        units += ch.len_utf16();
        if units > offset {
            return None;
        }
    }
    (units == offset).then_some(text.chars().count())
}

/// Isolate the edited paste from the surrounding AX window.
///
/// The caret-derived offset fixes the start. For long text, a unique unchanged
/// suffix fixes the end in linear work. Shorter text uses prefix Levenshtein
/// alignment under a fixed cell budget. Weak or equally-good alignments are
/// rejected so surrounding application text never becomes a dictionary pair.
#[cfg(test)]
fn align_captured_edit(pasted: &str, window: &str, expected_start_u16: usize) -> Option<String> {
    let pasted_chars: Vec<char> = pasted.chars().collect();
    let window_chars: Vec<char> = window.chars().collect();
    let start = utf16_offset_to_char_index(window, expected_start_u16)?;
    let tail = window_chars.get(start..)?;
    let end = align_end(&pasted_chars, tail, &|index| tail[index] == '\n')?;
    Some(tail[..end].iter().collect())
}

/// Where the edited paste ends in `tail`, which starts where the paste
/// started. See [`align_captured_edit`]. `line_break(i)` says whether
/// `tail[i]` ends a line.
fn align_end(
    pasted_chars: &[char],
    tail: &[char],
    line_break: &dyn Fn(usize) -> bool,
) -> Option<usize> {
    if pasted_chars.is_empty() || tail.is_empty() {
        return None;
    }

    // Long dictations usually change only one word. Their unchanged ending is
    // a cheap, strong boundary that avoids a full edit-distance matrix.
    if pasted_chars.len() >= ALIGNMENT_SUFFIX_CHARS {
        let suffix = &pasted_chars[pasted_chars.len() - ALIGNMENT_SUFFIX_CHARS..];
        let mut end = None;
        for index in 0..=tail.len().saturating_sub(suffix.len()) {
            if tail[index..].starts_with(suffix) {
                let candidate_end = index + suffix.len();
                if end.replace(candidate_end).is_some() {
                    return None; // the boundary anchor is ambiguous
                }
            }
        }
        if let Some(end) = end {
            let min_len = pasted_chars.len().saturating_mul(2) / 5;
            let max_len = pasted_chars.len().saturating_mul(8) / 5;
            if (min_len..=max_len).contains(&end) {
                return Some(end);
            }
            return None;
        }
    }

    let cells = pasted_chars.len().checked_mul(tail.len())?;
    if cells > ALIGNMENT_CELL_BUDGET {
        return None;
    }

    // Distance from `pasted` to every prefix of `tail`. The best unique prefix
    // is the current extent of the pasted text; later window content is not
    // allowed into learn_pairs.
    let mut previous: Vec<usize> = (0..=tail.len()).collect();
    let mut current = vec![0; tail.len() + 1];
    for (old_index, old) in pasted_chars.iter().enumerate() {
        current[0] = old_index + 1;
        for (new_index, new) in tail.iter().enumerate() {
            let substitution = previous[new_index] + if old == new { 0 } else { 1 };
            let deletion = previous[new_index + 1] + 1;
            let insertion = current[new_index] + 1;
            current[new_index + 1] = substitution.min(deletion).min(insertion);
        }
        std::mem::swap(&mut previous, &mut current);
    }

    let best_cost = previous.iter().skip(1).copied().min()?;
    let best_ends: Vec<usize> = previous
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(end, cost)| (*cost == best_cost).then_some(end))
        .collect();
    let last = *pasted_chars.last()?;
    let sentence_end = last.is_ascii_punctuation();
    let end = match best_ends.as_slice() {
        [end] if !sentence_end || tail[*end - 1] == last => *end,
        // A fix that lengthens the last word ("the SLN." -> "the asadón.")
        // aligns best as a deletion that stops early, often with ties. When
        // the paste ended in punctuation, its end is the first such mark at a
        // word boundary after the best match, on the same line. The search
        // stops at the first sentence mark: text after it is not Handy's,
        // even when the person changed the paste's own final mark ("Jon." ->
        // "John!"). Without such a mark the span stays ambiguous.
        ends if sentence_end => {
            let from = *ends.first()?;
            let limit = (from + MAX_END_EXTENSION_CHARS).min(tail.len());
            let mark = (from..limit)
                .take_while(|&index| !line_break(index))
                .find(|&index| {
                    (tail[index] == last || is_sentence_mark(tail[index]))
                        && tail.get(index + 1).is_none_or(|c| c.is_whitespace())
                })?;
            // A different sentence mark ends the span only when the paste
            // itself ended a sentence; after a closing quote or bracket it
            // is ambiguous.
            if tail[mark] != last && !is_sentence_mark(last) {
                return None;
            }
            mark + 1
        }
        _ => return None,
    };
    let best_cost = previous[end];
    let longer = pasted_chars.len().max(end);
    if (best_cost as f64) / (longer as f64) > MAX_ALIGNMENT_EDIT_RATIO {
        return None;
    }
    Some(end)
}

/// A mark that ends a sentence.
fn is_sentence_mark(c: char) -> bool {
    matches!(
        c,
        '.' | '!' | '?' | '\u{2026}' | '\u{3002}' | '\u{FF01}' | '\u{FF1F}'
    )
}

/// The form a character is compared in. Applications reformat pasted text:
/// smart quotes and dashes, non-breaking spaces, emoji variation selectors.
/// `None` drops the character from the comparison.
fn canonical_char(c: char) -> Option<char> {
    Some(match c {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{2032}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2033}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' => '-',
        // Variation selectors and zero-width characters that some
        // applications add to or strip from emoji and text.
        '\u{FE0E}' | '\u{FE0F}' | '\u{200B}' | '\u{2060}' | '\u{FEFF}' => return None,
        c if c.is_whitespace() => ' ',
        c => c,
    })
}

/// Text in its compared form, with the index of each character in the raw
/// text it came from.
struct Canonical {
    chars: Vec<char>,
    source: Vec<usize>,
    /// The space at this index stands for a run with a line break in it.
    breaks: Vec<bool>,
}

/// The compared form of `raw`: every run of whitespace, line breaks
/// included, is one space. A terminal or chat field that wraps or reflows
/// the paste then still shows the same text.
fn canonicalize(raw: &[char]) -> Canonical {
    let mut chars = Vec::with_capacity(raw.len());
    let mut source = Vec::with_capacity(raw.len());
    let mut breaks = Vec::with_capacity(raw.len());
    for (index, &c) in raw.iter().enumerate() {
        let Some(canon) = canonical_char(c) else {
            continue;
        };
        let is_break = matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
        if canon == ' ' && chars.last() == Some(&' ') {
            if is_break {
                *breaks.last_mut().expect("a space was pushed") = true;
            }
            continue;
        }
        chars.push(canon);
        source.push(index);
        breaks.push(is_break);
    }
    Canonical {
        chars,
        source,
        breaks,
    }
}

fn contains_chars(haystack: &[char], needle: &[char]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle)
}

/// What one read of the anchored field shows, from the text read around the
/// anchor. `expected_start_u16` is where the paste starts in `window`, and
/// `caret_u16` where the caret stands in it, when known.
///
/// The comparison ignores how the application laid the text out (see
/// [`canonicalize`]). The edited text comes back with single spaces, and
/// with the paste's own quote and dash characters where the application
/// only changed their style, so the learner sees only the person's change.
fn settle_window(
    pasted: &str,
    window: &str,
    expected_start_u16: usize,
    caret_u16: Option<usize>,
) -> SettledObservation {
    settle_window_detailed(pasted, window, expected_start_u16, caret_u16).0
}

/// [`settle_window`], and whether the observation needed the compared form:
/// the raw text alone would have matched or aligned nothing. Capture counts
/// these (`aligned_reformatted`) to show what the compared form gains.
fn settle_window_detailed(
    pasted: &str,
    window: &str,
    expected_start_u16: usize,
    caret_u16: Option<usize>,
) -> (SettledObservation, bool) {
    if window.trim().is_empty() {
        return (SettledObservation::Cleared, false);
    }
    let pasted = pasted.trim_end();
    if window.contains(pasted) {
        return (SettledObservation::Unchanged, false);
    }
    let window_chars: Vec<char> = window.chars().collect();
    let pasted_raw: Vec<char> = pasted.chars().collect();
    let pasted_canon = canonicalize(&pasted_raw).chars;
    if contains_chars(&canonicalize(&window_chars).chars, &pasted_canon) {
        return (SettledObservation::Unchanged, true);
    }
    let Some(start) = utf16_offset_to_char_index(window, expected_start_u16) else {
        return (SettledObservation::Unresolved, false);
    };
    let tail_raw = &window_chars[start..];
    let tail = canonicalize(tail_raw);
    let Some(end) = align_end(&pasted_canon, &tail.chars, &|index| tail.breaks[index]) else {
        return (SettledObservation::Unresolved, false);
    };
    let raw_aligns = align_end(&pasted_raw, tail_raw, &|index| tail_raw[index] == '\n').is_some();
    // Back to characters the person would recognise: the application's
    // quote style stays only where the paste used it too.
    let span: String = (0..end)
        .map(|index| {
            let raw = tail_raw[tail.source[index]];
            if !raw.is_whitespace() && pasted_raw.contains(&raw) {
                raw
            } else {
                tail.chars[index]
            }
        })
        .collect();
    let corrected = span.trim();
    let corrected_chars: Vec<char> = corrected.chars().collect();
    if canonicalize(&corrected_chars).chars == pasted_canon {
        return (SettledObservation::Unchanged, !raw_aligns);
    }
    let caret = match caret_u16 {
        None => Caret::Unknown,
        Some(caret_u16) => {
            let lead = span.chars().take_while(|c| c.is_whitespace()).count();
            let len = corrected_chars.len();
            match utf16_offset_to_char_index(window, caret_u16) {
                Some(at) if at >= start => {
                    // Compared characters before the caret.
                    let before = tail.source.partition_point(|&src| src < at - start);
                    if before >= lead && before - lead <= len {
                        Caret::At(before - lead)
                    } else {
                        Caret::Outside
                    }
                }
                _ => Caret::Outside,
            }
        }
    };
    (
        SettledObservation::Edited {
            text: corrected.to_string(),
            caret,
        },
        !raw_aligns,
    )
}

/// How a replayed anchor closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplayClose {
    /// The next dictation starts a few seconds after the last edit step.
    NextDictation,
    /// The next dictation starts right after the last edit step: the person
    /// may still be typing.
    NextDictationAtOnce,
    /// Focus leaves the field a few seconds after the last edit step. That
    /// reads once and keeps the anchor; then the text stands still.
    FocusChange,
    /// Nothing happens: the text stands still until the stable close.
    Idle,
}

/// Gap between two replayed edit steps (typing).
const REPLAY_STEP_MS: u64 = 700;
/// Pause between the last replayed edit step and a next dictation or a
/// focus change.
const REPLAY_PAUSE_MS: u64 = 4_000;

/// One snapshot of a replayed capture, as the anchor saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplayStep {
    /// "unchanged", "edited", "cleared", or "unresolved".
    pub observation: &'static str,
    /// The aligned edit, for "edited".
    pub aligned: Option<String>,
    /// Milliseconds since the paste.
    pub at_ms: u64,
}

/// What a replayed capture did.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Replay {
    pub steps: Vec<ReplayStep>,
    /// The snapshots the anchor handed to the learner, when it judged.
    pub snapshots: Vec<Snapshot>,
    pub close_at_ms: u64,
    pub from_paste: bool,
    /// "learned" (judged), "nothing_waiting", or "dropped".
    pub outcome: &'static str,
    /// How the anchor closed when it judged.
    pub close: Close,
}

impl Replay {
    /// The text the learner judged, if any.
    pub fn learned(&self) -> Option<&str> {
        self.snapshots.last().map(|snap| snap.text.as_str())
    }
}

/// Replays one anchor with no Accessibility: `pasted` was pasted at the start
/// of an empty field, and each snapshot is the whole field after one edit
/// step, read once its notifications settle. The caret is not known, so the
/// judge takes the end of the last change, where a typing caret stands. The
/// timing model is the real one ([`CaptureTemporalState`]); only the clock
/// is simulated.
pub(crate) fn replay(pasted: &str, snapshots: &[String], close: ReplayClose) -> Replay {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut now = start;
    let mut state = CaptureTemporalState::new(start, true, pasted);
    let mut steps = Vec::new();

    let finish = |state: &CaptureTemporalState,
                  steps: Vec<ReplayStep>,
                  action: Option<TemporalAction>,
                  now: Instant| {
        let trajectory = state.trajectory(now);
        match action {
            Some(TemporalAction::Judge { close, .. }) => Replay {
                steps,
                snapshots: trajectory.snapshots.to_vec(),
                close_at_ms: trajectory.close_at_ms,
                from_paste: trajectory.from_paste,
                outcome: "learned",
                close,
            },
            Some(TemporalAction::Drop) => Replay {
                steps,
                snapshots: Vec::new(),
                close_at_ms: trajectory.close_at_ms,
                from_paste: trajectory.from_paste,
                outcome: "dropped",
                close: Close::Unknown,
            },
            _ => Replay {
                steps,
                snapshots: Vec::new(),
                close_at_ms: trajectory.close_at_ms,
                from_paste: trajectory.from_paste,
                outcome: "nothing_waiting",
                close: Close::Unknown,
            },
        }
    };
    let observe = |state: &mut CaptureTemporalState,
                   now: Instant,
                   snapshot: &str,
                   steps: &mut Vec<ReplayStep>| {
        let observation = settle_window(pasted, snapshot, 0, None);
        let (name, aligned) = match &observation {
            SettledObservation::Unchanged => ("unchanged", None),
            SettledObservation::Edited { text, .. } => ("edited", Some(text.clone())),
            SettledObservation::Cleared => ("cleared", None),
            SettledObservation::Unresolved => ("unresolved", None),
            SettledObservation::Unavailable => ("unavailable", None),
        };
        steps.push(ReplayStep {
            observation: name,
            aligned,
            at_ms: now.saturating_duration_since(start).as_millis() as u64,
        });
        state.observed(now, observation)
    };

    for snapshot in snapshots {
        // Typing toward this state, then a read once it settles.
        now += Duration::from_millis(REPLAY_STEP_MS);
        state.value_changed(now);
        now += Duration::from_millis(EDIT_DEBOUNCE_MS);
        if state.due_action(now) != Some(TemporalAction::Read) {
            continue;
        }
        let action = observe(&mut state, now, snapshot, &mut steps);
        if matches!(
            action,
            Some(TemporalAction::Judge { .. }) | Some(TemporalAction::Drop)
        ) {
            return finish(&state, steps, action, now);
        }
    }

    match close {
        ReplayClose::NextDictation | ReplayClose::NextDictationAtOnce => {
            if close == ReplayClose::NextDictation {
                now += Duration::from_millis(REPLAY_PAUSE_MS);
            }
            // `close_anchor`: read the field once more, then close.
            if let Some(last) = snapshots.last() {
                let action = observe(&mut state, now, last, &mut steps);
                if action.is_some() {
                    return finish(&state, steps, action, now);
                }
            }
            let action = state.close_now(Close::NextDictation, false);
            finish(&state, steps, action, now)
        }
        ReplayClose::FocusChange | ReplayClose::Idle => {
            let mut focus_left = false;
            if close == ReplayClose::FocusChange {
                now += Duration::from_millis(REPLAY_PAUSE_MS);
                if let Some(last) = snapshots.last() {
                    let action = observe(&mut state, now, last, &mut steps);
                    if action.is_some() {
                        return finish(&state, steps, action, now);
                    }
                }
                state.focus_left();
                focus_left = true;
            }
            // Nothing more happens: run the deadlines until the stable close.
            let deadline = now + Duration::from_millis(STABLE_CLOSE_MS * 2);
            while let Some(next) = state.next_deadline() {
                if next > deadline {
                    break;
                }
                now = now.max(next);
                match state.due_action(now) {
                    Some(TemporalAction::CheckFocus) if !focus_left => state.focus_unchanged(now),
                    Some(action @ (TemporalAction::Judge { .. } | TemporalAction::Drop)) => {
                        return finish(&state, steps, Some(action), now);
                    }
                    _ => {}
                }
            }
            finish(&state, steps, None, now)
        }
    }
}

/// For the trace bars: `reads` are polled reads of the pasted span (ms
/// since the paste, text, caret) in an app without notifications, then the
/// field empties at `cleared_at_ms`. The snapshots and the close capture
/// hands to the learner, or `None` when it judges nothing.
#[cfg(test)]
pub(crate) fn judge_on_clear(
    pasted: &str,
    reads: &[(u64, String, Caret)],
    cleared_at_ms: u64,
) -> Option<(Vec<Snapshot>, Close)> {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut state = CaptureTemporalState::new(start, false, pasted);
    for (at_ms, text, caret) in reads {
        let observation = if text.trim() == pasted.trim() {
            SettledObservation::Unchanged
        } else {
            SettledObservation::Edited {
                text: text.clone(),
                caret: *caret,
            }
        };
        if state
            .observed(start + Duration::from_millis(*at_ms), observation)
            .is_some()
        {
            return None;
        }
    }
    match state.observed(
        start + Duration::from_millis(cleared_at_ms),
        SettledObservation::Cleared,
    ) {
        Some(TemporalAction::Judge { close, .. }) => Some((state.snapshots.clone(), close)),
        _ => None,
    }
}

pub struct CaptureManager {
    #[cfg(target_os = "macos")]
    tx: std::sync::mpsc::Sender<macos_impl::Msg>,
}

impl CaptureManager {
    pub fn new(app: AppHandle) -> Self {
        #[cfg(target_os = "macos")]
        {
            Self {
                tx: macos_impl::spawn(app),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = app;
            Self {}
        }
    }

    /// Called just before a paste. Blocks for at most [`SNAPSHOT_BUDGET_MS`];
    /// on timeout the paste proceeds and this dictation is not captured.
    pub fn snapshot_before_paste(&self, pasted_text: String) {
        let language = PASTE_LANGUAGE.with(|cell| cell.borrow_mut().take());
        #[cfg(target_os = "macos")]
        {
            let deadline =
                std::time::Instant::now() + std::time::Duration::from_millis(SNAPSHOT_BUDGET_MS);
            let (ack_tx, ack_rx) = std::sync::mpsc::channel();
            if self
                .tx
                .send(macos_impl::Msg::Snapshot {
                    pasted: pasted_text,
                    language,
                    deadline,
                    ack: ack_tx,
                })
                .is_ok()
            {
                let _ = ack_rx.recv_timeout(std::time::Duration::from_millis(SNAPSHOT_BUDGET_MS));
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (pasted_text, language);
        }
    }

    /// Ask the AX thread to check the anchored text now (non-blocking).
    pub fn check_now(&self) {
        #[cfg(target_os = "macos")]
        {
            let _ = self.tx.send(macos_impl::Msg::Check);
        }
    }

    /// Drop any pending anchor. The paste it belonged to did not happen.
    pub fn cancel(&self) {
        #[cfg(target_os = "macos")]
        {
            let _ = self.tx.send(macos_impl::Msg::Cancel);
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::*;
    use accessibility_sys::{
        kAXErrorSuccess, kAXValueChangedNotification, AXError, AXObserverAddNotification,
        AXObserverCreate, AXObserverGetRunLoopSource, AXObserverRef, AXObserverRemoveNotification,
        AXUIElementCopyAttributeValue, AXUIElementCopyParameterizedAttributeValue,
        AXUIElementCreateApplication, AXUIElementCreateSystemWide, AXUIElementGetPid,
        AXUIElementRef, AXUIElementSetMessagingTimeout, AXValueCreate, AXValueGetValue, AXValueRef,
    };
    use core_foundation::base::{CFRange, CFRelease, CFTypeRef, TCFType};
    use core_foundation::number::CFNumber;
    use core_foundation::runloop::{kCFRunLoopDefaultMode, CFRunLoop, CFRunLoopSource};
    use core_foundation::string::{CFString, CFStringRef};
    use log::{debug, info, warn};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{Receiver, Sender};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tauri::Manager;

    /// kAXValueCFRangeType (AXValue.h). accessibility-sys spells it as an enum
    /// constant; the numeric value is stable ABI.
    const AX_VALUE_CFRANGE_TYPE: u32 = 4;

    /// Messaging timeout (seconds) of each AX call made while the paste
    /// waits. Well under [`SNAPSHOT_BUDGET_MS`], so one slow answer cannot
    /// use the whole budget.
    const SNAPSHOT_AX_TIMEOUT_S: f32 = 0.04;
    /// Messaging timeout of the reads after the paste. The paste does not
    /// wait on them.
    const READ_AX_TIMEOUT_S: f32 = 0.1;

    thread_local! {
        /// Applications (bundle identifiers) whose focused element was asked
        /// for twice and both times refused with the same error, other than
        /// "cannot complete" (which a waking application answers). Their next
        /// paste skips the retry wait. An element found removes the entry.
        /// Lives for the session, on the AX thread.
        static NO_ELEMENT: RefCell<std::collections::HashMap<String, AXError>> =
            RefCell::new(std::collections::HashMap::new());
    }

    pub enum Msg {
        Snapshot {
            pasted: String,
            /// The pasted text's language; see [`super::set_paste_language`].
            language: Option<String>,
            /// Discard the request past this point: the caller stopped
            /// waiting, the paste went ahead, and a late snapshot would
            /// anchor the wrong caret or application.
            deadline: Instant,
            ack: Sender<()>,
        },
        Check,
        Cancel,
    }

    /// RAII wrapper so every AX/CF object gets released exactly once.
    struct Retained(CFTypeRef);
    impl Drop for Retained {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    unsafe extern "C" fn value_changed_callback(
        _observer: AXObserverRef,
        _element: AXUIElementRef,
        _notification: CFStringRef,
        refcon: *mut c_void,
    ) {
        if let Some(generation) = unsafe { (refcon as *const AtomicU64).as_ref() } {
            generation.fetch_add(1, Ordering::Release);
        }
    }

    /// Registration for one anchored element. The run-loop source and refcon
    /// live exactly as long as the anchor and are removed on the AX thread.
    struct ValueObserver {
        observer: Retained,
        source: CFRunLoopSource,
        element: AXUIElementRef,
        generation: Arc<AtomicU64>,
        seen_generation: u64,
    }

    impl ValueObserver {
        fn register(element: AXUIElementRef, pid: i32) -> Option<Self> {
            let generation = Arc::new(AtomicU64::new(0));
            let mut observer: AXObserverRef = std::ptr::null_mut();
            let err = unsafe { AXObserverCreate(pid, value_changed_callback, &mut observer) };
            if err != kAXErrorSuccess || observer.is_null() {
                debug!("capture: AX value observer creation failed ({err}); using fallback");
                return None;
            }
            let observer = Retained(observer as CFTypeRef);
            let notification = CFString::new(kAXValueChangedNotification);
            let err = unsafe {
                AXObserverAddNotification(
                    observer.0 as AXObserverRef,
                    element,
                    notification.as_concrete_TypeRef(),
                    Arc::as_ptr(&generation) as *mut c_void,
                )
            };
            if err != kAXErrorSuccess {
                debug!("capture: AX value notification unsupported ({err}); using fallback");
                return None;
            }
            let source_ref = unsafe { AXObserverGetRunLoopSource(observer.0 as AXObserverRef) };
            if source_ref.is_null() {
                unsafe {
                    AXObserverRemoveNotification(
                        observer.0 as AXObserverRef,
                        element,
                        notification.as_concrete_TypeRef(),
                    );
                }
                return None;
            }
            let source = unsafe { CFRunLoopSource::wrap_under_get_rule(source_ref) };
            CFRunLoop::get_current().add_source(&source, unsafe { kCFRunLoopDefaultMode });
            Some(Self {
                observer,
                source,
                element,
                generation,
                seen_generation: 0,
            })
        }

        fn take_change(&mut self) -> bool {
            let current = self.generation.load(Ordering::Acquire);
            if current == self.seen_generation {
                false
            } else {
                self.seen_generation = current;
                true
            }
        }
    }

    impl Drop for ValueObserver {
        fn drop(&mut self) {
            let notification = CFString::new(kAXValueChangedNotification);
            unsafe {
                AXObserverRemoveNotification(
                    self.observer.0 as AXObserverRef,
                    self.element,
                    notification.as_concrete_TypeRef(),
                );
            }
            CFRunLoop::get_current().remove_source(&self.source, unsafe { kCFRunLoopDefaultMode });
        }
    }

    struct Anchor {
        // Drop the observer before the element whose raw reference it uses.
        observer: Option<ValueObserver>,
        element: Retained,
        /// The process that owns `element`.
        pid: i32,
        /// Caret position (UTF-16 units) just before the paste keystroke.
        caret: usize,
        pasted: String,
        pasted_u16: usize,
        /// The pasted text's language; learned entries apply only to it.
        language: Option<String>,
        created: Instant,
        temporal: CaptureTemporalState,
        /// The bundle identifier of the application that owns `element`,
        /// for the per-application counters. Never a title or text.
        app_id: Option<String>,
        /// Fields that keep changing (a terminal, a live document) repeat the
        /// same outcome every few hundred milliseconds. Log and count it once
        /// per paste.
        noted_unaligned: bool,
        /// Counted once per paste: a read matched only in the compared form.
        noted_reformatted: bool,
    }

    /// Adds one to a coverage counter (review section 4.6), and to its
    /// per-application twin (`name@bundle.id`). Counts only.
    fn count(app: &AppHandle, name: &str, app_id: Option<&str>) {
        if let Some(manager) = app.try_state::<Arc<crate::dictionary_store::DictionaryManager>>() {
            manager.count_event(name);
            manager.count_event(&app_counter_name(name, app_id));
        }
    }

    /// The bundle identifier of a running process.
    fn bundle_id_of(pid: i32) -> Option<String> {
        let app =
            objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
        Some(app.bundleIdentifier()?.to_string())
    }

    /// True when the process is an Electron application. Electron answers
    /// Accessibility only after a client sets `AXManualAccessibility`, which
    /// capture does not do (see [`focused_in_application`]).
    fn is_electron(pid: i32) -> bool {
        objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
            .and_then(|app| app.bundleURL())
            .and_then(|url| url.path())
            .is_some_and(|path| {
                std::path::Path::new(&path.to_string())
                    .join("Contents/Frameworks/Electron Framework.framework")
                    .exists()
            })
    }

    pub fn spawn(app: AppHandle) -> Sender<Msg> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("dictionary-capture-ax".into())
            .spawn(move || run(app, rx))
            .expect("spawn dictionary capture thread");
        tx
    }

    /// What one turn of the capture loop says to do next.
    enum Turn {
        Continue,
        /// The paste side hung up: the app is quitting.
        Exit,
    }

    fn run(app: AppHandle, rx: Receiver<Msg>) {
        let mut anchor: Option<Anchor> = None;
        loop {
            // One bad read (an application answering with something
            // unexpected) must not stop capture until Handy restarts. A
            // panic drops only the current anchor. The paste never waits on
            // this: a snapshot request whose turn panics drops its ack, and
            // the paste goes ahead at once.
            let turn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_turn(&app, &rx, &mut anchor)
            }));
            match turn {
                Ok(Turn::Continue) => {}
                Ok(Turn::Exit) => return,
                Err(_) => {
                    warn!("capture: a read failed unexpectedly; dropping this anchor");
                    let stale = anchor.take();
                    let app = &app;
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                        drop(stale);
                        count(app, "capture_panic", None);
                    }));
                }
            }
        }
    }

    fn run_turn(app: &AppHandle, rx: &Receiver<Msg>, anchor: &mut Option<Anchor>) -> Turn {
        // With no anchor there is no timer and no run-loop polling. The
        // thread sleeps until the next paste asks for a snapshot.
        if anchor.is_none() {
            return match rx.recv() {
                Ok(msg) => {
                    handle_msg(app, msg, anchor);
                    Turn::Continue
                }
                Err(_) => Turn::Exit,
            };
        }

        loop {
            match rx.try_recv() {
                Ok(msg) => handle_msg(app, msg, anchor),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Turn::Exit,
            }
        }
        let Some(a) = anchor.as_mut() else {
            return Turn::Continue;
        };

        let now = Instant::now();
        if a.created.elapsed() > Duration::from_secs(ANCHOR_TTL_SECS) {
            // An edit still waiting is judged, but not as a final read.
            debug!("capture: anchor expired");
            close_anchor(app, anchor, Close::Unknown, true);
            *anchor = None;
            return Turn::Continue;
        }

        if a.observer.as_mut().is_some_and(ValueObserver::take_change) {
            a.temporal.value_changed(now);
        }

        if let Some(action) = a.temporal.due_action(now) {
            apply_temporal_action(app, action, anchor);
            return Turn::Continue;
        }

        let Some(a) = anchor.as_ref() else {
            return Turn::Continue;
        };
        let ttl_deadline = a.created + Duration::from_secs(ANCHOR_TTL_SECS);
        let next_deadline = a.temporal.next_deadline().unwrap_or(ttl_deadline);
        let wait = next_deadline.saturating_duration_since(Instant::now());
        if a.observer.is_some() {
            // Pumping delivers AX callbacks on this dedicated thread.
            // Slice the wait because mpsc sends cannot wake a CFRunLoop.
            CFRunLoop::run_in_mode(
                unsafe { kCFRunLoopDefaultMode },
                wait.min(Duration::from_millis(RUN_LOOP_SLICE_MS)),
                true,
            );
        } else {
            // recv_timeout is interruptible by snapshot/check/cancel, so
            // the unsupported-app fallback does no extra channel polling.
            match rx.recv_timeout(wait) {
                Ok(msg) => handle_msg(app, msg, anchor),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Turn::Exit,
            }
        }
        Turn::Continue
    }

    fn handle_msg(app: &AppHandle, msg: Msg, anchor: &mut Option<Anchor>) {
        match msg {
            Msg::Snapshot {
                pasted,
                language,
                deadline,
                ack,
            } => {
                // Removing the previous AX registration can itself take time.
                // Do it before the snapshot and include it in the same caller
                // deadline so a late request never leaves a live new anchor.
                *anchor = None;
                if Instant::now() > deadline {
                    debug!("capture: discarding stale snapshot request");
                    return;
                }
                let snapshot = take_snapshot(pasted, language);
                let app_id = snapshot.app_id.clone();
                // AX calls carry their own messaging timeouts and can outlive
                // the caller's budget. A late caret can be post-paste, so the
                // temporary anchor (including observer) must be discarded.
                let counter = if Instant::now() > deadline {
                    debug!("capture: snapshot finished late; discarding");
                    "skip_late"
                } else {
                    let counter = match snapshot.taken {
                        Ok(taken) => {
                            *anchor = Some(taken);
                            "anchor"
                        }
                        Err(skip) => skip,
                    };
                    let _ = ack.send(());
                    counter
                };
                // Counted after the ack: the paste never waits on the store,
                // and the logs below never delay it either.
                let app_id = app_id.as_deref();
                count(app, "paste", app_id);
                count(app, counter, app_id);
                if snapshot.retried && counter == "anchor" {
                    count(app, "anchor_on_retry", app_id);
                }
                if counter == "skip_no_element" {
                    let electron = snapshot.pid.is_some_and(is_electron);
                    info!(
                        "capture: no focused AX element in {} (AX error {}{}); skipping this dictation",
                        app_id.unwrap_or("unknown app"),
                        snapshot.ax_error.unwrap_or(0),
                        if electron { ", Electron app" } else { "" }
                    );
                    if electron {
                        count(app, "skip_no_element_electron", app_id);
                    }
                }
            }
            Msg::Check => close_anchor(app, anchor, Close::NextDictation, false),
            Msg::Cancel => {
                if let Some(a) = anchor.as_mut() {
                    debug!("capture: anchor cancelled (paste failed)");
                    a.temporal.cancel();
                }
                *anchor = None;
            }
        }
    }

    // ------------------------------------------------------------------
    // AX helpers (all called on this thread only)
    // ------------------------------------------------------------------

    fn ax_attr(element: AXUIElementRef, name: &str) -> Option<Retained> {
        ax_attr_err(element, name).ok()
    }

    /// [`ax_attr`], with the AX error on failure (0: success with no value).
    fn ax_attr_err(element: AXUIElementRef, name: &str) -> Result<Retained, AXError> {
        let attr = CFString::new(name);
        let mut out: CFTypeRef = std::ptr::null();
        let err: AXError =
            unsafe { AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut out) };
        if err == kAXErrorSuccess && !out.is_null() {
            Ok(Retained(out))
        } else {
            Err(err)
        }
    }

    /// The UTF-16 units of a CFString value, or `None` when the value is not
    /// a string. AX text is UTF-16 and can hold a lone surrogate: a window
    /// cut inside an emoji. `CFString::to_string` asserts on that and would
    /// stop the capture thread, so the units are copied as they are.
    pub(super) fn cf_utf16(v: CFTypeRef) -> Option<Vec<u16>> {
        use core_foundation::base::CFGetTypeID;
        use core_foundation::string::{
            CFStringGetCharacters, CFStringGetLength, CFStringGetTypeID,
        };
        if v.is_null() || unsafe { CFGetTypeID(v) } != unsafe { CFStringGetTypeID() } {
            return None;
        }
        let s = v as CFStringRef;
        let len = unsafe { CFStringGetLength(s) }.max(0);
        let mut units = vec![0u16; len as usize];
        if len > 0 {
            unsafe {
                CFStringGetCharacters(
                    s,
                    CFRange {
                        location: 0,
                        length: len,
                    },
                    units.as_mut_ptr(),
                )
            };
        }
        Some(units)
    }

    /// A CFString value as text; a lone surrogate becomes U+FFFD.
    fn cf_to_string(v: &Retained) -> Option<String> {
        cf_utf16(v.0).map(|units| String::from_utf16_lossy(&units))
    }

    /// The focused element and its process. Ask the frontmost application
    /// first: on current macOS the system-wide element answers
    /// `AXFocusedUIElement` with `kAXErrorCannotComplete`, even for a trusted
    /// process, while the application's own element answers. The system-wide
    /// query stays as the fallback.
    ///
    /// `pid` is the frontmost application. On failure the error is the
    /// application's answer (0 when there is none).
    fn focused_element(pid: Option<i32>) -> Result<(Retained, i32), AXError> {
        let in_app = match pid {
            Some(pid) => focused_in_application(pid, SNAPSHOT_AX_TIMEOUT_S),
            None => Err(0),
        };
        in_app.or_else(|err| focused_system_wide(SNAPSHOT_AX_TIMEOUT_S).ok_or(err))
    }

    fn frontmost_pid() -> Option<i32> {
        let app = objc2_app_kit::NSWorkspace::sharedWorkspace().frontmostApplication()?;
        Some(app.processIdentifier())
    }

    fn focused_in_application(pid: i32, timeout: f32) -> Result<(Retained, i32), AXError> {
        unsafe {
            let app = AXUIElementCreateApplication(pid);
            if app.is_null() {
                return Err(0);
            }
            AXUIElementSetMessagingTimeout(app, timeout);
            let app = Retained(app as CFTypeRef);
            let app_ref = app.0 as AXUIElementRef;
            // Chromium and Electron apps (Slack, Superhuman) answer only after
            // a client sets AXManualAccessibility. Do not set it: the app then
            // keeps its full accessibility tree until it quits, which made
            // Slack visibly slower. Such apps are skipped.
            let elem = ax_attr_err(app_ref, "AXFocusedUIElement")?;
            AXUIElementSetMessagingTimeout(elem.0 as AXUIElementRef, timeout);
            Ok((elem, pid))
        }
    }

    fn focused_system_wide(timeout: f32) -> Option<(Retained, i32)> {
        unsafe {
            let system = AXUIElementCreateSystemWide();
            if system.is_null() {
                return None;
            }
            AXUIElementSetMessagingTimeout(system, timeout);
            let system = Retained(system as CFTypeRef);
            let elem = ax_attr(system.0 as AXUIElementRef, "AXFocusedUIElement")?;
            AXUIElementSetMessagingTimeout(elem.0 as AXUIElementRef, timeout);
            let mut pid: i32 = 0;
            if AXUIElementGetPid(elem.0 as AXUIElementRef, &mut pid) != kAXErrorSuccess {
                return None;
            }
            Some((elem, pid))
        }
    }

    /// True when the element is a password field (role or subrole
    /// `AXSecureTextField`). Both attributes are CFStrings.
    fn is_secure_text_field(element: AXUIElementRef) -> bool {
        const SECURE: &str = "AXSecureTextField";
        ["AXRole", "AXSubrole"].iter().any(|attr| {
            ax_attr(element, attr)
                .and_then(|v| cf_to_string(&v))
                .is_some_and(|s| s == SECURE)
        })
    }

    fn selected_range(element: AXUIElementRef) -> Option<CFRange> {
        let v = ax_attr(element, "AXSelectedTextRange")?;
        let mut range = CFRange {
            location: 0,
            length: 0,
        };
        let ok = unsafe {
            AXValueGetValue(
                v.0 as AXValueRef,
                AX_VALUE_CFRANGE_TYPE,
                &mut range as *mut CFRange as *mut _,
            )
        };
        if ok {
            Some(range)
        } else {
            None
        }
    }

    fn char_count(element: AXUIElementRef) -> Option<i64> {
        let v = ax_attr(element, "AXNumberOfCharacters")?;
        // An application can answer with another type; never read it as a
        // number.
        if unsafe { core_foundation::base::CFGetTypeID(v.0) }
            != unsafe { core_foundation::number::CFNumberGetTypeID() }
        {
            return None;
        }
        let n = unsafe { CFNumber::wrap_under_get_rule(v.0 as _) };
        n.to_i64()
    }

    /// Bounded window read: AXStringForRange first, truncated AXValue second.
    fn read_window(element: AXUIElementRef, start: usize, len: usize) -> Option<String> {
        // Clamp to the field's length when the app reports one.
        let (start, len) = match char_count(element) {
            Some(total) if total >= 0 => {
                let total = total as usize;
                let start = start.min(total);
                (start, len.min(total.saturating_sub(start)))
            }
            _ => (start, len),
        };
        if len == 0 {
            return Some(String::new());
        }

        let range = CFRange {
            location: start as isize,
            length: len as isize,
        };
        let param =
            unsafe { AXValueCreate(AX_VALUE_CFRANGE_TYPE, &range as *const CFRange as *const _) };
        if !param.is_null() {
            let param = Retained(param as CFTypeRef);
            let attr = CFString::new("AXStringForRange");
            let mut out: CFTypeRef = std::ptr::null();
            let err = unsafe {
                AXUIElementCopyParameterizedAttributeValue(
                    element,
                    attr.as_concrete_TypeRef(),
                    param.0,
                    &mut out,
                )
            };
            if err == kAXErrorSuccess && !out.is_null() {
                return cf_to_string(&Retained(out));
            }
        }

        // Fallback: full value read, truncated to a window at once. The rest
        // of the value is dropped here and never leaves this function.
        let v = ax_attr(element, "AXValue")?;
        let units = cf_utf16(v.0)?;
        drop(v);
        let end = (start + len).min(units.len()).min(start + FALLBACK_WINDOW);
        let start = start.min(units.len());
        Some(String::from_utf16_lossy(&units[start..end]))
    }

    // ------------------------------------------------------------------
    // Snapshot and check
    // ------------------------------------------------------------------

    /// What the pre-paste snapshot found.
    struct TakenSnapshot {
        /// The anchor for this paste, or the coverage counter that says why
        /// there is none.
        taken: Result<Anchor, &'static str>,
        /// The application in front (or owning the anchored element).
        pid: Option<i32>,
        app_id: Option<String>,
        /// The AX error when no focused element was found.
        ax_error: Option<AXError>,
        /// The focused element was asked for twice.
        retried: bool,
    }

    /// A first failed lookup that answered this fast is asked again once,
    /// after [`ELEMENT_RETRY_DELAY_MS`]. Applications can refuse the first
    /// question while they wake their accessibility server. Slower failures
    /// are not retried: the paste waits at most [`SNAPSHOT_BUDGET_MS`]. An
    /// application that refused the same way twice before is not retried
    /// either ([`NO_ELEMENT`]).
    const ELEMENT_RETRY_WITHIN_MS: u64 = 40;
    const ELEMENT_RETRY_DELAY_MS: u64 = 15;

    fn take_snapshot(pasted: String, language: Option<String>) -> TakenSnapshot {
        let started = Instant::now();
        let front = frontmost_pid();
        let front_id = front.and_then(bundle_id_of);
        let mut found = focused_element(front);
        let mut retried = false;
        if let Err(&first) = found.as_ref() {
            if should_retry(front_id.as_deref(), first, started.elapsed()) {
                std::thread::sleep(Duration::from_millis(ELEMENT_RETRY_DELAY_MS));
                retried = true;
                found = focused_element(front);
                if let (Err(again), Some(id)) = (found.as_ref(), front_id.as_deref()) {
                    note_no_element(id, first, *again);
                }
            }
        }
        if let (Ok(_), Some(id)) = (found.as_ref(), front_id.as_deref()) {
            note_element_found(id);
        }
        let pid = found.as_ref().map(|(_, pid)| *pid).ok().or(front);
        let ax_error = found.as_ref().err().copied();
        let app_id = if pid == front {
            front_id
        } else {
            pid.and_then(bundle_id_of)
        };
        TakenSnapshot {
            taken: anchor_for(found, pasted, language, app_id.clone()),
            pid,
            app_id,
            ax_error,
            retried,
        }
    }

    /// Whether a first failed lookup is asked again: it answered fast, and
    /// the application has not refused the same way twice before.
    /// An element was found: the application answers again.
    pub(super) fn note_element_found(app_id: &str) {
        NO_ELEMENT.with(|known| known.borrow_mut().remove(app_id));
    }

    pub(super) fn should_retry(app_id: Option<&str>, first: AXError, elapsed: Duration) -> bool {
        if elapsed >= Duration::from_millis(ELEMENT_RETRY_WITHIN_MS) {
            return false;
        }
        let known = app_id
            .is_some_and(|id| NO_ELEMENT.with(|known| known.borrow().get(id) == Some(&first)));
        !known
    }

    /// The retry failed too. The same error twice, other than "cannot
    /// complete", is the application's answer: remember it.
    pub(super) fn note_no_element(app_id: &str, first: AXError, again: AXError) {
        if first == again && first != accessibility_sys::kAXErrorCannotComplete {
            NO_ELEMENT.with(|known| known.borrow_mut().insert(app_id.to_string(), first));
        }
    }

    fn anchor_for(
        found: Result<(Retained, i32), AXError>,
        pasted: String,
        language: Option<String>,
        app_id: Option<String>,
    ) -> Result<Anchor, &'static str> {
        let Ok((element, pid)) = found else {
            return Err("skip_no_element");
        };
        // Never read a password field. This is checked on the element itself.
        // A global "secure input is on" check is too wide: loginwindow or a
        // chat app can hold secure input for hours and block every capture.
        if is_secure_text_field(element.0 as AXUIElementRef) {
            info!("capture: focused element is a secure text field; skipping");
            return Err("skip_secure");
        }
        let Some(range) = selected_range(element.0 as AXUIElementRef) else {
            info!("capture: focused element reports no selected-text range (app may not expose AX text); skipping");
            return Err("skip_no_range");
        };
        if range.location < 0 {
            return Err("skip_no_range");
        }
        let pasted_u16 = pasted.encode_utf16().count();
        let observer = ValueObserver::register(element.0 as AXUIElementRef, pid);
        // The paste no longer waits: later reads may take longer.
        unsafe { AXUIElementSetMessagingTimeout(element.0 as AXUIElementRef, READ_AX_TIMEOUT_S) };
        let now = Instant::now();
        debug!("capture: anchored at {} in pid {}", range.location, pid);
        Ok(Anchor {
            observer,
            element,
            pid,
            caret: range.location as usize,
            // Keep the fallback active until the observer proves that this
            // application actually delivers AXValueChanged notifications.
            temporal: CaptureTemporalState::new(now, false, &pasted),
            pasted,
            pasted_u16,
            language,
            created: now,
            app_id,
            noted_unaligned: false,
            noted_reformatted: false,
        })
    }

    fn observe_anchor(app: &AppHandle, a: &mut Anchor) -> SettledObservation {
        let start = a.caret.saturating_sub(PRE_MARGIN);
        let len = a.pasted_u16 + PRE_MARGIN + POST_MARGIN;
        let window = match read_window(a.element.0 as AXUIElementRef, start, len) {
            Some(w) => w,
            None => {
                info!("capture: window read failed (app closed or AX text unsupported); dropping anchor");
                return SettledObservation::Unavailable;
            }
        };
        // The caret, relative to the window. Only an offset: no text.
        let caret = selected_range(a.element.0 as AXUIElementRef)
            .filter(|range| range.location >= 0 && range.length == 0)
            .and_then(|range| (range.location as usize).checked_sub(start));

        let expected_start_u16 = a.caret.saturating_sub(start);
        let (observation, reformatted) =
            settle_window_detailed(&a.pasted, &window, expected_start_u16, caret);
        if reformatted && !std::mem::replace(&mut a.noted_reformatted, true) {
            debug!("capture: the app reflowed or restyled the paste; compared without layout");
            count(app, "aligned_reformatted", a.app_id.as_deref());
        }
        match &observation {
            SettledObservation::Cleared => debug!("capture: anchored field is empty"),
            SettledObservation::Unchanged => debug!("capture: pasted text unchanged; watching"),
            SettledObservation::Unresolved => {
                const MSG: &str =
                    "capture: the field no longer shows the paste where it was put, and the edited span could not be aligned safely; keeping anchor";
                if std::mem::replace(&mut a.noted_unaligned, true) {
                    debug!("{MSG}");
                } else {
                    info!("{MSG}");
                    count(app, "unaligned", a.app_id.as_deref());
                }
            }
            _ => {}
        }
        observation
    }

    /// The next dictation started, or the anchor expired: read the field once
    /// more, then judge the edit that waits, if any. Synchronous on the AX
    /// thread. `close` says how final the read is.
    fn close_anchor(app: &AppHandle, anchor: &mut Option<Anchor>, close: Close, then_drop: bool) {
        if anchor.is_none() {
            return;
        }
        apply_temporal_action(app, TemporalAction::Read, anchor);
        if let Some(action) = anchor
            .as_mut()
            .and_then(|a| a.temporal.close_now(close, then_drop))
        {
            apply_temporal_action(app, action, anchor);
        }
    }

    /// True while the anchored element still has keyboard focus. Unknown
    /// (the app does not answer) counts as still focused.
    fn still_focused(a: &Anchor) -> bool {
        extern "C" {
            fn CFEqual(cf1: CFTypeRef, cf2: CFTypeRef) -> u8;
        }
        match focused_in_application(a.pid, READ_AX_TIMEOUT_S) {
            Ok((element, _)) => unsafe { CFEqual(element.0, a.element.0) != 0 },
            Err(_) => frontmost_pid().is_none_or(|pid| pid == a.pid),
        }
    }

    fn apply_temporal_action(app: &AppHandle, action: TemporalAction, anchor: &mut Option<Anchor>) {
        match action {
            TemporalAction::CheckFocus => {
                let Some(a) = anchor.as_mut() else {
                    return;
                };
                if frontmost_pid().is_some_and(|pid| pid != a.pid) || !still_focused(a) {
                    // Maybe a pause to look something up: read once and keep
                    // the anchor. Only the next dictation or still text close.
                    debug!("capture: focus left the field; reading once, keeping anchor");
                    apply_temporal_action(app, TemporalAction::Read, anchor);
                    if let Some(a) = anchor.as_mut() {
                        a.temporal.focus_left();
                    }
                } else {
                    a.temporal.focus_unchanged(Instant::now());
                }
            }
            TemporalAction::Read => {
                let Some(a) = anchor.as_mut() else {
                    return;
                };
                let observation = observe_anchor(app, a);
                let cleared = observation == SettledObservation::Cleared;
                let action = a.temporal.observed(Instant::now(), observation);
                if cleared && matches!(action, Some(TemporalAction::Judge { .. })) {
                    // An edit, then the field emptied (a chat message sent).
                    // Shows how often that happens.
                    count(app, "judged_on_clear", a.app_id.as_deref());
                }
                if let Some(action) = action {
                    apply_temporal_action(app, action, anchor);
                }
            }
            TemporalAction::Judge { close, then_drop } => {
                let Some(a) = anchor.as_mut() else {
                    return;
                };
                store_learned(
                    app,
                    a.pasted.trim_end(),
                    &a.temporal.trajectory(Instant::now()),
                    a.language.as_deref(),
                    close,
                );
                // Keep the anchor: a second fix in the same paste counts too.
                a.temporal.mark_judged();
                if then_drop {
                    *anchor = None;
                }
            }
            TemporalAction::Drop => *anchor = None,
        }
    }

    fn store_learned(
        app: &AppHandle,
        original: &str,
        trajectory: &Trajectory,
        language: Option<&str>,
        close: Close,
    ) {
        let settings = crate::settings::get_settings(app);
        // Authoritative runtime gate: the user may have turned the feature (or
        // Experimental as a whole) off while this anchor was live.
        if !settings.experimental_enabled || !settings.dictionary_capture_enabled {
            debug!("capture: learning disabled since anchor was taken; discarding");
            return;
        }
        let Some(manager) = app.try_state::<Arc<crate::dictionary_store::DictionaryManager>>()
        else {
            warn!("capture: dictionary store not ready; discarding");
            return;
        };
        match manager.learn_from_capture(original, trajectory, language, close) {
            // Log counts only. Learned pairs can contain confidential names,
            // and the log file must never hold field content (design doc
            // section 12).
            Ok(report) => info!(
                "capture: judged {} snapshot(s) at {}: {} new, {} known pair(s)",
                trajectory.snapshots.len(),
                close.code(),
                report.added.len(),
                report.known.len()
            ),
            Err(err) => warn!("capture: could not store learned pairs: {err}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_excludes_surrounding_window_text() {
        let pasted = "We use Catapult for releases.";
        let prefix = "before: ";
        let window = format!("{prefix}We use Katapult for releases. after");
        let aligned = align_captured_edit(pasted, &window, prefix.encode_utf16().count());
        assert_eq!(aligned.as_deref(), Some("We use Katapult for releases."));
    }

    #[test]
    fn alignment_handles_utf16_caret_offset() {
        let pasted = "Catapult";
        let prefix = "🙂 ";
        let window = format!("{prefix}Katapult trailing context");
        let aligned = align_captured_edit(pasted, &window, prefix.encode_utf16().count());
        assert_eq!(aligned.as_deref(), Some("Katapult"));
    }

    #[test]
    fn alignment_keeps_simple_full_field_correction() {
        let aligned = align_captured_edit("Catapult", "Katapult", 0);
        assert_eq!(aligned.as_deref(), Some("Katapult"));
    }

    #[test]
    fn alignment_fails_closed_when_best_boundary_is_ambiguous() {
        // "ab" (delete c) and "abx" (replace c) are equally close. Without
        // surrounding context there is no safe way to choose the edit span.
        assert_eq!(align_captured_edit("abc", "abx suffix", 0), None);
    }

    #[test]
    fn alignment_keeps_a_fix_to_the_last_word() {
        // From a real capture in Notes: the suffix anchor contains the edit,
        // and the fallback tied "…asadón" with "…asadón.".
        let pasted = "We're gonna eat some great lunch and then I'm gonna grab the SLN.";
        let prefix = "notes: ";
        let window = format!("{prefix}We're gonna eat some great lunch and then I'm gonna grab the asadón.\nNext line");
        let aligned = align_captured_edit(pasted, &window, prefix.encode_utf16().count());
        assert_eq!(
            aligned.as_deref(),
            Some("We're gonna eat some great lunch and then I'm gonna grab the asadón.")
        );
        // At the very end of the field, too.
        let window =
            format!("{prefix}We're gonna eat some great lunch and then I'm gonna grab the asadón.");
        let aligned = align_captured_edit(pasted, &window, prefix.encode_utf16().count());
        assert!(aligned.is_some_and(|text| text.ends_with("asadón.")));
        // The final mark was removed: never borrow one from the next line.
        let window = format!("{prefix}We're gonna eat some great lunch and then I'm gonna grab the asadón\nNext line.");
        assert_eq!(
            align_captured_edit(pasted, &window, prefix.encode_utf16().count()),
            None
        );
    }

    #[test]
    fn alignment_budget_rejects_large_text_without_suffix_anchor() {
        let pasted = "a".repeat(400);
        let window = "b".repeat(500);
        assert_eq!(align_captured_edit(&pasted, &window, 0), None);
    }

    fn ms(start: std::time::Instant, ms: u64) -> std::time::Instant {
        start + std::time::Duration::from_millis(ms)
    }

    fn edited(text: &str) -> SettledObservation {
        SettledObservation::Edited {
            text: text.into(),
            caret: Caret::Unknown,
        }
    }

    const PASTED: &str = "we use catapult daily";

    /// With notifications, the read that confirms new text stood still.
    fn confirm(state: &mut CaptureTemporalState, read_at: std::time::Instant, text: &str) {
        let at = ms(read_at, SETTLE_CONFIRM_MS);
        assert_eq!(state.due_action(at), Some(TemporalAction::Read));
        assert_eq!(state.observed(at, edited(text)), None);
    }

    /// The judgement due at `now`, after any reads and focus checks due.
    fn judge_due(
        state: &mut CaptureTemporalState,
        now: std::time::Instant,
    ) -> Option<TemporalAction> {
        loop {
            match state.due_action(now) {
                Some(TemporalAction::CheckFocus) => state.focus_unchanged(now),
                Some(TemporalAction::Read) => {}
                other => return other,
            }
        }
    }

    #[test]
    fn a_burst_is_read_once_it_settles() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, true, PASTED);
        state.value_changed(start);
        state.value_changed(ms(start, 100));
        assert_eq!(state.due_action(ms(start, 349)), None);
        assert_eq!(state.due_action(ms(start, 350)), Some(TemporalAction::Read));
        assert_eq!(state.due_action(ms(start, 2_000)), None);
    }

    #[test]
    fn steady_typing_is_read_at_least_every_sample_interval() {
        // Keystrokes every 150 ms never settle, but a read still comes, so a
        // typed word leaves intermediate states.
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, true, PASTED);
        for step in 0..3 {
            state.value_changed(ms(start, step * 150));
        }
        assert_eq!(state.due_action(ms(start, SAMPLE_MAX_WAIT_MS - 1)), None);
        assert_eq!(
            state.due_action(ms(start, SAMPLE_MAX_WAIT_MS)),
            Some(TemporalAction::Read)
        );
        // The next burst starts its own sample window.
        state.value_changed(ms(start, 450));
        assert_eq!(state.next_read, Some(ms(start, 450 + EDIT_DEBOUNCE_MS)));
    }

    #[test]
    fn an_edit_is_judged_only_when_the_text_stood_still_for_thirty_seconds() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, true, PASTED);
        let read = ms(start, 1_000);
        assert_eq!(state.observed(read, edited("we use Katapult daily")), None);
        confirm(&mut state, read, "we use Katapult daily");
        // The old 5 s idle close is gone: focus checks run, nothing judges.
        let mut now = read;
        while now < ms(read, STABLE_CLOSE_MS - FOCUS_CHECK_MS) {
            now = ms(now, FOCUS_CHECK_MS);
            assert_eq!(state.due_action(now), Some(TemporalAction::CheckFocus));
            state.focus_unchanged(now);
        }
        assert_eq!(
            state.due_action(ms(read, STABLE_CLOSE_MS)),
            Some(TemporalAction::Judge {
                close: Close::Stable,
                then_drop: false
            })
        );
        let trajectory = state.trajectory(ms(read, STABLE_CLOSE_MS));
        assert_eq!(trajectory.snapshots.len(), 1);
        assert_eq!(trajectory.snapshots[0].at_ms, 1_000);
        assert_eq!(trajectory.close_at_ms, 1_000 + STABLE_CLOSE_MS);
        assert!(trajectory.from_paste);
    }

    #[test]
    fn typing_again_restarts_the_stable_window_and_keeps_each_state() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, true, PASTED);
        state.observed(start, edited("we use Kata daily"));
        let later = ms(start, 20_000);
        state.observed(later, edited("we use Katapult daily"));
        assert_eq!(state.stable_at, Some(ms(later, STABLE_CLOSE_MS)));
        assert_eq!(judge_due(&mut state, ms(start, STABLE_CLOSE_MS)), None);
        let texts: Vec<&str> = state.snapshots.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["we use Kata daily", "we use Katapult daily"]);
    }

    #[test]
    fn focus_leaving_reads_once_and_keeps_the_anchor() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, true, PASTED);
        state.observed(start, edited("we use Kat daily"));
        confirm(&mut state, start, "we use Kat daily");
        assert_eq!(
            state.due_action(ms(start, FOCUS_CHECK_MS)),
            Some(TemporalAction::CheckFocus)
        );
        // The caller saw focus leave: it reads once, then calls focus_left.
        assert_eq!(
            state.observed(ms(start, FOCUS_CHECK_MS), edited("we use Kat daily")),
            None
        );
        state.focus_left();
        assert_eq!(state.focus_check_at, None);
        // Nothing judges on the focus change; the snapshots stay.
        assert_eq!(state.snapshots.len(), 1);
        assert!(state.pending().is_some());
        // Back in the field, typing goes on and is judged later.
        state.observed(ms(start, 9_000), edited("we use Katapult daily"));
        assert_eq!(state.snapshots.len(), 2);
    }

    #[test]
    fn the_next_dictation_judges_and_a_second_fix_is_still_seen() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, true, PASTED);
        state.observed(start, edited("we use Katapult daily"));
        confirm(&mut state, start, "we use Katapult daily");
        assert_eq!(
            state.close_now(Close::NextDictation, false),
            Some(TemporalAction::Judge {
                close: Close::NextDictation,
                then_drop: false
            })
        );
        state.mark_judged();
        assert_eq!(state.next_deadline(), None);
        assert_eq!(
            state.close_now(Close::NextDictation, false),
            None,
            "the same text is not judged twice"
        );
        // A stable close with the same text does not judge again either.
        state.observed(ms(start, 1_000), edited("we use Katapult daily"));
        assert_eq!(
            judge_due(&mut state, ms(start, 1_000 + STABLE_CLOSE_MS)),
            None
        );
        // A second fix in the same paste (review L9).
        state.observed(ms(start, 40_000), edited("we use Katapult weekly"));
        assert_eq!(
            judge_due(&mut state, ms(start, 40_000 + STABLE_CLOSE_MS)),
            Some(TemporalAction::Judge {
                close: Close::Stable,
                then_drop: false
            })
        );
    }

    #[test]
    fn clearing_the_field_after_the_text_settled_is_a_sent_message() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, true, PASTED);
        state.observed(start, edited("we use Katapult daily"));
        // With notifications, a second read confirms the text stood still.
        assert_eq!(state.next_read, Some(ms(start, SETTLE_CONFIRM_MS)));
        assert_eq!(
            state.due_action(ms(start, SETTLE_CONFIRM_MS)),
            Some(TemporalAction::Read)
        );
        state.observed(
            ms(start, SETTLE_CONFIRM_MS),
            edited("we use Katapult daily"),
        );
        assert_eq!(
            state.observed(ms(start, 900), SettledObservation::Cleared),
            Some(TemporalAction::Judge {
                close: Close::Sent,
                then_drop: true
            })
        );
        // Read once, then emptied: maybe half-typed. Judged, not final.
        let mut once = CaptureTemporalState::new(start, true, PASTED);
        once.observed(start, edited("we use Katapult daily"));
        assert_eq!(
            once.observed(ms(start, 250), SettledObservation::Cleared),
            Some(TemporalAction::Judge {
                close: Close::Unknown,
                then_drop: true
            })
        );
        // The paste was seen and never edited: nothing to judge.
        let mut quiet = CaptureTemporalState::new(start, true, PASTED);
        quiet.observed(start, SettledObservation::Unchanged);
        assert_eq!(
            quiet.observed(ms(start, 300), SettledObservation::Cleared),
            Some(TemporalAction::Drop)
        );
    }

    #[test]
    fn without_notifications_only_a_recent_poll_makes_a_clear_a_send() {
        let start = std::time::Instant::now();
        // A polled app (WhatsApp sends no value notifications).
        let mut polled = CaptureTemporalState::new(start, false, PASTED);
        polled.observed(start, edited("we use Katapult daily"));
        polled.observed(ms(start, 200), edited("we use Katapult daily"));
        assert_eq!(
            polled.observed(ms(start, 400), SettledObservation::Cleared),
            Some(TemporalAction::Judge {
                close: Close::Sent,
                then_drop: true
            })
        );
        // The last look was long before the field emptied: maybe not what
        // was sent.
        let mut stale = CaptureTemporalState::new(start, false, PASTED);
        stale.observed(start, edited("we use Katapult daily"));
        stale.observed(ms(start, 200), edited("we use Katapult daily"));
        assert_eq!(
            stale.observed(ms(start, SENT_FRESH_MS + 700), SettledObservation::Cleared),
            Some(TemporalAction::Judge {
                close: Close::Unknown,
                then_drop: true
            })
        );
    }

    #[test]
    fn a_newer_value_that_cannot_be_aligned_is_never_judged_final() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, true, PASTED);
        state.observed(start, edited("we use Katapult daily"));
        assert_eq!(
            state.observed(ms(start, 500), SettledObservation::Unresolved),
            None
        );
        assert_eq!(judge_due(&mut state, ms(start, STABLE_CLOSE_MS * 2)), None);
        assert_eq!(
            state.close_now(Close::NextDictation, false),
            Some(TemporalAction::Judge {
                close: Close::Unknown,
                then_drop: false
            })
        );
        // Aligned again: the stable window runs again.
        let mut state = CaptureTemporalState::new(start, true, PASTED);
        state.observed(start, edited("we use Katapult daily"));
        state.observed(ms(start, 500), SettledObservation::Unresolved);
        state.observed(ms(start, 900), edited("we use Katapult daily"));
        assert_eq!(state.stable_at, Some(ms(start, 900 + STABLE_CLOSE_MS)));
    }

    #[test]
    fn cancellation_drops_snapshots_and_work() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, true, PASTED);
        state.value_changed(start);
        state.observed(start, edited("private correction"));
        state.cancel();
        assert_eq!(state.next_deadline(), None);
        assert!(state.snapshots.is_empty());
        assert_eq!(state.close_now(Close::NextDictation, false), None);
    }

    #[test]
    fn an_unchanged_or_reverted_paste_is_never_judged() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, true, PASTED);
        assert_eq!(state.observed(start, SettledObservation::Unchanged), None);
        assert!(state.snapshots.is_empty());
        assert_eq!(state.next_deadline(), None);
        assert_eq!(state.close_now(Close::NextDictation, false), None);
        // Edited, then put back: nothing waits.
        state.observed(start, edited("we use Katapul daily"));
        assert_eq!(state.due_action(ms(start, 700)), Some(TemporalAction::Read));
        state.observed(ms(start, 700), SettledObservation::Unchanged);
        assert_eq!(state.next_deadline(), None);
        assert_eq!(state.close_now(Close::NextDictation, false), None);
    }

    #[test]
    fn at_most_thirty_two_snapshots_are_kept() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, true, PASTED);
        for step in 0..40u64 {
            state.observed(
                ms(start, step * 100),
                edited(&format!("we use K{step} daily")),
            );
        }
        assert_eq!(state.snapshots.len(), MAX_SNAPSHOTS);
        assert!(!state.from_paste, "older states were dropped");
        assert_eq!(state.snapshots[0].text, "we use K8 daily");
    }

    #[test]
    fn unsupported_app_fallback_schedules_bounded_single_reads() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, false, PASTED);
        // Fast right after the paste, then the slow pace.
        let mut due = ms(start, FALLBACK_FAST_MS);
        while due < ms(start, FALLBACK_FAST_AFTER_PASTE_MS + 2 * FALLBACK_CHECK_MS) {
            assert_eq!(state.due_action(due), Some(TemporalAction::Read));
            assert_eq!(state.observed(due, SettledObservation::Unchanged), None);
            let interval = if due < ms(start, FALLBACK_FAST_AFTER_PASTE_MS) {
                FALLBACK_FAST_MS
            } else {
                FALLBACK_CHECK_MS
            };
            assert_eq!(state.next_deadline(), Some(ms(due, interval)));
            due = ms(due, interval);
        }
    }

    #[test]
    fn a_new_edit_brings_back_fast_fallback_reads() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, false, PASTED);
        let late = ms(start, 60_000);
        state.observed(late, SettledObservation::Unchanged);
        assert_eq!(state.next_deadline(), Some(ms(late, FALLBACK_CHECK_MS)));
        let edit = ms(late, FALLBACK_CHECK_MS);
        state.observed(edit, edited("we use Katapult daily"));
        assert_eq!(state.next_read, Some(ms(edit, FALLBACK_FAST_MS)));
        // The same text again is no new work.
        let quiet = ms(edit, FALLBACK_FAST_AFTER_CHANGE_MS);
        state.observed(quiet, edited("we use Katapult daily"));
        assert_eq!(state.next_read, Some(ms(quiet, FALLBACK_CHECK_MS)));
    }

    #[test]
    fn fallback_rereads_of_the_same_text_keep_the_stable_window() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, false, PASTED);
        let first = ms(start, FALLBACK_CHECK_MS);
        assert_eq!(state.due_action(first), Some(TemporalAction::Read));
        state.observed(first, edited("we use Katapult daily"));
        let close_at = ms(first, STABLE_CLOSE_MS);
        let mut judged = None;
        while let Some(next) = state.next_deadline() {
            if next > close_at {
                break;
            }
            match state.due_action(next) {
                Some(TemporalAction::Read) => {
                    state.observed(next, edited("we use Katapult daily"));
                }
                Some(TemporalAction::CheckFocus) => state.focus_unchanged(next),
                Some(action) => {
                    judged = Some((next, action));
                    break;
                }
                None => {}
            }
        }
        assert_eq!(
            judged,
            Some((
                close_at,
                TemporalAction::Judge {
                    close: Close::Stable,
                    then_drop: false
                }
            ))
        );
        assert_eq!(state.snapshots.len(), 1);
    }

    #[test]
    fn the_caret_is_read_relative_to_the_aligned_span() {
        let prefix = "notes: ";
        let window = format!("{prefix}we use Katap daily. Later text");
        let start = prefix.encode_utf16().count();
        let caret = start + "we use Katap".len();
        assert_eq!(
            settle_window(PASTED, &window, start, Some(caret)),
            SettledObservation::Edited {
                text: "we use Katap daily".into(),
                caret: Caret::At("we use Katap".len()),
            }
        );
        // The caret moved past the pasted span, or before it.
        let past = settle_window(PASTED, &window, start, Some(window.encode_utf16().count()));
        assert!(matches!(
            past,
            SettledObservation::Edited {
                caret: Caret::Outside,
                ..
            }
        ));
        let before = settle_window(PASTED, &window, start, Some(2));
        assert!(matches!(
            before,
            SettledObservation::Edited {
                caret: Caret::Outside,
                ..
            }
        ));
        assert!(matches!(
            settle_window(PASTED, &window, start, None),
            SettledObservation::Edited {
                caret: Caret::Unknown,
                ..
            }
        ));
    }

    #[test]
    fn per_app_counters_record_only_a_clean_bundle_id() {
        assert_eq!(
            app_counter_name("skip_no_element", Some("net.whatsapp.WhatsApp")),
            "skip_no_element@net.whatsapp.WhatsApp"
        );
        assert_eq!(
            app_counter_name("anchor", Some("com.superlogical.rex")),
            "anchor@com.superlogical.rex"
        );
        // Anything that is not a bundle identifier never reaches the store.
        for odd in [None, Some(""), Some("My Chat — draft"), Some("a/b")] {
            assert_eq!(app_counter_name("paste", odd), "paste@unknown");
        }
        assert_eq!(
            app_counter_name("paste", Some(&"x".repeat(200))),
            "paste@unknown"
        );
    }

    const LONG: &str = "we use catapult for releases every single day of the week";

    #[test]
    fn a_paste_the_field_wrapped_onto_new_lines_is_unchanged() {
        // A terminal prompt (Claude Code in Rex) breaks the paste at its
        // width and indents the next line.
        let window = "> we use catapult for releases every\n  single day of the week\n";
        assert_eq!(
            settle_window_detailed(LONG, window, 2, None),
            (SettledObservation::Unchanged, true)
        );
    }

    #[test]
    fn an_edit_in_a_wrapped_paste_aligns_with_single_spaces() {
        let window = "> we use Katapult for releases every\n  single day of the week\n───";
        assert_eq!(
            settle_window_detailed(LONG, window, 2, None),
            (
                SettledObservation::Edited {
                    text: "we use Katapult for releases every single day of the week".into(),
                    caret: Caret::Unknown,
                },
                // Short enough that the raw text aligns too.
                false
            )
        );
    }

    /// `text` broken into lines of at most `width` characters at spaces,
    /// each new line indented by two spaces, as a terminal prompt does.
    fn wrap(text: &str, width: usize) -> String {
        let mut out = String::new();
        let mut line = 0;
        for word in text.split(' ') {
            if line > 0 && line + 1 + word.len() > width {
                out.push_str("\n  ");
                line = 2;
            } else if line > 0 {
                out.push(' ');
                line += 1;
            }
            out.push_str(word);
            line += word.len();
        }
        out
    }

    #[test]
    fn a_long_wrapped_paste_aligns_only_in_the_compared_form() {
        let pasted = "so the plan for tomorrow is that we use catapult for the releases, \
            then we ask the design team for the new icons, after that we review the \
            onboarding copy with the writers, and on friday we send the build to the \
            testers so they can tell us what still feels slow, which pages break on small \
            screens, and what we should cut before the launch next week."
            .to_string();
        assert!(pasted.chars().count() > 300);
        let fixed = pasted.replacen("catapult", "Katapult", 1);
        // A line break in the last 24 characters.
        let window = format!(
            "{}\n\n",
            wrap(&fixed, 52).replace(" the launch", "\n  the launch")
        );
        assert!(window.contains("\n  the launch"));
        // Too long for the edit-distance budget, and a line break falls in
        // the unchanged ending: the raw text cannot be aligned.
        let raw = align_captured_edit(&pasted, &window, 0);
        assert_eq!(raw, None);
        assert_eq!(
            settle_window_detailed(&pasted, &window, 0, None),
            (edited(&fixed), true)
        );
        // Not edited: the wrapped paste is the paste.
        let window = wrap(&pasted, 52);
        assert_eq!(
            settle_window_detailed(&pasted, &window, 0, None),
            (SettledObservation::Unchanged, true)
        );
    }

    #[test]
    fn smart_quotes_and_dashes_from_the_app_are_not_an_edit() {
        let pasted = "don't ship it - say \"no\" to catapult";
        let window = "don\u{2019}t ship it \u{2013} say \u{201C}no\u{201D} to catapult";
        assert_eq!(
            settle_window(pasted, window, 0, None),
            SettledObservation::Unchanged
        );
        // The person's fix comes back in the paste's own quote style.
        let window = "don\u{2019}t ship it \u{2013} say \u{201C}no\u{201D} to Katapult";
        assert_eq!(
            settle_window(pasted, window, 0, None),
            edited("don't ship it - say \"no\" to Katapult")
        );
        // A curly quote the paste had is kept.
        let pasted = "don\u{2019}t use catapult";
        assert_eq!(
            settle_window(pasted, "don\u{2019}t use Katapult", 0, None),
            edited("don\u{2019}t use Katapult")
        );
    }

    #[test]
    fn non_breaking_spaces_and_emoji_selectors_are_not_an_edit() {
        let pasted = "see you at 5 \u{2764} catapult";
        let window = "see\u{00A0}you at 5 \u{2764}\u{FE0F} catapult";
        assert_eq!(
            settle_window(pasted, window, 0, None),
            SettledObservation::Unchanged
        );
    }

    #[test]
    fn a_wrapped_line_break_still_stops_the_end_search() {
        // As with a raw newline: never borrow the final mark from the next
        // line.
        let pasted = "We're gonna eat some great lunch and then I'm gonna grab the SLN.";
        let window =
            "We're gonna eat some great lunch and then I'm gonna grab the asadón\n  Next line.";
        assert_eq!(
            settle_window(pasted, window, 0, None),
            SettledObservation::Unresolved
        );
    }

    #[test]
    fn the_caret_counts_collapsed_whitespace_once() {
        let pasted = "we use catapult daily";
        let window = "we use\n   Katap daily";
        let caret = "we use\n   Katap".encode_utf16().count();
        assert_eq!(
            settle_window(pasted, window, 0, Some(caret)),
            SettledObservation::Edited {
                text: "we use Katap daily".into(),
                caret: Caret::At("we use Katap".len()),
            }
        );
    }

    #[test]
    fn plain_text_needs_no_compared_form() {
        let window = "we use Katapult daily";
        assert_eq!(
            settle_window_detailed(PASTED, window, 0, None),
            (edited("we use Katapult daily"), false)
        );
        assert_eq!(
            settle_window_detailed(PASTED, PASTED, 0, None),
            (SettledObservation::Unchanged, false)
        );
    }

    fn typed(steps: &[&str]) -> Vec<String> {
        steps.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn replay_judges_at_the_next_dictation_with_every_typed_state() {
        let snapshots = typed(&[
            "we use K daily",
            "we use Kat daily",
            "we use Katapult daily",
        ]);
        let replay = replay(PASTED, &snapshots, ReplayClose::NextDictation);
        assert_eq!(replay.outcome, "learned");
        assert_eq!(replay.close, Close::NextDictation);
        assert_eq!(replay.learned(), Some("we use Katapult daily"));
        assert_eq!(replay.snapshots.len(), 3);
        let last = replay.snapshots.last().unwrap().at_ms;
        assert_eq!(replay.close_at_ms, last + REPLAY_PAUSE_MS);
    }

    #[test]
    fn replay_focus_change_reads_once_then_waits_for_still_text() {
        let snapshots = typed(&["we use Katapult daily"]);
        let replay = replay(PASTED, &snapshots, ReplayClose::FocusChange);
        assert_eq!(replay.outcome, "learned");
        assert_eq!(replay.close, Close::Stable, "focus loss is not a close");
        assert_eq!(
            replay.steps.len(),
            2,
            "one read per edit step and one when focus left"
        );
    }

    #[test]
    fn replay_idle_closes_after_thirty_still_seconds() {
        let snapshots = typed(&["we use Katapult daily"]);
        let replay = replay(PASTED, &snapshots, ReplayClose::Idle);
        assert_eq!(replay.close, Close::Stable);
        let last = replay.snapshots.last().unwrap().at_ms;
        assert_eq!(replay.close_at_ms, last + STABLE_CLOSE_MS);
        // Nothing changed: nothing waits.
        let replay = super::replay(PASTED, &[], ReplayClose::Idle);
        assert_eq!(replay.outcome, "nothing_waiting");
    }

    /// Finding 9: AX text cut inside an emoji used to panic the capture
    /// thread in `CFString::to_string`.
    #[cfg(target_os = "macos")]
    #[test]
    fn ax_text_with_a_lone_surrogate_reads_with_a_replacement_character() {
        use core_foundation::base::{kCFAllocatorDefault, CFRelease, TCFType};
        use core_foundation::string::CFStringCreateWithCharacters;
        let read = |units: &[u16]| unsafe {
            let s = CFStringCreateWithCharacters(
                kCFAllocatorDefault,
                units.as_ptr(),
                units.len() as isize,
            );
            let out = macos_impl::cf_utf16(s as _).map(|u| String::from_utf16_lossy(&u));
            CFRelease(s as _);
            out
        };
        let head: Vec<u16> = "\u{1F642} hello".encode_utf16().collect();
        assert_eq!(read(&head).as_deref(), Some("\u{1F642} hello"));
        // The window starts on the low surrogate.
        assert_eq!(read(&head[1..]).as_deref(), Some("\u{FFFD} hello"));
        // The window ends on the high surrogate.
        let tail: Vec<u16> = "hello \u{1F642}".encode_utf16().collect();
        assert_eq!(
            read(&tail[..tail.len() - 1]).as_deref(),
            Some("hello \u{FFFD}")
        );
        assert_eq!(read(&[]).as_deref(), Some(""));
        // A value that is not a string is not read as one.
        let number = core_foundation::number::CFNumber::from(7);
        assert_eq!(macos_impl::cf_utf16(number.as_CFTypeRef()), None);
        // The cut text still settles: the paste is seen, nothing panics.
        let window = read(&head[1..]).unwrap();
        assert_eq!(
            settle_window("hello", &window, 0, None),
            SettledObservation::Unchanged
        );
    }

    /// Finding 10: the first fallback read comes 200 ms after the snapshot
    /// and can come before the paste lands. An empty field then is not a
    /// cleared one.
    #[test]
    fn an_empty_field_before_the_paste_lands_keeps_the_anchor() {
        let start = std::time::Instant::now();
        let pasted = "hello there";
        let mut state = CaptureTemporalState::new(start, false, pasted);
        let early = ms(start, FALLBACK_FAST_MS);
        assert_eq!(state.due_action(early), Some(TemporalAction::Read));
        let seen = settle_window(pasted, "", 0, None);
        assert_eq!(seen, SettledObservation::Cleared);
        assert_eq!(state.observed(early, seen), None, "the anchor stays");
        assert_eq!(state.close_now(Close::NextDictation, false), None);
        // The paste lands, the person fixes it and sends: judged as usual.
        state.observed(ms(start, 400), SettledObservation::Unchanged);
        state.observed(ms(start, 1_000), edited("hello their"));
        assert!(matches!(
            state.observed(ms(start, 1_200), SettledObservation::Cleared),
            Some(TemporalAction::Judge { .. })
        ));
        // A paste that never shows up ends the anchor once it is overdue.
        let mut never = CaptureTemporalState::new(start, false, pasted);
        assert_eq!(never.observed(early, SettledObservation::Cleared), None);
        assert_eq!(
            never.observed(
                ms(start, PASTE_LANDS_WITHIN_MS),
                SettledObservation::Cleared
            ),
            Some(TemporalAction::Drop)
        );
    }

    /// Finding 10: a changed final mark used to extend the span to the next
    /// matching mark, taking in text Handy did not paste.
    #[test]
    fn the_end_search_stops_at_the_first_sentence_mark() {
        let pasted = "I will call Jon.";
        let window = "I will call John! Then we go. More text here.";
        assert_eq!(
            settle_window(pasted, window, 0, None),
            SettledObservation::Edited {
                text: "I will call John!".into(),
                caret: Caret::Unknown
            }
        );
        // The same mark still ends the span where it did.
        assert_eq!(
            settle_window(pasted, "I will call John. Then we go.", 0, None),
            SettledObservation::Edited {
                text: "I will call John.".into(),
                caret: Caret::Unknown
            }
        );
        // After a closing bracket, a sentence mark before the bracket comes
        // back is ambiguous: not aligned.
        assert_eq!(
            settle_window(
                "call Jon (the new hire)",
                "call John (the new higher. Then more)",
                0,
                None
            ),
            SettledObservation::Unresolved
        );
    }

    /// Review finding 3, reproduced: keys 100 ms apart, Enter 100 ms after
    /// the last one, in an app with notifications. The clear is read with
    /// "open the Supab console" as the last text. It used to be judged as a
    /// send, and the learner acted on the half-typed word.
    #[test]
    fn a_quick_send_after_typing_is_not_a_send() {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let pasted = "open the super base console";
        let word = "Supabase";
        let mut state = CaptureTemporalState::new(start, false, pasted);
        state.value_changed(at(100)); // the paste's own notification
        assert_eq!(state.due_action(at(350)), Some(TemporalAction::Read));
        assert_eq!(
            state.observed(at(350), settle_window(pasted, pasted, 0, None)),
            None
        );
        let field = |t: u64| -> String {
            if t < 3_000 {
                pasted.to_string()
            } else if t >= 3_800 {
                String::new()
            } else {
                format!(
                    "open the {} console",
                    &word[..((t - 3_000) / 100 + 1) as usize]
                )
            }
        };
        let mut judged = None;
        for t in (3_000..=4_500u64).step_by(10) {
            if t <= 3_800 && t % 100 == 0 {
                state.value_changed(at(t));
            }
            if state.due_action(at(t)) == Some(TemporalAction::Read) {
                let action = state.observed(at(t), settle_window(pasted, &field(t), 0, None));
                if action.is_some() {
                    judged = Some((action, state.snapshots.last().unwrap().text.clone()));
                    break;
                }
            }
        }
        let (action, text) = judged.expect("the clear is judged");
        assert_eq!(text, "open the Supab console");
        assert_eq!(
            action,
            Some(TemporalAction::Judge {
                close: Close::Unknown,
                then_drop: true
            }),
            "a half-typed word read once is not a sent message"
        );
    }

    /// Select-all and delete, or a cut, empties the field like a send. Mid-
    /// edit, the text had not settled: not final.
    #[test]
    fn wiping_the_field_mid_edit_is_not_a_send() {
        let start = std::time::Instant::now();
        let mut state = CaptureTemporalState::new(start, false, PASTED);
        state.observed(ms(start, 200), edited("we use K daily"));
        state.observed(ms(start, 400), edited("we use Ka daily"));
        assert_eq!(
            state.observed(ms(start, 600), SettledObservation::Cleared),
            Some(TemporalAction::Judge {
                close: Close::Unknown,
                then_drop: true
            })
        );
        // Settled, then changed again and emptied: the text before the
        // clear is not the settled one.
        let mut state = CaptureTemporalState::new(start, false, PASTED);
        state.observed(ms(start, 200), edited("we use Katapult daily"));
        state.observed(ms(start, 400), edited("we use Katapult daily"));
        state.observed(ms(start, 600), edited("we use Katapult dail"));
        assert_eq!(
            state.observed(ms(start, 800), SettledObservation::Cleared),
            Some(TemporalAction::Judge {
                close: Close::Unknown,
                then_drop: true
            })
        );
        // A newer value that could not be aligned resets the count.
        let mut state = CaptureTemporalState::new(start, false, PASTED);
        state.observed(ms(start, 200), edited("we use Katapult daily"));
        state.observed(ms(start, 400), SettledObservation::Unresolved);
        state.observed(ms(start, 600), edited("we use Katapult daily"));
        assert_eq!(
            state.observed(ms(start, 800), SettledObservation::Cleared),
            Some(TemporalAction::Judge {
                close: Close::Unknown,
                then_drop: true
            })
        );
    }

    /// The paste waits 15 ms for a retry only where it can help: not for an
    /// application that already refused the same way twice.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_element_retry_is_skipped_for_an_app_that_never_answers() {
        use accessibility_sys::{kAXErrorCannotComplete, kAXErrorNoValue};
        use macos_impl::{note_element_found, note_no_element, should_retry};
        use std::time::Duration;
        let fast = Duration::from_millis(5);
        let app = "com.example.terminal";
        assert!(should_retry(Some(app), kAXErrorNoValue, fast));
        assert!(
            !should_retry(Some(app), kAXErrorNoValue, Duration::from_millis(40)),
            "a slow first failure is never retried"
        );
        // A waking application answers "cannot complete": never remembered.
        note_no_element(app, kAXErrorCannotComplete, kAXErrorCannotComplete);
        assert!(should_retry(Some(app), kAXErrorCannotComplete, fast));
        // Two different answers: not remembered either.
        note_no_element(app, kAXErrorNoValue, kAXErrorCannotComplete);
        assert!(should_retry(Some(app), kAXErrorNoValue, fast));
        // The same refusal twice: the next paste does not wait.
        note_no_element(app, kAXErrorNoValue, kAXErrorNoValue);
        assert!(!should_retry(Some(app), kAXErrorNoValue, fast));
        assert!(should_retry(Some(app), kAXErrorCannotComplete, fast));
        assert!(should_retry(
            Some("com.example.other"),
            kAXErrorNoValue,
            fast
        ));
        // Once it answers, it gets the retry again.
        note_element_found(app);
        assert!(should_retry(Some(app), kAXErrorNoValue, fast));
    }
}
