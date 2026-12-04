//! The correction lab: the real learner, run against a sandbox.
//!
//! A [`Sandbox`] holds its own in-memory SQLite store (the same tables as
//! `dictionary.db`, from `dictionary_db::ensure_learning_tables`) and its
//! own copy of the settings the learner reads and writes. Every call runs
//! the same code as a real edit (`dictionary_store::observe_edit_as`,
//! `confirm`, `reject`, the gates in `dictionary`, the exact tier in
//! `managers::transcription::word_corrections`), then explains what
//! happened. Nothing here opens `dictionary.db`, writes settings, or sends a
//! notice or event. Only the debug-mode Correction Lab and the playground
//! call it, each on its own sandbox ([`BenchSandbox`]), so what one learns
//! never shows in the other, and the playground's "Keep" copies only what
//! the playground learned.

use crate::correction_notices::{CorrectionNoticeKind, NoticeRequest};
use crate::dictionary::{Close, Decision, LearnedPair, RunTrace, Trajectory, Verdict};
use crate::dictionary_capture::{replay, ReplayClose};
use crate::dictionary_store::{
    confirm, dictation_id, get_by_id, get_by_keys, list_rows, observe_capture, observe_edit_as,
    reject, stored_dictations, DictionaryRow, Outcome, Scope,
};
use crate::settings::{AppSettings, WordReplacement};
use anyhow::{anyhow, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::HashMap;
use std::sync::Mutex;

/// A fixed start for the sandbox clock, so the same inputs give the same
/// report.
const CLOCK_START: i64 = 1_700_000_000;

/// One gate a changed run went through.
#[derive(Serialize, Debug, Clone, PartialEq, Type)]
pub struct BenchGate {
    /// Machine code: "diff", "shape", "charset", "truncation",
    /// "common_words", "contraction", "punctuation", "added_words", "fold",
    /// "edit_distance", "sound", "verdict", "dedupe", "fragment", "target",
    /// "heard", "decision", or, for a capture, the rules on the reading:
    /// "final", "still_typing", "in_progress", "bulk", "scope".
    pub gate: String,
    pub passed: bool,
    /// Machine code of the outcome, e.g. "ok", "artifact", "cut_start".
    pub reason: String,
    /// English debug text.
    pub detail: String,
}

/// A notice the overlay would show.
#[derive(Serialize, Debug, Clone, PartialEq, Type)]
pub struct BenchNotice {
    pub kind: CorrectionNoticeKind,
    pub entry_id: i64,
    pub wrong: String,
    pub right: String,
    /// Set when "Always in <language>" would show.
    pub guard_language: Option<String>,
}

/// One changed run of the edit and what became of it.
#[derive(Serialize, Debug, Clone, PartialEq, Type)]
pub struct BenchPair {
    /// The run as the diff saw it, before trimming.
    pub wrong: String,
    pub right: String,
    pub gates: Vec<BenchGate>,
    /// The pair the run taught, when it passed every gate.
    pub from: Option<String>,
    pub to: Option<String>,
    /// "act", "ask", or "term_only"; `None` when dropped by a gate.
    pub verdict: Option<String>,
    /// The decision table's answer for this source and close: "act",
    /// "hold", "hold_ask", "offer", "term", or "drop".
    pub decision: Option<String>,
    /// The class of the target: "known", "name", or "plain".
    pub to_class: Option<String>,
    /// The class of the heard form: "not_a_word", "phrase", or "real_word".
    pub from_class: Option<String>,
    pub namey: bool,
    pub match_case: bool,
    /// "dropped", "noted", "held", "held_ask", "offer", "proposed", "ask",
    /// "active", "rejected", or "expired".
    pub state: String,
    /// Machine code for the state, e.g. "waits_second_dictation".
    pub state_reason: String,
    pub entry_id: Option<i64>,
    pub sightings: i64,
    /// The dictation ids that count toward promotion.
    pub dictations: Vec<String>,
    /// `to` joined the Custom Words with this edit.
    pub word_added: bool,
    pub notice: Option<BenchNotice>,
    /// What the person sees after this edit: "nothing", "pill",
    /// "question", "suggestion" (a question waiting in Settings), or
    /// "offer" (the one-click line in History).
    pub sees: String,
}

/// A learned rule the edit put back to what was heard.
#[derive(Serialize, Debug, Clone, PartialEq, Type)]
pub struct BenchRevert {
    pub output: String,
    pub heard: String,
}

/// One snapshot of a replayed capture.
#[derive(Serialize, Debug, Clone, PartialEq, Type)]
pub struct BenchCaptureStep {
    /// "unchanged", "edited", "cleared", or "unresolved".
    pub observation: String,
    pub aligned: Option<String>,
    /// Milliseconds since the paste.
    pub at_ms: u32,
}

/// What a replayed capture anchor did before it reached the learner.
#[derive(Serialize, Debug, Clone, PartialEq, Type)]
pub struct BenchCapture {
    pub steps: Vec<BenchCaptureStep>,
    /// The corrected text handed to the learner, if any.
    pub learned: Option<String>,
    /// "learned", "nothing_waiting", or "dropped".
    pub outcome: String,
    /// How the anchor closed: "next_dictation" or "stable" (final), or
    /// "unknown".
    pub close: String,
    /// When the anchor closed, in milliseconds since the paste.
    pub close_at_ms: u32,
}

/// One rule on the whole observation: Final, Scope, Still typing, In
/// progress, or Bulk (capture only).
#[derive(Serialize, Debug, Clone, PartialEq, Type)]
pub struct BenchRule {
    /// "final", "scope", "still_typing", "in_progress", or "bulk".
    pub rule: String,
    /// The rule found what it looks for: the pairs are held at most.
    pub fired: bool,
    /// Machine code of the outcome.
    pub reason: String,
    /// English debug text.
    pub detail: String,
}

/// Everything one observation did in the sandbox.
#[derive(Serialize, Debug, Clone, PartialEq, Type)]
pub struct BenchReport {
    /// Experimental is off in the sandbox: the real app learns nothing then.
    pub learning_off: bool,
    pub source: String,
    pub dictation_id: String,
    /// The language the pairs were tagged with; `None` when unknown.
    pub language: Option<String>,
    pub pairs: Vec<BenchPair>,
    pub reverted: Vec<BenchRevert>,
    /// Every notice, in queue order.
    pub notices: Vec<BenchNotice>,
    pub words_added: Vec<String>,
    pub words_removed: Vec<String>,
    pub rules_added: Vec<WordReplacement>,
    pub rules_removed: Vec<WordReplacement>,
    pub custom_words: Vec<String>,
    pub word_replacements: Vec<WordReplacement>,
    pub capture: Option<BenchCapture>,
    /// The rules on the whole observation; empty unless the source is
    /// capture.
    pub rules: Vec<BenchRule>,
}

/// One learning row of the sandbox.
#[derive(Serialize, Debug, Clone, PartialEq, Type)]
pub struct BenchRow {
    pub entry: DictionaryRow,
    pub dictations: Vec<String>,
    /// The guard language of the last Ask notice for this row.
    pub guard_language: Option<String>,
}

/// The sandbox as it is now.
#[derive(Serialize, Debug, Clone, PartialEq, Type)]
pub struct BenchSnapshot {
    pub rows: Vec<BenchRow>,
    pub custom_words: Vec<String>,
    pub word_replacements: Vec<WordReplacement>,
    pub spoken_languages: Vec<String>,
    pub learning_enabled: bool,
}

/// The learner's world, apart from the real one.
pub struct Sandbox {
    conn: Connection,
    settings: AppSettings,
    clock: i64,
    /// Guard language of the last Ask notice per row, as the notice queue
    /// would hold it.
    guards: HashMap<i64, Option<String>>,
}

fn key(s: &str) -> String {
    s.trim().to_lowercase()
}

fn notice(request: &NoticeRequest) -> BenchNotice {
    BenchNotice {
        kind: request.kind,
        entry_id: request.entry.id,
        wrong: request.entry.wrong.clone(),
        right: request.entry.right.clone(),
        guard_language: request.guard_language.clone(),
    }
}

fn verdict_code(verdict: &Verdict) -> &'static str {
    match verdict {
        Verdict::Act => "act",
        Verdict::Ask { .. } => "ask",
        Verdict::TermOnly => "term_only",
    }
}

