//! The learner: evidence in `dictionary.db`, rules in settings.
//!
//! `dictionary.db` keeps evidence only (tables in `dictionary_db.rs`). What
//! applies lives in settings: `word_replacements` and `custom_words`. A pair
//! becomes a rule only by writing it there. The gates in `dictionary` give
//! each sighting a [`Decision`]; this module applies it (learning review,
//! sections 3.3 and 3.4):
//!
//! | Decision | What happens                                                  |
//! | -------- | ------------------------------------------------------------- |
//! | Act      | A rule now, its Custom Word with it, and a "learned" notice.  |
//! | Hold     | Stored as `held`, shown nowhere; acts at a second dictation.  |
//! | HoldAsk  | Stored as `held_ask`, shown nowhere; one question at a second |
//! |          | dictation (`proposed`, listed in Settings until answered).    |
//! | Offer    | History only: `offered`, a one-click line under the entry.    |
//! | Term     | The Custom Word only, no pair.                                |
//!
//! Nothing is visible at a first sighting except a rule that acts at once:
//! a History edit of a term, or a final capture of a name over a phrase no
//! one says. At most one question per dictation. A rejected pair stays
//! rejected. A learned rule that the person puts back is held again, with
//! no question; a rule the person accepted is never demoted. A Custom Word
//! the learner added leaves the bias list after 90 days without use.

use crate::correction_notices::NoticeRequest;
use crate::dictionary::{
    classify_pair, judge, Close, Decision, FromClass, LearnContext, LearnedPair, RuleCheck,
    RunTrace, Source, ToClass, Trajectory, Verdict,
};
use crate::settings::{AppSettings, WordReplacement};
use anyhow::{anyhow, Result};
use log::{info, warn};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use tauri::{AppHandle, Emitter};

/// Emitted after every change. Windows reload their copy of the list and of
/// settings, which the learner may have written.
pub const ENTRIES_CHANGED_EVENT: &str = "dictionary-entries-changed";
/// Sent after a pasted dictation is counted, so the stats line can refresh.
pub const STATS_CHANGED_EVENT: &str = "dictation-stats-changed";

/// How many dictation ids a pair remembers. Two are enough to promote.
const MAX_DICTATIONS: usize = 16;
/// A learned Custom Word unused this long leaves the bias list.
const ARCHIVE_AFTER_SECS: i64 = 90 * 24 * 60 * 60;
/// At most this many questions wait in Settings; another one stays held.
const MAX_WAITING: i64 = 3;
/// A question left unanswered this long expires and never asks again.
const ASK_EXPIRES_SECS: i64 = 30 * 24 * 60 * 60;
/// A held or offered pair not seen again this long is forgotten.
const HOLD_EXPIRES_SECS: i64 = 60 * 24 * 60 * 60;
/// Fuzzy alone asks about a heard word only after this many dictations.
const FUZZY_ASK_AFTER: usize = 3;

