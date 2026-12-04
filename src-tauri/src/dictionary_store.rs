//! The learner: evidence in `dictionary.db`, rules in settings.
//!
//! `dictionary.db` keeps evidence only (tables in `dictionary_db.rs`). What
//! applies lives in settings: `word_replacements` and `custom_words`. A pair
//! becomes a rule only by writing it there. The gates in `dictionary` give
//! each sighting a [`Decision`]; this module applies it:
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
//! a History edit of a term over a heard form that is no common word.
//! Capture always waits for a second dictation. At most one question per
//! dictation. A rejected pair stays rejected. A learned rule that the person
//! puts back is held again, with no question; a rule the person accepted is
//! never demoted. A Custom Word the learner added leaves the bias list after
//! 90 days without use.
//!
//! Who owns a rule: `learning.rule_written` is 1 only when the learner wrote
//! the rule into settings. Undo and demotion remove only such a rule, with
//! the Custom Word the learner added for it; a rule the person typed, or one
//! copied from the old table, stays. A missing rule is never read as an
//! answer: only the person's explicit removal (Settings, Undo, Ignore)
//! rejects a pair. Settings' two lists change one item at a time, under the
//! same lock as the learner ([`edit_custom_words`], [`edit_word_replacements`]).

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
/// Daily counts (`counters`, `usage_daily`) older than this are deleted.
const DAILY_KEEP_SECS: i64 = 90 * 24 * 60 * 60;
/// Expired or held pairs, and heard sound forms, not seen this long are
/// deleted.
const EVIDENCE_KEEP_SECS: i64 = 180 * 24 * 60 * 60;
/// A rejected pair blocks relearning; it is deleted only when neither seen
/// nor changed for this long.
const REJECTED_KEEP_SECS: i64 = 365 * 24 * 60 * 60;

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
    /// unknown. A rule is scoped to it only on request, or when its `from` is a common
    /// word in another spoken language.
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

/// True when `rule` writes `after` for `before`, the way an edit read
/// it. A rule whose two sides differ only in case ("neon" -> "Neon") is
/// compared with case, so the same fix made again is not read backwards.
fn rule_maps(rule: &WordReplacement, before: &str, after: &str) -> bool {
    if key(&rule.from) == key(&rule.to) {
        rule.from.trim() == before.trim() && rule.to.trim() == after.trim()
    } else {
        key(&rule.from) == key(before) && key(&rule.to) == key(after)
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
    /// Another rule already writes snything else for this sound.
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

/// Records one sighting. Returns the row, whether it is new, and whether
/// this dictation is new for it (a second read of the same paste counts
/// nothing). A new row starts in `state`. The person's corrections (History,
/// capture) count as dictations; fuzzy's count apart, with [`FUZZY_PREFIX`].
#[allow(clippy::too_many_arguments)]
fn record_sighting(
    conn: &Connection,
    pair: &LearnedPair,
    source: &str,
    dictation: &str,
    language: &str,
    state: &str,
    now: i64,
) -> Result<(DictionaryRow, bool, bool)> {
    let evidence: Vec<String> = if is_evidence(source) {
        vec![dictation.to_string()]
    } else {
        vec![format!("{FUZZY_PREFIX}{dictation}")]
    };
    if let Some(existing) = get_by_keys(conn, &pair.from, &pair.to)? {
        let mut ids = stored_dictations(conn, existing.id)?;
        let fresh = evidence.iter().any(|id| !ids.contains(id));
        if !fresh {
            return Ok((existing, false, false));
        }
        for id in evidence {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        if ids.len() > MAX_DICTATIONS {
            ids.drain(..ids.len() - MAX_DICTATIONS);
        }
        // A sighting with the heard form in another casing ("catalyst" after
        // "Catalyst") shows the rule must match either: drop `match_case`.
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
        return Ok((require(conn, existing.id)?, false, true));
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
    Ok((row, true, true))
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
    /// The pair's language when its `from` is a common word in another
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
        // Reading the feedback takes what the tier wrote in this paste. A
        // read that may be mid-edit leaves it for the final read.
        let kept = (!ctx.close.is_final()).then(|| {
            let hits = crate::dictionary_sound::take_recent(dictation);
            crate::dictionary_sound::remember(dictation, hits.clone());
            hits
        });
        let feedback = SoundFeedback::read(conn, settings, original, corrected, dictation)?;
        if let Some(hits) = kept.filter(|hits| !hits.is_empty()) {
            crate::dictionary_sound::remember(dictation, hits);
        }
        Some(feedback)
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
            .any(|rule| rule_maps(rule, &pair.to, &pair.from));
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

    if let Some(sound) = &sound {
        sound.apply(conn, settings, &pairs, corrected, ctx.close, now)?;
    }

    let mut fresh = false;
    for pair in &pairs {
        fresh |= observe_pair(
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
    // The live metric counts the person's corrections, not fuzzy's guesses,
    // and a paste once however often it is read.
    if is_evidence(source) && (fresh || !reverted.is_empty()) {
        add_corrections(conn, now, 1)?;
    }
    // A heard form is taught to the sound tier as evidence for its term only
    // once a rule writes that term from it, or the person fixed it
    // explicitly. A held pair's form would otherwise let the tier write what
    // the learner still holds back. A rejected surface stays rejected.
    if sound.is_some() {
        for pair in pairs.iter().filter(|pair| pair.to_class.is_term()) {
            let ruled =
                get_by_keys(conn, &pair.from, &pair.to)?.is_some_and(|row| row.state == "active");
            let explicit_term = source == "history" && pair.decision == Decision::Term;
            if ruled || explicit_term {
                teach_form(conn, &pair.to, &pair.from, &spoken, dictation, now)?;
            }
            let learned_now = outcome.notices.iter().any(|notice| {
                notice.kind == crate::correction_notices::CorrectionNoticeKind::Learned
                    && key(&notice.entry.right) == key(&pair.to)
            });
            if learned_now {
                // The held forms that made the term repeat ("JNE" before
                // "JNR") are its evidence too, now that it writes.
                for (heard, ids) in held_forms_of(conn, &pair.to)? {
                    for id in ids.iter().filter(|id| !id.starts_with(FUZZY_PREFIX)) {
                        teach_form(conn, &pair.to, &heard, &spoken, id, now)?;
                    }
                }
            }
        }
    }
    count_notices(conn, now, &outcome)?;
    Ok(outcome)
}

#[path = "dictionary_store_sound.rs"]
mod sound_evidence;
pub(crate) use sound_evidence::{load_sound_state, record_sound_applied, term_dictations};
use sound_evidence::{teach_form, SoundFeedback};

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
/// offered pairs not seen for 60 (so at most 3 wait, each at most 30
/// days). Returns `(expired, forgotten)`.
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

/// Rows deleted by [`prune_old`], per table.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Pruned {
    pub counters: usize,
    pub usage_daily: usize,
    pub learning: usize,
    pub sound_forms: usize,
}

/// Deletes what the learner no longer needs, so `dictionary.db` keeps only
/// recent local data: daily counts older than 90 days, expired or held
/// pairs not seen for 180 days, rejected pairs neither seen nor changed for
/// 365 days, and heard sound forms not seen for 180 days. Active pairs,
/// taught forms, and rejected forms (they block a match) stay. One
/// immediate transaction; never changes `user_version`.
pub(crate) fn prune_old(conn: &mut Connection, now: i64) -> Result<Pruned> {
    let tx = begin_write(conn)?;
    let oldest_day = local_day(now - DAILY_KEEP_SECS);
    let pruned = Pruned {
        counters: tx.execute("DELETE FROM counters WHERE day < ?1", [&oldest_day])?,
        usage_daily: tx.execute("DELETE FROM usage_daily WHERE day < ?1", [&oldest_day])?,
        learning: tx.execute(
            "DELETE FROM learning WHERE state IN (?1, ?2, ?3, ?4) AND last_seen < ?5",
            params![EXPIRED, HELD, HELD_ASK, OFFERED, now - EVIDENCE_KEEP_SECS],
        )? + tx.execute(
            "DELETE FROM learning WHERE state = 'rejected'
             AND last_seen < ?1 AND updated_at < ?1",
            [now - REJECTED_KEEP_SECS],
        )?,
        sound_forms: tx.execute(
            "DELETE FROM sound_forms WHERE polarity = 'heard' AND last_seen < ?1",
            [now - EVIDENCE_KEEP_SECS],
        )?,
    };
    tx.commit()?;
    Ok(pruned)
}

/// What a sighting does to a pair that is neither active nor answered.
#[derive(Debug, PartialEq)]
enum Step {
    Activate,
    Ask,
    Hold,
    Offer,
}

/// How many of the person's dictations wrote `term` over any heard form, as
/// the learner's own rows record them (rejected and expired rows aside).
/// Fuzzy's guesses never count. A History fix that only added the Custom
/// Word has no row; its form is the sound tier's evidence
/// ([`term_dictations`]), so callers take the larger of the two.
fn term_person_dictations(conn: &Connection, term: &str) -> Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT dictations FROM learning
         WHERE to_key = ?1 AND state NOT IN ('rejected', ?2)",
    )?;
    let rows = stmt.query_map(params![key(term), EXPIRED], |row| row.get::<_, String>(0))?;
    let mut ids: HashSet<String> = HashSet::new();
    for row in rows {
        let list: Vec<String> = serde_json::from_str(&row?).unwrap_or_default();
        ids.extend(list.into_iter().filter(|id| !id.starts_with(FUZZY_PREFIX)));
    }
    Ok(ids.len())
}

/// The heard forms of `term`'s held pairs (not `held_ask`: those are words
/// people say), with the dictations that showed each.
fn held_forms_of(conn: &Connection, term: &str) -> Result<Vec<(String, Vec<String>)>> {
    let mut stmt = conn
        .prepare("SELECT from_text, dictations FROM learning WHERE to_key = ?1 AND state = ?2")?;
    let rows = stmt
        .query_map(params![key(term), HELD], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .map(|(heard, ids)| (heard, serde_json::from_str(&ids).unwrap_or_default()))
        .collect())
}

fn set_rule_written(conn: &Connection, id: i64, written: bool) -> Result<()> {
    conn.execute(
        "UPDATE learning SET rule_written = ?2 WHERE id = ?1",
        params![id, written],
    )?;
    Ok(())
}

/// True when the learner wrote the pair's rule into settings.
pub(crate) fn rule_written(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT rule_written FROM learning WHERE id = ?1",
        params![id],
        |row| row.get::<_, i64>(0),
    )? != 0)
}

/// Applies the decision table to one sighting:
/// nothing shows at a first sighting except a rule that acts at once; a
/// held pair acts, or asks once, when a second dictation shows it. Returns
/// whether this dictation was new for the pair.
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
) -> Result<bool> {
    let explicit = source == "history";
    match pair.decision {
        Decision::Term => {
            if add_learned_term(conn, settings, &pair.to, now)? {
                outcome.settings_changed = true;
            }
            return Ok(false);
        }
        Decision::Drop => return Ok(false),
        _ => {}
    }
    let first_state = match pair.decision {
        Decision::HoldAsk => HELD_ASK,
        Decision::Offer => OFFERED,
        _ => HELD,
    };
    let (row, is_new, fresh) =
        record_sighting(conn, pair, source, dictation, language, first_state, now)?;
    let report = |outcome: &mut Outcome, row: DictionaryRow| {
        if is_new {
            outcome.report.added.push(row);
        } else {
            outcome.report.known.push(row);
        }
    };
    let row = if row.state == "active" && !has_rule(settings, &row.wrong, &row.right) {
        // The rule is gone, and no explicit removal said so (that rejects
        // the pair): an older build or a lost write. Not an answer, so the
        // pair starts again from this sighting.
        set_state(conn, row.id, HELD, false, now)?;
        set_rule_written(conn, row.id, false)?;
        conn.execute(
            "UPDATE learning SET dictations = ?2 WHERE id = ?1",
            params![row.id, serde_json::to_string(&[dictation])?],
        )?;
        count(conn, now, "rule_missing", 1)?;
        require(conn, row.id)?
    } else {
        row
    };
    match row.state.as_str() {
        "rejected" => {
            outcome.report.known.push(row);
            return Ok(fresh);
        }
        // Left to expire: as good as a no, unless the person now fixes the
        // term by hand in History.
        EXPIRED if !(explicit && pair.decision == Decision::Act) => {
            outcome.report.known.push(row);
            return Ok(fresh);
        }
        "active" => {
            if !row.match_case
                && rule_written(conn, row.id)?
                && relax_match_case(settings, &row.wrong, &row.right)
            {
                // Only a rule the learner wrote follows what it sees.
                outcome.settings_changed = true;
            }
            outcome.report.known.push(require(conn, row.id)?);
            return Ok(fresh);
        }
        // A question already waits. Only an explicit edit of a term answers
        // it; anything else leaves it as it is.
        "proposed" if !(explicit && pair.decision == Decision::Act) => {
            outcome.report.known.push(row);
            return Ok(fresh);
        }
        HELD | HELD_ASK | OFFERED if !is_new && fresh && is_evidence(source) => {
            count(conn, now, "repeat_correction", 1)?;
        }
        _ => {}
    }

    let (person, _fuzzy) = dictation_counts(&stored_dictations(conn, row.id)?);
    // A term the person wrote over a non-word or a phrase in two dictations
    // repeats, whatever the model wrote each time ("JNE", then "JNR"): the
    // evidence is the term's, not the exact pair's.
    let term_repeated = is_evidence(source)
        && pair.to_class.is_term()
        && matches!(pair.from_class, FromClass::NotAWord | FromClass::Phrase)
        && term_person_dictations(conn, &pair.to)?.max(term_dictations(conn, &pair.to)?) >= 2;
    // A second dictation of the person's own shows the fix. Fuzzy's guess is
    // a machine's: it never stands in for the person.
    let pair_repeated = person >= 2;
    let repeated = pair_repeated || term_repeated;
    if fresh && term_repeated && !pair_repeated && pair.decision != Decision::Act {
        count(conn, now, "term_repeat", 1)?;
    }
    let asks_on_repeat = row.state == HELD_ASK || pair.decision == Decision::HoldAsk;
    let step = match pair.decision {
        Decision::Act => Step::Activate,
        Decision::Offer => Step::Offer,
        // Fuzzy alone never acts or asks.
        _ if person == 0 => Step::Hold,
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
            if fresh {
                count(conn, now, "offer", 1)?;
            }
            report(outcome, require(conn, row.id)?);
        }
        Step::Hold => {
            if row.state == HELD && pair.decision == Decision::HoldAsk {
                set_state(conn, row.id, HELD_ASK, false, now)?;
            }
            if fresh {
                count(conn, now, "hold", 1)?;
            }
            report(outcome, require(conn, row.id)?);
        }
        Step::Ask => ask_once(conn, pair, row, is_new, dictation, now, outcome)?,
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
                    ask_once(conn, pair, row, is_new, dictation, now, outcome)?;
                }
                Activation::Conflict => {
                    set_state(conn, row.id, HELD_ASK, false, now)?;
                    count(conn, now, "hold", 1)?;
                    report(outcome, require(conn, row.id)?);
                }
                // The person's own rule already writes this: nothing
                // changed, so no notice and nothing to undo. The pair stays
                // as it was, and the rule stays theirs.
                Activation::AlreadyThere => {
                    if fresh {
                        count(conn, now, "already_ruled", 1)?;
                    }
                    report(outcome, require(conn, row.id)?);
                }
                Activation::Added => {
                    outcome.settings_changed = true;
                    // The Custom Word comes with the rule, never before it.
                    if pair.to_class == ToClass::Name
                        && add_learned_term(conn, settings, &row.right, now)?
                    {
                        outcome.settings_changed = true;
                    }
                    set_state(conn, row.id, "active", false, now)?;
                    set_rule_written(conn, row.id, true)?;
                    let row = require(conn, row.id)?;
                    outcome.notices.push(NoticeRequest::learned(row.clone()));
                    report(outcome, row);
                }
            }
        }
    }
    Ok(fresh)
}