fn missing_words(from: &[String], other: &[String]) -> Vec<String> {
    from.iter()
        .filter(|word| !other.iter().any(|o| key(o) == key(word)))
        .cloned()
        .collect()
}

fn missing_rules(from: &[WordReplacement], other: &[WordReplacement]) -> Vec<WordReplacement> {
    from.iter()
        .filter(|rule| !other.contains(rule))
        .cloned()
        .collect()
}

impl Sandbox {
    /// A new, empty sandbox. With `seed`, it starts with a copy of the
    /// seed's Custom Words, word replacements, spoken languages, and
    /// Experimental switch; without, Experimental is on and the rest empty.
    pub fn new(seed: Option<&AppSettings>) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        crate::dictionary_db::ensure_learning_tables(&conn)?;
        let mut settings = crate::settings::get_default_settings();
        settings.custom_words = Vec::new();
        settings.word_replacements = Vec::new();
        settings.spoken_languages = Vec::new();
        settings.experimental_enabled = true;
        if let Some(seed) = seed {
            settings.custom_words = seed.custom_words.clone();
            settings.word_replacements = seed.word_replacements.clone();
            settings.spoken_languages = seed.spoken_languages.clone();
            settings.experimental_enabled = seed.experimental_enabled;
        }
        Ok(Self {
            conn,
            settings,
            clock: CLOCK_START,
            guards: HashMap::new(),
        })
    }

    fn tick(&mut self) -> i64 {
        self.clock += 1;
        self.clock
    }

    /// Runs `change` in one transaction on a copy of the settings, as
    /// `DictionaryManager::mutate` does; keeps both only when it succeeds.
    fn mutate<R>(
        &mut self,
        change: impl FnOnce(&Connection, &mut AppSettings, i64) -> Result<(Outcome, R)>,
    ) -> Result<(Outcome, R, AppSettings)> {
        let now = self.tick();
        let before = self.settings.clone();
        let mut settings = before.clone();
        let tx = self.conn.transaction()?;
        let (outcome, extra) = change(&tx, &mut settings, now)?;
        tx.commit()?;
        self.settings = settings;
        for request in &outcome.notices {
            if request.kind == CorrectionNoticeKind::Ask {
                self.guards
                    .insert(request.entry.id, request.guard_language.clone());
            }
        }
        Ok((outcome, extra, before))
    }

    /// Learns from one edit, as a History edit, a capture, or a fuzzy
    /// proposal would, and explains it. `dictation` replaces the id the
    /// real path derives from `original`, so the same text can count as a
    /// new dictation.
    pub fn observe(
        &mut self,
        original: &str,
        corrected: &str,
        source: &str,
        dictation: Option<&str>,
        language: Option<&str>,
        close: Close,
    ) -> Result<BenchReport> {
        self.observe_with(
            original, corrected, source, dictation, language, close, None, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn observe_with(
        &mut self,
        original: &str,
        corrected: &str,
        source: &str,
        dictation: Option<&str>,
        language: Option<&str>,
        close: Close,
        trajectory: Option<&Trajectory>,
        capture: Option<BenchCapture>,
    ) -> Result<BenchReport> {
        if !matches!(source, "history" | "capture" | "fuzzy") {
            return Err(anyhow!("unknown source {source:?}"));
        }
        let dictation = dictation
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| dictation_id(original));
        let language = language.map(str::trim).filter(|code| !code.is_empty());
        if !self.settings.experimental_enabled {
            return Ok(self.empty_report(source, dictation, true, capture));
        }

        let (outcome, pairs, before) = self.mutate(|conn, settings, now| {
            let words_before = settings.custom_words.clone();
            let outcome = match trajectory {
                Some(trajectory) => observe_capture(
                    conn, settings, original, trajectory, language, close, &dictation, now,
                )?,
                None => observe_edit_as(
                    conn, settings, original, corrected, source, language, close, &dictation, now,
                )?,
            };
            // The traces the learner itself recorded, so the lab shows
            // exactly what it decided.
            let pairs = outcome
                .traces
                .clone()
                .into_iter()
                .map(|trace| fate(conn, settings, &words_before, &outcome, source, trace))
                .collect::<Result<Vec<_>>>()?;
            Ok((outcome, pairs))
        })?;

        let after = &self.settings;
        Ok(BenchReport {
            learning_off: false,
            source: source.to_string(),
            dictation_id: dictation,
            language: Some(outcome.language.clone()).filter(|code| !code.is_empty()),
            pairs,
            reverted: outcome
                .reverted
                .iter()
                .map(|(output, heard)| BenchRevert {
                    output: output.clone(),
                    heard: heard.clone(),
                })
                .collect(),
            notices: outcome.notices.iter().map(notice).collect(),
            words_added: missing_words(&after.custom_words, &before.custom_words),
            words_removed: missing_words(&before.custom_words, &after.custom_words),
            rules_added: missing_rules(&after.word_replacements, &before.word_replacements),
            rules_removed: missing_rules(&before.word_replacements, &after.word_replacements),
            custom_words: after.custom_words.clone(),
            word_replacements: after.word_replacements.clone(),
            capture,
            rules: outcome
                .rules
                .iter()
                .map(|rule| BenchRule {
                    rule: rule.rule.to_string(),
                    fired: rule.fired,
                    reason: rule.reason.to_string(),
                    detail: rule.detail.clone(),
                })
                .collect(),
        })
    }

    fn empty_report(
        &self,
        source: &str,
        dictation: String,
        learning_off: bool,
        capture: Option<BenchCapture>,
    ) -> BenchReport {
        BenchReport {
            learning_off,
            source: source.to_string(),
            dictation_id: dictation,
            language: None,
            pairs: Vec::new(),
            reverted: Vec::new(),
            notices: Vec::new(),
            words_added: Vec::new(),
            words_removed: Vec::new(),
            rules_added: Vec::new(),
            rules_removed: Vec::new(),
            custom_words: self.settings.custom_words.clone(),
            word_replacements: self.settings.word_replacements.clone(),
            capture,
            rules: Vec::new(),
        }
    }

    /// Replays a capture anchor: `pasted` lands in an empty field, each
    /// snapshot is the field after one edit step, and the anchor closes by
    /// `close`. When the anchor judges, the learner gets its snapshots and
    /// close, as source "capture", exactly as the real anchor hands them.
    pub fn capture(
        &mut self,
        pasted: &str,
        snapshots: &[String],
        close: ReplayClose,
        dictation: Option<&str>,
        language: Option<&str>,
    ) -> Result<BenchReport> {
        let replay = replay(pasted, snapshots, close);
        let capture = BenchCapture {
            steps: replay
                .steps
                .iter()
                .map(|step| BenchCaptureStep {
                    observation: step.observation.to_string(),
                    aligned: step.aligned.clone(),
                    at_ms: step.at_ms.min(u32::MAX as u64) as u32,
                })
                .collect(),
            learned: replay.learned().map(str::to_string),
            outcome: replay.outcome.to_string(),
            close: replay.close.code().to_string(),
            close_at_ms: replay.close_at_ms.min(u32::MAX as u64) as u32,
        };
        match replay.learned() {
            Some(corrected) => {
                let trajectory = Trajectory {
                    snapshots: &replay.snapshots,
                    close_at_ms: replay.close_at_ms,
                    from_paste: replay.from_paste,
                };
                self.observe_with(
                    pasted.trim_end(),
                    corrected,
                    "capture",
                    dictation,
                    language,
                    replay.close,
                    Some(&trajectory),
                    Some(capture),
                )
            }
            None => {
                let id = dictation
                    .map(str::to_string)
                    .unwrap_or_else(|| dictation_id(pasted));
                Ok(self.empty_report("capture", id, false, Some(capture)))
            }
        }
    }

    /// Answers a row as the overlay's buttons do: "accept" (every
    /// language), "accept_in_language" (the notice's guard language),
    /// "reject", or "undo" (both reject).
    pub fn act(&mut self, id: i64, action: &str) -> Result<BenchSnapshot> {
        let row = get_by_id(&self.conn, id)?.ok_or_else(|| anyhow!("entry {id} not found"))?;
        let scope = match action {
            "accept" => Some(Scope::Everywhere),
            "accept_in_language" => {
                let guard = self.guards.get(&id).cloned().flatten().or_else(|| {
                    crate::dictionary::scope_language(
                        &row.wrong,
                        &self.settings.spoken_languages,
                        row.language.as_deref(),
                    )
                });
                Some(Scope::Language(guard.ok_or_else(|| {
                    anyhow!("entry {id} has no language to keep the rule to")
                })?))
            }
            "reject" | "undo" => None,
            other => return Err(anyhow!("unknown action {other:?}")),
        };
        self.mutate(|conn, settings, now| {
            let outcome = match scope {
                Some(scope) => confirm(conn, settings, id, scope, now)?,
                None => reject(conn, settings, id, now)?,
            };
            Ok((outcome, ()))
        })?;
        self.guards.remove(&id);
        self.snapshot()
    }

    /// What the exact tier writes for `text` with the sandbox's rules. When
    /// `language` is unknown and a rule is scoped, the text's language is
    /// detected among the spoken languages, as the paste path does.
    pub fn apply(&self, text: &str, language: Option<&str>) -> String {
        let replacer = crate::managers::transcription::word_corrections(&self.settings);
        let language = language
            .map(str::trim)
            .filter(|code| !code.is_empty())
            .map(str::to_string)
            .or_else(|| {
                replacer
                    .has_language_rules()
                    .then(|| {
                        crate::audio_toolkit::detect_output_language(
                            text,
                            &self.settings.spoken_languages,
                        )
                    })
                    .flatten()
            });
        replacer.apply(text, language.as_deref())
    }

    /// What the dictation pipeline writes for the model's text `heard` with
    /// the sandbox's words and rules, and where each change landed. Settings
    /// the sandbox does not hold (filler words, for example) come from
    /// `base`.
    pub fn apply_traced(
        &self,
        heard: &str,
        language: Option<&str>,
        base: &AppSettings,
    ) -> (String, Vec<crate::playground::ByteChange>) {
        let mut settings = base.clone();
        settings.custom_words = self.settings.custom_words.clone();
        settings.word_replacements = self.settings.word_replacements.clone();
        settings.spoken_languages = self.settings.spoken_languages.clone();
        settings.experimental_enabled = self.settings.experimental_enabled;
        // The sandbox's own sound evidence, never the app's.
        let sound = crate::dictionary_store::load_sound_state(&self.conn).unwrap_or_default();
        crate::managers::transcription::trace_text(heard, &settings, language, Some(&sound))
    }

    /// Removes a Custom Word from the sandbox. Its forms stay, as in
    /// Settings.
    pub fn remove_word(&mut self, word: &str) -> Result<BenchSnapshot> {
        self.settings.custom_words.retain(|w| key(w) != key(word));
        self.snapshot()
    }

    /// Removes a word replacement from the sandbox.
    pub fn remove_rule(&mut self, rule: &WordReplacement) -> Result<BenchSnapshot> {
        self.settings.word_replacements.retain(|r| r != rule);
        self.snapshot()
    }

    /// The sandbox's words and rules that `real` does not have yet.
    pub fn additions(&self, real: &AppSettings) -> (Vec<String>, Vec<WordReplacement>) {
        let words = missing_words(&self.settings.custom_words, &real.custom_words);
        let rules = self
            .settings
            .word_replacements
            .iter()
            .filter(|rule| {
                !real.word_replacements.iter().any(|r| {
                    key(&r.from) == key(&rule.from)
                        && r.to == rule.to
                        && r.language == rule.language
                })
            })
            .cloned()
            .collect();
        (words, rules)
    }

    pub fn snapshot(&self) -> Result<BenchSnapshot> {
        let rows = list_rows(&self.conn)?
            .into_iter()
            .map(|entry| {
                Ok(BenchRow {
                    dictations: stored_dictations(&self.conn, entry.id)?,
                    guard_language: self.guards.get(&entry.id).cloned().flatten(),
                    entry,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(BenchSnapshot {
            rows,
            custom_words: self.settings.custom_words.clone(),
            word_replacements: self.settings.word_replacements.clone(),
            spoken_languages: self.settings.spoken_languages.clone(),
            learning_enabled: self.settings.experimental_enabled,
        })
    }

    /// True when the store is in memory, never a file.
    #[cfg(test)]
    fn is_in_memory(&self) -> bool {
        self.conn.path().is_none_or(str::is_empty)
    }
}

/// What became of one changed run, read from the store after the edit.
fn fate(
    conn: &Connection,
    settings: &AppSettings,
    words_before: &[String],
    outcome: &Outcome,
    source: &str,
    trace: RunTrace,
) -> Result<BenchPair> {
    let gates = trace
        .steps
        .iter()
        .map(|step| BenchGate {
            gate: step.gate.to_string(),
            passed: step.passed,
            reason: step.reason.to_string(),
            detail: step.detail.clone(),
        })
        .collect::<Vec<_>>();
    let mut out = BenchPair {
        wrong: trace.wrong,
        right: trace.right,
        state: "dropped".to_string(),
        state_reason: trace
            .steps
            .iter()
            .rev()
            .find(|step| !step.passed)
            .map_or("no_pair", |step| step.reason)
            .to_string(),
        gates,
        from: None,
        to: None,
        verdict: None,
        decision: None,
        to_class: None,
        from_class: None,
        namey: false,
        match_case: false,
        entry_id: None,
        sightings: 0,
        dictations: Vec::new(),
        word_added: false,
        notice: None,
        sees: "nothing".to_string(),
    };
    let Some(pair) = trace.pair else {
        return Ok(out);
    };
    let LearnedPair {
        from,
        to,
        verdict,
        match_case,
        namey,
        ..
    } = &pair;
    out.from = Some(from.clone());
    out.to = Some(to.clone());
    out.verdict = Some(verdict_code(verdict).to_string());
    out.decision = Some(pair.decision.code().to_string());
    out.to_class = Some(pair.to_class.code().to_string());
    out.from_class = Some(pair.from_class.code().to_string());
    out.namey = *namey;
    out.match_case = *match_case;
    out.word_added = !words_before.iter().any(|w| key(w) == key(to))
        && settings.custom_words.iter().any(|w| key(w) == key(to));

    if let Some((_, why)) = outcome.set_aside.iter().find(|(p, _)| *p == pair) {
        out.state_reason = why.to_string();
        return Ok(out);
    }
    if *verdict == Verdict::TermOnly {
        out.state = "noted".to_string();
        out.state_reason = "term_only".to_string();
        return Ok(out);
    }
    let Some(row) = get_by_keys(conn, from, to)? else {
        out.state_reason = "not_recorded".to_string();
        return Ok(out);
    };
    let request = outcome.notices.iter().find(|n| n.entry.id == row.id);
    out.notice = request.map(notice);
    out.entry_id = Some(row.id);
    out.sightings = row.seen_count;
    out.dictations = stored_dictations(conn, row.id)?;
    let asks = request.is_some_and(|n| n.kind == CorrectionNoticeKind::Ask);
    let new_row = outcome.report.added.iter().any(|r| r.id == row.id);
    let other_asked = outcome
        .notices
        .iter()
        .any(|n| n.kind == CorrectionNoticeKind::Ask && n.entry.id != row.id);
    let (state, reason) = match row.state.as_str() {
        "active" if request.is_some() => ("active", "learned"),
        "active" => ("active", "already_active"),
        "rejected" => ("rejected", "rejected"),
        "expired" => ("expired", "left_unanswered"),
        "proposed" if asks && pair.decision == Decision::Act => ("ask", "rule_conflict"),
        "proposed" if asks => ("ask", "needs_answer"),
        "proposed" => ("proposed", "asked_before"),
        "offered" => ("offer", "one_click_in_history"),
        "held_ask" if source == "fuzzy" => ("held_ask", "fuzzy_guess"),
        "held_ask" if new_row => ("held_ask", "asks_on_repeat"),
        "held_ask" if other_asked => ("held_ask", "one_question_per_dictation"),
        "held_ask" if pair.decision == Decision::Act => ("held_ask", "rule_conflict"),
        "held_ask" => ("held_ask", "three_waiting"),
        "held" if source == "fuzzy" => ("held", "fuzzy_guess"),
        "held" if pair.decision == Decision::Act => ("held", "put_back"),
        "held" => ("held", "acts_on_repeat"),
        _ => ("held", "waiting"),
    };
    out.sees = match (request.map(|n| n.kind), state) {
        (Some(CorrectionNoticeKind::Learned), _) => "pill",
        (Some(CorrectionNoticeKind::Ask), _) => "question",
        (_, "proposed") => "suggestion",
        (_, "offer") => "offer",
        _ => "nothing",
    }
    .to_string();
    out.state = state.to_string();
    out.state_reason = reason.to_string();
    Ok(out)
}

/// Which debug tool's sandbox a command works on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum BenchSandbox {
    /// The Correction Lab. Nothing in it ever reaches the real settings.
    Lab,
    /// The playground. Its "Keep" copies its additions to the settings.
    Playground,
}

/// The two sandboxes, held in app state. Each is created on first use.
#[derive(Default)]
pub struct BenchState {
    lab: Mutex<Option<Sandbox>>,
    playground: Mutex<Option<Sandbox>>,
}

impl BenchState {
    fn slot(&self, which: BenchSandbox) -> &Mutex<Option<Sandbox>> {
        match which {
            BenchSandbox::Lab => &self.lab,
            BenchSandbox::Playground => &self.playground,
        }
    }

    /// Runs `f` on the sandbox, creating an empty one first if needed.
    pub fn with<R>(
        &self,
        which: BenchSandbox,
        f: impl FnOnce(&mut Sandbox) -> Result<R>,
    ) -> Result<R> {
        let mut guard = self
            .slot(which)
            .lock()
            .map_err(|_| anyhow!("correction lab lock poisoned"))?;
        if guard.is_none() {
            *guard = Some(Sandbox::new(None)?);
        }
        f(guard.as_mut().expect("sandbox just created"))
    }

    /// Replaces the sandbox with a new one.
    pub fn reset(&self, which: BenchSandbox, seed: Option<&AppSettings>) -> Result<BenchSnapshot> {
        let sandbox = Sandbox::new(seed)?;
        let snapshot = sandbox.snapshot()?;
        *self
            .slot(which)
            .lock()
            .map_err(|_| anyhow!("correction lab lock poisoned"))? = Some(sandbox);
        Ok(snapshot)
    }
}

/// How a directly observed edit was read: "next_dictation" and "stable" are
/// final. "idle" (the playground's short pause) and "focus_change" may be
/// mid-edit.
pub fn parse_read(close: Option<&str>) -> Result<Close> {
    match close {
        None => Ok(Close::Unknown),
        Some("next_dictation" | "next_dictation_now") => Ok(Close::NextDictation),
        Some("stable") => Ok(Close::Stable),
        Some("sent") => Ok(Close::Sent),
        Some("idle" | "focus_change") => Ok(Close::Unknown),
        Some(other) => Err(anyhow!("unknown close reason {other:?}")),
    }
}

/// Parses a capture replay's close reason. "idle" and "stable" both let the
/// text stand still until the stable close; "next_dictation_now" starts the
/// next dictation right after the last edit step.
pub fn parse_close(close: &str) -> Result<ReplayClose> {
    match close {
        "next_dictation" => Ok(ReplayClose::NextDictation),
        "next_dictation_now" => Ok(ReplayClose::NextDictationAtOnce),
        "focus_change" => Ok(ReplayClose::FocusChange),
        "idle" | "stable" => Ok(ReplayClose::Idle),
        other => Err(anyhow!("unknown close reason {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded() -> AppSettings {
        let mut settings = crate::settings::get_default_settings();
        settings.experimental_enabled = true;
        settings.spoken_languages = vec!["en".into(), "es".into()];
        settings.custom_words = vec!["Vercel".into()];
        settings.word_replacements = vec![WordReplacement {
            from: "Maine".into(),
            to: "main".into(),
            language: None,
            match_case: false,
        }];
        settings
    }

    fn pair<'a>(report: &'a BenchReport, from: &str) -> &'a BenchPair {
        report
            .pairs
            .iter()
            .find(|p| p.from.as_deref() == Some(from))
            .unwrap_or_else(|| panic!("no pair from {from}: {report:#?}"))
    }

    #[test]
    fn one_fix_in_the_lab_makes_an_unseen_spelling_sound_like_the_word() {
        let mut seed = crate::settings::get_default_settings();
        seed.experimental_enabled = true;
        seed.spoken_languages = vec!["en".into(), "es".into()];
        seed.custom_words = Vec::new();
        seed.word_replacements = Vec::new();
        let mut sandbox = Sandbox::new(Some(&seed)).unwrap();
        sandbox
            .observe(
                "Y JFE está programado.",
                "Y Yoifer está programado.",
                "history",
                None,
                Some("es"),
                Close::Saved,
            )
            .unwrap();
        let mut base = crate::settings::get_default_settings();
        base.filler_word_removal_enabled = false;
        let (text, changes) = sandbox.apply_traced("le dije a Yoyfer y a JFR", None, &base);
        assert_eq!(text, "le dije a Yoifer y a Yoifer");
        let marked: Vec<_> = changes.iter().map(|c| (c.heard.as_str(), c.why)).collect();
        assert_eq!(marked, vec![("Yoyfer", "sound"), ("JFR", "sound")]);
    }

    #[test]
    fn apply_traced_uses_the_sandbox_rules_and_marks_each_change() {
        let mut sandbox = Sandbox::new(Some(&seeded())).unwrap();
        sandbox.settings.word_replacements.push(WordReplacement {
            from: "verselle".into(),
            to: "Vercel".into(),
            language: None,
            match_case: false,
        });
        let mut base = crate::settings::get_default_settings();
        base.filler_word_removal_enabled = false;
        let (text, changes) = sandbox.apply_traced("um deploy verselle to maine", None, &base);
        assert_eq!(text, "um deploy Vercel to main");
        let marked: Vec<_> = changes
            .iter()
            .map(|c| (&text[c.start..c.end], c.heard.as_str(), c.why))
            .collect();
        assert_eq!(
            marked,
            vec![("Vercel", "verselle", "form"), ("main", "maine", "rule")]
        );
    }

    /// The Correction Lab and the playground learn in separate sandboxes,
    /// so the playground's "Keep" can copy only what the playground learned.
    #[test]
    fn the_lab_and_the_playground_never_share_a_sandbox() {
        let real = seeded();
        let bench = BenchState::default();
        bench.reset(BenchSandbox::Lab, Some(&real)).unwrap();
        bench.reset(BenchSandbox::Playground, Some(&real)).unwrap();
        bench
            .with(BenchSandbox::Lab, |lab| {
                lab.settings.custom_words.push("Katapult".into());
                Ok(())
            })
            .unwrap();
        let additions = |which| bench.with(which, |s| Ok(s.additions(&real))).unwrap();
        assert_eq!(additions(BenchSandbox::Playground), (vec![], vec![]));
        assert_eq!(
            additions(BenchSandbox::Lab),
            (vec!["Katapult".to_string()], vec![])
        );
        // Resetting one leaves the other alone.
        bench.reset(BenchSandbox::Playground, None).unwrap();
        assert_eq!(
            additions(BenchSandbox::Lab),
            (vec!["Katapult".to_string()], vec![])
        );
    }

    #[test]
    fn additions_are_what_the_real_settings_lack() {
        let real = seeded();
        let mut sandbox = Sandbox::new(Some(&real)).unwrap();
        assert_eq!(sandbox.additions(&real), (vec![], vec![]));
        sandbox.settings.custom_words.push("Katapult".into());
        let form = WordReplacement {
            from: "catapult".into(),
            to: "Katapult".into(),
            language: None,
            match_case: false,
        };
        sandbox.settings.word_replacements.push(form.clone());
        assert_eq!(
            sandbox.additions(&real),
            (vec!["Katapult".to_string()], vec![form.clone()])
        );
        sandbox.remove_word("katapult").unwrap();
        sandbox.remove_rule(&form).unwrap();
        assert_eq!(sandbox.additions(&real), (vec![], vec![]));
    }

    #[test]
    fn the_same_inputs_give_the_same_report() {
        let run = || {
            let mut sandbox = Sandbox::new(Some(&seeded())).unwrap();
            let first = sandbox
                .observe(
                    "we use catapult daily",
                    "we use Katapult daily",
                    "capture",
                    Some("d1"),
                    Some("en"),
                    Close::NextDictation,
                )
                .unwrap();
            let second = sandbox
                .observe(
                    "we use catapult daily",
                    "we use Katapult daily",
                    "capture",
                    Some("d2"),
                    Some("en"),
                    Close::NextDictation,
                )
                .unwrap();
            (first, second, sandbox.snapshot().unwrap())
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn a_capture_read_mid_edit_is_held_until_a_second_dictation() {
        let mut sandbox = Sandbox::new(Some(&seeded())).unwrap();
        let observe = |sandbox: &mut Sandbox, id: &str| {
            sandbox
                .observe(
                    "we use cata pult daily",
                    "we use Katapult daily",
                    "capture",
                    Some(id),
                    Some("en"),
                    Close::Unknown,
                )
                .unwrap()
        };
        let first = observe(&mut sandbox, "d1");
        let p = pair(&first, "cata pult");
        assert_eq!(p.verdict.as_deref(), Some("act"));
        assert_eq!(p.state, "held");
        assert_eq!(p.state_reason, "acts_on_repeat");
        assert!(!p.word_added, "a held pair adds no Custom Word");
        assert!(p.gates.iter().all(|g| g.passed));
        let last = p.gates.last().unwrap();
        assert_eq!(
            (last.gate.as_str(), last.reason.as_str()),
            ("decision", "read_not_final")
        );
        assert!(first.notices.is_empty());

        // The same dictation again is no new evidence.
        let again = observe(&mut sandbox, "d1");
        assert_eq!(pair(&again, "cata pult").state, "held");

        let second = observe(&mut sandbox, "d2");
        let p = pair(&second, "cata pult");
        assert_eq!(p.state, "active");
        assert!(p.word_added, "the word comes with the rule");
        assert_eq!(p.dictations, vec!["d1".to_string(), "d2".to_string()]);
        assert_eq!(
            p.notice.as_ref().map(|n| n.kind),
            Some(CorrectionNoticeKind::Learned)
        );
        assert_eq!(second.rules_added.len(), 1);
        assert_eq!(
            sandbox.apply("cata pult ships", Some("en")),
            "Katapult ships"
        );
    }

    #[test]
    fn a_final_capture_of_a_name_over_a_phrase_acts_on_a_second_dictation() {
        let mut sandbox = Sandbox::new(Some(&seeded())).unwrap();
        let mut observe = |id: &str| {
            sandbox
                .observe(
                    "we use cata pult daily",
                    "we use Katapult daily",
                    "capture",
                    Some(id),
                    Some("en"),
                    Close::NextDictation,
                )
                .unwrap()
        };
        let p = pair(&observe("d1"), "cata pult").clone();
        assert_eq!(
            (p.state.as_str(), p.state_reason.as_str()),
            ("held", "acts_on_repeat")
        );
        let report = observe("d2");
        let p = pair(&report, "cata pult");
        assert_eq!(
            (p.state.as_str(), p.state_reason.as_str()),
            ("active", "learned")
        );
    }

    #[test]
    fn the_lab_shows_what_the_person_sees() {
        let mut sandbox = Sandbox::new(Some(&seeded())).unwrap();
        let mut observe = |original: &str, corrected: &str, source: &str, id: &str| {
            sandbox
                .observe(
                    original,
                    corrected,
                    source,
                    Some(id),
                    Some("en"),
                    Close::NextDictation,
                )
                .unwrap()
        };
        // An ordinary word fixed in History: offered, nothing pops up.
        let report = observe(
            "we deploy the service",
            "we deployed the service",
            "history",
            "d1",
        );
        let p = &report.pairs[0];
        assert_eq!((p.state.as_str(), p.sees.as_str()), ("offer", "offer"));
        assert_eq!(p.decision.as_deref(), Some("offer"));
        assert_eq!(p.to_class.as_deref(), Some("plain"));
        // A name over a common word in capture: held, then one question.
        let first = observe("talk to con soon", "talk to Kon soon", "capture", "d2");
        let p = pair(&first, "con");
        assert_eq!((p.state.as_str(), p.sees.as_str()), ("held_ask", "nothing"));
        assert_eq!(
            (p.to_class.as_deref(), p.from_class.as_deref()),
            (Some("name"), Some("real_word"))
        );
        let second = observe("back to con now", "back to Kon now", "capture", "d3");
        assert_eq!(pair(&second, "con").sees, "question");
        let third = observe("ask con again", "ask Kon again", "capture", "d4");
        assert_eq!(pair(&third, "con").sees, "suggestion");
        // A name over a phrase no one says, read final: nothing at first,
        // a pill when a second dictation shows it.
        let report = observe("open super base now", "open Supabase now", "capture", "d5");
        assert_eq!(pair(&report, "super base").sees, "nothing");
        let report = observe("pay super base now", "pay Supabase now", "capture", "d6");
        assert_eq!(pair(&report, "super base").sees, "pill");
    }

    #[test]
    fn a_truncation_is_dropped_at_its_gate() {
        let mut sandbox = Sandbox::new(None).unwrap();
        let report = sandbox
            .observe(
                "Something broke",
                "omething broke",
                "history",
                None,
                None,
                Close::NextDictation,
            )
            .unwrap();
        assert_eq!(report.pairs.len(), 1);
        let p = &report.pairs[0];
        assert_eq!(p.state, "dropped");
        assert_eq!(p.state_reason, "cut_start");
        let last = p.gates.last().unwrap();
        assert_eq!((last.gate.as_str(), last.passed), ("truncation", false));
    }

    #[test]
    fn a_pure_deletion_is_explained() {
        let mut sandbox = Sandbox::new(None).unwrap();
        let report = sandbox
            .observe(
                "I think we should go",
                "we should go",
                "history",
                None,
                None,
                Close::NextDictation,
            )
            .unwrap();
        assert_eq!(report.pairs.len(), 1);
        assert_eq!(report.pairs[0].state_reason, "deleted");
        assert!(report.word_replacements.is_empty());
    }

    #[test]
    fn a_name_over_a_common_word_is_offered_in_history_and_asks_on_a_capture_repeat() {
        // History: explicit, but "con" is a word people say: offered, with
        // no rule until a click.
        let mut sandbox = Sandbox::new(Some(&seeded())).unwrap();
        let report = sandbox
            .observe(
                "talk to con soon",
                "talk to Kon soon",
                "history",
                None,
                Some("en"),
                Close::Saved,
            )
            .unwrap();
        assert_eq!(pair(&report, "con").state, "offer");
        assert!(report.rules_added.is_empty());
        assert_eq!(sandbox.apply("con queso", Some("es")), "con queso");

        // Capture: held at first, one question with a guard on a repeat.
        let mut sandbox = Sandbox::new(Some(&seeded())).unwrap();
        let mut observe = |id: &str| {
            sandbox
                .observe(
                    "talk to con soon",
                    "talk to Kon soon",
                    "capture",
                    Some(id),
                    Some("en"),
                    Close::NextDictation,
                )
                .unwrap()
        };
        let first = observe("d1");
        assert_eq!(pair(&first, "con").state, "held_ask");
        assert!(first.notices.is_empty());
        let second = observe("d2");
        let p = pair(&second, "con").clone();
        assert_eq!(p.state, "ask");
        let notice = p.notice.clone().unwrap();
        assert_eq!(notice.guard_language.as_deref(), Some("en"));
        let snapshot = sandbox
            .act(p.entry_id.unwrap(), "accept_in_language")
            .unwrap();
        let rule = snapshot
            .word_replacements
            .iter()
            .find(|r| r.from == "con")
            .unwrap();
        assert_eq!(rule.language.as_deref(), Some("en"));
        assert_eq!(sandbox.apply("con queso", Some("es")), "con queso");
    }

    #[test]
    fn undo_takes_the_rule_back() {
        let mut sandbox = Sandbox::new(None).unwrap();
        let report = sandbox
            .observe(
                "we use Catapult",
                "we use Katapult",
                "history",
                None,
                None,
                Close::NextDictation,
            )
            .unwrap();
        let p = pair(&report, "Catapult");
        assert_eq!(p.state, "active");
        let snapshot = sandbox.act(p.entry_id.unwrap(), "undo").unwrap();
        assert!(snapshot.word_replacements.is_empty());
        assert_eq!(snapshot.rows[0].entry.state, "rejected");
    }

    #[test]
    fn capture_replay_learns_only_when_the_anchor_closes() {
        let pasted = "we use catapult daily";
        let snapshots = vec![
            "we use Kcatapult daily".to_string(),
            "we use Katapult daily".to_string(),
        ];
        let mut sandbox = Sandbox::new(None).unwrap();
        let report = sandbox
            .capture(pasted, &snapshots, ReplayClose::Idle, Some("d1"), None)
            .unwrap();
        let capture = report.capture.as_ref().unwrap();
        assert_eq!(capture.outcome, "learned");
        assert_eq!(capture.learned.as_deref(), Some("we use Katapult daily"));
        // Judged after 30 s of still text: final, but a name over a word
        // people say, so it is held until a repeat asks.
        assert_eq!(capture.close, "stable");
        assert_eq!(pair(&report, "catapult").state, "held_ask");

        let report = sandbox
            .capture(pasted, &[], ReplayClose::NextDictation, Some("d2"), None)
            .unwrap();
        assert_eq!(report.capture.unwrap().outcome, "nothing_waiting");
        assert!(report.pairs.is_empty());
    }

    fn fired(report: &BenchReport) -> Vec<&str> {
        report
            .rules
            .iter()
            .filter(|r| r.fired)
            .map(|r| r.rule.as_str())
            .collect()
    }

    #[test]
    fn a_replayed_half_typed_name_is_held_and_the_lab_says_why() {
        let pasted = "open the super base console";
        let half: Vec<String> = [
            "open the S console",
            "open the Su console",
            "open the Supa console",
        ]
        .map(String::from)
        .to_vec();
        let mut sandbox = Sandbox::new(None).unwrap();
        let report = sandbox
            .capture(pasted, &half, ReplayClose::NextDictation, Some("d1"), None)
            .unwrap();
        let capture = report.capture.as_ref().unwrap();
        assert_eq!(capture.close, "next_dictation");
        assert_eq!(
            capture.steps.iter().map(|s| s.at_ms).collect::<Vec<_>>(),
            [950, 1900, 2850, 6850],
            "three typed reads and the read at the next dictation"
        );
        let p = pair(&report, "super base");
        assert_eq!(
            (p.decision.as_deref(), p.state.as_str()),
            (Some("hold"), "held")
        );
        assert_eq!(p.sees, "nothing");
        assert!(p.gates.iter().any(|g| g.gate == "in_progress" && !g.passed));
        assert_eq!(fired(&report), ["in_progress"]);
        assert!(report.notices.is_empty() && report.rules_added.is_empty());

        // The finished name, with the next dictation right after the last
        // keystroke: still typing.
        let done: Vec<String> = ["open the Supa console", "open the Supabase console"]
            .map(String::from)
            .to_vec();
        let report = sandbox
            .capture(
                pasted,
                &done,
                ReplayClose::NextDictationAtOnce,
                Some("d2"),
                None,
            )
            .unwrap();
        assert!(
            fired(&report).contains(&"still_typing"),
            "{:?}",
            report.rules
        );
        assert_eq!(pair(&report, "super base").state, "held");
    }

    #[test]
    fn the_sandbox_never_touches_the_real_store_or_settings() {
        // Stand-ins for the real store and settings: a file database with
        // the learner's tables and one row, and a settings value.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::dictionary_db::FILE_NAME);
        let real = Connection::open(&path).unwrap();
        crate::dictionary_db::ensure_learning_tables(&real).unwrap();
        let mut real_settings = seeded();
        crate::dictionary_store::observe_edit(
            &real,
            &mut real_settings,
            "we use Catapult",
            "we use Katapult",
            "history",
            Some("en"),
            Close::Saved,
            1,
        )
        .unwrap();
        let rows_before = list_rows(&real).unwrap();
        let settings_before = serde_json::to_string(&real_settings).unwrap();

        let mut sandbox = Sandbox::new(Some(&real_settings)).unwrap();
        assert!(sandbox.is_in_memory());
        let report = sandbox
            .observe(
                "ask versal today",
                "ask Vercel today",
                "history",
                None,
                None,
                Close::NextDictation,
            )
            .unwrap();
        sandbox
            .observe(
                "we use Katapult",
                "we use Catapult",
                "history",
                None,
                None,
                Close::NextDictation,
            )
            .unwrap();
        for p in &report.pairs {
            if let Some(id) = p.entry_id {
                sandbox.act(id, "reject").unwrap();
            }
        }
        sandbox.apply("Maine", None);

        assert_eq!(list_rows(&real).unwrap(), rows_before);
        assert_eq!(
            serde_json::to_string(&real_settings).unwrap(),
            settings_before
        );
        // The sandbox did learn: its copy moved on, the real one did not.
        let learned = |rows: &[DictionaryRow]| rows.iter().any(|r| r.wrong == "versal");
        let sandbox_rows: Vec<DictionaryRow> = sandbox
            .snapshot()
            .unwrap()
            .rows
            .into_iter()
            .map(|r| r.entry)
            .collect();
        assert!(learned(&sandbox_rows));
        assert!(!learned(&list_rows(&real).unwrap()));
    }

    #[test]
    fn learning_off_learns_nothing() {
        let mut settings = seeded();
        settings.experimental_enabled = false;
        let mut sandbox = Sandbox::new(Some(&settings)).unwrap();
        let report = sandbox
            .observe(
                "we use Catapult",
                "we use Katapult",
                "history",
                None,
                None,
                Close::NextDictation,
            )
            .unwrap();
        assert!(report.learning_off);
        assert!(report.pairs.is_empty());
        assert!(sandbox.snapshot().unwrap().rows.is_empty());
    }
}