/// One learned pair, as the frontend sees it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Type)]
pub struct DictionaryRow {
    pub id: i64,
    /// What was heard (the rule's `from`).
    pub wrong: String,
    /// What it should be (the rule's `to`).
    pub right: String,
    /// The first producer: "history", "capture", "fuzzy", or the source an
    /// older build stored.
    pub source: String,
    /// "proposed", "active", or "rejected".
    pub state: String,
    /// The rule matches `wrong` with its exact casing only.
    pub match_case: bool,
    pub seen_count: i64,
    /// The language of the dictation the pair was first seen in; `None` when
    /// unknown. A rule is scoped to it only on request (or by D5).
    pub language: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Result of learning from one edit.
#[derive(Serialize, Deserialize, Debug, Clone, Default, Type)]
pub struct LearnReport {
    /// Pairs this edit created or made active.
    pub added: Vec<DictionaryRow>,
    /// Pairs that already existed and did not change state.
    pub known: Vec<DictionaryRow>,
}

/// Lowercase and trimmed: how pairs, rules, and Custom Words are compared
/// (the same as the frontend's `sameTerm`).
fn key(s: &str) -> String {
    s.trim().to_lowercase()
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// A stable id for the dictation an edit belongs to: FNV-1a over the text
/// Handy pasted. Two edits of the same paste (History and capture) count as
/// one dictation.
pub fn dictation_id(pasted: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in pasted.trim().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The language learned pairs are tagged with: the transcription's own
/// language when known; otherwise the language of the text, detected with
/// high confidence among the person's spoken languages. Unsure: `""`.
pub(crate) fn learned_language(
    language: Option<&str>,
    original: &str,
    spoken: &[String],
) -> String {
    language
        .map(language_key)
        .filter(|code| !code.is_empty())
        .or_else(|| {
            crate::audio_toolkit::detect_output_language(original, spoken)
                .map(|code| language_key(&code))
        })
        .unwrap_or_default()
}

pub use crate::audio_toolkit::replacements::language_key;

/// Sources whose sightings are the person's own corrections.
fn is_evidence(source: &str) -> bool {
    matches!(source, "history" | "capture")
}

// ---------------------------------------------------------------------------
// Settings: the rules that apply
// ---------------------------------------------------------------------------

/// Two rules for one sound in overlapping languages would fight.
fn languages_overlap(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => language_key(a) == language_key(b),
        _ => true,
    }
}

fn has_rule(settings: &AppSettings, from: &str, to: &str) -> bool {
    let (fk, tk) = (key(from), key(to));
    settings
        .word_replacements
        .iter()
        .any(|rule| key(&rule.from) == fk && key(&rule.to) == tk)
}

#[derive(Debug, PartialEq)]
enum Activation {
    Added,
    AlreadyThere,
    /// Another rule already writes something else for this sound.
    Conflict,
}

fn add_rule(
    settings: &mut AppSettings,
    from: &str,
    to: &str,
    match_case: bool,
    language: Option<String>,
) -> Activation {
    let (fk, tk) = (key(from), key(to));
    let mut same = false;
    for rule in &settings.word_replacements {
        if key(&rule.from) != fk {
            continue;
        }
        if key(&rule.to) == tk {
            same = true;
        } else if languages_overlap(rule.language.as_deref(), language.as_deref()) {
            return Activation::Conflict;
        }
    }
    if same {
        return Activation::AlreadyThere;
    }
    settings.word_replacements.push(WordReplacement {
        from: from.trim().to_string(),
        to: to.trim().to_string(),
        language,
        match_case,
    });
    Activation::Added
}

/// Lets the rule for `from` → `to` match any casing. True when it changed.
fn relax_match_case(settings: &mut AppSettings, from: &str, to: &str) -> bool {
    let (fk, tk) = (key(from), key(to));
    let mut changed = false;
    for rule in &mut settings.word_replacements {
        if rule.match_case && key(&rule.from) == fk && key(&rule.to) == tk {
            rule.match_case = false;
            changed = true;
        }
    }
    changed
}

/// Removes every rule for `from` → `to`. True when one was there.
fn remove_rule(settings: &mut AppSettings, from: &str, to: &str) -> bool {
    let (fk, tk) = (key(from), key(to));
    let before = settings.word_replacements.len();
    settings
        .word_replacements
        .retain(|rule| !(key(&rule.from) == fk && key(&rule.to) == tk));
    settings.word_replacements.len() != before
}

/// Adds `term` to the Custom Words and records that the learner added it.
/// True when settings changed. A word the person already has stays theirs.
fn add_learned_term(
    conn: &Connection,
    settings: &mut AppSettings,
    term: &str,
    now: i64,
) -> Result<bool> {
    let term = term.trim();
    let k = key(term);
    if k.is_empty() || settings.custom_words.iter().any(|word| key(word) == k) {
        return Ok(false);
    }
    settings.custom_words.push(term.to_string());
    conn.execute(
        "INSERT INTO usage (kind, key, label, learned, added_at)
         VALUES ('term', ?1, ?2, 1, ?3)
         ON CONFLICT(kind, key) DO UPDATE SET learned = 1, label = excluded.label,
             added_at = excluded.added_at",
        params![k, term, now],
    )?;
    Ok(true)
}

/// Undoing a learned pair also takes back the Custom Word the learner
/// added for it, unless another rule still writes that word.
fn remove_learned_term(conn: &Connection, settings: &mut AppSettings, term: &str) -> Result<bool> {
    let k = key(term);
    let learned = conn
        .query_row(
            "SELECT learned FROM usage WHERE kind = 'term' AND key = ?1",
            params![k],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some_and(|learned| learned != 0);
    if !learned || settings.word_replacements.iter().any(|r| key(&r.to) == k) {
        return Ok(false);
    }
    conn.execute(
        "DELETE FROM usage WHERE kind = 'term' AND key = ?1",
        params![k],
    )?;
    let before = settings.custom_words.len();
    settings.custom_words.retain(|word| key(word) != k);
    Ok(settings.custom_words.len() != before)
}

// ---------------------------------------------------------------------------
// The learning table
// ---------------------------------------------------------------------------

const SELECT: &str = "SELECT id, from_text, to_text, source, state, match_case, seen_count, \
     language, first_seen, updated_at FROM learning";

fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DictionaryRow> {
    Ok(DictionaryRow {
        id: row.get(0)?,
        wrong: row.get(1)?,
        right: row.get(2)?,
        source: row.get(3)?,
        state: row.get(4)?,
        match_case: row.get::<_, i64>(5)? != 0,
        seen_count: row.get(6)?,
        language: Some(row.get::<_, String>(7)?).filter(|code| !code.is_empty()),
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

pub(crate) fn get_by_id(conn: &Connection, id: i64) -> Result<Option<DictionaryRow>> {
    Ok(conn
        .query_row(&format!("{SELECT} WHERE id = ?1"), params![id], map_row)
        .optional()?)
}

pub(crate) fn get_by_keys(
    conn: &Connection,
    from: &str,
    to: &str,
) -> Result<Option<DictionaryRow>> {
    Ok(conn
        .query_row(
            &format!("{SELECT} WHERE from_key = ?1 AND to_key = ?2"),
            params![key(from), key(to)],
            map_row,
        )
        .optional()?)
}

fn user_owned(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT user_owned FROM learning WHERE id = ?1",
        params![id],
        |row| row.get::<_, i64>(0),
    )? != 0)
}

fn set_state(conn: &Connection, id: i64, state: &str, user_owned: bool, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE learning SET state = ?2, user_owned = ?3, updated_at = ?4 WHERE id = ?1",
        params![id, state, user_owned, now],
    )?;
    Ok(())
}

fn require(conn: &Connection, id: i64) -> Result<DictionaryRow> {
    get_by_id(conn, id)?.ok_or_else(|| anyhow!("entry {id} not found"))
}

/// Every pair, newest change first.
pub(crate) fn list_rows(conn: &Connection) -> Result<Vec<DictionaryRow>> {
    let mut stmt = conn.prepare(&format!("{SELECT} ORDER BY updated_at DESC, id DESC"))?;
    let rows = stmt
        .query_map([], map_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn stored_dictations(conn: &Connection, id: i64) -> Result<Vec<String>> {
    let stored: String = conn.query_row(
        "SELECT dictations FROM learning WHERE id = ?1",
        params![id],
        |row| row.get(0),
    )?;
    Ok(serde_json::from_str(&stored).unwrap_or_default())
}

/// Fuzzy's sightings are stored among a pair's dictations with this prefix,
/// so they never count as the person's own.
const FUZZY_PREFIX: &str = "f:";

/// How many of `ids` are the person's dictations and how many are fuzzy's.
fn dictation_counts(ids: &[String]) -> (usize, usize) {
    let fuzzy = ids.iter().filter(|id| id.starts_with(FUZZY_PREFIX)).count();
    (ids.len() - fuzzy, fuzzy)
}

/// Records one sighting. Returns the row and whether it is new. A new row
/// starts in `state`. The person's corrections (History, capture) count as
/// dictations; fuzzy's count apart, with [`FUZZY_PREFIX`].
#[allow(clippy::too_many_arguments)]
fn record_sighting(
    conn: &Connection,
    pair: &LearnedPair,
    source: &str,
    dictation: &str,
    language: &str,
    state: &str,
    now: i64,
) -> Result<(DictionaryRow, bool)> {
    let evidence: Vec<String> = if is_evidence(source) {
        vec![dictation.to_string()]
    } else {
        vec![format!("{FUZZY_PREFIX}{dictation}")]
    };
    if let Some(existing) = get_by_keys(conn, &pair.from, &pair.to)? {
        let mut ids = stored_dictations(conn, existing.id)?;
        for id in evidence {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        if ids.len() > MAX_DICTATIONS {
            ids.drain(..ids.len() - MAX_DICTATIONS);
        }
        // A sighting with the heard form in another casing ("catapult" after
        // "Catapult") shows the rule must match either: drop `match_case`.
        let match_case = existing.match_case && pair.match_case && existing.wrong == pair.from;
        // A question's age counts from when it was asked, so a sighting
        // leaves `updated_at` alone while it waits.
        conn.execute(
            "UPDATE learning SET seen_count = seen_count + 1, dictations = ?2,
                 match_case = ?4, last_seen = ?3,
                 updated_at = CASE WHEN state = 'proposed' THEN updated_at ELSE ?3 END
             WHERE id = ?1",
            params![existing.id, serde_json::to_string(&ids)?, now, match_case],
        )?;
        return Ok((require(conn, existing.id)?, false));
    }
    conn.execute(
        "INSERT INTO learning
           (from_text, to_text, from_key, to_key, state, source, match_case, language,
            user_owned, seen_count, dictations, first_seen, last_seen, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 1, ?9, ?10, ?10, ?10)",
        params![
            pair.from,
            pair.to,
            key(&pair.from),
            key(&pair.to),
            state,
            source,
            pair.match_case,
            language,
            serde_json::to_string(&evidence)?,
            now,
        ],
    )?;
    let row = get_by_keys(conn, &pair.from, &pair.to)?
        .ok_or_else(|| anyhow!("row missing after insert"))?;
    Ok((row, true))
}

// ---------------------------------------------------------------------------
// The learner, without I/O beyond the connection and a settings value
// ---------------------------------------------------------------------------

/// What one call changed, for the caller to publish.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    pub report: LearnReport,
    pub notices: Vec<NoticeRequest>,
    /// Settings were changed and must be written.
    pub settings_changed: bool,
    /// Classified pairs the learner set aside before recording, with a
    /// machine reason. Read only by the correction lab.
    pub set_aside: Vec<(LearnedPair, &'static str)>,
    /// Every `(rule output, heard form)` the edit put back.
    pub reverted: Vec<(String, String)>,
    /// The language the edit's pairs were tagged with (`""`: unknown).
    pub language: String,
    /// Every changed run of the edit and each gate and decision step it
    /// went through. Read only by the correction lab.
    pub traces: Vec<RunTrace>,
    /// The rules on the whole observation (capture only). Read only by the
    /// correction lab.
    pub rules: Vec<RuleCheck>,
}

/// How a confirmation scopes its rule.
#[derive(Debug, Clone, PartialEq)]
pub enum Scope {
    /// Every language ("Always replace").
    Everywhere,
    /// One language ("Always in <language>").
    Language(String),
    /// D5: the pair's language when its `from` is a common word in another
    /// spoken language, otherwise every language. Used by Settings, which
    /// shows the pair's language on the suggestion.
    Default,
}

/// Learns from one edit: demotes learned rules the edit put back, then
/// records and judges each classified pair by its source's trust. `close`
/// says how the edit was read: only a final read lets capture act at once.
#[allow(clippy::too_many_arguments)]
pub(crate) fn observe_edit(
    conn: &Connection,
    settings: &mut AppSettings,
    original: &str,
    corrected: &str,
    source: &str,
    language: Option<&str>,
    close: Close,
    now: i64,
) -> Result<Outcome> {
    let dictation = dictation_id(original);
    observe_edit_as(
        conn, settings, original, corrected, source, language, close, &dictation, now,
    )
}

/// [`observe_edit`] with the dictation id given. The correction lab uses
/// it so the same text can count as a second dictation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn observe_edit_as(
    conn: &Connection,
    settings: &mut AppSettings,
    original: &str,
    corrected: &str,
    source: &str,
    language: Option<&str>,
    close: Close,
    dictation: &str,
    now: i64,
) -> Result<Outcome> {
    observe_reading(
        conn, settings, original, corrected, None, source, language, close, dictation, now,
    )
}

/// Learns from what capture read of one paste: the snapshots it kept and
/// how the anchor closed. The last snapshot is the text judged.
#[allow(clippy::too_many_arguments)]
pub(crate) fn observe_capture(
    conn: &Connection,
    settings: &mut AppSettings,
    original: &str,
    trajectory: &Trajectory,
    language: Option<&str>,
    close: Close,
    dictation: &str,
    now: i64,
) -> Result<Outcome> {
    let corrected = trajectory
        .snapshots
        .last()
        .map_or(original, |snap| snap.text.as_str());
    observe_reading(
        conn,
        settings,
        original,
        corrected,
        Some(trajectory),
        "capture",
        language,
        close,
        dictation,
        now,
    )
}

/// The one learning path: [`judge`] the observation (pure), then apply its
/// decisions to the store and the settings.
#[allow(clippy::too_many_arguments)]
fn observe_reading(
    conn: &Connection,
    settings: &mut AppSettings,
    original: &str,
    corrected: &str,
    trajectory: Option<&Trajectory>,
    source: &str,
    language: Option<&str>,
    close: Close,
    dictation: &str,
    now: i64,
) -> Result<Outcome> {
    expire_waiting(conn, now)?;
    let mut outcome = Outcome::default();
    let spoken = settings.spoken_languages.clone();
    let custom_words = settings.custom_words.clone();
    let language = learned_language(language, original, &spoken);
    outcome.language = language.clone();
    let kind = Source::parse(source).ok_or_else(|| anyhow!("unknown source {source:?}"))?;
    let ctx = LearnContext {
        spoken: &spoken,
        language: Some(language.as_str()).filter(|code| !code.is_empty()),
        custom_words: &custom_words,
        source: kind,
        close: match kind {
            Source::History => Close::Saved,
            _ => close,
        },
    };
    let judgement = judge(original, corrected, trajectory, &ctx);
    let corrected = judgement.corrected.as_str();

    // A rule's output changed back to what was heard is evidence against
    // the rule, never a new pair to learn the other way round.
    let reverted = if is_evidence(source) {
        demote_reverted(conn, settings, original, corrected, now, &mut outcome)?
    } else {
        Vec::new()
    };
    // The same for the sound tier: a word it wrote, put back, is evidence
    // against that surface for that term. Read before this edit's forms are
    // stored, so a missed correction is scored as the tier saw it.
    let sound = if is_evidence(source) {
        Some(SoundFeedback::read(
            conn, settings, original, corrected, dictation,
        )?)
    } else {
        None
    };

    count(conn, now, &format!("judged_{source}"), 1)?;
    if kind == Source::Capture {
        count(conn, now, &format!("close_{}", ctx.close.code()), 1)?;
    }
    let mut pairs = Vec::new();
    outcome.traces = judgement.traces;
    outcome.rules = judgement.rules;
    for trace in &outcome.traces {
        match &trace.pair {
            Some(pair) => {
                // Each rule on the whole reading that held an act back.
                for step in &trace.steps {
                    if step.reason == "hold_at_most" && step.gate != "decision" {
                        count(conn, now, &format!("capped_{}", step.gate), 1)?;
                    }
                }
                pairs.push(pair.clone());
            }
            None => {
                // Pure insertions and deletions are edits, not corrections:
                // no drop to count.
                let failed = trace.steps.iter().rev().find(|step| !step.passed);
                if let Some(step) = failed.filter(|step| step.gate != "diff") {
                    count(conn, now, &format!("drop_{}", step.reason), 1)?;
                }
            }
        }
    }
    let set_aside = &mut outcome.set_aside;
    pairs.retain(|pair| {
        let (from, to) = (key(&pair.from), key(&pair.to));
        let undoes_a_rule = settings
            .word_replacements
            .iter()
            .any(|rule| key(&rule.to) == from && key(&rule.from) == to);
        let undoes_a_demoted_rule = reverted
            .iter()
            .any(|(before, after)| key(before) == from && key(after) == to);
        let undoes_sound = sound.as_ref().is_some_and(|sound| {
            sound
                .reverts
                .iter()
                .any(|(term, surface)| key(term) == from && key(surface) == to)
        });
        if undoes_a_rule {
            set_aside.push((pair.clone(), "undoes_rule"));
        } else if undoes_a_demoted_rule {
            set_aside.push((pair.clone(), "undoes_demoted_rule"));
        } else if undoes_sound {
            set_aside.push((pair.clone(), "undoes_sound"));
        }
        !undoes_a_rule && !undoes_a_demoted_rule && !undoes_sound
    });
    for (_, why) in &outcome.set_aside {
        count(conn, now, &format!("drop_{why}"), 1)?;
    }
    outcome.reverted = reverted.clone();
    #[cfg(debug_assertions)]
    log::debug!(
        "dictionary: learn ({source}, language {language:?}) pairs={:?}",
        pairs
            .iter()
            .map(|p| format!("{} -> {} {:?}", p.from, p.to, p.verdict))
            .collect::<Vec<_>>()
    );

    // The live metric counts the person's corrections, not fuzzy's guesses.
    if is_evidence(source) && (!pairs.is_empty() || !reverted.is_empty()) {
        add_corrections(conn, now, 1)?;
    }

    if let Some(sound) = &sound {
        sound.apply(conn, settings, &pairs, corrected, ctx.close, now)?;
        // Evidence accrues per term: every heard form a term-like fix came
        // from, whatever its spelling, before the pairs are judged.
        for pair in &pairs {
            if pair.to_class.is_term() {
                note_form(conn, &pair.to, &pair.from, &spoken, dictation, now)?;
            }
        }
    }

    for pair in &pairs {
        observe_pair(
            conn,
            settings,
            pair,
            source,
            dictation,
            &language,
            now,
            &mut outcome,
        )?;
    }
    count_notices(conn, now, &outcome)?;
    Ok(outcome)
}

#[path = "dictionary_store_sound.rs"]
mod sound_evidence;
pub(crate) use sound_evidence::{load_sound_state, record_sound_applied, term_dictations};
use sound_evidence::{note_form, SoundFeedback};

/// Counts the questions and the rules learned without a click that one call
/// raised.
fn count_notices(conn: &Connection, now: i64, outcome: &Outcome) -> Result<()> {
    use crate::correction_notices::CorrectionNoticeKind;
    let of = |kind| outcome.notices.iter().filter(|n| n.kind == kind).count() as i64;
    count(conn, now, "ask_shown", of(CorrectionNoticeKind::Ask))?;
    count(conn, now, "learned_auto", of(CorrectionNoticeKind::Learned))?;
    Ok(())
}

/// States of a pair that the person never sees: a hold waits for a second
/// dictation, an offer for a click in History.
pub(crate) const HELD: &str = "held";
pub(crate) const HELD_ASK: &str = "held_ask";
pub(crate) const OFFERED: &str = "offered";
/// A question nobody answered in [`ASK_EXPIRES_SECS`]: it never asks again.
pub(crate) const EXPIRED: &str = "expired";

/// Expires questions left unanswered for 30 days and forgets held or
/// offered pairs not seen for 60 (review section 4.1: at most 3 waiting,
/// each at most 30 days). Returns `(expired, forgotten)`.
pub(crate) fn expire_waiting(conn: &Connection, now: i64) -> Result<(usize, usize)> {
    let expired = conn.execute(
        "UPDATE learning SET state = ?1, updated_at = ?2
         WHERE state = 'proposed' AND updated_at < ?3",
        params![EXPIRED, now, now - ASK_EXPIRES_SECS],
    )?;
    count(conn, now, "ask_expired", expired as i64)?;
    let forgotten = conn.execute(
        "DELETE FROM learning WHERE state IN (?1, ?2, ?3) AND last_seen < ?4",
        params![HELD, HELD_ASK, OFFERED, now - HOLD_EXPIRES_SECS],
    )?;
    Ok((expired, forgotten))
}

/// What a sighting does to a pair that is neither active nor answered.
#[derive(Debug, PartialEq)]
enum Step {
    Activate,
    Ask,
    Hold,
    Offer,
}

/// Applies the decision table to one sighting (review sections 3.3, 3.4):
/// nothing shows at a first sighting except a rule that acts at once; a
/// held pair acts, or asks once, when a second dictation shows it.
#[allow(clippy::too_many_arguments)]
fn observe_pair(
    conn: &Connection,
    settings: &mut AppSettings,
    pair: &LearnedPair,
    source: &str,
    dictation: &str,
    language: &str,
    now: i64,
    outcome: &mut Outcome,
) -> Result<()> {
    let explicit = source == "history";
    match pair.decision {
        Decision::Term => {
            if add_learned_term(conn, settings, &pair.to, now)? {
                outcome.settings_changed = true;
            }
            return Ok(());
        }
        Decision::Drop => return Ok(()),
        _ => {}
    }
    let first_state = match pair.decision {
        Decision::HoldAsk => HELD_ASK,
        Decision::Offer => OFFERED,
        _ => HELD,
    };
    let (row, is_new) = record_sighting(conn, pair, source, dictation, language, first_state, now)?;
    let report = |outcome: &mut Outcome, row: DictionaryRow| {
        if is_new {
            outcome.report.added.push(row);
        } else {
            outcome.report.known.push(row);
        }
    };
    match row.state.as_str() {
        "rejected" => {
            outcome.report.known.push(row);
            return Ok(());
        }
        // Left to expire: as good as a no, unless the person now fixes the
        // term by hand in History.
        EXPIRED if !(explicit && pair.decision == Decision::Act) => {
            outcome.report.known.push(row);
            return Ok(());
        }
        "active" => {
            if !has_rule(settings, &row.wrong, &row.right) {
                // The person deleted the rule in Settings: that is an answer.
                set_state(conn, row.id, "rejected", true, now)?;
            } else if !row.match_case && relax_match_case(settings, &row.wrong, &row.right) {
                outcome.settings_changed = true;
            }
            outcome.report.known.push(require(conn, row.id)?);
            return Ok(());
        }
        // A question already waits. Only an explicit edit of a term answers
        // it; anything else leaves it as it is.
        "proposed" if !(explicit && pair.decision == Decision::Act) => {
            outcome.report.known.push(row);
            return Ok(());
        }
        HELD | HELD_ASK | OFFERED if !is_new && is_evidence(source) => {
            count(conn, now, "repeat_correction", 1)?;
        }
        _ => {}
    }

    let (person, fuzzy) = dictation_counts(&stored_dictations(conn, row.id)?);
    // A term the person wrote over a non-word or a phrase in two dictations
    // repeats, whatever the model wrote each time ("JFE", then "JFR"): the
    // evidence is the term's, not the exact pair's.
    let term_repeated = is_evidence(source)
        && pair.to_class.is_term()
        && matches!(pair.from_class, FromClass::NotAWord | FromClass::Phrase)
        && term_dictations(conn, &pair.to)? >= 2;
    // A second dictation shows the fix: the person's own twice, or the
    // person's once and fuzzy's guess once.
    let pair_repeated = person >= 2 || (person >= 1 && fuzzy >= 1);
    let repeated = pair_repeated || term_repeated;
    if term_repeated && !pair_repeated && pair.decision != Decision::Act {
        count(conn, now, "term_repeat", 1)?;
    }
    let asks_on_repeat = row.state == HELD_ASK || pair.decision == Decision::HoldAsk;
    let step = match pair.decision {
        Decision::Act => Step::Activate,
        Decision::Offer => Step::Offer,
        // Fuzzy alone: a guess about a word people say asks once after three
        // dictations; nothing else it sees acts or asks by itself.
        _ if person == 0 => {
            if pair.from_class == FromClass::RealWord && fuzzy >= FUZZY_ASK_AFTER {
                Step::Ask
            } else {
                Step::Hold
            }
        }
        _ if repeated && asks_on_repeat => Step::Ask,
        _ if repeated => Step::Activate,
        _ => Step::Hold,
    };
    match step {
        Step::Offer => {
            // A pair held from capture or fuzzy that the person now fixes in
            // History becomes that entry's one-click offer.
            if row.state != OFFERED {
                set_state(conn, row.id, OFFERED, false, now)?;
            }
            count(conn, now, "offer", 1)?;
            report(outcome, require(conn, row.id)?);
        }
        Step::Hold => {
            if row.state == HELD && pair.decision == Decision::HoldAsk {
                set_state(conn, row.id, HELD_ASK, false, now)?;
            }
            count(conn, now, "hold", 1)?;
            report(outcome, require(conn, row.id)?);
        }
        Step::Ask => ask_once(conn, pair, row, is_new, now, outcome)?,
        Step::Activate => {
            let language = crate::dictionary::scope_language(
                &row.wrong,
                &settings.spoken_languages,
                row.language.as_deref(),
            );
            match add_rule(settings, &row.wrong, &row.right, row.match_case, language) {
                // Another rule owns this sound. Only the person may replace
                // it: offer it in History, ask about a repeat, else hold.
                Activation::Conflict if explicit => {
                    if row.state != "proposed" {
                        set_state(conn, row.id, OFFERED, false, now)?;
                    }
                    count(conn, now, "offer", 1)?;
                    report(outcome, require(conn, row.id)?);
                }
                Activation::Conflict if repeated => {
                    ask_once(conn, pair, row, is_new, now, outcome)?;
                }
                Activation::Conflict => {
                    set_state(conn, row.id, HELD_ASK, false, now)?;
                    count(conn, now, "hold", 1)?;
                    report(outcome, require(conn, row.id)?);
                }
                activation => {
                    if activation == Activation::Added {
                        outcome.settings_changed = true;
                    }
                    // The Custom Word comes with the rule, never before it.
                    if pair.to_class == ToClass::Name
                        && add_learned_term(conn, settings, &row.right, now)?
                    {
                        outcome.settings_changed = true;
                    }
                    set_state(conn, row.id, "active", false, now)?;
                    let row = require(conn, row.id)?;
                    outcome.notices.push(NoticeRequest::learned(row.clone()));
                    report(outcome, row);
                }
            }
        }
    }
    Ok(())
}

/// Raises the pair's one question, unless this call already raised one (at
/// most one question per dictation) or [`MAX_WAITING`] questions already
/// wait. A question that must wait stays held and asks at its next
/// sighting.
fn ask_once(
    conn: &Connection,
    pair: &LearnedPair,
    row: DictionaryRow,
    is_new: bool,
    now: i64,
    outcome: &mut Outcome,
) -> Result<()> {
    use crate::correction_notices::CorrectionNoticeKind;
    let asked = outcome
        .notices
        .iter()
        .any(|n| n.kind == CorrectionNoticeKind::Ask);
    let waiting: i64 = conn.query_row(
        "SELECT COUNT(*) FROM learning WHERE state = 'proposed'",
        [],
        |r| r.get(0),
    )?;
    let asked = asked || waiting >= MAX_WAITING;
    let state = if asked { HELD_ASK } else { "proposed" };
    set_state(conn, row.id, state, false, now)?;
    let row = require(conn, row.id)?;
    if asked {
        count(conn, now, "ask_deferred", 1)?;
    } else {
        let guard = match &pair.verdict {
            Verdict::Ask { guard_language } => guard_language.clone(),
            _ => None,
        };
        outcome.notices.push(NoticeRequest::ask(row.clone(), guard));
    }
    if is_new {
        outcome.report.added.push(row);
    } else {
        outcome.report.known.push(row);
    }
    Ok(())
}

/// Demotes each active learned rule whose output the edit changed back to
/// what was heard: the rule and its learned Custom Word leave settings and
/// the pair is held again from scratch, with no question. A rule the person
/// accepted, or typed in Settings, stays. Returns every reverted `(rule
/// output, heard form)`.
fn demote_reverted(
    conn: &Connection,
    settings: &mut AppSettings,
    original: &str,
    corrected: &str,
    now: i64,
    outcome: &mut Outcome,
) -> Result<Vec<(String, String)>> {
    let mut reverted = Vec::new();
    for (before, after) in crate::dictionary::changed_pairs(original, corrected) {
        let rule = settings
            .word_replacements
            .iter()
            .find(|rule| key(&rule.to) == key(&before) && key(&rule.from) == key(&after))
            .cloned();
        let Some(rule) = rule else {
            continue;
        };
        reverted.push((before.clone(), after.clone()));
        let Some(row) = get_by_keys(conn, &rule.from, &rule.to)? else {
            continue; // typed in Settings by the person
        };
        if row.state != "active" || user_owned(conn, row.id)? {
            continue;
        }
        if remove_rule(settings, &rule.from, &rule.to) {
            outcome.settings_changed = true;
        }
        outcome.settings_changed |= remove_learned_term(conn, settings, &rule.to)?;
        set_state(conn, row.id, HELD, false, now)?;
        // Only new dictations may bring it back.
        conn.execute(
            "UPDATE learning SET dictations = '[]' WHERE id = ?1",
            params![row.id],
        )?;
        count(conn, now, "demoted", 1)?;
        let row = require(conn, row.id)?;
        info!("dictionary: a learned rule was put back by the person; it is held again");
        // Reported as known, so History offers to approve it again and
        // capture closes the anchor.
        outcome.report.known.push(row);
    }
    Ok(reverted)
}

/// Accepts a pair: its rule goes into settings with `scope`, replacing any
/// rule that wrote something else for the same sound, and the pair becomes
/// the person's, never demoted.
pub(crate) fn confirm(
    conn: &Connection,
    settings: &mut AppSettings,
    id: i64,
    scope: Scope,
    now: i64,
) -> Result<Outcome> {
    let row = require(conn, id)?;
    if row.state == "proposed" {
        count(conn, now, "ask_accepted", 1)?;
    }
    let language = match scope {
        Scope::Everywhere => None,
        Scope::Language(code) => Some(language_key(&code)).filter(|code| !code.is_empty()),
        Scope::Default => crate::dictionary::scope_language(
            &row.wrong,
            &settings.spoken_languages,
            row.language.as_deref(),
        ),
    };
    let mut outcome = Outcome::default();
    if add_rule(
        settings,
        &row.wrong,
        &row.right,
        row.match_case,
        language.clone(),
    ) == Activation::Conflict
    {
        let fk = key(&row.wrong);
        let replaced: Vec<WordReplacement> = settings
            .word_replacements
            .iter()
            .filter(|rule| {
                key(&rule.from) == fk
                    && languages_overlap(rule.language.as_deref(), language.as_deref())
            })
            .cloned()
            .collect();
        for rule in &replaced {
            remove_rule(settings, &rule.from, &rule.to);
            if let Some(other) = get_by_keys(conn, &rule.from, &rule.to)? {
                if other.state == "active" {
                    set_state(conn, other.id, "proposed", false, now)?;
                }
            }
        }
        add_rule(settings, &row.wrong, &row.right, row.match_case, language);
    }
    if crate::dictionary::is_namey(&row.right, false) {
        add_learned_term(conn, settings, &row.right, now)?;
    }
    outcome.settings_changed = true;
    set_state(conn, id, "active", true, now)?;
    outcome.report.added.push(require(conn, id)?);
    Ok(outcome)
}

/// Rejects a pair for good. An active pair's rule leaves settings, with the
/// Custom Word the learner added for it (Undo).
pub(crate) fn reject(
    conn: &Connection,
    settings: &mut AppSettings,
    id: i64,
    now: i64,
) -> Result<Outcome> {
    let row = require(conn, id)?;
    let mut outcome = Outcome::default();
    match row.state.as_str() {
        "proposed" => count(conn, now, "ask_rejected", 1)?,
        "active" if !user_owned(conn, id)? => count(conn, now, "learned_undone", 1)?,
        _ => {}
    }
    if row.state == "active" {
        outcome.settings_changed |= remove_rule(settings, &row.wrong, &row.right);
        outcome.settings_changed |= remove_learned_term(conn, settings, &row.right)?;
    }
    set_state(conn, id, "rejected", true, now)?;
    outcome.report.known.push(require(conn, id)?);
    Ok(outcome)
}

/// One row of the old `dictionary` table.
type OldRow = (String, String, String, String, bool, i64, String, i64);

/// Carries the rows of the old `dictionary` table into `learning`, once.
/// Active rows (already copied into settings by `dictionary_import`) become
/// the person's pairs; disabled and rejected rows stay rejected; proposed
/// rows pass the gates again, and the noise among them is dropped. The old
/// table is only read.
pub(crate) fn carry_over_old_rows(conn: &Connection, spoken: &[String], now: i64) -> Result<usize> {
    let has_old: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'dictionary')",
        [],
        |row| row.get(0),
    )?;
    if !has_old {
        return Ok(0);
    }
    let mut stmt = conn.prepare(
        "SELECT wrong, right, source, state, enabled, seen_count, language, created_at
         FROM dictionary WHERE app_id = '' ORDER BY id",
    )?;
    let old = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get::<_, i64>(4)? != 0,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<OldRow>>>()?;
    let mut carried = 0;
    for (wrong, right, source, state, enabled, seen, language, created) in old {
        let (wrong, right) = (wrong.trim(), right.trim());
        if wrong.is_empty() || right.is_empty() {
            continue;
        }
        let (state, user_owned, match_case) = match (state.as_str(), enabled) {
            ("active", true) => ("active", true, false),
            ("proposed", _) => {
                // An old suggestion is no repeat: it is judged as one capture
                // that may be mid-edit, so it is held or dropped, never shown.
                let ctx = LearnContext {
                    spoken,
                    language: Some(language.as_str()).filter(|code| !code.is_empty()),
                    source: Source::Capture,
                    close: Close::Unknown,
                    ..Default::default()
                };
                match classify_pair(wrong, right, &ctx).map(|pair| (pair.decision, pair)) {
                    Some((Decision::Hold, pair)) => (HELD, false, pair.match_case),
                    Some((Decision::HoldAsk, pair)) => (HELD_ASK, false, pair.match_case),
                    _ => continue,
                }
            }
            _ => ("rejected", true, false),
        };
        carried += conn.execute(
            "INSERT OR IGNORE INTO learning
               (from_text, to_text, from_key, to_key, state, source, match_case, language,
                user_owned, seen_count, dictations, first_seen, last_seen, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, '[]', ?11, ?11, ?12)",
            params![
                wrong,
                right,
                key(wrong),
                key(right),
                state,
                source,
                match_case,
                language,
                user_owned,
                seen,
                created,
                now,
            ],
        )?;
    }
    Ok(carried)
}

// ---------------------------------------------------------------------------
// Usage snapshot: read on the transcription path
// ---------------------------------------------------------------------------

/// What the transcription path needs to know about term use, read without
/// touching the database.
#[derive(Debug, Default)]
pub struct UsageSnapshot {
    /// Last time each term was seen in pasted text, by [`key`].
    last_seen: HashMap<String, i64>,
    /// Learned terms unused for 90 days: they leave the bias list.
    archived: HashSet<String>,
}

impl UsageSnapshot {
    pub fn last_seen(&self, term: &str) -> Option<i64> {
        self.last_seen.get(&key(term)).copied()
    }

    pub fn is_archived(&self, term: &str) -> bool {
        self.archived.contains(&key(term))
    }
}

static USAGE: OnceLock<RwLock<Arc<UsageSnapshot>>> = OnceLock::new();

fn usage_cell() -> &'static RwLock<Arc<UsageSnapshot>> {
    USAGE.get_or_init(|| RwLock::new(Arc::new(UsageSnapshot::default())))
}

/// The current usage snapshot. One `Arc` clone.
pub fn usage_snapshot() -> Arc<UsageSnapshot> {
    match usage_cell().read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn load_usage_snapshot(conn: &Connection, now: i64) -> Result<UsageSnapshot> {
    let mut stmt =
        conn.prepare("SELECT key, last_seen, learned, added_at FROM usage WHERE kind = 'term'")?;
    let mut snapshot = UsageSnapshot::default();
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<i64>>(1)?,
            row.get::<_, i64>(2)? != 0,
            row.get::<_, i64>(3)?,
        ))
    })?;
    for row in rows {
        let (term, last_seen, learned, added_at) = row?;
        if let Some(seen) = last_seen {
            snapshot.last_seen.insert(term.clone(), seen);
        }
        if learned && last_seen.unwrap_or(0).max(added_at) < now - ARCHIVE_AFTER_SECS {
            snapshot.archived.insert(term);
        }
    }
    Ok(snapshot)
}