/// Raises the pair's one question, unless a question was already raised for
/// this dictation (by this call or an earlier read of the same paste) or
/// [`MAX_WAITING`] questions already wait. A question that must wait stays
/// held and asks at its next sighting.
fn ask_once(
    conn: &Connection,
    pair: &LearnedPair,
    row: DictionaryRow,
    is_new: bool,
    dictation: &str,
    now: i64,
    outcome: &mut Outcome,
) -> Result<()> {
    use crate::correction_notices::CorrectionNoticeKind;
    let asked_here = outcome
        .notices
        .iter()
        .any(|n| n.kind == CorrectionNoticeKind::Ask);
    let waiting: i64 = conn.query_row(
        "SELECT COUNT(*) FROM learning WHERE state = 'proposed'",
        [],
        |r| r.get(0),
    )?;
    // Each waiting question keeps the dictations that showed it; one that
    // holds this dictation was asked about this paste.
    let asked_for_dictation: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM learning WHERE state = 'proposed' AND id != ?1
             AND instr(dictations, ?2) > 0)",
        params![row.id, format!("\"{dictation}\"")],
        |r| r.get(0),
    )?;
    let asked = asked_here || asked_for_dictation || waiting >= MAX_WAITING;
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
/// what was heard: the rule and its learned Custom Word leave settings, the
/// heard form stops being a sound form of the term, and the pair is held
/// again from scratch, with no question. Only a rule the learner wrote and
/// the person never accepted is demoted; a rule the person typed or
/// accepted stays. Returns every reverted `(rule output, heard form)`.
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
            .find(|rule| rule_maps(rule, &after, &before))
            .cloned();
        let Some(rule) = rule else {
            continue;
        };
        reverted.push((before.clone(), after.clone()));
        let Some(row) = get_by_keys(conn, &rule.from, &rule.to)? else {
            continue; // typed in Settings by the person
        };
        if row.state != "active" || user_owned(conn, row.id)? || !rule_written(conn, row.id)? {
            continue;
        }
        if remove_rule(settings, &rule.from, &rule.to) {
            outcome.settings_changed = true;
        }
        outcome.settings_changed |= remove_learned_term(conn, settings, &rule.to)?;
        sound_evidence::reject_form(conn, &rule.to, &rule.from, now)?;
        set_state(conn, row.id, HELD, false, now)?;
        set_rule_written(conn, row.id, false)?;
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
/// rule that wrote snything else for the same sound, and the pair becomes
/// the person's, never demoted. A rule the person already has for the pair
/// stays as they wrote it.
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
    let mut written = rule_written(conn, id)?;
    match add_rule(
        settings,
        &row.wrong,
        &row.right,
        row.match_case,
        language.clone(),
    ) {
        Activation::Added => written = true,
        Activation::AlreadyThere => {}
        Activation::Conflict => {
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
                        set_rule_written(conn, other.id, false)?;
                    }
                }
            }
            add_rule(settings, &row.wrong, &row.right, row.match_case, language);
            written = true;
        }
    }
    if crate::dictionary::is_namey(&row.right, false) {
        add_learned_term(conn, settings, &row.right, now)?;
    }
    outcome.settings_changed = true;
    set_state(conn, id, "active", true, now)?;
    set_rule_written(conn, id, written)?;
    // Accepted: the heard form is the term's evidence now.
    let spoken = settings.spoken_languages.clone();
    teach_form(
        conn,
        &row.right,
        &row.wrong,
        &spoken,
        &format!("confirm:{id}"),
        now,
    )?;
    outcome.report.added.push(require(conn, id)?);
    Ok(outcome)
}

/// Rejects a pair for good: the person said no (Undo, Ignore, or removing
/// the rule in Settings). Undo takes back exactly what the learning added:
/// the rule if the learner wrote it, the Custom Word if the learner added it
/// for that rule. The heard form never becomes the term by sound again. A
/// rule the person typed stays.
pub(crate) fn reject(
    conn: &Connection,
    settings: &mut AppSettings,
    id: i64,
    now: i64,
) -> Result<Outcome> {
    let row = require(conn, id)?;
    let mut outcome = Outcome::default();
    let written = rule_written(conn, id)?;
    match row.state.as_str() {
        "proposed" => count(conn, now, "ask_rejected", 1)?,
        "active" if written && !user_owned(conn, id)? => count(conn, now, "learned_undone", 1)?,
        _ => {}
    }
    if row.state == "active" && written {
        outcome.settings_changed |= remove_rule(settings, &row.wrong, &row.right);
        outcome.settings_changed |= remove_learned_term(conn, settings, &row.right)?;
    }
    sound_evidence::reject_form(conn, &row.right, &row.wrong, now)?;
    set_state(conn, id, "rejected", true, now)?;
    set_rule_written(conn, id, false)?;
    outcome.report.known.push(require(conn, id)?);
    Ok(outcome)
}

/// One row of the old `dictionary` table.
type OldRow = (String, String, String, String, bool, i64, String, i64, bool);

/// Carries the rows of the old `dictionary` table into `learning`, once.
/// Active rows the person made (already copied into settings by
/// `dictionary_import`) become the person's pairs, with the casing the
/// import gave their rule; disabled and rejected rows stay rejected;
/// proposed rows pass the gates again, and the noise among them is dropped.
/// Rows the old automatic learner activated only fired near their context
/// words, so they are held as learned pairs, not the person's: a new
/// dictation must show them again before a rule writes them everywhere.
/// The old table is only read.
pub(crate) fn carry_over_old_rows(
    conn: &Connection,
    settings: &AppSettings,
    now: i64,
) -> Result<usize> {
    let spoken = settings.spoken_languages.as_slice();
    let has_old: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'dictionary')",
        [],
        |row| row.get(0),
    )?;
    if !has_old {
        return Ok(0);
    }
    let person = crate::dictionary_import::person_owned_clause(conn)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT wrong, right, source, state, enabled, seen_count, language, created_at,
             NOT ({person})
         FROM dictionary WHERE app_id = '' ORDER BY id"
    ))?;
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
                row.get::<_, i64>(8)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<Vec<OldRow>>>()?;
    let mut carried = 0;
    for (wrong, right, source, state, enabled, seen, language, created, auto) in old {
        let (wrong, right) = (wrong.trim(), right.trim());
        if wrong.is_empty() || right.is_empty() {
            continue;
        }
        let imported_case = settings
            .word_replacements
            .iter()
            .find(|rule| key(&rule.from) == key(wrong) && key(&rule.to) == key(right))
            .is_some_and(|rule| rule.match_case);
        let (state, user_owned, match_case, last_seen) = match (state.as_str(), enabled) {
            ("active", true) if auto => {
                let match_case = classify_pair(
                    wrong,
                    right,
                    &LearnContext {
                        spoken,
                        ..Default::default()
                    },
                )
                .is_some_and(|pair| pair.match_case);
                (HELD, false, match_case, now)
            }
            ("active", true) => ("active", true, imported_case, created),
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
                    Some((Decision::Hold, pair)) => (HELD, false, pair.match_case, created),
                    Some((Decision::HoldAsk, pair)) => (HELD_ASK, false, pair.match_case, created),
                    _ => continue,
                }
            }
            _ => ("rejected", true, false, created),
        };
        carried += conn.execute(
            "INSERT OR IGNORE INTO learning
               (from_text, to_text, from_key, to_key, state, source, match_case, language,
                user_owned, seen_count, dictations, first_seen, last_seen, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, '[]', ?11, ?12, ?13)",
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
                last_seen,
                now,
            ],
        )?;
    }
    Ok(carried)
}

/// The `meta` key that says [`hold_auto_learned_rules`] ran.
const AUTO_HELD_MARKER: &str = "auto_learned_held";