// ---------------------------------------------------------------------------
// Usage: what each dictation used, counted after the paste
// ---------------------------------------------------------------------------

/// What the exact tier did since the current dictation started. The
/// transcription path only appends; the paste thread drains it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Applied {
    /// Each replacement that fired, as `(from, to)`, once per firing.
    pub rules: Vec<(String, String)>,
    /// What each change wrote, Custom Words included; "" for a deletion.
    pub fixes: Vec<String>,
    /// Each change of the sound tier, as `(term, heard)`.
    pub sound: Vec<(String, String)>,
}

static APPLIED: Mutex<Applied> = Mutex::new(Applied {
    rules: Vec::new(),
    fixes: Vec::new(),
    sound: Vec::new(),
});
/// A runaway loop must not grow the buffer without bound.
const MAX_APPLIED: usize = 512;

/// Notes what the exact tier just did. Cheap: no I/O.
pub fn note_applied(rules: Vec<(String, String)>, fixes: Vec<String>) {
    if rules.is_empty() && fixes.is_empty() {
        return;
    }
    if let Ok(mut buffer) = APPLIED.lock() {
        let room = MAX_APPLIED.saturating_sub(buffer.rules.len());
        buffer.rules.extend(rules.into_iter().take(room));
        let room = MAX_APPLIED.saturating_sub(buffer.fixes.len());
        buffer.fixes.extend(fixes.into_iter().take(room));
    }
}

/// Notes what the sound tier just did: each hit, and what it wrote (counted
/// with the exact tier's fixes). Cheap: no I/O.
pub fn note_sound(hits: Vec<crate::dictionary_sound::SoundHit>, wrote: Vec<String>) {
    if hits.is_empty() {
        return;
    }
    if let Ok(mut buffer) = APPLIED.lock() {
        let room = MAX_APPLIED.saturating_sub(buffer.sound.len());
        buffer
            .sound
            .extend(hits.into_iter().take(room).map(|hit| (hit.term, hit.heard)));
        let room = MAX_APPLIED.saturating_sub(buffer.fixes.len());
        buffer.fixes.extend(wrote.into_iter().take(room));
    }
}

/// Drains what was noted since the last drain.
pub fn take_applied() -> Applied {
    APPLIED
        .lock()
        .map(|mut buffer| std::mem::take(&mut *buffer))
        .unwrap_or_default()
}

/// How many of the exact tier's changes (`fixes`, what each wrote) are
/// still in the pasted `text`. A word an LLM undid and the second pass
/// fixed again counts once; a word the LLM dropped counts not at all.
/// Deletions can't be seen in the text, so each counts.
pub(crate) fn words_fixed(text: &str, fixes: &[String]) -> i64 {
    let lower = text.to_lowercase();
    let mut seen: Vec<(String, i64)> = Vec::new();
    for wrote in fixes {
        let wrote = wrote.trim().to_lowercase();
        match seen.iter_mut().find(|(w, _)| *w == wrote) {
            Some((_, n)) => *n += 1,
            None => seen.push((wrote, 1)),
        }
    }
    seen.into_iter()
        .map(|(wrote, n)| {
            if wrote.is_empty() {
                n
            } else {
                n.min(count_term(&lower, &wrote))
            }
        })
        .sum()
}

/// The local day of a Unix time, as `YYYY-MM-DD`.
fn local_day(at: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(at, 0)
        .single()
        .map(|time| time.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// True when `term` occurs in `text` as whole words, ignoring case.
fn contains_term(text_lower: &str, term: &str) -> bool {
    count_term(text_lower, &term.trim().to_lowercase()) > 0
}

/// How often `term_lower` occurs in `text_lower` as whole words.
fn count_term(text_lower: &str, term_lower: &str) -> i64 {
    if term_lower.is_empty() {
        return 0;
    }
    let is_word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    text_lower
        .match_indices(term_lower)
        .filter(|(at, found)| {
            !is_word(text_lower[..*at].chars().next_back())
                && !is_word(text_lower[at + found.len()..].chars().next())
        })
        .count() as i64
}

fn add_corrections(conn: &Connection, now: i64, count: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO usage_daily (day, corrections) VALUES (?1, ?2)
         ON CONFLICT(day) DO UPDATE SET corrections = corrections + excluded.corrections",
        params![local_day(now), count],
    )?;
    Ok(())
}

/// Adds `n` to the counter `name` for the local day of `now`. Counters hold
/// no text: `name` is a fixed machine code such as `ask_shown`.
pub(crate) fn count(conn: &Connection, now: i64, name: &str, n: i64) -> Result<()> {
    if n == 0 {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO counters (day, name, n) VALUES (?1, ?2, ?3)
         ON CONFLICT(day, name) DO UPDATE SET n = n + excluded.n",
        params![local_day(now), name, n],
    )?;
    Ok(())
}

/// Counts one pasted dictation: its words, the Custom Words in it, the
/// replacements that fired (each pair once per dictation), and the words
/// the exact tier fixed (counter `words_fixed`).
pub(crate) fn record_usage(
    conn: &Connection,
    custom_words: &[String],
    text: &str,
    applied: &[(String, String)],
    fixes: &[String],
    now: i64,
) -> Result<()> {
    count(conn, now, "words_fixed", words_fixed(text, fixes))?;
    let words = text.split_whitespace().count() as i64;
    let mut rules: Vec<(String, String)> = Vec::new();
    for (from, to) in applied {
        if !rules
            .iter()
            .any(|(f, t)| key(f) == key(from) && key(t) == key(to))
        {
            rules.push((from.clone(), to.clone()));
        }
    }
    conn.execute(
        "INSERT INTO usage_daily (day, dictations, words, rules_applied) VALUES (?1, 1, ?2, ?3)
         ON CONFLICT(day) DO UPDATE SET dictations = dictations + 1,
             words = words + excluded.words,
             rules_applied = rules_applied + excluded.rules_applied",
        params![local_day(now), words, rules.len() as i64],
    )?;
    let lower = text.to_lowercase();
    for term in custom_words {
        if !contains_term(&lower, term) {
            continue;
        }
        conn.execute(
            "INSERT INTO usage (kind, key, label, count, last_seen, added_at)
             VALUES ('term', ?1, ?2, 1, ?3, ?3)
             ON CONFLICT(kind, key) DO UPDATE SET count = count + 1, last_seen = excluded.last_seen",
            params![key(term), term.trim(), now],
        )?;
    }
    for (from, to) in &rules {
        conn.execute(
            "INSERT INTO usage (kind, key, label, count, last_seen, added_at)
             VALUES ('rule', ?1, ?2, 1, ?3, ?3)
             ON CONFLICT(kind, key) DO UPDATE SET count = count + 1, last_seen = excluded.last_seen",
            params![
                format!("{}\u{1f}{}", key(from), key(to)),
                format!("{} → {}", from.trim(), to.trim()),
                now
            ],
        )?;
    }
    Ok(())
}

/// How often one term or rule was used.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Type)]
pub struct UsageCount {
    /// The term, or the rule as "from → to".
    pub label: String,
    /// For a rule: its `from` and `to`, lowercase. `None` for a term.
    pub rule: Option<(String, String)>,
    pub count: i64,
    pub last_seen: Option<i64>,
    /// A Custom Word the learner added.
    pub learned: bool,
    /// A learned word unused for 90 days, left out of the bias list.
    pub archived: bool,
}

/// One local day of dictation, for the live metric.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Type)]
pub struct DayUsage {
    /// `YYYY-MM-DD`, local time.
    pub day: String,
    pub dictations: i64,
    pub words: i64,
    pub rules_applied: i64,
    /// Edits the learner saw (History and capture).
    pub corrections: i64,
}

/// One learner counter on one local day.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Type)]
pub struct DayCounter {
    /// `YYYY-MM-DD`, local time.
    pub day: String,
    /// Machine code, e.g. "ask_shown", "hold", "drop_cut_start".
    pub name: String,
    pub n: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Type)]