/// Once, on a store an earlier build already imported: a rule copied from a
/// row the old automatic learner activated lost the context words it needed,
/// so it fires everywhere. Each such rule leaves settings (when it is still
/// exactly as imported) and its pair is held as learned, not the person's.
/// True when settings changed.
pub(crate) fn hold_auto_learned_rules(
    conn: &Connection,
    settings: &mut AppSettings,
    now: i64,
) -> Result<bool> {
    if crate::dictionary_db::meta_get(conn, AUTO_HELD_MARKER)?.is_some() {
        return Ok(false);
    }
    let mut changed = false;
    let has_auto: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('dictionary') WHERE name = 'auto_learned')",
        [],
        |row| row.get(0),
    )?;
    if has_auto {
        let mut stmt = conn.prepare(
            "SELECT wrong, right FROM dictionary
             WHERE app_id = '' AND state = 'active' AND enabled = 1 AND auto_learned = 1",
        )?;
        let auto = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (wrong, right) in auto {
            let Some(row) = get_by_keys(conn, wrong.trim(), right.trim())? else {
                continue;
            };
            // Carried over as the person's by an earlier build, and never
            // touched since: the learner did not write it, the person did
            // not answer it.
            if row.state != "active" || !user_owned(conn, row.id)? || rule_written(conn, row.id)? {
                continue;
            }
            changed |= remove_rule(settings, &row.wrong, &row.right);
            conn.execute(
                "UPDATE learning SET state = ?2, user_owned = 0, last_seen = ?3, updated_at = ?3
                 WHERE id = ?1",
                params![row.id, HELD, now],
            )?;
            count(conn, now, "auto_learned_held", 1)?;
        }
    }
    crate::dictionary_db::meta_set(conn, AUTO_HELD_MARKER, "1")?;
    Ok(changed)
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

/// What the exact and sound tiers did in one dictation. The transcription
/// path only appends; the paste thread drains it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Applied {
    /// Each replacement that fired, as `(from, to)`, once per firing.
    pub rules: Vec<(String, String)>,
    /// What each change wrote, Custom Words included; "" for a deletion.
    pub fixes: Vec<String>,
    /// Each change of the sound tier, as `(term, heard)`.
    pub sound: Vec<(String, String)>,
}

/// The dictation a note belongs to. Callers pass the same id to note and to
/// take, so a background file job's notes never reach a pasted dictation's
/// count. [`LEGACY_DICTATION`] is the id the old global calls use.
pub type AppliedId = u64;

/// The id [`note_applied`], [`note_sound`], and [`take_applied`] share, for
/// callers that do not pass one yet.
pub const LEGACY_DICTATION: AppliedId = 0;

/// Per dictation, oldest first. A dictation nobody takes is dropped once
/// [`MAX_OPEN`] newer ones exist.
static APPLIED: Mutex<Vec<(AppliedId, Applied)>> = Mutex::new(Vec::new());
/// A runaway loop must not grow a buffer without bound.
const MAX_APPLIED: usize = 512;
/// Dictations noted and not taken, at most.
const MAX_OPEN: usize = 16;

fn with_applied(id: AppliedId, change: impl FnOnce(&mut Applied)) {
    let mut open = APPLIED.lock().unwrap_or_else(|p| p.into_inner());
    let at = match open.iter().position(|(open_id, _)| *open_id == id) {
        Some(at) => at,
        None => {
            if open.len() >= MAX_OPEN {
                open.remove(0);
            }
            open.push((id, Applied::default()));
            open.len() - 1
        }
    };
    change(&mut open[at].1);
}

/// Notes what the exact tier just did in dictation `id`. Cheap: no I/O.
pub fn note_applied_to(id: AppliedId, rules: Vec<(String, String)>, fixes: Vec<String>) {
    if rules.is_empty() && fixes.is_empty() {
        return;
    }
    with_applied(id, |buffer| {
        let room = MAX_APPLIED.saturating_sub(buffer.rules.len());
        buffer.rules.extend(rules.into_iter().take(room));
        let room = MAX_APPLIED.saturating_sub(buffer.fixes.len());
        buffer.fixes.extend(fixes.into_iter().take(room));
    });
}

/// Notes what the sound tier just did in dictation `id`: each hit, and what
/// it wrote (counted with the exact tier's fixes). Cheap: no I/O.
pub fn note_sound_to(
    id: AppliedId,
    hits: Vec<crate::dictionary_sound::SoundHit>,
    wrote: Vec<String>,
) {
    if hits.is_empty() {
        return;
    }
    with_applied(id, |buffer| {
        let room = MAX_APPLIED.saturating_sub(buffer.sound.len());
        buffer
            .sound
            .extend(hits.into_iter().take(room).map(|hit| (hit.term, hit.heard)));
        let room = MAX_APPLIED.saturating_sub(buffer.fixes.len());
        buffer.fixes.extend(wrote.into_iter().take(room));
    });
}

/// Drains what was noted for dictation `id`.
pub fn take_applied_of(id: AppliedId) -> Applied {
    let mut open = APPLIED.lock().unwrap_or_else(|p| p.into_inner());
    match open.iter().position(|(open_id, _)| *open_id == id) {
        Some(at) => open.remove(at).1,
        None => Applied::default(),
    }
}

/// [`note_applied_to`] with [`LEGACY_DICTATION`]: every caller shares it,
/// so a file job's notes reach the next paste. Pass an id instead.
pub fn note_applied(rules: Vec<(String, String)>, fixes: Vec<String>) {
    note_applied_to(LEGACY_DICTATION, rules, fixes);
}

/// [`note_sound_to`] with [`LEGACY_DICTATION`]. Pass an id instead.
pub fn note_sound(hits: Vec<crate::dictionary_sound::SoundHit>, wrote: Vec<String>) {
    note_sound_to(LEGACY_DICTATION, hits, wrote);
}

/// [`take_applied_of`] with [`LEGACY_DICTATION`]. Pass an id instead.
pub fn take_applied() -> Applied {
    take_applied_of(LEGACY_DICTATION)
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
// Settings' two lists, one item at a time
// ---------------------------------------------------------------------------

/// One change to the Custom Words, as Settings sends it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CustomWordEdit {
    Add { word: String },
    Remove { word: String },
}

/// One change to the word replacements, as Settings sends it. A rule is
/// found by its `from` and `to` (any case) and its language.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WordReplacementEdit {
    Add {
        rule: WordReplacement,
    },
    Remove {
        rule: WordReplacement,
    },
    Replace {
        old: WordReplacement,
        new: WordReplacement,
    },
}

fn same_rule(a: &WordReplacement, b: &WordReplacement) -> bool {
    let lang = |r: &WordReplacement| r.language.as_deref().map(language_key);
    key(&a.from) == key(&b.from) && key(&a.to) == key(&b.to) && lang(a) == lang(b)
}

fn clean_rule(rule: &WordReplacement) -> Result<WordReplacement> {
    let from = rule.from.trim();
    if from.is_empty() {
        return Err(anyhow!("a replacement needs a word to find"));
    }
    Ok(WordReplacement {
        from: from.to_string(),
        to: rule.to.trim().to_string(),
        language: rule
            .language
            .as_deref()
            .map(language_key)
            .filter(|code| !code.is_empty()),
        match_case: rule.match_case,
    })
}

/// The person removed or rewrote the rule for `from` → `to` in Settings: an
/// active pair for it is answered no, as by Undo.
fn removed_by_person(
    conn: &Connection,
    settings: &mut AppSettings,
    from: &str,
    to: &str,
    now: i64,
) -> Result<()> {
    if let Some(row) = get_by_keys(conn, from, to)? {
        if row.state == "active" {
            reject(conn, settings, row.id, now)?;
        }
    }
    Ok(())
}

/// The person wrote the rule for `from` → `to` themselves: its pair, if
/// any, is theirs and the rule is not the learner's to take back.
fn written_by_person(conn: &Connection, from: &str, to: &str, now: i64) -> Result<()> {
    if let Some(row) = get_by_keys(conn, from, to)? {
        set_state(conn, row.id, "active", true, now)?;
        set_rule_written(conn, row.id, false)?;
    }
    Ok(())
}

/// Applies one change to the Custom Words. Fails when the list no longer
/// holds what the change expects (another window or the learner changed
/// it), so Settings reloads instead of overwriting.
pub(crate) fn edit_custom_words(
    conn: &Connection,
    settings: &mut AppSettings,
    edit: &CustomWordEdit,
) -> Result<Outcome> {
    let mut outcome = Outcome::default();
    match edit {
        CustomWordEdit::Add { word } => {
            let word = word.trim();
            if word.is_empty() {
                return Err(anyhow!("a Custom Word cannot be empty"));
            }
            if settings.custom_words.iter().any(|w| key(w) == key(word)) {
                return Err(anyhow!("\"{word}\" is already a Custom Word"));
            }
            settings.custom_words.push(word.to_string());
        }
        CustomWordEdit::Remove { word } => {
            let before = settings.custom_words.len();
            settings.custom_words.retain(|w| key(w) != key(word));
            if settings.custom_words.len() == before {
                return Err(anyhow!("\"{}\" is not a Custom Word", word.trim()));
            }
        }
    }
    // Either way the word is now the person's choice, not the learner's.
    let word = match edit {
        CustomWordEdit::Add { word } | CustomWordEdit::Remove { word } => word,
    };
    conn.execute(
        "UPDATE usage SET learned = 0 WHERE kind = 'term' AND key = ?1",
        params![key(word)],
    )?;
    outcome.settings_changed = true;
    Ok(outcome)
}

/// Applies one change to the word replacements. Removing or rewriting a
/// rule the learner wrote answers its pair no; adding a rule makes its pair,
/// if any, the person's. Fails when the list no longer holds what the change
/// expects.
pub(crate) fn edit_word_replacements(
    conn: &Connection,
    settings: &mut AppSettings,
    edit: &WordReplacementEdit,
    now: i64,
) -> Result<Outcome> {
    let mut outcome = Outcome::default();
    let clash = |rules: &[WordReplacement], rule: &WordReplacement, except: Option<usize>| {
        rules.iter().enumerate().any(|(i, other)| {
            Some(i) != except
                && key(&other.from) == key(&rule.from)
                && languages_overlap(other.language.as_deref(), rule.language.as_deref())
        })
    };
    match edit {
        WordReplacementEdit::Add { rule } => {
            let rule = clean_rule(rule)?;
            if clash(&settings.word_replacements, &rule, None) {
                return Err(anyhow!(
                    "a replacement for \"{}\" already exists",
                    rule.from
                ));
            }
            written_by_person(conn, &rule.from, &rule.to, now)?;
            settings.word_replacements.push(rule);
        }
        WordReplacementEdit::Remove { rule } => {
            let Some(at) = settings
                .word_replacements
                .iter()
                .position(|r| same_rule(r, rule))
            else {
                return Err(anyhow!(
                    "the replacement for \"{}\" changed",
                    rule.from.trim()
                ));
            };
            let removed = settings.word_replacements.remove(at);
            removed_by_person(conn, settings, &removed.from, &removed.to, now)?;
        }
        WordReplacementEdit::Replace { old, new } => {
            let new = clean_rule(new)?;
            let Some(at) = settings
                .word_replacements
                .iter()
                .position(|r| same_rule(r, old))
            else {
                return Err(anyhow!(
                    "the replacement for \"{}\" changed",
                    old.from.trim()
                ));
            };
            if clash(&settings.word_replacements, &new, Some(at)) {
                return Err(anyhow!("a replacement for \"{}\" already exists", new.from));
            }
            let previous = std::mem::replace(&mut settings.word_replacements[at], new.clone());
            let same_pair =
                key(&previous.from) == key(&new.from) && key(&previous.to) == key(&new.to);
            if same_pair {
                // Only its options changed: the pair is now the person's,
                // and Undo may still take back the rule the learner wrote.
                if let Some(row) = get_by_keys(conn, &new.from, &new.to)? {
                    if row.state == "active" {
                        set_state(conn, row.id, "active", true, now)?;
                    }
                }
            } else {
                // `reject` must not find the new rule under the old keys.
                removed_by_person(conn, settings, &previous.from, &previous.to, now)?;
                written_by_person(conn, &new.from, &new.to, now)?;
            }
        }
    }
    outcome.settings_changed = true;
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

/// How long a write waits for another connection to `dictionary.db` (a
/// second Handy process, a backup tool) before it fails.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Starts a write transaction that takes the write lock at once. A deferred
/// one reads first and fails with "database is locked" when another
/// connection writes in between; an immediate one waits its turn.
pub(crate) fn begin_write(conn: &mut Connection) -> Result<rusqlite::Transaction<'_>> {
    Ok(conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // A panic while held leaves nothing half-done: the transaction rolled
    // back and settings were not written. Keep learning.
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub struct DictionaryManager {
    app_handle: AppHandle,
    /// One connection for the life of the app, shared by every call.
    conn: Mutex<Connection>,
    /// Keeps a read-modify-write of the store and of settings' two lists in
    /// one order when capture, History, the overlay, and Settings act at
    /// once. Taken before `conn`.
    mutation_lock: Mutex<()>,
}

impl DictionaryManager {
    /// Opens the store. `HistoryManager::new` must have run first: it moves
    /// entries out of `history.db` from older builds.
    pub fn new(app_handle: &AppHandle) -> Result<Self> {
        let app_data_dir = crate::portable::app_data_dir(app_handle)?;
        let db_path = app_data_dir.join(crate::dictionary_db::FILE_NAME);
        let mut conn = crate::dictionary_db::open(&db_path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let created = crate::dictionary_db::ensure_learning_tables(&conn)?;
        // The paste path reads settings; copy the old active rows there once.
        crate::dictionary_import::run_once(app_handle, &conn);
        if created {
            let settings = crate::settings::get_settings(app_handle);
            match carry_over_old_rows(&conn, &settings, now()) {
                Ok(count) => info!("dictionary: carried {count} pairs into the evidence store"),
                Err(err) => warn!("dictionary: could not carry pairs over: {err}"),
            }
        }
        let mut settings = crate::settings::get_settings(app_handle);
        match hold_auto_learned_rules(&conn, &mut settings, now()) {
            Ok(true) => {
                info!("dictionary: rules the old automatic learner made are held again");
                crate::settings::write_settings(app_handle, settings);
            }
            Ok(false) => {}
            Err(err) => warn!("dictionary: could not hold old automatic rules: {err}"),
        }
        match expire_waiting(&conn, now()) {
            Ok((0, 0)) => {}
            Ok((expired, forgotten)) => {
                info!("dictionary: {expired} questions expired, {forgotten} held pairs forgotten")
            }
            Err(err) => warn!("dictionary: could not expire waiting pairs: {err}"),
        }
        match prune_old(&mut conn, now()) {
            Ok(pruned) if pruned == Pruned::default() => {}
            Ok(pruned) => info!("dictionary: deleted old rows: {pruned:?}"),
            Err(err) => warn!("dictionary: could not delete old rows: {err}"),
        }
        let manager = Self {
            app_handle: app_handle.clone(),
            conn: Mutex::new(conn),
            mutation_lock: Mutex::new(()),
        };
        manager.refresh_usage(&lock(&manager.conn));
        Ok(manager)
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
    /// one immediate transaction, then writes settings' two lists, publishes
    /// notices, and tells the windows. Settings are read again just before
    /// the write, so a change to any other setting made meanwhile stays.
    fn mutate_with<R>(
        &self,
        change: impl FnOnce(&Connection, &mut AppSettings) -> Result<(Outcome, R)>,
    ) -> Result<(LearnReport, R)> {
        let _guard = lock(&self.mutation_lock);
        let mut conn = lock(&self.conn);
        let mut settings = crate::settings::get_settings(&self.app_handle);
        let tx = begin_write(&mut conn)?;
        let (outcome, extra) = change(&tx, &mut settings)?;
        tx.commit()?;
        if outcome.settings_changed {
            let mut fresh = crate::settings::get_settings(&self.app_handle);
            fresh.custom_words = settings.custom_words;
            fresh.word_replacements = settings.word_replacements;
            crate::settings::write_settings(&self.app_handle, fresh);
        }
        self.refresh_usage(&conn);
        drop(conn);
        let _ = self.app_handle.emit(ENTRIES_CHANGED_EVENT, ());
        crate::correction_notices::enqueue(&self.app_handle, outcome.notices);
        Ok((outcome.report, extra))
    }

    fn mutate(
        &self,
        change: impl FnOnce(&Connection, &mut AppSettings) -> Result<Outcome>,
    ) -> Result<LearnReport> {
        Ok(self
            .mutate_with(|conn, settings| Ok((change(conn, settings)?, ())))?
            .0)
    }

    /// Every pair, newest change first.
    pub fn list(&self) -> Result<Vec<DictionaryRow>> {
        list_rows(&lock(&self.conn))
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
    /// capture for its coverage.
    pub fn count_event(&self, name: &str) {
        if let Err(err) = count(&lock(&self.conn), now(), name, 1) {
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
        let mut conn = lock(&self.conn);
        let tx = begin_write(&mut conn)?;
        record_usage(&tx, custom_words, text, applied, fixes, now())?;
        record_sound_applied(&tx, text, sound, now())?;
        tx.commit()?;
        self.refresh_usage(&conn);
        drop(conn);
        let _ = self.app_handle.emit(STATS_CHANGED_EVENT, ());
        Ok(())
    }

    /// Today's and the last 7 days' totals, for the Settings line.
    pub fn dictation_stats(&self) -> Result<DictationStats> {
        dictation_stats(&lock(&self.conn), now())
    }

    /// Use counts per term and rule, and the last 30 days.
    pub fn usage_report(&self) -> Result<UsageReport> {
        usage_report(&lock(&self.conn), now())
    }

    /// Accepts a pair from Settings or History (scope: the default language rule).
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

    /// Settings' one write path for the Custom Words. Returns the list as
    /// it now stands.
    pub fn edit_custom_words(&self, edit: &CustomWordEdit) -> Result<Vec<String>> {
        Ok(self
            .mutate_with(|conn, settings| {
                let outcome = edit_custom_words(conn, settings, edit)?;
                Ok((outcome, settings.custom_words.clone()))
            })?
            .1)
    }

    /// Settings' one write path for the word replacements. Returns the
    /// lists as they now stand (removing a learned rule can also take back
    /// its Custom Word).
    pub fn edit_word_replacements(
        &self,
        edit: &WordReplacementEdit,
    ) -> Result<(Vec<WordReplacement>, Vec<String>)> {
        Ok(self
            .mutate_with(|conn, settings| {
                let outcome = edit_word_replacements(conn, settings, edit, now())?;
                Ok((
                    outcome,
                    (
                        settings.word_replacements.clone(),
                        settings.custom_words.clone(),
                    ),
                ))
            })?
            .1)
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
            "we use Catalyst",
            "we use Katalyst",
            "history",
        );
        let r = rule(&s, "Catalyst").expect("rule written to settings");
        assert_eq!(r.to, "Katalyst");
        assert!(r.match_case, "a mid-sentence capital keeps its casing");
        assert_eq!(r.language, None);
        assert!(s.custom_words.contains(&"Katalyst".to_string()));
        assert!(out.settings_changed);
        assert_eq!(kinds(&out), vec![Learned]);
        assert_eq!(out.report.added[0].state, "active");
    }

    #[test]
    fn a_name_over_a_real_word_asks_once_on_a_repeat_and_shows_nothing_before() {
        let (conn, mut s) = (fresh(), settings());
        let first = edit(&conn, &mut s, "we use Pareda", "we use Parera", "capture");
        assert!(rule(&s, "Pareda").is_none());
        assert!(first.notices.is_empty(), "nothing at the first sighting");
        assert_eq!(first.report.added[0].state, HELD_ASK);
        assert!(s.custom_words.is_empty(), "a held pair adds no Custom Word");

        // The same dictation again (History and capture of one paste).
        let again = edit(&conn, &mut s, "we use Pareda", "we use Parera", "capture");
        assert!(again.notices.is_empty());

        let second = edit(
            &conn,
            &mut s,
            "flying to Pareda tomorrow",
            "flying to Parera tomorrow",
            "capture",
        );
        assert!(rule(&s, "Pareda").is_none(), "a question, not a rule");
        assert_eq!(kinds(&second), vec![Ask]);
        assert_eq!(second.report.known[0].state, "proposed");
        // Answered or not, it never asks again.
        let third = edit(
            &conn,
            &mut s,
            "back from Pareda now",
            "back from Parera now",
            "capture",
        );
        assert!(third.notices.is_empty());
        assert_eq!(counter(&conn, "ask_shown"), 1);
        // The second read of the first paste counts nothing; the third
        // dictation finds the question waiting and leaves it as it is.
        assert_eq!(counter(&conn, "repeat_correction"), 1);
    }

    #[test]
    fn capture_acts_only_when_a_second_dictation_shows_the_fix() {
        // A final read of a name over a phrase no one says still waits: one
        // read can be a word typed halfway.
        let (conn, mut s) = (fresh(), settings());
        let final_read = |s: &mut AppSettings, text: &str| {
            observe_edit(
                &conn,
                s,
                text,
                &text.replace("super base", "Supabase"),
                "capture",
                Some("en"),
                Close::NextDictation,
                1_000,
            )
            .unwrap()
        };
        let first = final_read(&mut s, "open super base now");
        assert!(first.notices.is_empty());
        assert_eq!(first.report.added[0].state, HELD);
        assert!(s.custom_words.is_empty() && s.word_replacements.is_empty());
        let second = final_read(&mut s, "we pay super base");
        assert_eq!(kinds(&second), vec![Learned]);
        assert!(rule(&s, "super base").is_some());
        assert!(s.custom_words.contains(&"Supabase".to_string()));

        // Read before the next dictation, the same: held, then a habit.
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
    fn a_heard_non_word_at_its_first_final_capture_holds() {
        // "the nights won the game" -> "the Knights", read final,
        // once. It must not rewrite every "nights".
        let (conn, mut s) = (fresh(), settings());
        let out = edit(
            &conn,
            &mut s,
            "I use JNR daily",
            "I use Yoiner daily",
            "capture",
        );
        assert!(out.notices.is_empty());
        assert!(s.word_replacements.is_empty() && s.custom_words.is_empty());
        assert_eq!(out.report.added[0].state, HELD);
        // History, explicit, still acts at once.
        let (conn, mut s) = (fresh(), settings());
        let out = edit(
            &conn,
            &mut s,
            "I use JNR daily",
            "I use Yoiner daily",
            "history",
        );
        assert_eq!(kinds(&out), vec![Learned]);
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
        let text = "ask Pareda and Gomes";
        let fixed = "ask Parera and Gomez";
        edit(&conn, &mut s, text, fixed, "capture");
        let second = edit(
            &conn,
            &mut s,
            "then Pareda and Gomes left",
            "then Parera and Gomez left",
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
    fn fuzzy_never_stands_in_for_the_persons_repeat() {
        // Fuzzy guessed it; one capture of the same paste agrees: still one
        // dictation of the person's, so it holds.
        let (conn, mut s) = (fresh(), settings());
        let text = "open super base now";
        observe_edit(
            &conn,
            &mut s,
            text,
            &text.replace("super base", "Supabase"),
            "fuzzy",
            Some("en"),
            Close::Unknown,
            1_000,
        )
        .unwrap();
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
        assert!(out.notices.is_empty(), "{:?}", kinds(&out));
        assert!(rule(&s, "super base").is_none());

        // A name over a word people say: no question from one person's fix.
        let (conn, mut s) = (fresh(), settings());
        edit(&conn, &mut s, "we use Pareda", "we use Parera", "fuzzy");
        let out = edit(&conn, &mut s, "go to Pareda", "go to Parera", "capture");
        assert!(out.notices.is_empty());
        assert!(rule(&s, "Pareda").is_none());
    }

    #[test]
    fn fuzzy_alone_never_asks() {
        let (conn, mut s) = (fresh(), settings());
        s.custom_words.push("Kortyx".into());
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
            assert!(out.notices.is_empty(), "{text}");
        }
        assert!(rule(&s, "cortex").is_none(), "a guess never acts by itself");
        assert_eq!(counter(&conn, "ask_shown"), 0);
    }

    #[test]
    fn a_name_over_a_common_word_is_offered_in_history_and_asks_in_capture() {
        let (conn, mut s) = (fresh(), settings());
        let out = edit(
            &conn,
            &mut s,
            "we shop at los today",
            "we shop at Lowes today",
            "history",
        );
        // "los" is a common Spanish word: History offers, never acts.
        assert!(
            rule(&s, "los").is_none(),
            "a common heard word is only offered"
        );
        assert!(out.notices.is_empty());
        assert_eq!(out.report.added[0].state, OFFERED);
        // One click accepts it, kept to English.
        confirm(&conn, &mut s, out.report.added[0].id, Scope::Default, 2_000).unwrap();
        let r = rule(&s, "los").expect("accepted");
        assert_eq!(r.language.as_deref(), Some("en"), "Spanish los stays");
        // The language unknown: still only offered.
        let (conn, mut s) = (fresh(), settings());
        let out = observe_edit(
            &conn,
            &mut s,
            "we shop at los today",
            "we shop at Lowes today",
            "history",
            None,
            Close::Saved,
            1_000,
        )
        .unwrap();
        assert!(s.word_replacements.is_empty() && out.notices.is_empty());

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
        let out = edit(&conn, &mut s, "we use Pareda", "we use Parera", "capture");
        confirm(&conn, &mut s, out.report.added[0].id, Scope::Default, 2_000).unwrap();
        assert_eq!(rule(&s, "Pareda").unwrap().language, None);
    }

    #[test]
    fn undo_removes_the_rule_and_the_term_and_sticks() {
        let (conn, mut s) = (fresh(), settings());
        let out = edit(
            &conn,
            &mut s,
            "we use Catalyst",
            "we use Katalyst",
            "history",
        );
        let id = out.report.added[0].id;
        let undone = reject(&conn, &mut s, id, 2_000).unwrap();
        assert!(undone.settings_changed);
        assert!(rule(&s, "Catalyst").is_none());
        assert!(!s.custom_words.contains(&"Katalyst".to_string()));
        assert_eq!(undone.report.known[0].state, "rejected");
        // Learning the same pair again changes nothing.
        let again = edit(
            &conn,
            &mut s,
            "ship Catalyst now",
            "ship Katalyst now",
            "history",
        );
        assert!(rule(&s, "Catalyst").is_none());
        assert_eq!(again.report.known[0].state, "rejected");
    }

    #[test]
    fn undo_keeps_a_word_the_person_already_had() {
        let (conn, mut s) = (fresh(), settings());
        s.custom_words.push("Katalyst".into());
        let out = edit(
            &conn,
            &mut s,
            "we use Catalyst",
            "we use Katalyst",
            "history",
        );
        reject(&conn, &mut s, out.report.added[0].id, 2_000).unwrap();
        assert!(s.custom_words.contains(&"Katalyst".to_string()));
    }

    #[test]
    fn a_reverted_learned_rule_is_held_again_but_an_accepted_one_stays() {
        let (conn, mut s) = (fresh(), settings());
        edit(
            &conn,
            &mut s,
            "we use Catalyst",
            "we use Katalyst",
            "history",
        );
        assert!(rule(&s, "Catalyst").is_some());
        assert!(s.custom_words.contains(&"Katalyst".to_string()));
        // Capture sees the person change the rule's output back.
        let out = edit(
            &conn,
            &mut s,
            "the Katalyst threw rocks",
            "the Catalyst threw rocks",
            "capture",
        );
        assert!(rule(&s, "Catalyst").is_none(), "demoted out of settings");
        assert!(
            !s.custom_words.contains(&"Katalyst".to_string()),
            "its learned word goes with it"
        );
        assert!(out.notices.is_empty(), "no question about a put-back rule");
        assert_eq!(out.report.known.len(), 1, "capture closes its anchor");
        let row = get_by_keys(&conn, "Catalyst", "Katalyst").unwrap().unwrap();
        assert_eq!(row.state, HELD);
        assert!(stored_dictations(&conn, row.id).unwrap().is_empty());
        assert_eq!(counter(&conn, "demoted"), 1);
        assert!(
            get_by_keys(&conn, "Katalyst", "Catalyst")
                .unwrap()
                .is_none(),
            "the revert is not learned as a new pair"
        );

        // Accepted by the person: a revert leaves it alone.
        confirm(&conn, &mut s, row.id, Scope::Everywhere, 3_000).unwrap();
        edit(
            &conn,
            &mut s,
            "the Katalyst threw rocks",
            "the Catalyst threw rocks",
            "capture",
        );
        assert!(rule(&s, "Catalyst").is_some());
        assert!(get_by_keys(&conn, "Katalyst", "Catalyst")
            .unwrap()
            .is_none());
    }
    #[test]
    fn a_rule_typed_in_settings_is_never_demoted_or_overwritten() {
        let (conn, mut s) = (fresh(), settings());
        s.word_replacements.push(WordReplacement {
            from: "Pareda".into(),
            to: "Paredes".into(),
            language: None,
            match_case: false,
        });
        let out = edit(&conn, &mut s, "we use Pareda", "we use Parera", "history");
        assert_eq!(rule(&s, "Pareda").unwrap().to, "Paredes");
        assert!(out.notices.is_empty(), "a conflict is offered, not asked");
        assert_eq!(out.report.added[0].state, OFFERED);
        edit(&conn, &mut s, "go to Paredes", "go to Pareda", "capture");
        assert_eq!(rule(&s, "Pareda").unwrap().to, "Paredes");
    }
    #[test]
    fn a_rule_missing_from_settings_is_not_an_answer() {
        let (conn, mut s) = (fresh(), settings());
        edit(
            &conn,
            &mut s,
            "we use Catalyst",
            "we use Katalyst",
            "history",
        );
        // An older build rewrote settings without the rule.
        s.word_replacements.clear();
        let out = edit(
            &conn,
            &mut s,
            "ship Catalyst now",
            "ship Katalyst now",
            "capture",
        );
        assert!(
            rule(&s, "Catalyst").is_none(),
            "capture does not bring it back at once"
        );
        let state = out.report.known[0].state.as_str();
        assert!(matches!(state, HELD | HELD_ASK), "never rejected: {state}");
        assert_eq!(counter(&conn, "rule_missing"), 1);
        // An explicit edit learns it again.
        let out = edit(
            &conn,
            &mut s,
            "the Catalyst team",
            "the Katalyst team",
            "history",
        );
        assert!(rule(&s, "Catalyst").is_some());
        assert_eq!(kinds(&out), vec![Learned]);
    }

    #[test]
    fn removing_a_learned_rule_in_settings_answers_no() {
        let (conn, mut s) = (fresh(), settings());
        edit(
            &conn,
            &mut s,
            "we use Catalyst",
            "we use Katalyst",
            "history",
        );
        let rule_now = rule(&s, "Catalyst").unwrap().clone();
        edit_word_replacements(
            &conn,
            &mut s,
            &WordReplacementEdit::Remove { rule: rule_now },
            2_000,
        )
        .unwrap();
        let row = get_by_keys(&conn, "Catalyst", "Katalyst").unwrap().unwrap();
        assert_eq!(row.state, "rejected");
        assert!(
            !s.custom_words.contains(&"Katalyst".to_string()),
            "its word went too"
        );
        // A later sighting stays rejected.
        edit(
            &conn,
            &mut s,
            "ship Catalyst now",
            "ship Katalyst now",
            "history",
        );
        assert!(rule(&s, "Catalyst").is_none());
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
        add_learned_term(&conn, &mut s, "Ollama", 0).unwrap();
        s.custom_words.push("Typed".into());
        let day = 24 * 60 * 60;
        let soon = load_usage_snapshot(&conn, 89 * day).unwrap();
        assert!(!soon.is_archived("Ollama"));
        let later = load_usage_snapshot(&conn, 91 * day).unwrap();
        assert!(later.is_archived("ollama"));
        assert!(
            !later.is_archived("Typed"),
            "a typed word is never archived"
        );
    }

    #[test]
    fn usage_counts_words_terms_rules_and_corrections() {
        let (conn, mut s) = (fresh(), settings());
        let words = vec!["Katalyst".to_string(), "UX/UI".to_string(), "Vercel".into()];
        let applied = vec![
            ("catalyst".to_string(), "Katalyst".to_string()),
            ("Catalyst".to_string(), "Katalyst".to_string()),
        ];
        let now = 100 * 24 * 60 * 60;
        record_usage(
            &conn,
            &words,
            "Katalyst ships the ux/ui today, katalysting",
            &applied,
            &[],
            now,
        )
        .unwrap();
        record_usage(&conn, &words, "nothing here", &[], &[], now).unwrap();
        // Two corrections seen, one of them a fuzzy guess that does not count.
        edit(&conn, &mut s, "we use Pareda", "we use Parera", "capture");
        edit(&conn, &mut s, "we use Pareda", "we use Parera", "fuzzy");

        let report = usage_report(&conn, now).unwrap();
        let entry = |label: &str| report.entries.iter().find(|e| e.label == label).cloned();
        assert_eq!(entry("Katalyst").unwrap().count, 1, "whole words only");
        assert_eq!(entry("UX/UI").unwrap().last_seen, Some(now));
        assert!(entry("Vercel").is_none());
        let rule = entry("catalyst → Katalyst").unwrap();
        assert_eq!(rule.count, 1, "one pair, once per dictation");
        assert_eq!(rule.rule, Some(("catalyst".into(), "katalyst".into())));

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
        assert_eq!(snapshot.last_seen("katalyst"), Some(now));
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
            "we use Catalyst",
            "we use Katalyst",
            "history",
        );
        reject(&conn, &mut s, out.report.added[0].id, 2_000).unwrap();
        // A mid-edit read, dropped at its gate.
        edit(&conn, &mut s, "Anything broke", "nything broke", "capture");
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
        for (heard, name) in [("Pareda", "Parera"), ("Gomes", "Gomez"), ("Silvo", "Sylvo")] {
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
        let id = get_by_keys(&conn, "Pareda", "Parera").unwrap().unwrap().id;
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
    fn old_counts_and_stale_evidence_are_pruned_but_blocks_stay() {
        let mut conn = fresh();
        let day = 24 * 60 * 60;
        let now = 1_000 * day;
        let insert_pair = |from: &str, state: &str, seen: i64| {
            conn.execute(
                "INSERT INTO learning (from_text, to_text, from_key, to_key, state, source,
                     first_seen, last_seen, updated_at)
                 VALUES (?1, 'Zorbix', ?2, 'zorbix', ?3, 'capture', ?4, ?4, ?4)",
                params![from, key(from), state, seen],
            )
            .unwrap();
        };
        insert_pair("zor a", EXPIRED, now - 181 * day);
        insert_pair("zor b", HELD_ASK, now - 181 * day);
        insert_pair("zor c", EXPIRED, now - 179 * day);
        insert_pair("zor d", "rejected", now - 200 * day);
        insert_pair("zor e", "rejected", now - 366 * day);
        insert_pair("zor f", "active", now - 900 * day);
        for (form, polarity, seen) in [
            ("zor g", "heard", now - 181 * day),
            ("zor h", "heard", now - 10 * day),
            ("zor i", "taught", now - 900 * day),
            ("zor j", "rejected", now - 900 * day),
        ] {
            conn.execute(
                "INSERT INTO sound_forms (term_key, form_key, form, polarity, first_seen, last_seen)
                 VALUES ('zorbix', ?1, ?1, ?2, ?3, ?3)",
                params![form, polarity, seen],
            )
            .unwrap();
        }
        count(&conn, now - 91 * day, "ask_shown", 1).unwrap();
        count(&conn, now - 2 * day, "ask_shown", 1).unwrap();
        add_corrections(&conn, now - 91 * day, 1).unwrap();
        add_corrections(&conn, now - 2 * day, 1).unwrap();

        let pruned = prune_old(&mut conn, now).unwrap();
        assert_eq!(
            pruned,
            Pruned {
                counters: 1,
                usage_daily: 1,
                learning: 3,
                sound_forms: 1
            }
        );
        let left = |sql: &str| -> Vec<String> {
            let mut stmt = conn.prepare(sql).unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(
            left("SELECT from_text FROM learning ORDER BY from_text"),
            ["zor c", "zor d", "zor f"]
        );
        assert_eq!(
            left("SELECT form FROM sound_forms ORDER BY form"),
            ["zor h", "zor i", "zor j"]
        );
        assert_eq!(left("SELECT day FROM counters").len(), 1);
        assert_eq!(left("SELECT day FROM usage_daily").len(), 1);
        // Nothing left to prune the second time.
        assert_eq!(prune_old(&mut conn, now).unwrap(), Pruned::default());
    }

    #[test]
    fn a_question_left_thirty_days_expires_and_never_asks_again() {
        let (conn, mut s) = (fresh(), settings());
        ask_about(&conn, &mut s, "Pareda", "Parera", 1_000);
        let day = 24 * 60 * 60;
        // Seen again while it waits: its age still counts from the question.
        ask_about(&conn, &mut s, "Pareda", "Parera", 1_000 + 20 * day);
        assert_eq!(expire_waiting(&conn, 1_000 + 29 * day).unwrap(), (0, 0));
        assert_eq!(expire_waiting(&conn, 1_001 + 30 * day).unwrap(), (1, 0));
        let row = get_by_keys(&conn, "Pareda", "Parera").unwrap().unwrap();
        assert_eq!(row.state, EXPIRED);
        assert_eq!(counter(&conn, "ask_expired"), 1);
        let again = ask_about(&conn, &mut s, "Pareda", "Parera", 1_000 + 31 * day);
        assert!(again.notices.is_empty(), "an expired question stays quiet");
        assert!(rule(&s, "Pareda").is_none());
        // A fix by hand in History still acts.
        edit(&conn, &mut s, "we use Pareda", "we use Parera", "history");
        assert!(rule(&s, "Pareda").is_some());
    }

    #[test]
    fn held_and_offered_pairs_not_seen_for_sixty_days_are_forgotten() {
        let (conn, mut s) = (fresh(), settings());
        let day = 24 * 60 * 60;
        edit(&conn, &mut s, "we use Pareda", "we use Parera", "capture");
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
        assert_eq!(words_fixed("Katalyst ships", &fixes(&["Katalyst"])), 1);
        // Fixed, undone by the LLM, fixed again: one word in the text.
        assert_eq!(
            words_fixed("Katalyst ships", &fixes(&["Katalyst", "Katalyst"])),
            1
        );
        // Two real fixes of the same word.
        assert_eq!(
            words_fixed("Katalyst and katalyst", &fixes(&["Katalyst", "Katalyst"])),
            2
        );
        // The LLM dropped the word; a deletion always counts.
        assert_eq!(words_fixed("ships today", &fixes(&["Katalyst", ""])), 1);
        assert_eq!(words_fixed("Katalysting", &fixes(&["Katalyst"])), 0);
    }

    #[test]
    fn dictation_stats_sum_today_and_the_week() {
        let conn = fresh();
        let day = 24 * 60 * 60;
        let now = 100 * day + 12 * 60 * 60;
        let fix = vec!["Katalyst".to_string()];
        record_usage(&conn, &[], "Katalyst today", &[], &fix, now).unwrap();
        record_usage(&conn, &[], "plain", &[], &[], now).unwrap();
        record_usage(&conn, &[], "Katalyst then", &[], &fix, now - 3 * day).unwrap();
        record_usage(&conn, &[], "Katalyst long ago", &[], &fix, now - 10 * day).unwrap();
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
                ('catalyst', 'Katalyst', 'history', 'active'),
                ('Andreas', 'Andrés', 'capture', 'rejected'),
                ('Anything', 'nything', 'capture', 'proposed'),
                ('harvest', 'Harvest', 'capture', 'proposed'),
                ('Pareda', 'Parera', 'capture', 'proposed');
             INSERT INTO dictionary (wrong, right, source, state, enabled) VALUES
                ('Maine', 'Mane', 'manual', 'active', 0);",
        )
        .unwrap();
        assert_eq!(carry_over_old_rows(&conn, &settings(), 9).unwrap(), 4);
        let state = |from: &str, to: &str| get_by_keys(&conn, from, to).unwrap().map(|r| r.state);
        assert_eq!(state("catalyst", "Katalyst").as_deref(), Some("active"));
        assert_eq!(state("Andreas", "Andrés").as_deref(), Some("rejected"));
        assert_eq!(state("Anything", "nything"), None, "noise dropped");
        // An old suggestion is no repeat: wording drops, a name is held.
        assert_eq!(state("harvest", "Harvest"), None);
        assert_eq!(state("Pareda", "Parera").as_deref(), Some(HELD_ASK));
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

        // 7 of the 10 accepted rows take effect with no click: the manual
        // rule, the 5 History edits ("Catalyst's" is the same pair as
        // "catalyst" once the possessive is set aside), and UX/UI as a word.
        // Ollama, a name over a phrase no one says, was captured once: it
        // waits for a second dictation.
        assert!(applies("Maine", "main"));
        assert!(applies("Vurcell", "Vercel"));
        assert!(applies("clod design", "Claude Design"));
        assert!(applies("catalyst", "Katalyst"));
        assert!(applies("Miller", "Müller"));
        assert!(!applies("Oh lama", "Ollama") && !term("Ollama"));
        assert!(
            rule(&s, "Miller").unwrap().match_case,
            "local miller is safe"
        );
        assert!(term("UX/UI"));
        // One rule for Katalyst: "Catalyst's" arrived first as "Catalyst",
        // and the lowercase sighting is the same pair, so the rule now
        // matches either casing.
        let katalyst: Vec<_> = s
            .word_replacements
            .iter()
            .filter(|r| key(&r.to) == "katalyst")
            .collect();
        assert_eq!(katalyst.len(), 1);
        assert!(!katalyst[0].match_case);

        // Parera waits, held, until a second dictation asks once; it is not
        // a Custom Word yet. Capture drops Laguna: only its first letter's
        // case changed, so the fix is an ordinary word.
        assert!(!applies("Pareda", "Parera") && !term("Parera"));
        assert_eq!(
            get_by_keys(&conn, "Pareda", "Parera")
                .unwrap()
                .unwrap()
                .state,
            HELD_ASK
        );
        assert!(get_by_keys(&conn, "laguna", "Laguna").unwrap().is_none());

        // No junk rule is active, and no question was asked.
        let accepted: HashSet<String> = ["maine", "vurcell", "clod design", "catalyst", "miller"]
            .into_iter()
            .map(String::from)
            .collect();
        for r in &s.word_replacements {
            assert!(accepted.contains(&key(&r.from)), "junk rule {r:?}");
        }
        assert_eq!(s.word_replacements.len(), 5);
        assert!(notices.iter().all(|n| n.kind == Learned), "{notices:?}");

        // Of the 23 rows the user did not accept, 22 leave no trace; only
        // Andreas, a name over a real name, is held, and nothing is listed
        // as a suggestion. Ollama and Parera (accepted) are held too.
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
        assert_eq!(held, ["Andreas", "Oh lama", "Pareda"], "{states:?}");
        assert!(states
            .iter()
            .all(|(from, state)| state == if from == "Oh lama" { HELD } else { HELD_ASK }));
    }

    /// Fixture H's 27 capture rows (29 sightings with the two seen twice),
    /// replayed: what the person would see.
    #[test]
    fn the_fixture_capture_events_show_nothing_at_first_sight() {
        let (_, _, notices) = replay_fixture_h();
        let capture_rows: Vec<_> = FIXTURE_H.iter().filter(|r| r.2 == "capture").collect();
        assert_eq!(capture_rows.len(), 27);
        let capture_notices: Vec<_> = notices
            .iter()
            .filter(|n| n.entry.source == "capture")
            .collect();
        // No pill and no question: every capture waits for a second
        // dictation, including the rows the user rejected.
        assert!(capture_notices.is_empty(), "{capture_notices:?}");
    }
}

#[cfg(test)]
#[path = "dictionary_fixture_bars.rs"]
mod fixture_bars;

#[cfg(test)]
#[path = "dictionary_trace_bars.rs"]
mod trace_bars;

/// Regression tests for learner and store bugs. Each names the example
/// that showed the bug.
#[cfg(test)]
mod regression_tests {
    use super::*;
    use crate::correction_notices::CorrectionNoticeKind::{Ask, Learned};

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

    #[allow(clippy::too_many_arguments)]
    fn observe(
        conn: &Connection,
        settings: &mut AppSettings,
        original: &str,
        corrected: &str,
        source: &str,
        close: Close,
        dictation: &str,
    ) -> Outcome {
        observe_edit_as(
            conn,
            settings,
            original,
            corrected,
            source,
            Some("en"),
            close,
            dictation,
            1_000,
        )
        .unwrap()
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

    fn counter(conn: &Connection, name: &str) -> i64 {
        conn.query_row(
            "SELECT COALESCE(SUM(n), 0) FROM counters WHERE name = ?1",
            params![name],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn typed(from: &str, to: &str, language: Option<&str>) -> WordReplacement {
        WordReplacement {
            from: from.into(),
            to: to.into(),
            language: language.map(String::from),
            match_case: false,
        }
    }

    fn forms_of(conn: &Connection, term: &str) -> (Vec<String>, Vec<String>) {
        let state = load_sound_state(conn).unwrap();
        state
            .term(term)
            .map(|t| {
                (
                    t.forms
                        .iter()
                        .filter(|f| f.evidence)
                        .map(|f| f.form.clone())
                        .collect(),
                    t.rejected.clone(),
                )
            })
            .unwrap_or_default()
    }

    // ---- 4: forms are evidence only once a rule writes them --------------

    #[test]
    fn f4_a_held_pair_stores_no_sound_form() {
        // "Rust + stored form REST, no rule": a held pair must not let the
        // sound tier write what the learner holds back.
        let (conn, mut s) = (fresh(), settings());
        s.custom_words.push("Knights".into());
        let out = edit(
            &conn,
            &mut s,
            "the nights won",
            "the Knights won",
            "capture",
        );
        assert!(out.notices.is_empty() && s.word_replacements.is_empty());
        assert_eq!(forms_of(&conn, "Knights"), (vec![], vec![]));
        let (conn, mut s) = (fresh(), settings());
        edit(
            &conn,
            &mut s,
            "I use JNR daily",
            "I use Yoiner daily",
            "capture",
        );
        assert_eq!(forms_of(&conn, "Yoiner").0, Vec::<String>::new());
    }

    #[test]
    fn f4_a_rejected_pair_never_stores_its_form() {
        let (conn, mut s) = (fresh(), settings());
        let out = edit(&conn, &mut s, "Y JNE está", "Y Yoiner está", "history");
        assert_eq!(forms_of(&conn, "Yoiner").0, ["JNE"], "explicit: a form");
        reject(&conn, &mut s, out.report.added[0].id, 2_000).unwrap();
        for n in 0..3 {
            edit(
                &conn,
                &mut s,
                &format!("Y JNE está {n}"),
                &format!("Y Yoiner está {n}"),
                "history",
            );
        }
        let (heard, rejected) = forms_of(&conn, "Yoiner");
        assert!(heard.is_empty(), "{heard:?}");
        assert_eq!(rejected, ["JNE"]);
    }

    // ---- 5: Undo undoes ---------------------------------------------------

    #[test]
    fn f5_undo_removes_the_rule_the_word_and_the_sound_form() {
        // "History fix JNE -> Yoiner, then reject: matcher still writes".
        let (conn, mut s) = (fresh(), settings());
        let out = edit(&conn, &mut s, "Y JNE está.", "Y Yoiner está.", "history");
        assert_eq!(kinds(&out), vec![Learned]);
        assert!(s.custom_words.contains(&"Yoiner".to_string()));
        reject(&conn, &mut s, out.report.added[0].id, 2_000).unwrap();
        assert!(rule(&s, "JNE").is_none());
        assert!(!s.custom_words.contains(&"Yoiner".to_string()));
        assert_eq!(forms_of(&conn, "Yoiner"), (vec![], vec!["JNE".to_string()]));
        // Even with the word typed back, the tier never writes JNE as it.
        s.custom_words.push("Yoiner".into());
        let matcher =
            crate::dictionary_sound::SoundMatcher::new(&s, &load_sound_state(&conn).unwrap());
        assert!(!matcher.apply("Y JNE está.").0.contains("Yoiner"));
    }

    #[test]
    fn f5_history_fix_of_an_invented_name_then_undo_stops_the_sound_tier() {
        // "Y JNE está." -> "Y Yoiner está." in
        // History, then Undo. Before, the matcher kept writing Yoiner.
        let (conn, mut s) = (fresh(), settings());
        let out = edit(&conn, &mut s, "Y JNE está.", "Y Yoiner está.", "history");
        assert_eq!(kinds(&out), vec![Learned]);
        let taught = load_sound_state(&conn).unwrap();
        assert_eq!(forms_of(&conn, "Yoiner").0, ["JNE"], "taught as evidence");
        // With the rule out of the way, the tier alone writes it.
        let mut no_rule = s.clone();
        no_rule.word_replacements.clear();
        let before = crate::dictionary_sound::SoundMatcher::new(&no_rule, &taught);
        assert!(before.apply("Y JNE está.").0.contains("Yoiner"), "premise");

        reject(&conn, &mut s, out.report.added[0].id, 2_000).unwrap();
        assert!(s.word_replacements.is_empty());
        let state = load_sound_state(&conn).unwrap();
        assert_eq!(forms_of(&conn, "Yoiner"), (vec![], vec!["JNE".to_string()]));
        // Even with the word typed back as a Custom Word.
        s.custom_words.push("Yoiner".into());
        let after = crate::dictionary_sound::SoundMatcher::new(&s, &state);
        assert!(!after.apply("Y JNE está.").0.contains("Yoiner"));
    }

    #[test]
    fn f5_undo_keeps_a_rule_the_person_typed_and_no_notice_shows() {
        let (conn, mut s) = (fresh(), settings());
        s.word_replacements
            .push(typed("Catalyst", "Katalyst", Some("es")));
        let out = edit(
            &conn,
            &mut s,
            "we use Catalyst",
            "we use Katalyst",
            "history",
        );
        assert!(out.notices.is_empty(), "nothing changed: no Learned notice");
        assert!(!out.settings_changed);
        assert!(
            s.custom_words.is_empty(),
            "no word added behind a typed rule"
        );
        assert_eq!(
            rule(&s, "Catalyst").unwrap().language.as_deref(),
            Some("es")
        );
        let id = out
            .report
            .added
            .first()
            .or(out.report.known.first())
            .unwrap()
            .id;
        reject(&conn, &mut s, id, 2_000).unwrap();
        assert_eq!(
            s.word_replacements,
            [typed("Catalyst", "Katalyst", Some("es"))]
        );
        assert_eq!(counter(&conn, "learned_undone"), 0);
    }

    #[test]
    fn f5_a_case_only_rule_does_not_demote_itself() {
        // "neon" -> "Neon" again in a second entry is the same fix, not a
        // revert.
        let (conn, mut s) = (fresh(), settings());
        s.custom_words.push("Neon".into());
        edit(
            &conn,
            &mut s,
            "we use neon here",
            "we use Neon here",
            "capture",
        );
        let learned = edit(
            &conn,
            &mut s,
            "then neon broke",
            "then Neon broke",
            "capture",
        );
        assert_eq!(
            kinds(&learned),
            vec![Learned],
            "premise: a learned case rule"
        );
        let out = edit(&conn, &mut s, "and neon again", "and Neon again", "history");
        assert_eq!(counter(&conn, "demoted"), 0);
        assert!(out.set_aside.is_empty(), "{:?}", out.set_aside);
        assert!(rule(&s, "neon").is_some());
        // Put back to lowercase, it is demoted.
        edit(
            &conn,
            &mut s,
            "I like Neon a lot",
            "I like neon a lot",
            "history",
        );
        assert_eq!(counter(&conn, "demoted"), 1);
        assert!(rule(&s, "neon").is_none());
    }

    #[test]
    fn f5_a_demoted_rule_rejects_its_sound_form() {
        let (conn, mut s) = (fresh(), settings());
        edit(&conn, &mut s, "ask JNR now", "ask Yoiner now", "history");
        edit(
            &conn,
            &mut s,
            "then Yoiner left",
            "then JNR left",
            "capture",
        );
        assert_eq!(counter(&conn, "demoted"), 1);
        assert_eq!(forms_of(&conn, "Yoiner").1, ["JNR"]);
    }

    #[test]
    fn f5_a_carried_over_rule_keeps_the_casing_the_import_gave_it() {
        // "a local miller" -> "a late Müller".
        let conn = fresh();
        conn.execute_batch(
            "CREATE TABLE dictionary (
                id INTEGER PRIMARY KEY AUTOINCREMENT, wrong TEXT NOT NULL DEFAULT '',
                right TEXT NOT NULL, source TEXT NOT NULL, state TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1, seen_count INTEGER NOT NULL DEFAULT 1,
                app_id TEXT NOT NULL DEFAULT '', language TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL DEFAULT 5);
             INSERT INTO dictionary (wrong, right, source, state) VALUES
                ('Miller', 'Müller', 'history', 'active');",
        )
        .unwrap();
        let mut s = settings();
        crate::dictionary_import::merge_into_settings(
            &[crate::dictionary_import::ActiveRow {
                wrong: "Miller".into(),
                right: "Müller".into(),
                language: None,
            }],
            &mut s,
        );
        assert!(rule(&s, "Miller").unwrap().match_case, "premise");
        carry_over_old_rows(&conn, &s, 9).unwrap();
        assert!(
            get_by_keys(&conn, "Miller", "Müller")
                .unwrap()
                .unwrap()
                .match_case
        );
        edit(
            &conn,
            &mut s,
            "ask Miller today",
            "ask Müller today",
            "history",
        );
        edit(
            &conn,
            &mut s,
            "ask miller today",
            "ask Müller today",
            "capture",
        );
        assert!(
            rule(&s, "Miller").unwrap().match_case,
            "a local miller stays as said"
        );
    }

    // ---- 6: one write path, no rejection from a missing rule --------------

    #[test]
    fn f6_settings_edits_change_one_item_and_refuse_stale_ones() {
        let (conn, mut s) = (fresh(), settings());
        let add = WordReplacementEdit::Add {
            rule: typed("Maine", "main", None),
        };
        edit_word_replacements(&conn, &mut s, &add, 1).unwrap();
        // The learner writes a rule in between.
        edit(
            &conn,
            &mut s,
            "we use Catalyst",
            "we use Katalyst",
            "history",
        );
        // A window that never saw the learned rule removes Maine: only Maine
        // goes, the learned rule stays and is not rejected.
        let remove = WordReplacementEdit::Remove {
            rule: typed("Maine", "main", None),
        };
        edit_word_replacements(&conn, &mut s, &remove, 2).unwrap();
        assert!(rule(&s, "Maine").is_none());
        assert!(rule(&s, "Catalyst").is_some());
        let row = get_by_keys(&conn, "Catalyst", "Katalyst").unwrap().unwrap();
        assert_eq!(row.state, "active");
        // A second remove of the same rule fails instead of guessing.
        assert!(edit_word_replacements(&conn, &mut s, &remove, 3).is_err());
        assert!(edit_word_replacements(&conn, &mut s, &add, 4).is_ok());
        assert!(
            edit_word_replacements(&conn, &mut s, &add, 5).is_err(),
            "duplicate"
        );
        // Words: one at a time, duplicates refused, missing refused.
        let word = |w: &str| CustomWordEdit::Add { word: w.into() };
        edit_custom_words(&conn, &mut s, &word("Vercel")).unwrap();
        assert!(edit_custom_words(&conn, &mut s, &word("vercel")).is_err());
        let gone = CustomWordEdit::Remove {
            word: "Nobody".into(),
        };
        assert!(edit_custom_words(&conn, &mut s, &gone).is_err());
    }

    #[test]
    fn f6_a_rule_typed_in_settings_is_the_persons_and_undo_keeps_it() {
        let (conn, mut s) = (fresh(), settings());
        // Held from a capture first.
        edit(&conn, &mut s, "ask Pareda now", "ask Parera now", "capture");
        let add = WordReplacementEdit::Add {
            rule: typed("Pareda", "Parera", None),
        };
        edit_word_replacements(&conn, &mut s, &add, 2).unwrap();
        let row = get_by_keys(&conn, "Pareda", "Parera").unwrap().unwrap();
        assert_eq!(row.state, "active");
        assert!(!rule_written(&conn, row.id).unwrap());
        reject(&conn, &mut s, row.id, 3).unwrap();
        assert!(rule(&s, "Pareda").is_some(), "the typed rule stays");
    }

    #[test]
    fn f6_rewriting_a_learned_rule_answers_the_old_pair() {
        let (conn, mut s) = (fresh(), settings());
        edit(&conn, &mut s, "ask JNR now", "ask Yoiner now", "history");
        let old = rule(&s, "JNR").unwrap().clone();
        let new = WordReplacement {
            to: "Yoyner".into(),
            ..old.clone()
        };
        edit_word_replacements(&conn, &mut s, &WordReplacementEdit::Replace { old, new }, 2)
            .unwrap();
        assert_eq!(rule(&s, "JNR").unwrap().to, "Yoyner");
        assert_eq!(
            get_by_keys(&conn, "JNR", "Yoiner").unwrap().unwrap().state,
            "rejected"
        );
        assert!(!s.custom_words.contains(&"Yoiner".to_string()));
    }

    // ---- 7: decisions -----------------------------------------------------

    #[test]
    fn f7_history_offers_a_name_over_a_common_word() {
        // "we shop at los today" -> "Lowes", language unknown: it acted,
        // unscoped, on Spanish "los".
        let (conn, mut s) = (fresh(), settings());
        let out = observe_edit(
            &conn,
            &mut s,
            "we shop at los today",
            "we shop at Lowes today",
            "history",
            None,
            Close::Saved,
            1_000,
        )
        .unwrap();
        assert!(s.word_replacements.is_empty() && out.notices.is_empty());
        assert_eq!(out.report.added[0].state, OFFERED);
    }

    #[test]
    fn f7_fuzzy_and_one_person_fix_of_the_same_paste_do_not_act() {
        let (conn, mut s) = (fresh(), settings());
        let text = "we use super base daily";
        let fixed = "we use Supabase daily";
        observe(&conn, &mut s, text, fixed, "fuzzy", Close::Unknown, "d1");
        let out = observe(
            &conn,
            &mut s,
            text,
            fixed,
            "capture",
            Close::NextDictation,
            "d1",
        );
        assert!(out.notices.is_empty() && s.word_replacements.is_empty());
        // Three fuzzy guesses alone never raise a question.
        let (conn, mut s) = (fresh(), settings());
        s.custom_words.push("Kortyx".into());
        for n in 0..4 {
            let out = observe(
                &conn,
                &mut s,
                "the cortex team",
                "the Kortyx team",
                "fuzzy",
                Close::Unknown,
                &format!("f{n}"),
            );
            assert!(out.notices.is_empty());
        }
    }

    #[test]
    fn f7_a_spanish_question_can_teach_its_first_word() {
        // "¿JNR está listo?" -> "¿Yoiner...": dropped as an artifact. A
        // capital after "¿" starts a sentence, so the target is a Custom Word
        // here, the way a name is known.
        let (conn, mut s) = (fresh(), settings());
        s.custom_words.push("Yoiner".into());
        let out = edit(
            &conn,
            &mut s,
            "¿JNR está listo?",
            "¿Yoiner está listo?",
            "history",
        );
        assert_eq!(kinds(&out), vec![Learned]);
        assert!(rule(&s, "JNR").is_some());
        for (original, corrected) in [
            ("dijo «JNR» ayer", "dijo «Yoiner» ayer"),
            ("dijo ‘JNR’ ayer", "dijo ‘Yoiner’ ayer"),
            ("¡JNR llegó!", "¡Yoiner llegó!"),
        ] {
            let (conn, mut s) = (fresh(), settings());
            s.custom_words.push("Yoiner".into());
            let out = edit(&conn, &mut s, original, corrected, "history");
            assert_eq!(kinds(&out), vec![Learned], "{original}");
        }
    }

    // ---- 8: import --------------------------------------------------------

    fn old_table(conn: &Connection, rows: &str) {
        conn.execute_batch(&format!(
            "CREATE TABLE dictionary (
                id INTEGER PRIMARY KEY AUTOINCREMENT, wrong TEXT NOT NULL DEFAULT '',
                right TEXT NOT NULL, source TEXT NOT NULL, state TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1, seen_count INTEGER NOT NULL DEFAULT 1,
                app_id TEXT NOT NULL DEFAULT '', language TEXT NOT NULL DEFAULT '',
                created_at INTEGER NOT NULL DEFAULT 5,
                auto_learned INTEGER NOT NULL DEFAULT 0,
                context_words TEXT NOT NULL DEFAULT '[]');
             INSERT INTO dictionary (wrong, right, source, state, auto_learned, context_words)
             VALUES {rows};"
        ))
        .unwrap();
    }

    #[test]
    fn f8_an_old_automatic_rule_is_held_not_imported() {
        // "Maine -> main that only fired near cove becomes unconditional".
        let (conn, mut s) = (fresh(), settings());
        old_table(
            &conn,
            "('Maine', 'main', 'capture', 'active', 1, '[\"cove\"]'),
             ('catalyst', 'Katalyst', 'history', 'active', 0, '[]')",
        );
        let (rows, _) = crate::dictionary_import::import_once(&conn, &mut s)
            .unwrap()
            .unwrap();
        assert_eq!(rows, 1, "only the person's row");
        assert!(rule(&s, "Maine").is_none());
        assert!(rule(&s, "catalyst").is_some());
        carry_over_old_rows(&conn, &s, 50).unwrap();
        let maine = get_by_keys(&conn, "Maine", "main").unwrap().unwrap();
        assert_eq!(maine.state, HELD);
        assert!(!user_owned(&conn, maine.id).unwrap());
        // Held, so a new dictation is needed before it writes anything.
        assert!(!hold_auto_learned_rules(&conn, &mut s, 60).unwrap());
    }

    #[test]
    fn f8_an_earlier_import_of_an_automatic_rule_is_held_once() {
        let (conn, mut s) = (fresh(), settings());
        old_table(
            &conn,
            "('Maine', 'main', 'capture', 'active', 1, '[\"cove\"]')",
        );
        // What an earlier build did: copied it as the person's.
        s.word_replacements.push(typed("Maine", "main", None));
        conn.execute(
            "INSERT INTO learning (from_text, to_text, from_key, to_key, state, source,
                 user_owned, first_seen, last_seen, updated_at)
             VALUES ('Maine', 'main', 'maine', 'main', 'active', 'capture', 1, 5, 5, 5)",
            [],
        )
        .unwrap();
        assert!(hold_auto_learned_rules(&conn, &mut s, 60).unwrap());
        assert!(rule(&s, "Maine").is_none());
        let row = get_by_keys(&conn, "Maine", "main").unwrap().unwrap();
        assert_eq!(row.state, HELD);
        // Once only: the person may type it back.
        s.word_replacements.push(typed("Maine", "main", None));
        assert!(!hold_auto_learned_rules(&conn, &mut s, 70).unwrap());
        assert!(rule(&s, "Maine").is_some());
    }

    #[test]
    fn f6_the_import_marker_lives_in_the_database() {
        let (conn, mut s) = (fresh(), settings());
        old_table(
            &conn,
            "('catalyst', 'Katalyst', 'history', 'active', 0, '[]')",
        );
        assert!(crate::dictionary_import::import_once(&conn, &mut s)
            .unwrap()
            .is_some());
        // The person deletes the rule; an older build drops the settings flag.
        s.word_replacements.clear();
        s.custom_words.clear();
        s.dictionary_imported_to_settings = false;
        assert!(crate::dictionary_import::import_once(&conn, &mut s)
            .unwrap()
            .is_none());
        assert!(s.word_replacements.is_empty(), "not resurrected");
        // A store imported by a build with only the settings flag.
        let (conn, mut s) = (fresh(), settings());
        old_table(
            &conn,
            "('catalyst', 'Katalyst', 'history', 'active', 0, '[]')",
        );
        s.dictionary_imported_to_settings = true;
        assert!(crate::dictionary_import::import_once(&conn, &mut s)
            .unwrap()
            .is_none());
        assert!(s.word_replacements.is_empty());
        assert!(
            crate::dictionary_db::meta_get(&conn, crate::dictionary_import::IMPORT_MARKER)
                .unwrap()
                .is_some()
        );
    }

    // ---- 15: store state --------------------------------------------------

    #[test]
    fn f15_reading_the_same_paste_again_counts_nothing() {
        let (conn, mut s) = (fresh(), settings());
        for _ in 0..3 {
            observe(
                &conn,
                &mut s,
                "ask Pareda now",
                "ask Parera now",
                "capture",
                Close::Unknown,
                "d1",
            );
        }
        let row = get_by_keys(&conn, "Pareda", "Parera").unwrap().unwrap();
        assert_eq!(row.seen_count, 1);
        let corrections: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(corrections), 0) FROM usage_daily",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(corrections, 1);
        assert_eq!(counter(&conn, "repeat_correction"), 0);
    }

    #[test]
    fn f15_a_read_that_may_be_mid_edit_leaves_the_sound_hits_for_the_final_read() {
        let (conn, mut s) = (fresh(), settings());
        s.custom_words.push("Yoiner".into());
        let text = "Y Yoiner está listo";
        let dictation = dictation_id(text);
        let hit = crate::dictionary_sound::SoundHit {
            term: "Yoiner".into(),
            heard: "JNE".into(),
            score: 0.0,
        };
        crate::dictionary_sound::remember(&dictation, vec![hit.clone()]);
        observe(
            &conn,
            &mut s,
            text,
            "Y Yoiner está list",
            "capture",
            Close::Unknown,
            &dictation,
        );
        let left = crate::dictionary_sound::take_recent(&dictation);
        assert_eq!(left.len(), 1, "still there for the final read");
    }

    #[test]
    fn f15_one_question_per_dictation_across_reads() {
        let (conn, mut s) = (fresh(), settings());
        // Two names over real words, each seen once before.
        observe(
            &conn,
            &mut s,
            "ask Pareda",
            "ask Parera",
            "capture",
            Close::Unknown,
            "a",
        );
        observe(
            &conn,
            &mut s,
            "ask Gomes",
            "ask Gomez",
            "capture",
            Close::Unknown,
            "b",
        );
        // Dictation c shows both, in two reads of the same paste.
        let first = observe(
            &conn,
            &mut s,
            "then Pareda",
            "then Parera",
            "capture",
            Close::Unknown,
            "c",
        );
        assert_eq!(kinds(&first), vec![Ask]);
        let second = observe(
            &conn,
            &mut s,
            "then Gomes",
            "then Gomez",
            "capture",
            Close::Unknown,
            "c",
        );
        assert!(second.notices.is_empty(), "already asked about this paste");
        assert_eq!(
            get_by_keys(&conn, "Gomes", "Gomez").unwrap().unwrap().state,
            HELD_ASK
        );
    }

    #[test]
    fn f15_a_poisoned_lock_keeps_learning() {
        let mutex = std::sync::Arc::new(Mutex::new(()));
        let held = std::sync::Arc::clone(&mutex);
        let _ = std::thread::spawn(move || {
            let _guard = held.lock().unwrap();
            panic!("a learner bug");
        })
        .join();
        assert!(mutex.is_poisoned());
        drop(lock(&mutex));
    }

    #[test]
    fn f15_immediate_writes_wait_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dictionary.db");
        let setup = Connection::open(&path).unwrap();
        crate::dictionary_db::ensure_learning_tables(&setup).unwrap();
        setup
            .execute(
                "INSERT INTO learning (from_text, to_text, from_key, to_key, state, source,
                     first_seen, last_seen, updated_at)
                 VALUES ('a', 'B', 'a', 'b', 'proposed', 'capture', 0, 0, 0)",
                [],
            )
            .unwrap();
        drop(setup);
        let open = || {
            let conn = Connection::open(&path).unwrap();
            conn.busy_timeout(BUSY_TIMEOUT).unwrap();
            conn
        };
        // Premise: a deferred read-then-write fails
        // when another connection wrote in between.
        {
            let mut c1 = open();
            let t1 = c1.transaction().unwrap();
            let _: String = t1
                .query_row("SELECT state FROM learning", [], |r| r.get(0))
                .unwrap();
            let path2 = path.clone();
            let writer = std::thread::spawn(move || {
                let mut c2 = Connection::open(&path2).unwrap();
                c2.busy_timeout(BUSY_TIMEOUT).unwrap();
                let t2 = c2.transaction().unwrap();
                count(&t2, 1, "x", 1).unwrap();
                t2.commit()
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            let failed = count(&t1, 1, "ask_accepted", 1).is_err();
            drop(t1);
            writer.join().unwrap().unwrap();
            assert!(failed, "premise: deferred fails");
        }
        // With `begin_write` both wait their turn and succeed.
        let mut c1 = open();
        let t1 = begin_write(&mut c1).unwrap();
        let _: String = t1
            .query_row("SELECT state FROM learning", [], |r| r.get(0))
            .unwrap();
        let path2 = path.clone();
        let writer = std::thread::spawn(move || {
            let mut c2 = Connection::open(&path2).unwrap();
            c2.busy_timeout(BUSY_TIMEOUT).unwrap();
            let t2 = begin_write(&mut c2).unwrap();
            count(&t2, 1, "x", 1).unwrap();
            t2.commit().map_err(|e| e.to_string())
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        count(&t1, 1, "ask_accepted", 1).unwrap();
        t1.commit().unwrap();
        writer.join().unwrap().unwrap();
    }

    #[test]
    fn f15_a_file_jobs_notes_never_reach_a_pasted_dictation() {
        let (job, paste) = (9_001, 9_002);
        note_applied_to(
            job,
            vec![("job-from".into(), "job-to".into())],
            vec!["job-to".into()],
        );
        note_applied_to(paste, vec![("a".into(), "b".into())], vec!["b".into()]);
        let applied = take_applied_of(paste);
        assert_eq!(applied.rules, [("a".to_string(), "b".to_string())]);
        assert!(take_applied_of(paste).rules.is_empty(), "drained once");
        assert_eq!(take_applied_of(job).fixes, ["job-to"]);
    }
}