pub struct UsageReport {
    pub entries: Vec<UsageCount>,
    /// The last 30 days with any activity, newest first.
    pub days: Vec<DayUsage>,
    /// Learner counters of the last 30 days, newest day first.
    pub counters: Vec<DayCounter>,
}

/// Learner counters from `since_day` (`YYYY-MM-DD`) on, newest day first.
pub(crate) fn counters_since(conn: &Connection, since_day: &str) -> Result<Vec<DayCounter>> {
    let mut stmt =
        conn.prepare("SELECT day, name, n FROM counters WHERE day >= ?1 ORDER BY day DESC, name")?;
    let rows = stmt
        .query_map(params![since_day], |row| {
            Ok(DayCounter {
                day: row.get(0)?,
                name: row.get(1)?,
                n: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn usage_report(conn: &Connection, now: i64) -> Result<UsageReport> {
    let mut stmt = conn.prepare(
        "SELECT kind, key, label, count, last_seen, learned, added_at FROM usage
         ORDER BY count DESC, label",
    )?;
    let entries = stmt
        .query_map([], |row| {
            let kind: String = row.get(0)?;
            let key: String = row.get(1)?;
            let last_seen: Option<i64> = row.get(4)?;
            let learned = row.get::<_, i64>(5)? != 0;
            let added_at: i64 = row.get(6)?;
            Ok(UsageCount {
                label: row.get(2)?,
                rule: (kind == "rule")
                    .then(|| key.split_once('\u{1f}'))
                    .flatten()
                    .map(|(from, to)| (from.to_string(), to.to_string())),
                count: row.get(3)?,
                last_seen,
                learned,
                archived: kind == "term"
                    && learned
                    && last_seen.unwrap_or(0).max(added_at) < now - ARCHIVE_AFTER_SECS,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut stmt = conn.prepare(
        "SELECT day, dictations, words, rules_applied, corrections FROM usage_daily
         ORDER BY day DESC LIMIT 30",
    )?;
    let days = stmt
        .query_map([], |row| {
            Ok(DayUsage {
                day: row.get(0)?,
                dictations: row.get(1)?,
                words: row.get(2)?,
                rules_applied: row.get(3)?,
                corrections: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let counters = counters_since(conn, &local_day(now - 29 * 24 * 60 * 60))?;
    Ok(UsageReport {
        entries,
        days,
        counters,
    })
}

/// What Handy did for the person over some days. Counts only.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, Type)]
pub struct StatsWindow {
    /// Dictations pasted (`usage_daily.dictations`).
    pub dictations: i64,
    /// Words the exact tier fixed in them (counter `words_fixed`).
    pub words_fixed: i64,
    /// Rules the learner turned on, by itself or with a click on its
    /// question, less the ones undone (counters `learned_auto` +
    /// `ask_accepted` - `learned_undone`, at least 0).
    pub learned: i64,
}

/// Today and the last 7 local days, today included.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, Type)]
pub struct DictationStats {
    pub today: StatsWindow,
    pub week: StatsWindow,
}

fn stats_since(conn: &Connection, since_day: &str) -> Result<StatsWindow> {
    let dictations: i64 = conn.query_row(
        "SELECT COALESCE(SUM(dictations), 0) FROM usage_daily WHERE day >= ?1",
        params![since_day],
        |row| row.get(0),
    )?;
    let counter = |name: &str| -> Result<i64> {
        Ok(conn.query_row(
            "SELECT COALESCE(SUM(n), 0) FROM counters WHERE day >= ?1 AND name = ?2",
            params![since_day, name],
            |row| row.get(0),
        )?)
    };
    let learned = counter("learned_auto")? + counter("ask_accepted")? - counter("learned_undone")?;
    Ok(StatsWindow {
        dictations,
        words_fixed: counter("words_fixed")?,
        learned: learned.max(0),
    })
}

/// [`DictationStats`] as of `now`.
pub(crate) fn dictation_stats(conn: &Connection, now: i64) -> Result<DictationStats> {
    Ok(DictationStats {
        today: stats_since(conn, &local_day(now))?,
        week: stats_since(conn, &local_day(now - 6 * 24 * 60 * 60))?,
    })
}

/// Counts a pasted dictation on a background thread, while learning is on.
pub fn record_usage_later(app: &AppHandle, text: String, applied: Applied) {
    use tauri::Manager;
    let settings = crate::settings::get_settings(app);
    if !settings.experimental_enabled || text.trim().is_empty() {
        return;
    }
    let Some(manager) = app.try_state::<Arc<DictionaryManager>>() else {
        return;
    };
    let manager = Arc::clone(&manager);
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(err) = manager.record_usage(
            &settings.custom_words,
            &text,
            &applied.rules,
            &applied.fixes,
            &applied.sound,
        ) {
            warn!("dictionary: usage not recorded: {err}");
        }
    });
}

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

pub struct DictionaryManager {
    app_handle: AppHandle,
    db_path: PathBuf,
    /// Keeps a read-modify-write of the store and of settings in one order
    /// when capture, History, and the overlay act at once.
    mutation_lock: Mutex<()>,
}

impl DictionaryManager {
    /// Opens the store. `HistoryManager::new` must have run first: it moves
    /// entries out of `history.db` from older builds.
    pub fn new(app_handle: &AppHandle) -> Result<Self> {
        let app_data_dir = crate::portable::app_data_dir(app_handle)?;
        let db_path = app_data_dir.join(crate::dictionary_db::FILE_NAME);
        let conn = crate::dictionary_db::open(&db_path)?;
        // The paste path reads settings; copy the old active rows there once.
        crate::dictionary_import::run_once(app_handle, &db_path);
        if crate::dictionary_db::ensure_learning_tables(&conn)? {
            let spoken = crate::settings::get_settings(app_handle).spoken_languages;
            match carry_over_old_rows(&conn, &spoken, now()) {
                Ok(count) => info!("dictionary: carried {count} pairs into the evidence store"),
                Err(err) => warn!("dictionary: could not carry pairs over: {err}"),
            }
        }
        match expire_waiting(&conn, now()) {
            Ok((0, 0)) => {}
            Ok((expired, forgotten)) => {
                info!("dictionary: {expired} questions expired, {forgotten} held pairs forgotten")
            }
            Err(err) => warn!("dictionary: could not expire waiting pairs: {err}"),
        }
        let manager = Self {
            app_handle: app_handle.clone(),
            db_path,
            mutation_lock: Mutex::new(()),
        };
        manager.refresh_usage(&conn);
        Ok(manager)
    }

    fn conn(&self) -> Result<Connection> {
        Ok(Connection::open(&self.db_path)?)
    }

    fn refresh_usage(&self, conn: &Connection) {
        match load_sound_state(conn) {
            Ok(state) => crate::dictionary_sound::set_state(state),
            Err(err) => warn!("dictionary: sound state not loaded: {err}"),
        }
        match load_usage_snapshot(conn, now()) {
            Ok(snapshot) => {
                let next = Arc::new(snapshot);
                match usage_cell().write() {
                    Ok(mut guard) => *guard = next,
                    Err(poisoned) => *poisoned.into_inner() = next,
                }
            }
            Err(err) => warn!("dictionary: usage snapshot failed: {err}"),
        }
    }

    /// Runs `change` on the store and settings under the mutation lock, in
    /// one transaction, then writes settings, publishes notices, and tells
    /// the windows.
    fn mutate(
        &self,
        change: impl FnOnce(&Connection, &mut AppSettings) -> Result<Outcome>,
    ) -> Result<LearnReport> {
        let _guard = self
            .mutation_lock
            .lock()
            .map_err(|_| anyhow!("dictionary mutation lock poisoned"))?;
        let mut conn = self.conn()?;
        let mut settings = crate::settings::get_settings(&self.app_handle);
        let tx = conn.transaction()?;
        let outcome = change(&tx, &mut settings)?;
        tx.commit()?;
        if outcome.settings_changed {
            crate::settings::write_settings(&self.app_handle, settings);
        }
        self.refresh_usage(&conn);
        let _ = self.app_handle.emit(ENTRIES_CHANGED_EVENT, ());
        crate::correction_notices::enqueue(&self.app_handle, outcome.notices);
        Ok(outcome.report)
    }

    /// Every pair, newest change first.
    pub fn list(&self) -> Result<Vec<DictionaryRow>> {
        list_rows(&self.conn()?)
    }

    /// Learns from what capture read of one paste (see [`observe_capture`]).
    /// Never called from the paste path.
    pub fn learn_from_capture(
        &self,
        original: &str,
        trajectory: &Trajectory,
        language: Option<&str>,
        close: Close,
    ) -> Result<LearnReport> {
        let dictation = dictation_id(original);
        self.mutate(|conn, settings| {
            observe_capture(
                conn,
                settings,
                original,
                trajectory,
                language,
                close,
                &dictation,
                now(),
            )
        })
    }

    /// Adds one to today's counter `name`. Counts only, never text. Used by
    /// capture for its coverage (review section 4.6).
    pub fn count_event(&self, name: &str) {
        let result = self.conn().and_then(|conn| count(&conn, now(), name, 1));
        if let Err(err) = result {
            warn!("dictionary: could not count {name}: {err}");
        }
    }

    /// Learns from an edit to pasted text. Never called from the paste path.
    ///
    /// `source` is "history", "capture", or "fuzzy". `language` is the
    /// language of the transcription that was edited, when known.
    pub fn learn_from_edit(
        &self,
        original: &str,
        corrected: &str,
        source: &str,
        language: Option<&str>,
        close: Close,
    ) -> Result<LearnReport> {
        self.mutate(|conn, settings| {
            observe_edit(
                conn,
                settings,
                original,
                corrected,
                source,
                language,
                close,
                now(),
            )
        })
    }

    /// Counts one pasted dictation. Writes only usage tables, so it takes
    /// no settings and sends no event.
    pub fn record_usage(
        &self,
        custom_words: &[String],
        text: &str,
        applied: &[(String, String)],
        fixes: &[String],
        sound: &[(String, String)],
    ) -> Result<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        record_usage(&tx, custom_words, text, applied, fixes, now())?;
        record_sound_applied(&tx, text, sound, now())?;
        tx.commit()?;
        self.refresh_usage(&conn);
        let _ = self.app_handle.emit(STATS_CHANGED_EVENT, ());
        Ok(())
    }

    /// Today's and the last 7 days' totals, for the Settings line.
    pub fn dictation_stats(&self) -> Result<DictationStats> {
        dictation_stats(&self.conn()?, now())
    }

    /// Use counts per term and rule, and the last 30 days.
    pub fn usage_report(&self) -> Result<UsageReport> {
        usage_report(&self.conn()?, now())
    }

    /// Accepts a pair from Settings or History (scope: D5 default).
    pub fn confirm_dictionary_entry(&self, id: i64) -> Result<DictionaryRow> {
        self.confirm_with(id, Scope::Default)
    }

    /// Accepts a pair with an explicit scope (the overlay's buttons).
    pub fn confirm_with(&self, id: i64, scope: Scope) -> Result<DictionaryRow> {
        let report = self.mutate(|conn, settings| confirm(conn, settings, id, scope, now()))?;
        crate::correction_notices::remove_entry(&self.app_handle, id);
        report
            .added
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("entry {id} not confirmed"))
    }

    /// Rejects a pair for good; for an active pair this is Undo.
    pub fn reject_dictionary_entry(&self, id: i64) -> Result<DictionaryRow> {
        let report = self.mutate(|conn, settings| reject(conn, settings, id, now()))?;
        crate::correction_notices::remove_entry(&self.app_handle, id);
        report
            .known
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("entry {id} not rejected"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::correction_notices::CorrectionNoticeKind::{Ask, Learned};
    use crate::dictionary::tests::{fixture_edit, FIXTURE_H};

    fn fresh() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::dictionary_db::ensure_learning_tables(&conn).unwrap();
        conn
    }

    fn settings() -> AppSettings {
        let mut settings = crate::settings::get_default_settings();
        settings.spoken_languages = vec!["en".into(), "es".into()];
        settings
    }

    fn edit(
        conn: &Connection,
        settings: &mut AppSettings,
        original: &str,
        corrected: &str,
        source: &str,
    ) -> Outcome {
        observe_edit(
            conn,
            settings,
            original,
            corrected,
            source,
            Some("en"),
            Close::NextDictation,
            1_000,
        )
        .unwrap()
    }

    fn rule<'a>(settings: &'a AppSettings, from: &str) -> Option<&'a WordReplacement> {
        settings
            .word_replacements
            .iter()
            .find(|r| key(&r.from) == key(from))
    }

    fn kinds(outcome: &Outcome) -> Vec<crate::correction_notices::CorrectionNoticeKind> {
        outcome.notices.iter().map(|n| n.kind).collect()
    }

    #[test]
    fn a_history_edit_applies_at_once_and_says_so() {
        let (conn, mut s) = (fresh(), settings());
        let out = edit(
            &conn,
            &mut s,
            "we use Catapult",
            "we use Katapult",
            "history",
        );
        let r = rule(&s, "Catapult").expect("rule written to settings");
        assert_eq!(r.to, "Katapult");
        assert!(r.match_case, "a mid-sentence capital keeps its casing");
        assert_eq!(r.language, None);
        assert!(s.custom_words.contains(&"Katapult".to_string()));
        assert!(out.settings_changed);
        assert_eq!(kinds(&out), vec![Learned]);
        assert_eq!(out.report.added[0].state, "active");
    }

    #[test]
    fn a_name_over_a_real_word_asks_once_on_a_repeat_and_shows_nothing_before() {
        let (conn, mut s) = (fresh(), settings());
        let first = edit(&conn, &mut s, "we use Pereda", "we use Pereira", "capture");
        assert!(rule(&s, "Pereda").is_none());
        assert!(first.notices.is_empty(), "nothing at the first sighting");
        assert_eq!(first.report.added[0].state, HELD_ASK);
        assert!(s.custom_words.is_empty(), "a held pair adds no Custom Word");

        // The same dictation again (History and capture of one paste).
        let again = edit(&conn, &mut s, "we use Pereda", "we use Pereira", "capture");
        assert!(again.notices.is_empty());

        let second = edit(
            &conn,
            &mut s,
            "flying to Pereda tomorrow",
            "flying to Pereira tomorrow",
            "capture",
        );
        assert!(rule(&s, "Pereda").is_none(), "a question, not a rule");
        assert_eq!(kinds(&second), vec![Ask]);
        assert_eq!(second.report.known[0].state, "proposed");
        // Answered or not, it never asks again.
        let third = edit(
            &conn,
            &mut s,
            "back from Pereda now",
            "back from Pereira now",
            "capture",
        );
        assert!(third.notices.is_empty());
        assert_eq!(counter(&conn, "ask_shown"), 1);
        assert_eq!(counter(&conn, "repeat_correction"), 2);
    }

    #[test]
    fn capture_acts_at_once_only_on_a_final_phrase_fix() {
        let (conn, mut s) = (fresh(), settings());
        let out = observe_edit(
            &conn,
            &mut s,
            "open super base now",
            "open Supabase now",
            "capture",
            Some("en"),
            Close::NextDictation,
            1_000,
        )
        .unwrap();
        assert!(rule(&s, "super base").is_some());
        assert_eq!(kinds(&out), vec![Learned]);
        assert!(s.custom_words.contains(&"Supabase".to_string()));

        // Read before the next dictation: maybe mid-edit, so it is held.
        let (conn, mut s) = (fresh(), settings());
        let held = |text: &str, s: &mut AppSettings| {
            observe_edit(
                &conn,
                s,
                text,
                &text.replace("lang chain", "LangChain2"),
                "capture",
                Some("en"),
                Close::Unknown,
                1_000,
            )
            .unwrap()
        };
        let first = held("the lang chain agent", &mut s);
        assert!(first.notices.is_empty());
        assert_eq!(first.report.added[0].state, HELD);
        assert!(s.custom_words.is_empty() && s.word_replacements.is_empty());
        let second = held("restart lang chain now", &mut s);
        assert_eq!(kinds(&second), vec![Learned], "a habit repeats");
        assert!(rule(&s, "lang chain").is_some());
    }

    #[test]
    fn a_history_edit_of_an_ordinary_word_is_only_offered() {
        let (conn, mut s) = (fresh(), settings());
        let out = edit(
            &conn,
            &mut s,
            "we deploy the service",
            "we deployed the service",
            "history",
        );
        assert!(s.word_replacements.is_empty(), "no rule from wording");
        assert!(out.notices.is_empty());
        assert_eq!(out.report.added[0].state, OFFERED);
        assert_eq!(counter(&conn, "offer"), 1);
        // One click in History makes it a rule.
        confirm(&conn, &mut s, out.report.added[0].id, Scope::Default, 2_000).unwrap();
        assert!(rule(&s, "deploy").is_some());
        // Capture never learns wording at all.
        let (conn, mut s) = (fresh(), settings());
        let out = edit(
            &conn,
            &mut s,
            "we deploy the service",
            "we deployed the service",
            "capture",
        );
        assert!(out.report.added.is_empty() && out.report.known.is_empty());
        assert_eq!(counter(&conn, "drop_plain_target"), 1);
    }

    #[test]
    fn a_held_guess_fixed_in_history_becomes_its_offer() {
        let (conn, mut s) = (fresh(), settings());
        edit(&conn, &mut s, "we deploy it", "we deployed it", "fuzzy");
        let out = edit(&conn, &mut s, "we deploy it", "we deployed it", "history");
        assert_eq!(out.report.known[0].state, OFFERED);
        assert!(s.word_replacements.is_empty());
    }

    #[test]
    fn one_question_per_dictation_at_most() {
        let (conn, mut s) = (fresh(), settings());
        let text = "ask Pereda and Gomes";
        let fixed = "ask Pereira and Gomez";
        edit(&conn, &mut s, text, fixed, "capture");
        let second = edit(
            &conn,
            &mut s,
            "then Pereda and Gomes left",
            "then Pereira and Gomez left",
            "capture",
        );
        assert_eq!(kinds(&second), vec![Ask], "one question, the other waits");
        assert_eq!(counter(&conn, "ask_deferred"), 1);
        let waiting: Vec<_> = second
            .report
            .known
            .iter()
            .filter(|r| r.state == HELD_ASK)
            .collect();
        assert_eq!(waiting.len(), 1);
        // It asks at its next sighting.
        let third = edit(
            &conn,
            &mut s,
            "met Gomes again today",
            "met Gomez again today",
            "capture",
        );
        assert_eq!(kinds(&third), vec![Ask]);
    }
    #[test]
    fn fuzzy_alone_holds_and_never_adds_a_word() {
        let (conn, mut s) = (fresh(), settings());
        for text in ["we use super base", "we fly with super base"] {
            let out = edit(
                &conn,
                &mut s,
                text,
                &text.replace("super base", "Supabase"),
                "fuzzy",
            );
            assert!(out.notices.is_empty(), "fuzzy never pops a notice alone");
        }
        assert!(rule(&s, "super base").is_none());
        assert!(s.custom_words.is_empty(), "fuzzy adds no terms");
        let row = get_by_keys(&conn, "super base", "Supabase")
            .unwrap()
            .unwrap();
        assert_eq!(row.state, HELD, "held: listed nowhere");
        // A phrase never asks from fuzzy alone, however often it shows.
        for n in 0..5 {
            let text = format!("call super base {n}");
            let out = edit(
                &conn,
                &mut s,
                &text,
                &text.replace("super base", "Supabase"),
                "fuzzy",
            );
            assert!(out.notices.is_empty());
        }
    }

    #[test]
    fn fuzzy_and_a_person_agreeing_count_as_two_dictations() {
        // Fuzzy guessed it; one capture read mid-edit agrees: it acts.
        let (conn, mut s) = (fresh(), settings());
        let fuzzy = |s: &mut AppSettings, text: &str| {
            observe_edit(
                &conn,
                s,
                text,
                &text.replace("super base", "Supabase"),
                "fuzzy",
                Some("en"),
                Close::Unknown,
                1_000,
            )
            .unwrap()
        };
        fuzzy(&mut s, "open super base now");
        let out = observe_edit(
            &conn,
            &mut s,
            "we pay super base",
            "we pay Supabase",
            "capture",
            Some("en"),
            Close::Unknown,
            1_000,
        )
        .unwrap();
        assert_eq!(kinds(&out), vec![Learned]);
        assert!(rule(&s, "super base").is_some());

        // A name over a word people say: the agreement asks once instead.
        let (conn, mut s) = (fresh(), settings());
        edit(&conn, &mut s, "we use Pereda", "we use Pereira", "fuzzy");
        let out = edit(&conn, &mut s, "go to Pereda", "go to Pereira", "capture");
        assert_eq!(kinds(&out), vec![Ask]);
        assert!(rule(&s, "Pereda").is_none());
    }

    #[test]
    fn fuzzy_alone_asks_about_a_heard_word_after_three_dictations() {
        let (conn, mut s) = (fresh(), settings());
        s.custom_words.push("Kortyx".into());
        let mut asked = Vec::new();
        for text in [
            "the cortex team",
            "a cortex call",
            "cortex shipped it",
            "more cortex",
        ] {
            let out = edit(
                &conn,
                &mut s,
                text,
                &text.replace("cortex", "Kortyx"),
                "fuzzy",
            );
            asked.push(kinds(&out));
        }
        assert_eq!(
            asked,
            vec![vec![], vec![], vec![Ask], vec![]],
            "once, at the third"
        );
        assert!(rule(&s, "cortex").is_none(), "a guess never acts by itself");
    }

    #[test]
    fn a_name_over_a_common_word_acts_in_history_in_its_language_and_asks_in_capture() {
        let (conn, mut s) = (fresh(), settings());
        let out = edit(
            &conn,
            &mut s,
            "we shop at los today",
            "we shop at Lowes today",
            "history",
        );
        let r = rule(&s, "los").expect("an explicit edit of a term acts");
        assert_eq!(r.language.as_deref(), Some("en"), "Spanish los stays");
        assert_eq!(kinds(&out), vec![Learned]);

        let (conn, mut s) = (fresh(), settings());
        let first = edit(
            &conn,
            &mut s,
            "we shop at los today",
            "we shop at Lowes today",
            "capture",
        );
        assert!(first.notices.is_empty());
        let again = edit(
            &conn,
            &mut s,
            "back at los now",
            "back at Lowes now",
            "capture",
        );
        assert_eq!(kinds(&again), vec![Ask]);
        assert_eq!(again.notices[0].guard_language.as_deref(), Some("en"));
        assert!(rule(&s, "los").is_none());
    }
    #[test]
    fn accepting_in_a_language_scopes_the_rule() {
        let (conn, mut s) = (fresh(), settings());
        let out = edit(
            &conn,
            &mut s,
            "we shop at los today",
            "we shop at Lowes today",
            "history",
        );
        let id = out.report.added[0].id;
        confirm(&conn, &mut s, id, Scope::Language("en".into()), 2_000).unwrap();
        assert_eq!(rule(&s, "los").unwrap().language.as_deref(), Some("en"));
    }

    #[test]
    fn settings_accept_uses_d5_and_overlay_accept_applies_everywhere() {
        // A question about los: capture saw it in two dictations.
        let ask_los = |conn: &Connection, s: &mut AppSettings| {
            edit(
                conn,
                s,
                "we shop at los today",
                "we shop at Lowes today",
                "capture",
            );
            edit(conn, s, "back at los now", "back at Lowes now", "capture").notices[0]
                .entry
                .id
        };
        let (conn, mut s) = (fresh(), settings());
        let id = ask_los(&conn, &mut s);
        confirm(&conn, &mut s, id, Scope::Default, 2_000).unwrap();
        assert_eq!(
            rule(&s, "los").unwrap().language.as_deref(),
            Some("en"),
            "common in Spanish, learned in English: kept to English"
        );
        assert_eq!(counter(&conn, "ask_accepted"), 1);

        let (conn, mut s) = (fresh(), settings());
        let id = ask_los(&conn, &mut s);
        confirm(&conn, &mut s, id, Scope::Everywhere, 2_000).unwrap();
        assert_eq!(rule(&s, "los").unwrap().language, None);

        // No collision: language-free even by default.
        let (conn, mut s) = (fresh(), settings());
        let out = edit(&conn, &mut s, "we use Pereda", "we use Pereira", "capture");
        confirm(&conn, &mut s, out.report.added[0].id, Scope::Default, 2_000).unwrap();
        assert_eq!(rule(&s, "Pereda").unwrap().language, None);
    }

    #[test]
    fn undo_removes_the_rule_and_the_term_and_sticks() {
        let (conn, mut s) = (fresh(), settings());
        let out = edit(
            &conn,
            &mut s,
            "we use Catapult",
            "we use Katapult",
            "history",
        );
        let id = out.report.added[0].id;
        let undone = reject(&conn, &mut s, id, 2_000).unwrap();
        assert!(undone.settings_changed);
        assert!(rule(&s, "Catapult").is_none());
        assert!(!s.custom_words.contains(&"Katapult".to_string()));
        assert_eq!(undone.report.known[0].state, "rejected");
        // Learning the same pair again changes nothing.
        let again = edit(
            &conn,
            &mut s,
            "ship Catapult now",
            "ship Katapult now",
            "history",
        );
        assert!(rule(&s, "Catapult").is_none());
        assert_eq!(again.report.known[0].state, "rejected");
    }

    #[test]
    fn undo_keeps_a_word_the_person_already_had() {
        let (conn, mut s) = (fresh(), settings());
        s.custom_words.push("Katapult".into());
        let out = edit(
            &conn,
            &mut s,
            "we use Catapult",
            "we use Katapult",
            "history",
        );
        reject(&conn, &mut s, out.report.added[0].id, 2_000).unwrap();
        assert!(s.custom_words.contains(&"Katapult".to_string()));
    }

    #[test]
    fn a_reverted_learned_rule_is_held_again_but_an_accepted_one_stays() {
        let (conn, mut s) = (fresh(), settings());
        edit(
            &conn,
            &mut s,
            "we use Catapult",
            "we use Katapult",
            "history",
        );
        assert!(rule(&s, "Catapult").is_some());
        assert!(s.custom_words.contains(&"Katapult".to_string()));
        // Capture sees the person change the rule's output back.
        let out = edit(
            &conn,
            &mut s,
            "the Katapult threw rocks",
            "the Catapult threw rocks",
            "capture",
        );
        assert!(rule(&s, "Catapult").is_none(), "demoted out of settings");
        assert!(
            !s.custom_words.contains(&"Katapult".to_string()),
            "its learned word goes with it"
        );
        assert!(out.notices.is_empty(), "no question about a put-back rule");
        assert_eq!(out.report.known.len(), 1, "capture closes its anchor");
        let row = get_by_keys(&conn, "Catapult", "Katapult").unwrap().unwrap();
        assert_eq!(row.state, HELD);
        assert!(stored_dictations(&conn, row.id).unwrap().is_empty());
        assert_eq!(counter(&conn, "demoted"), 1);
        assert!(
            get_by_keys(&conn, "Katapult", "Catapult")
                .unwrap()
                .is_none(),
            "the revert is not learned as a new pair"
        );

        // Accepted by the person: a revert leaves it alone.
        confirm(&conn, &mut s, row.id, Scope::Everywhere, 3_000).unwrap();
        edit(
            &conn,
            &mut s,
            "the Katapult threw rocks",
            "the Catapult threw rocks",
            "capture",
        );
        assert!(rule(&s, "Catapult").is_some());
        assert!(get_by_keys(&conn, "Katapult", "Catapult")
            .unwrap()
            .is_none());
    }
    #[test]
    fn a_rule_typed_in_settings_is_never_demoted_or_overwritten() {
        let (conn, mut s) = (fresh(), settings());
        s.word_replacements.push(WordReplacement {
            from: "Pereda".into(),
            to: "Paredes".into(),
            language: None,
            match_case: false,
        });
        let out = edit(&conn, &mut s, "we use Pereda", "we use Pereira", "history");
        assert_eq!(rule(&s, "Pereda").unwrap().to, "Paredes");
        assert!(out.notices.is_empty(), "a conflict is offered, not asked");
        assert_eq!(out.report.added[0].state, OFFERED);
        edit(&conn, &mut s, "go to Paredes", "go to Pereda", "capture");
        assert_eq!(rule(&s, "Pereda").unwrap().to, "Paredes");
    }
    #[test]
    fn a_rule_deleted_in_settings_counts_as_rejected() {
        let (conn, mut s) = (fresh(), settings());
        edit(
            &conn,
            &mut s,
            "we use Catapult",
            "we use Katapult",
            "history",
        );
        s.word_replacements.clear();
        let out = edit(
            &conn,
            &mut s,
            "ship Catapult now",
            "ship Katapult now",
            "history",
        );
        assert!(rule(&s, "Catapult").is_none());
        assert_eq!(out.report.known[0].state, "rejected");
    }

    #[test]
    fn term_only_pairs_add_a_word_and_no_pair() {
        let (conn, mut s) = (fresh(), settings());
        let out = edit(&conn, &mut s, "the UXUI team", "the UX/UI team", "capture");
        assert!(s.custom_words.contains(&"UX/UI".to_string()));
        assert!(s.word_replacements.is_empty());
        assert!(out.report.added.is_empty() && out.report.known.is_empty());
    }

    #[test]
    fn learned_terms_leave_the_bias_list_after_90_days() {
        let (conn, mut s) = (fresh(), settings());
        add_learned_term(&conn, &mut s, "Omarchy", 0).unwrap();
        s.custom_words.push("Typed".into());
        let day = 24 * 60 * 60;
        let soon = load_usage_snapshot(&conn, 89 * day).unwrap();
        assert!(!soon.is_archived("Omarchy"));
        let later = load_usage_snapshot(&conn, 91 * day).unwrap();
        assert!(later.is_archived("omarchy"));
        assert!(
            !later.is_archived("Typed"),
            "a typed word is never archived"
        );
    }

    #[test]
    fn usage_counts_words_terms_rules_and_corrections() {
        let (conn, mut s) = (fresh(), settings());
        let words = vec!["Katapult".to_string(), "UX/UI".to_string(), "Vercel".into()];
        let applied = vec![
            ("catapult".to_string(), "Katapult".to_string()),
            ("Catapult".to_string(), "Katapult".to_string()),
        ];
        let now = 100 * 24 * 60 * 60;
        record_usage(
            &conn,
            &words,
            "Katapult ships the ux/ui today, katapulting",
            &applied,
            &[],
            now,
        )
        .unwrap();
        record_usage(&conn, &words, "nothing here", &[], &[], now).unwrap();
        // Two corrections seen, one of them a fuzzy guess that does not count.
        edit(&conn, &mut s, "we use Pereda", "we use Pereira", "capture");
        edit(&conn, &mut s, "we use Pereda", "we use Pereira", "fuzzy");

        let report = usage_report(&conn, now).unwrap();
        let entry = |label: &str| report.entries.iter().find(|e| e.label == label).cloned();
        assert_eq!(entry("Katapult").unwrap().count, 1, "whole words only");
        assert_eq!(entry("UX/UI").unwrap().last_seen, Some(now));
        assert!(entry("Vercel").is_none());
        let rule = entry("catapult → Katapult").unwrap();
        assert_eq!(rule.count, 1, "one pair, once per dictation");
        assert_eq!(rule.rule, Some(("catapult".into(), "katapult".into())));

        let today = report
            .days
            .iter()
            .find(|d| d.day == local_day(now))
            .unwrap();
        assert_eq!(
            (today.dictations, today.words, today.rules_applied),
            (2, 8, 1)
        );
        let edits = report
            .days
            .iter()
            .find(|d| d.day == local_day(1_000))
            .unwrap();
        assert_eq!(edits.corrections, 1);

        // Recent use orders the vocabulary; the snapshot reads it.
        let snapshot = load_usage_snapshot(&conn, now).unwrap();
        assert_eq!(snapshot.last_seen("katapult"), Some(now));
        assert_eq!(snapshot.last_seen("Vercel"), None);
    }

    fn counter(conn: &Connection, name: &str) -> i64 {
        conn.query_row(
            "SELECT COALESCE(SUM(n), 0) FROM counters WHERE name = ?1",
            params![name],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn counters_record_each_learner_event_without_text() {
        let (conn, mut s) = (fresh(), settings());
        // Learned without a click, then undone.
        let out = edit(
            &conn,
            &mut s,
            "we use Catapult",
            "we use Katapult",
            "history",
        );
        reject(&conn, &mut s, out.report.added[0].id, 2_000).unwrap();
        // A mid-edit read, dropped at its gate.
        edit(
            &conn,
            &mut s,
            "Something broke",
            "omething broke",
            "capture",
        );
        // A pure insertion is an edit, not a dropped correction.
        edit(
            &conn,
            &mut s,
            "push the branch",
            "push the new branch",
            "history",
        );

        assert_eq!(counter(&conn, "judged_history"), 2);
        assert_eq!(counter(&conn, "judged_capture"), 1);
        assert_eq!(counter(&conn, "learned_auto"), 1);
        assert_eq!(counter(&conn, "learned_undone"), 1);
        assert_eq!(counter(&conn, "drop_cut_start"), 1);
        assert_eq!(counter(&conn, "drop_inserted"), 0);

        // Only names and numbers are stored.
        let names: Vec<String> = {
            let mut stmt = conn.prepare("SELECT name FROM counters").unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        for name in &names {
            assert!(
                name.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{name}"
            );
        }
        let report = usage_report(&conn, 1_000).unwrap();
        assert!(report
            .counters
            .iter()
            .any(|c| c.name == "judged_history" && c.n == 2));
    }

    /// Asks about `name` with two capture dictations at time `at`.
    fn ask_about(
        conn: &Connection,
        s: &mut AppSettings,
        heard: &str,
        name: &str,
        at: i64,
    ) -> Outcome {
        for n in 0..2 {
            let out = observe_edit(
                conn,
                s,
                &format!("we met {heard} today {n}"),
                &format!("we met {name} today {n}"),
                "capture",
                Some("en"),
                Close::NextDictation,
                at,
            )
            .unwrap();
            if n == 1 {
                return out;
            }
        }
        unreachable!()
    }

    #[test]
    fn at_most_three_questions_wait_and_the_next_one_stays_held() {
        let (conn, mut s) = (fresh(), settings());
        for (heard, name) in [
            ("Pereda", "Pereira"),
            ("Gomes", "Gomez"),
            ("Silvo", "Sylvo"),
        ] {
            assert_eq!(
                kinds(&ask_about(&conn, &mut s, heard, name, 1_000)),
                vec![Ask]
            );
        }
        let fourth = ask_about(&conn, &mut s, "Mora", "Morah", 1_000);
        assert!(fourth.notices.is_empty(), "three already wait");
        assert_eq!(
            get_by_keys(&conn, "Mora", "Morah").unwrap().unwrap().state,
            HELD_ASK
        );
        // One answer frees a place: the held one asks at its next sighting.
        let id = get_by_keys(&conn, "Pereda", "Pereira").unwrap().unwrap().id;
        reject(&conn, &mut s, id, 2_000).unwrap();
        let out = observe_edit(
            &conn,
            &mut s,
            "back with Mora now",
            "back with Morah now",
            "capture",
            Some("en"),
            Close::NextDictation,
            3_000,
        )
        .unwrap();
        assert_eq!(kinds(&out), vec![Ask]);
    }

    #[test]
    fn a_question_left_thirty_days_expires_and_never_asks_again() {
        let (conn, mut s) = (fresh(), settings());
        ask_about(&conn, &mut s, "Pereda", "Pereira", 1_000);
        let day = 24 * 60 * 60;
        // Seen again while it waits: its age still counts from the question.
        ask_about(&conn, &mut s, "Pereda", "Pereira", 1_000 + 20 * day);
        assert_eq!(expire_waiting(&conn, 1_000 + 29 * day).unwrap(), (0, 0));
        assert_eq!(expire_waiting(&conn, 1_001 + 30 * day).unwrap(), (1, 0));
        let row = get_by_keys(&conn, "Pereda", "Pereira").unwrap().unwrap();
        assert_eq!(row.state, EXPIRED);
        assert_eq!(counter(&conn, "ask_expired"), 1);
        let again = ask_about(&conn, &mut s, "Pereda", "Pereira", 1_000 + 31 * day);
        assert!(again.notices.is_empty(), "an expired question stays quiet");
        assert!(rule(&s, "Pereda").is_none());
        // A fix by hand in History still acts.
        edit(&conn, &mut s, "we use Pereda", "we use Pereira", "history");
        assert!(rule(&s, "Pereda").is_some());
    }

    #[test]
    fn held_and_offered_pairs_not_seen_for_sixty_days_are_forgotten() {
        let (conn, mut s) = (fresh(), settings());
        let day = 24 * 60 * 60;
        edit(&conn, &mut s, "we use Pereda", "we use Pereira", "capture");
        edit(&conn, &mut s, "we deploy it", "we deployed it", "history");
        let states = |conn: &Connection| {
            let mut stmt = conn
                .prepare("SELECT state FROM learning ORDER BY state")
                .unwrap();
            stmt.query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert_eq!(states(&conn), [HELD_ASK, OFFERED]);
        assert_eq!(expire_waiting(&conn, 1_000 + 59 * day).unwrap(), (0, 0));
        assert_eq!(expire_waiting(&conn, 1_001 + 60 * day).unwrap(), (0, 2));
        assert!(states(&conn).is_empty());
    }

    #[test]
    fn words_fixed_counts_what_reached_the_paste() {
        let fixes = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(words_fixed("Katapult ships", &fixes(&["Katapult"])), 1);
        // Fixed, undone by the LLM, fixed again: one word in the text.
        assert_eq!(
            words_fixed("Katapult ships", &fixes(&["Katapult", "Katapult"])),
            1
        );
        // Two real fixes of the same word.
        assert_eq!(
            words_fixed("Katapult and katapult", &fixes(&["Katapult", "Katapult"])),
            2
        );
        // The LLM dropped the word; a deletion always counts.
        assert_eq!(words_fixed("ships today", &fixes(&["Katapult", ""])), 1);
        assert_eq!(words_fixed("Katapulting", &fixes(&["Katapult"])), 0);
    }

    #[test]
    fn dictation_stats_sum_today_and_the_week() {
        let conn = fresh();
        let day = 24 * 60 * 60;
        let now = 100 * day + 12 * 60 * 60;
        let fix = vec!["Katapult".to_string()];
        record_usage(&conn, &[], "Katapult today", &[], &fix, now).unwrap();
        record_usage(&conn, &[], "plain", &[], &[], now).unwrap();
        record_usage(&conn, &[], "Katapult then", &[], &fix, now - 3 * day).unwrap();
        record_usage(&conn, &[], "Katapult long ago", &[], &fix, now - 10 * day).unwrap();
        count(&conn, now, "learned_auto", 2).unwrap();
        count(&conn, now, "learned_undone", 1).unwrap();
        count(&conn, now - 2 * day, "ask_accepted", 1).unwrap();
        // Other counters are not "learned".
        count(&conn, now, "ask_shown", 5).unwrap();

        let stats = dictation_stats(&conn, now).unwrap();
        assert_eq!(
            stats.today,
            StatsWindow {
                dictations: 2,
                words_fixed: 1,
                learned: 1
            }
        );
        assert_eq!(
            stats.week,
            StatsWindow {
                dictations: 3,
                words_fixed: 2,
                learned: 2
            }
        );
        // Undone more than learned never shows a negative.
        count(&conn, now, "learned_undone", 5).unwrap();
        assert_eq!(dictation_stats(&conn, now).unwrap().today.learned, 0);
    }

    #[test]
    fn applied_rules_drain_once() {
        // Other tests run the exact tier at the same time, so look only for
        // this test's own pair.
        let mine = ("drain-test-from".to_string(), "drain-test-to".to_string());
        note_applied(vec![mine.clone()], vec!["drain-test-to".into()]);
        assert!(take_applied().rules.contains(&mine));
        assert!(!take_applied().rules.contains(&mine));
    }

    #[test]
    fn dictation_ids_are_stable() {
        assert_eq!(dictation_id("hello"), dictation_id(" hello "));
        assert_ne!(dictation_id("hello"), dictation_id("hullo"));
        assert_eq!(dictation_id(""), "cbf29ce484222325");
    }

    #[test]
    fn old_rows_carry_over_through_the_gates() {
        let conn = fresh();
        conn.execute_batch(
            "CREATE TABLE dictionary (
                id INTEGER PRIMARY KEY AUTOINCREMENT, wrong TEXT NOT NULL DEFAULT '',
                right TEXT NOT NULL, source TEXT NOT NULL, state TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1, seen_count INTEGER NOT NULL DEFAULT 1,
                app_id TEXT NOT NULL DEFAULT '', language TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL DEFAULT 5);
             INSERT INTO dictionary (wrong, right, source, state) VALUES
                ('catapult', 'Katapult', 'history', 'active'),
                ('Matthias', 'Matías', 'capture', 'rejected'),
                ('Something', 'omething', 'capture', 'proposed'),
                ('marathon', 'Marathon', 'capture', 'proposed'),
                ('Pereda', 'Pereira', 'capture', 'proposed');
             INSERT INTO dictionary (wrong, right, source, state, enabled) VALUES
                ('Maine', 'Mane', 'manual', 'active', 0);",
        )
        .unwrap();
        let spoken = vec!["en".to_string(), "es".to_string()];
        assert_eq!(carry_over_old_rows(&conn, &spoken, 9).unwrap(), 4);
        let state = |from: &str, to: &str| get_by_keys(&conn, from, to).unwrap().map(|r| r.state);
        assert_eq!(state("catapult", "Katapult").as_deref(), Some("active"));
        assert_eq!(state("Matthias", "Matías").as_deref(), Some("rejected"));
        assert_eq!(state("Something", "omething"), None, "noise dropped");
        // An old suggestion is no repeat: wording drops, a name is held.
        assert_eq!(state("marathon", "Marathon"), None);
        assert_eq!(state("Pereda", "Pereira").as_deref(), Some(HELD_ASK));
        assert_eq!(state("Maine", "Mane").as_deref(), Some("rejected"));
    }

    /// Replay fixture H through the gates and the trust rules: each row
    /// arrives from its source as many times as it was seen, each time in a
    /// different dictation, captures read at the next dictation, and nobody
    /// clicks anything. Returns the store, settings, and every notice.
    pub(crate) fn replay_fixture_h() -> (Connection, AppSettings, Vec<NoticeRequest>) {
        let (conn, mut s) = (fresh(), settings());
        let mut notices = Vec::new();
        for &(from, to, source, _, seen, language) in FIXTURE_H {
            if source == "manual" {
                // Typed in Settings: a rule at once, no learner involved.
                s.word_replacements.push(WordReplacement {
                    from: from.into(),
                    to: to.into(),
                    language: None,
                    match_case: false,
                });
                continue;
            }
            for sighting in 0..seen {
                let (original, corrected) = fixture_edit(from, to);
                let original = format!("{original} {sighting}");
                let corrected = format!("{corrected} {sighting}");
                let language = (!language.is_empty()).then_some(language);
                let out = observe_edit(
                    &conn,
                    &mut s,
                    &original,
                    &corrected,
                    source,
                    language,
                    Close::NextDictation,
                    1_000,
                )
                .unwrap();
                notices.extend(out.notices);
            }
        }
        (conn, s, notices)
    }

    #[test]
    fn fixture_h_replay() {
        let (conn, s, notices) = replay_fixture_h();
        let applies = |from: &str, to: &str| has_rule(&s, from, to);
        let term = |word: &str| s.custom_words.iter().any(|w| w == word);

        // 8 of the 10 accepted rows take effect with no click: the manual
        // rule, the 5 History edits ("Catapult's" is the same pair as
        // "catapult" once the possessive is set aside), UX/UI as a word, and
        // Omarchy, a name over a phrase no one says, read final.
        assert!(applies("Maine", "main"));
        assert!(applies("Verselle", "Vercel"));
        assert!(applies("claw design", "Claude Design"));
        assert!(applies("catapult", "Katapult"));
        assert!(applies("Bloomer", "Blumer"));
        assert!(applies("Omar key", "Omarchy") && term("Omarchy"));
        assert!(
            rule(&s, "Bloomer").unwrap().match_case,
            "late bloomer is safe"
        );
        assert!(term("UX/UI"));
        // One rule for Katapult: "Catapult's" arrived first as "Catapult",
        // and the lowercase sighting is the same pair, so the rule now
        // matches either casing.
        let katapult: Vec<_> = s
            .word_replacements
            .iter()
            .filter(|r| key(&r.to) == "katapult")
            .collect();
        assert_eq!(katapult.len(), 1);
        assert!(!katapult[0].match_case);

        // Pereira waits, held, until a second dictation asks once; it is not
        // a Custom Word yet. Capture drops Cerritos: only its first letter's
        // case changed, so the fix is an ordinary word.
        assert!(!applies("Pereda", "Pereira") && !term("Pereira"));
        assert_eq!(
            get_by_keys(&conn, "Pereda", "Pereira")
                .unwrap()
                .unwrap()
                .state,
            HELD_ASK
        );
        assert!(get_by_keys(&conn, "cerritos", "Cerritos")
            .unwrap()
            .is_none());

        // No junk rule is active, and no question was asked.
        let accepted: HashSet<String> = [
            "maine",
            "verselle",
            "claw design",
            "catapult",
            "bloomer",
            "omar key",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        for r in &s.word_replacements {
            assert!(accepted.contains(&key(&r.from)), "junk rule {r:?}");
        }
        assert_eq!(s.word_replacements.len(), 6);
        assert!(notices.iter().all(|n| n.kind == Learned), "{notices:?}");

        // Of the 23 rows the user did not accept, 22 leave no trace; only
        // Matthias, a name over a real name, is held, and nothing is listed
        // as a suggestion.
        let states: Vec<(String, String)> = {
            let mut stmt = conn
                .prepare("SELECT from_text, state FROM learning WHERE state != 'active'")
                .unwrap();
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let mut held: Vec<&str> = states.iter().map(|(from, _)| from.as_str()).collect();
        held.sort();
        assert_eq!(held, ["Matthias", "Pereda"], "{states:?}");
        assert!(states.iter().all(|(_, state)| state == HELD_ASK));
    }

    /// The 27 real capture proposals (fixture H's capture rows, 29 sightings
    /// with the two seen twice), replayed: what the person would see.
    #[test]
    fn the_real_capture_events_show_one_pill_and_no_question() {
        let (_, _, notices) = replay_fixture_h();
        let capture_rows: Vec<_> = FIXTURE_H.iter().filter(|r| r.2 == "capture").collect();
        assert_eq!(capture_rows.len(), 27);
        let capture_notices: Vec<_> = notices
            .iter()
            .filter(|n| n.entry.source == "capture")
            .collect();
        // One pill, for Omarchy, a pair the owner accepted. No question.
        assert_eq!(capture_notices.len(), 1, "{capture_notices:?}");
        assert_eq!(capture_notices[0].kind, Learned);
        assert_eq!(capture_notices[0].entry.right, "Omarchy");
    }
}

#[cfg(test)]
#[path = "dictionary_fixture_bars.rs"]
mod fixture_bars;

#[cfg(test)]
#[path = "dictionary_trace_bars.rs"]
mod trace_bars;
