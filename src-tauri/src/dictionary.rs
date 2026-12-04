//! The learner's gates: from an edit to classified pairs.
//!
//! [`classify_edit`] uses a bounded word diff and the learning gates
//! (truncation, charset, common words in every spoken language, fold-equal,
//! spelling and sound) to find plausible corrections, and says for each
//! whether it may act, must ask, or only adds a word. It reads nothing and
//! writes nothing; `dictionary_store` decides what a verdict does.

use crate::audio_toolkit::replacements::{fold_key, language_key};

// ---------------------------------------------------------------------------
// Learning: from an edit to classified pairs
// ---------------------------------------------------------------------------

/// Punctuation trimmed from the edges of a diff run before it becomes a pair.
/// Deliberately conservative: `+`, `#`, `@`, `.` inside identifiers survive.
/// Spanish opening marks (`¿`, `¡`), guillemets, curly single quotes, and
/// square brackets are edges too: "¿JFR" is the word "JFR" asked about.
const EDGE_PUNCT: &[char] = &[
    ',', '.', '!', '?', ';', ':', '"', '\'', '(', ')', '“', '”', '¿', '¡', '«', '»', '‘', '’', '[',
    ']',
];

/// Punctuation a learned word may hold besides letters, digits, and spaces:
/// "UX/UI", "C++", "Jean-Luc", "O'Neil", "AT&T", "C#", "node.js", "snake_case".
/// Anything else ("confirmar´å", "automatically? ⏺ Y", "want…") is an
/// editing artifact, not a word.
const WORD_PUNCT: &[char] = &['-', '\'', '’', '.', '/', '&', '+', '#', '@', '_'];

/// Marks that end a sentence, so the next word may be capitalized by position.
const SENTENCE_END: &[char] = &['.', '!', '?', '…'];

fn trim_edges(s: &str) -> &str {
    s.trim_matches(|c: char| EDGE_PUNCT.contains(&c))
}

/// Normalize a run for similarity tests: lowercase, alphanumeric only, and
/// accents removed. A Spanish fix usually adds an accent the model left out
/// ("acylon" -> "asadón"); counting "ó" as a different letter from "o"
/// failed the edit-distance gate, and the accent also turned off the
/// phonetic gate, which needs ASCII. Stored and applied text keeps its
/// accents; only the comparison folds them.
fn norm_key(s: &str) -> String {
    use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};
    s.nfd()
        .filter(|c| !is_combining_mark(*c))
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn phonetic_key(s: &str) -> Option<String> {
    // Double Metaphone is defined for ASCII letters. Skip the phonetic gate
    // for anything else (CJK, Cyrillic, digits-only) per the design doc.
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    use rphonetic::Encoder;
    let encoder = rphonetic::DoubleMetaphone::default();
    let key = encoder.encode(s);
    if key.is_empty() {
        None
    } else {
        Some(key)
    }
}

/// A word run changed between original and corrected text.
struct ChangedRun {
    wrong: String,
    right: String,
    /// The run starts a sentence in the original text, so a capital on its
    /// first letter says nothing about the word.
    wrong_at_start: bool,
    /// The same, in the corrected text.
    right_at_start: bool,
}

/// True when the word at `index` starts a sentence: the first word, or the
/// word after one that ends in `.`, `!`, `?`, or `…` (closing quotes and
/// brackets aside).
fn starts_sentence(words: &[&str], index: usize) -> bool {
    index == 0
        || words
            .get(index)
            .is_some_and(|word| word.starts_with(['¿', '¡']))
        || words[index - 1]
            .trim_end_matches(['"', '\'', '”', '’', ')', ']'])
            .ends_with(SENTENCE_END)
}

/// How a diff op changed the words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunKind {
    Replace,
    /// Words added only: an edit, not a correction.
    Insert,
    /// Words removed only: an edit, not a correction.
    Delete,
}

/// Every changed op of a word-level diff, with its kind.
fn diff_runs(original: &str, corrected: &str) -> Vec<(RunKind, ChangedRun)> {
    let old: Vec<&str> = original.split_whitespace().collect();
    let new: Vec<&str> = corrected.split_whitespace().collect();
    let diff = similar::TextDiff::from_slices(&old, &new);

    let mut runs = Vec::new();
    for op in diff.ops() {
        let (kind, old_index, old_len, new_index, new_len) = match *op {
            similar::DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                new_len,
            } => (RunKind::Replace, old_index, old_len, new_index, new_len),
            similar::DiffOp::Insert {
                old_index,
                new_index,
                new_len,
            } => (RunKind::Insert, old_index, 0, new_index, new_len),
            similar::DiffOp::Delete {
                old_index,
                old_len,
                new_index,
            } => (RunKind::Delete, old_index, old_len, new_index, 0),
            similar::DiffOp::Equal { .. } => continue,
        };
        runs.push((
            kind,
            ChangedRun {
                wrong: old[old_index..old_index + old_len].join(" "),
                right: new[new_index..new_index + new_len].join(" "),
                wrong_at_start: starts_sentence(&old, old_index),
                right_at_start: starts_sentence(&new, new_index),
            },
        ));
    }
    runs
}

/// Compute changed runs with a word-level diff. Pure insertions and
/// deletions are edits, not corrections: they are skipped.
fn changed_runs(original: &str, corrected: &str) -> Vec<ChangedRun> {
    diff_runs(original, corrected)
        .into_iter()
        .filter(|(kind, _)| *kind == RunKind::Replace)
        .map(|(_, run)| run)
        .collect()
}

/// Where an edit came from. It decides how far the learner trusts it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Source {
    /// The person edited the transcript in History: explicit and final.
    #[default]
    History,
    /// In-place capture read the field the text was pasted into.
    Capture,
    /// What fuzzy correction would have written: a machine guess.
    Fuzzy,
}

impl Source {
    pub fn parse(source: &str) -> Option<Self> {
        match source {
            "history" => Some(Self::History),
            "capture" => Some(Self::Capture),
            "fuzzy" => Some(Self::Fuzzy),
            _ => None,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::History => "history",
            Self::Capture => "capture",
            Self::Fuzzy => "fuzzy",
        }
    }
}

/// How the observed text came to be read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Close {
    /// The person saved the edit (History).
    Saved,
    /// Capture read the field once more when the next dictation started.
    NextDictation,
    /// Capture saw the text stand still for [`STABLE_CLOSE_MS`].
    Stable,
    /// The field emptied right after the edit had settled: capture read the
    /// same text standing at least twice, and the clear followed the last
    /// read. A chat message sent. A clear after text read only once (a quick
    /// Enter mid-word, select-all and delete, a cut) is [`Close::Unknown`].
    /// Settled text was not still being typed, so the Still typing rule
    /// does not apply; a caret left on the word still holds (In progress).
    Sent,
    /// Anything else: the field cleared, the anchor expiring, or a machine
    /// guess. The text may be mid-edit.
    #[default]
    Unknown,
}

impl Close {
    /// The read is the text the person meant to leave.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            Self::Saved | Self::NextDictation | Self::Stable | Self::Sent
        )
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Saved => "saved",
            Self::NextDictation => "next_dictation",
            Self::Stable => "stable",
            Self::Sent => "sent",
            Self::Unknown => "unknown",
        }
    }
}

/// What the learner knows about the person while it classifies an edit.
#[derive(Debug, Clone, Copy, Default)]
pub struct LearnContext<'a> {
    /// Every language the person dictates in (`spoken_languages`). Empty
    /// means English, the old default.
    pub spoken: &'a [String],
    /// The language of the dictation that was edited, when known.
    pub language: Option<&'a str>,
    /// The person's Custom Words: a target among them is a known term.
    pub custom_words: &'a [String],
    pub source: Source,
    pub close: Close,
}

impl LearnContext<'_> {
    fn languages(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for code in self.spoken {
            let code = language_key(code);
            if !code.is_empty() && !out.contains(&code) {
                out.push(code);
            }
        }
        if out.is_empty() {
            out.push("en".to_string());
        }
        out
    }

    fn language(&self) -> Option<String> {
        self.language
            .map(language_key)
            .filter(|code| !code.is_empty())
    }
}

type WordSet = std::collections::HashSet<&'static str>;

/// The ISO stop-word list of `language`, or `None` when the crate has none.
fn common_words(language: &str) -> Option<&'static WordSet> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static SETS: OnceLock<Mutex<HashMap<String, Option<&'static WordSet>>>> = OnceLock::new();
    let sets = SETS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut sets = sets.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *sets.entry(language.to_string()).or_insert_with(|| {
        // `lookup`, not `get`: `get` panics on a language the crate lacks.
        stop_words::lookup(language).map(|words| {
            // Leaked once per language for the life of the process.
            let set: &'static WordSet = Box::leak(Box::new(words.iter().copied().collect()));
            set
        })
    })
}

fn common_key(word: &str) -> String {
    trim_edges(word).to_lowercase().replace('’', "'")
}

/// True when `word` is a stop word of `language`.
pub(crate) fn is_common_word(word: &str, language: &str) -> bool {
    common_words(language).is_some_and(|set| set.contains(common_key(word).as_str()))
}

/// True when every word of `s` is a common word of `language`.
fn all_common_in(s: &str, language: &str) -> bool {
    let Some(set) = common_words(language) else {
        return false;
    };
    let mut words = s.split_whitespace().peekable();
    words.peek().is_some() && words.all(|word| set.contains(common_key(word).as_str()))
}

/// True when every word of `s` is a common word of some spoken language.
/// Each word may come from a different language ("Work OS": English
/// "work", Spanish "os").
fn all_common_in_any(s: &str, languages: &[String]) -> bool {
    let mut words = s.split_whitespace().peekable();
    words.peek().is_some()
        && words.all(|word| {
            let key = common_key(word);
            languages.iter().any(|language| {
                common_words(language).is_some_and(|set| set.contains(key.as_str()))
            })
        })
}

/// The language an "Always in <language>" rule would use for a `from` that
/// is a common word: the dictation's language, when `from` is common in
/// another spoken language. Then a rule scoped to the dictation's language
/// leaves the other language alone ("con" stays Spanish "con").
fn guard_language(from: &str, ctx: &LearnContext) -> Option<String> {
    let language = ctx.language()?;
    ctx.languages()
        .iter()
        .any(|other| *other != language && all_common_in(from, other))
        .then_some(language)
}

fn has_apostrophe(s: &str) -> bool {
    s.contains('\'') || s.contains('’')
}

/// Lowercase word tokens, split at every non-alphanumeric character.
/// "hand-created" and "hand created" give the same tokens.
fn alnum_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect()
}

/// True when `shorter` can be made by removing one or more complete tokens
/// from `longer` without changing the remaining tokens or their order.
fn is_strict_token_subsequence(shorter: &[String], longer: &[String]) -> bool {
    if shorter.len() >= longer.len() {
        return false;
    }
    let mut next = 0;
    for token in longer {
        if shorter.get(next) == Some(token) {
            next += 1;
        }
    }
    next == shorter.len()
}

/// "Catapult's" → "Catapult".
fn without_possessive(s: &str) -> Option<&str> {
    s.strip_suffix("'s")
        .or_else(|| s.strip_suffix("’s"))
        .filter(|rest| !rest.is_empty())
}

/// Gate 2: only letters, digits, spaces, and [`WORD_PUNCT`].
fn has_word_charset(s: &str) -> bool {
    s.chars()
        .all(|c| c.is_alphanumeric() || c == ' ' || WORD_PUNCT.contains(&c))
}

/// Gate 1: `to` is `from` with characters cut from its start ("Something"
/// → "omething", "Where" → "ere"). A read in the middle of an edit looks
/// like this; a misheard word does not. A cut end is not dropped: "Maine"
/// → "main" is a real fix, and a stray trailing cut needs a second sighting
/// or an explicit History edit anyway.
fn is_truncation(from: &str, to: &str) -> bool {
    let from: Vec<char> = from.chars().flat_map(char::to_lowercase).collect();
    let to: Vec<char> = to.chars().flat_map(char::to_lowercase).collect();
    !to.is_empty() && to.len() < from.len() && from.ends_with(&to)
}

/// A capital that the word's place in the sentence does not explain: one
/// after the first letter of a word ("GitHub", "UX"), or a first letter
/// that is not the sentence's first ("we use Bloomer").
fn has_unexplained_capital(s: &str, at_sentence_start: bool) -> bool {
    s.split_whitespace().enumerate().any(|(index, word)| {
        let mut letters = word.chars().filter(|c| c.is_alphabetic());
        let first_upper = letters.next().is_some_and(char::is_uppercase);
        (first_upper && !(index == 0 && at_sentence_start)) || letters.any(char::is_uppercase)
    })
}

/// "Namey": a word that should join the bias list on first sight. It has a
/// digit, a symbol, or a capital its position does not explain.
pub(crate) fn is_namey(s: &str, at_sentence_start: bool) -> bool {
    let s = without_possessive(s).unwrap_or(s);
    s.chars().any(|c| c.is_ascii_digit())
        || s.chars()
            .any(|c| !c.is_alphanumeric() && !c.is_whitespace() && !"-'’".contains(c))
        || has_unexplained_capital(s, at_sentence_start)
}

/// True when the two differ only in the case of their first letter
/// ("marathon" → "Marathon").
fn first_letter_case_only(from: &str, to: &str) -> bool {
    let (mut f, mut t) = (from.chars(), to.chars());
    match (f.next(), t.next()) {
        (Some(a), Some(b)) => {
            a != b && a.to_lowercase().eq(b.to_lowercase()) && f.as_str() == t.as_str()
        }
        _ => false,
    }
}

/// What the learner may do with a pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// It may become a rule by itself, as its source's trust allows.
    Act,
    /// It never becomes a rule by itself; the person decides. `guard_language`
    /// is set when an "Always in <language>" rule would protect another
    /// spoken language.
    Ask { guard_language: Option<String> },
    /// Store no pair: `to` joins the Custom Words, and the exact tier's fold
    /// match fixes the case, accents, and spacing ("UXUI" → "UX/UI").
    TermOnly,
}

/// One correction an edit taught, after every gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearnedPair {
    pub from: String,
    pub to: String,
    pub verdict: Verdict,
    /// The misheard form had a capital its position does not explain
    /// ("we use Bloomer"), so the rule matches that casing only and "a late
    /// bloomer" stays as said.
    pub match_case: bool,
    /// `to` is namey: it joins the Custom Words when its pair acts.
    pub namey: bool,
    pub to_class: ToClass,
    pub from_class: FromClass,
    /// What this sighting does, from the classes, the source, and the
    /// close. Never [`Decision::Drop`]: a dropped pair is not returned.
    pub decision: Decision,
}

/// The class of the new text of a pair (`to`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToClass {
    /// Already one of the person's Custom Words.
    Known,
    /// Name-like: a digit, a symbol, or a capital its position does not
    /// explain ([`is_namey`]).
    Name,
    /// An ordinary word. Without a lexicon, every other target.
    Plain,
}

impl ToClass {
    pub fn code(self) -> &'static str {
        match self {
            Self::Known => "known",
            Self::Name => "name",
            Self::Plain => "plain",
        }
    }

    pub fn is_term(self) -> bool {
        matches!(self, Self::Known | Self::Name)
    }
}

/// The class of the heard form of a pair (`from`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FromClass {
    /// Every token is a letter clump or a token no spoken language can say
    /// ("JFER", "jfr"): no one says it, so a rule over it is safe.
    NotAWord,
    /// Two or three tokens, not all of them common words ("super base").
    Phrase,
    /// One token, or only common words. Without a lexicon, a single token
    /// may always be a word people say ("cortex", a first name).
    RealWord,
}

impl FromClass {
    pub fn code(self) -> &'static str {
        match self {
            Self::NotAWord => "not_a_word",
            Self::Phrase => "phrase",
            Self::RealWord => "real_word",
        }
    }
}

/// What the learner does with a pair at this sighting (review section 3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// A rule (and a Custom Word for a term) now, with a "learned" notice.
    Act,
    /// Stored and shown nowhere; acts when a second dictation shows it.
    Hold,
    /// Stored and shown nowhere; one question when a second dictation
    /// shows it.
    HoldAsk,
    /// History only: a one-click line under the entry; never a rule by
    /// itself.
    Offer,
    /// Store no pair: `to` joins the Custom Words (case, accent, or spacing
    /// of a name; the exact tier's fold match does the rest).
    Term,
    /// Nothing is stored.
    Drop,
}

impl Decision {
    pub fn code(self) -> &'static str {
        match self {
            Self::Act => "act",
            Self::Hold => "hold",
            Self::HoldAsk => "hold_ask",
            Self::Offer => "offer",
            Self::Term => "term",
            Self::Drop => "drop",
        }
    }
}

/// One gate a changed run went through, in order. Only the correction lab
/// (`dictionary_bench`) asks for these; learning itself records nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateStep {
    /// Machine code of the gate, e.g. "charset".
    pub gate: &'static str,
    pub passed: bool,
    /// Machine code of the outcome, e.g. "ok" or "artifact".
    pub reason: &'static str,
    /// English debug text.
    pub detail: String,
}

/// Collects [`GateStep`]s when on. Off, it builds no text.
struct Trace {
    steps: Option<Vec<GateStep>>,
}

impl Trace {
    fn off() -> Self {
        Self { steps: None }
    }

    fn on() -> Self {
        Self {
            steps: Some(Vec::new()),
        }
    }

    fn step(
        &mut self,
        gate: &'static str,
        passed: bool,
        reason: &'static str,
        detail: impl FnOnce() -> String,
    ) {
        if let Some(steps) = &mut self.steps {
            steps.push(GateStep {
                gate,
                passed,
                reason,
                detail: detail(),
            });
        }
    }

    fn pass(&mut self, gate: &'static str, detail: impl FnOnce() -> String) {
        self.step(gate, true, "ok", detail);
    }

    fn fail(&mut self, gate: &'static str, reason: &'static str, detail: impl FnOnce() -> String) {
        self.step(gate, false, reason, detail);
    }

    fn take(self) -> Vec<GateStep> {
        self.steps.unwrap_or_default()
    }
}

/// Decide whether one changed run is a learnable correction, and how.
fn evaluate_run(run: &ChangedRun, ctx: &LearnContext) -> Option<LearnedPair> {
    evaluate_run_traced(run, ctx, &mut Trace::off())
}

/// [`evaluate_run`], recording each gate in `trace`: the gates, then the
/// fragment gate, the classes of both sides, and the decision.
fn evaluate_run_traced(
    run: &ChangedRun,
    ctx: &LearnContext,
    trace: &mut Trace,
) -> Option<LearnedPair> {
    let pair = gate_run(run, ctx, trace)?;
    judge_pair(pair, ctx, trace)
}

/// Fragment: `to` is `from` with its start or its end cut, compared after
/// folding ("Vercel" → "Verc", "meeting" → "meetin"). A read in the middle
/// of typing looks like this.
fn is_fragment(from: &str, to: &str) -> bool {
    let cut = |f: &str, t: &str| {
        !t.is_empty() && t.len() < f.len() && (f.starts_with(t) || f.ends_with(t))
    };
    let (f, t) = (fold_key(from), fold_key(to));
    if cut(&f, &t) {
        return true;
    }
    // The same, word by word, at the end of the fix: "Timo Brenner" →
    // "Thimo Bre" stops inside the heard "Brenner".
    let from_words: Vec<String> = from.split_whitespace().map(fold_key).collect();
    let to_words: Vec<String> = to.split_whitespace().map(fold_key).collect();
    from_words.len() >= 2
        && from_words.len() == to_words.len()
        && to_words
            .last()
            .zip(from_words.last())
            .is_some_and(|(t, f)| cut(f, t) && f.starts_with(t.as_str()))
}

/// True when `from` and `to` differ only in the case of letters.
fn case_only(from: &str, to: &str) -> bool {
    from != to && from.to_lowercase() == to.to_lowercase()
}

/// The decision table of review section 3.3, without a lexicon. Returns the
/// decision and a machine reason.
fn decide(
    verdict: &Verdict,
    to: ToClass,
    from: FromClass,
    case_only: bool,
    ctx: &LearnContext,
) -> (Decision, &'static str) {
    use Decision::*;
    if *verdict == Verdict::TermOnly {
        // Case, accent, or spacing of a name: a Custom Word, no pair.
        return match ctx.source {
            Source::Fuzzy => (Drop, "fuzzy_adds_no_words"),
            _ => (Term, "term_only"),
        };
    }
    match ctx.source {
        // A machine guess: never acts or asks by itself.
        Source::Fuzzy => (Hold, "fuzzy_guess"),
        // An explicit edit acts on a term at once and offers anything else.
        Source::History => match (to.is_term(), from) {
            (false, _) => (Offer, "plain_target"),
            (true, FromClass::NotAWord) => (Act, "term_from_not_a_word"),
            (true, FromClass::Phrase) => (Act, "term_from_phrase"),
            // The heard form is a common word ("los" -> "Lowes"): a rule
            // would rewrite speech. The person decides, with one click.
            (true, FromClass::RealWord) if matches!(verdict, Verdict::Ask { .. }) => {
                (Offer, "ask_common_from")
            }
            (true, FromClass::RealWord) => (Act, "term_explicit"),
        },
        Source::Capture => match (to.is_term(), from) {
            // Ordinary word to ordinary word is wording.
            (false, _) => (Drop, "plain_target"),
            // A term over a heard form no one says. One read, even a final
            // one, can be a word typed halfway or a sound-alike the tier
            // mistook: it acts when a second dictation shows the term.
            (true, FromClass::Phrase | FromClass::NotAWord) if ctx.close.is_final() => {
                (Hold, "needs_repeat")
            }
            (true, FromClass::Phrase | FromClass::NotAWord) => (Hold, "read_not_final"),
            // The heard form is a word people say: only a repeat may ask.
            (true, FromClass::RealWord) if case_only => (Hold, "case_only"),
            (true, FromClass::RealWord) => (HoldAsk, "heard_real_word"),
        },
    }
}

/// The fragment gate, the classes of both sides, and the decision, for a
/// pair that passed the gates. `None` when the pair is dropped.
fn judge_pair(mut pair: LearnedPair, ctx: &LearnContext, trace: &mut Trace) -> Option<LearnedPair> {
    if ctx.source == Source::History {
        trace.step("fragment", true, "explicit", || {
            "a saved edit is final: a cut end can be a real fix".to_string()
        });
    } else if is_fragment(&pair.from, &pair.to) {
        trace.fail("fragment", "cut_end", || {
            "the fix is the heard form with a part cut: a read in mid-edit".to_string()
        });
        return None;
    } else {
        trace.pass("fragment", || "not a cut-off read".to_string());
    }

    let to_key = pair.to.trim().to_lowercase();
    pair.to_class = if ctx
        .custom_words
        .iter()
        .any(|word| word.trim().to_lowercase() == to_key)
    {
        ToClass::Known
    } else if pair.namey {
        ToClass::Name
    } else {
        ToClass::Plain
    };
    let to_class = pair.to_class;
    trace.step("target", true, to_class.code(), || match to_class {
        ToClass::Known => "the fix is already a Custom Word".to_string(),
        ToClass::Name => "the fix looks like a name: a capital, a digit, or a symbol".to_string(),
        ToClass::Plain => "the fix is an ordinary word".to_string(),
    });

    let languages = ctx.languages();
    let tokens = pair.from.split_whitespace().count();
    let not_a_word = crate::dictionary_sound::heard_class(&pair.from, ctx.spoken)
        == crate::dictionary_sound::FormClass::NotAWord;
    pair.from_class = if not_a_word {
        FromClass::NotAWord
    } else if tokens >= 2 && !all_common_in_any(&pair.from, &languages) {
        FromClass::Phrase
    } else {
        FromClass::RealWord
    };
    let from_class = pair.from_class;
    trace.step("heard", true, from_class.code(), || match from_class {
        FromClass::NotAWord => {
            "the heard form is a letter clump or a token no language can say".to_string()
        }
        FromClass::Phrase => "the heard form is two or three words that make no term".to_string(),
        FromClass::RealWord if tokens >= 2 => "the heard form is only common words".to_string(),
        FromClass::RealWord => {
            "the heard form is one word: it may be a word people say".to_string()
        }
    });

    let (decision, reason) = decide(
        &pair.verdict,
        to_class,
        from_class,
        case_only(&pair.from, &pair.to),
        ctx,
    );
    pair.decision = decision;
    let (close, source) = (ctx.close, ctx.source);
    trace.step("decision", decision != Decision::Drop, reason, || {
        let read = if close.is_final() {
            "final"
        } else {
            "maybe mid-edit"
        };
        format!(
            "{} from {}, read {read} ({close:?})",
            decision.code(),
            source.code()
        )
    });
    (decision != Decision::Drop).then_some(pair)
}

/// The gates, from a changed run to a pair with a verdict.
fn gate_run(run: &ChangedRun, ctx: &LearnContext, trace: &mut Trace) -> Option<LearnedPair> {
    let mut wrong = trim_edges(&run.wrong).trim();
    let mut right = trim_edges(&run.right).trim();
    if wrong.is_empty() || right.is_empty() {
        trace.fail("shape", "empty", || {
            "one side is only punctuation".to_string()
        });
        return None;
    }
    if wrong == right {
        trace.fail("shape", "unchanged", || {
            "only edge punctuation changed".to_string()
        });
        return None;
    }
    let word_count = |s: &str| s.split_whitespace().count();
    if !(1..=3).contains(&word_count(wrong)) || !(1..=3).contains(&word_count(right)) {
        trace.fail("shape", "too_many_words", || {
            format!(
                "{} -> {} words; a pair has 1 to 3 words a side",
                word_count(wrong),
                word_count(right)
            )
        });
        return None;
    }
    trace.pass("shape", || "1 to 3 words a side".to_string());
    // The exact tier carries a trailing 's past a match, so the bare pair
    // covers the possessive too ("Catapult's" → "Katapult's").
    if let (Some(w), Some(r)) = (without_possessive(wrong), without_possessive(right)) {
        (wrong, right) = (w, r);
    }

    // Gate 2: editing artifacts, not words.
    if !has_word_charset(wrong) || !has_word_charset(right) {
        trace.fail("charset", "artifact", || {
            "a character no word holds: an editing artifact".to_string()
        });
        return None;
    }
    trace.pass("charset", || {
        "letters, digits, and word punctuation".to_string()
    });
    // Gate 1: a dropped first or last letter is a read in mid-edit.
    if is_truncation(wrong, right) {
        trace.fail("truncation", "cut_start", || {
            "the fix is the heard form with its start cut: a read in mid-edit".to_string()
        });
        return None;
    }
    trace.pass("truncation", || "not a cut-off word".to_string());

    let languages = ctx.languages();
    // Style and grammar edits are not corrections of a misheard term. A rule
    // applies to every later transcription, so these must never become one.
    //
    // Gate 3. Every word on both sides is a common word of a spoken
    //    language: "there" -> "their", "were" -> "we're", "the" -> "The",
    //    "porque" -> "por qué".
    if all_common_in_any(wrong, &languages) && all_common_in_any(right, &languages) {
        trace.fail("common_words", "both_common", || {
            format!(
                "every word on both sides is common in {}: grammar or style",
                languages.join("/")
            )
        });
        return None;
    }
    trace.pass("common_words", || {
        "a side holds a word that is not common".to_string()
    });
    // Contraction shape: two or more words become one with an apostrophe
    // (or the reverse): "we are" -> "we're", "Handy is" -> "Handy's".
    let multi_word = |s: &str| word_count(s) > 1;
    if (has_apostrophe(right) && !has_apostrophe(wrong) && multi_word(wrong))
        || (has_apostrophe(wrong) && !has_apostrophe(right) && multi_word(right))
    {
        trace.fail("contraction", "contraction", || {
            "words joined or split with an apostrophe".to_string()
        });
        return None;
    }
    trace.pass("contraction", || "not a contraction".to_string());
    // The same words on both sides, and only the punctuation or spacing
    // between them changed: "so there" -> "so, there", "hand created" ->
    // "hand-created". A merge into a new token ("char gebee" ->
    // "ChargeBee") or a split ("UXUI" -> "UX/UI") is not this case.
    if (multi_word(wrong) || multi_word(right)) && alnum_tokens(wrong) == alnum_tokens(right) {
        trace.fail("punctuation", "punctuation_only", || {
            "the same words; only punctuation or spacing between them changed".to_string()
        });
        return None;
    }
    trace.pass("punctuation", || {
        "more than punctuation changed".to_string()
    });
    // One side only adds or removes complete words. Punctuation can make
    // the word-level diff report this as a replacement instead of a pure
    // insertion/deletion ("sense again." -> "sense."). Compare the
    // normalized token structure so that cosmetic punctuation cannot mask
    // that shape. Genuine split/joined names remain eligible because their
    // token values differ ("char gebee" -> "ChargeBee").
    let wrong_tokens = alnum_tokens(wrong);
    let right_tokens = alnum_tokens(right);
    if is_strict_token_subsequence(&wrong_tokens, &right_tokens)
        || is_strict_token_subsequence(&right_tokens, &wrong_tokens)
    {
        trace.fail("added_words", "words_added_or_removed", || {
            "one side only adds or removes whole words".to_string()
        });
        return None;
    }
    trace.pass("added_words", || {
        "not only added or removed words".to_string()
    });

    let from_is_common = all_common_in_any(wrong, &languages);
    let namey = is_namey(right, run.right_at_start);
    let pair = |verdict: Verdict, namey: bool| LearnedPair {
        from: wrong.to_string(),
        to: right.to_string(),
        verdict,
        match_case: has_unexplained_capital(wrong, run.wrong_at_start),
        namey,
        // Set by `judge_pair` once the gates pass.
        to_class: ToClass::Plain,
        from_class: FromClass::RealWord,
        decision: Decision::Drop,
    };

    // Gate 4: the two sides differ only in case, accents, spacing, or
    // punctuation. The Custom Word's fold match covers that, so no pair is
    // needed, unless it would be a wrong change.
    if fold_key(wrong) == fold_key(right) {
        if first_letter_case_only(wrong, right) {
            // A capital at a sentence start is sentence casing, not a name.
            if run.right_at_start || run.wrong_at_start {
                trace.fail("fold", "sentence_case", || {
                    "only the first letter's case changed, at a sentence start".to_string()
                });
                return None;
            }
            // "cerritos" -> "Cerritos" may be a name or plain casing. A
            // Custom Word would not fix it (the exact tier leaves a name
            // written as an ordinary lowercase word alone), so ask.
            trace.step("fold", true, "ask_capital", || {
                "only the first letter's case changed mid-sentence: name or casing? ask".to_string()
            });
            return Some(LearnedPair {
                match_case: false,
                ..pair(
                    Verdict::Ask {
                        guard_language: None,
                    },
                    false,
                )
            });
        }
        if from_is_common {
            // A term made of common words would fold-match ordinary speech
            // ("del U" -> "de Lu").
            trace.step("fold", true, "ask_common_term", || {
                "same letters, but the heard form is common: a term would match speech; ask"
                    .to_string()
            });
            return Some(pair(
                Verdict::Ask {
                    guard_language: guard_language(wrong, ctx),
                },
                false,
            ));
        }
        if namey {
            trace.step("fold", true, "term_only", || {
                "same letters and a namey fix: a Custom Word covers it, no rule".to_string()
            });
            return Some(pair(Verdict::TermOnly, true));
        }
        // An accent or spacing fix of an ordinary word ("reunion" ->
        // "reunión") would rewrite that word everywhere as a term. Ask.
        trace.step("fold", true, "ask_accent", || {
            "an accent or spacing fix of an ordinary word: ask".to_string()
        });
        return Some(pair(
            Verdict::Ask {
                guard_language: None,
            },
            false,
        ));
    }
    trace.pass("fold", || {
        "differs in more than case and accents".to_string()
    });

    let (nw, nr) = (norm_key(wrong), norm_key(right));
    if nw.is_empty() || nr.is_empty() {
        trace.fail("edit_distance", "no_letters", || {
            "no letters or digits to compare".to_string()
        });
        return None;
    }

    // How alike the two sides sound by the sound tier's classes, a letter
    // clump also read as spelled letters ("JFR" as "jay ef ar"). A model
    // spells a name it never heard far from the name, so this can carry a
    // pair that the spelling and Double Metaphone gates below would drop.
    let classes = crate::dictionary_sound::sounds_alike(wrong, right, ctx.spoken);
    let heard_not_a_word = crate::dictionary_sound::heard_class(wrong, ctx.spoken)
        == crate::dictionary_sound::FormClass::NotAWord;

    // Gate 5a, look similar: bounded character edit distance.
    let longer = nw.chars().count().max(nr.chars().count());
    let distance = strsim::levenshtein(&nw, &nr);
    let spelled_apart = longer == 0 || (distance as f64) / (longer as f64) > 0.6;
    if spelled_apart && heard_not_a_word && classes >= crate::dictionary_sound::START_THRESHOLD {
        trace.step("edit_distance", true, "sounds_alike", || {
            format!(
                "{distance} edits over {longer} letters, but the heard non-word sounds \
                 alike ({classes:.2})"
            )
        });
    } else if spelled_apart {
        trace.fail("edit_distance", "too_different", || {
            format!("{distance} edits over {longer} letters is more than 60%")
        });
        return None;
    }
    trace.pass("edit_distance", || {
        format!("{distance} edits over {longer} letters")
    });

    // Gate 5b, sound similar: equal Double Metaphone keys, or keys one apart,
    // are a strong match. Badly misheard proper nouns can differ more.
    // Example: "Bededa" -> "Pereira" folds to PTT vs PRR. So a weak match,
    // where the keys begin with the same sound, is also accepted for a
    // right-hand side that carries named casing. That keeps the fallback
    // focused on its purpose instead of turning ordinary lowercase wording
    // preferences into global replacements. The edit-distance gate above
    // already holds. Different first sounds ("meeting" -> "sync") stay
    // rejected. When the phonetic algorithm does not cover the text
    // (non-ASCII), the edit-distance gate stands alone.
    if let (Some(kw), Some(kr)) = (phonetic_key(&nw), phonetic_key(&nr)) {
        let close_keys = strsim::levenshtein(&kw, &kr) <= 1;
        let same_first_sound = kw.chars().next() == kr.chars().next();
        let named_right = right.chars().any(char::is_uppercase);
        let classes_close = classes >= crate::dictionary_sound::FLOOR;
        if !close_keys && !(same_first_sound && named_right) && !classes_close {
            trace.fail("sound", "sounds_different", || {
                format!("sound keys {kw} and {kr} are too far apart")
            });
            return None;
        }
        trace.pass("sound", || {
            format!("sound keys {kw} and {kr}; sound classes {classes:.2}")
        });
    } else {
        trace.step("sound", true, "not_ascii", || {
            "no sound key outside ASCII letters; edit distance stands alone".to_string()
        });
    }

    // Ask instead of act when the misheard form is a common word of a
    // spoken language ("con", "main"): a rule would rewrite ordinary speech.
    let verdict = if from_is_common {
        Verdict::Ask {
            guard_language: guard_language(wrong, ctx),
        }
    } else {
        Verdict::Act
    };
    match &verdict {
        Verdict::Act => trace.step("verdict", true, "act", || {
            "the heard form is no common word: may act".to_string()
        }),
        _ => trace.step("verdict", true, "ask_common_from", || {
            "the heard form is a common word: a rule would rewrite speech; ask".to_string()
        }),
    }
    Some(pair(verdict, namey))
}

/// One changed run of an edit and its way through the gates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTrace {
    pub wrong: String,
    pub right: String,
    pub steps: Vec<GateStep>,
    /// The pair it taught, when it passed.
    pub pair: Option<LearnedPair>,
}

/// [`classify_edit`], explained: every changed run of the edit, including
/// pure insertions and deletions, with each gate it passed or failed.
/// `classify_edit` returns exactly the passing pairs, deduplicated.
pub fn explain_edit(original: &str, corrected: &str, ctx: &LearnContext) -> Vec<RunTrace> {
    let mut out: Vec<RunTrace> = Vec::new();
    for (kind, run) in diff_runs(original, corrected) {
        let mut trace = Trace::on();
        let pair = match kind {
            RunKind::Replace => evaluate_run_traced(&run, ctx, &mut trace),
            RunKind::Insert => {
                trace.fail("diff", "inserted", || {
                    "words only added: an edit, not a correction".to_string()
                });
                None
            }
            RunKind::Delete => {
                trace.fail("diff", "deleted", || {
                    "words only removed: an edit, not a correction".to_string()
                });
                None
            }
        };
        let mut steps = trace.take();
        let pair = pair.filter(|pair| {
            let dup = out
                .iter()
                .filter_map(|t| t.pair.as_ref())
                .any(|p| p.from.to_lowercase() == pair.from.to_lowercase() && p.to == pair.to);
            if dup {
                steps.push(GateStep {
                    gate: "dedupe",
                    passed: false,
                    reason: "duplicate",
                    detail: "the same pair appeared earlier in this edit".to_string(),
                });
            }
            !dup
        });
        out.push(RunTrace {
            wrong: run.wrong,
            right: run.right,
            steps,
            pair,
        });
    }
    out
}

/// Classify the corrections in an edit.
///
/// `original` is the text Handy produced (what was pasted); `corrected` is
/// the text after the user's edit. Returns deduplicated pairs that passed
/// every gate; what a pair's verdict lets the learner do depends on where
/// the edit came from (see `dictionary_store`). The learner itself calls
/// [`explain_edit`], which also counts why a run was dropped.
#[cfg(test)]
pub fn classify_edit(original: &str, corrected: &str, ctx: &LearnContext) -> Vec<LearnedPair> {
    let mut out: Vec<LearnedPair> = Vec::new();
    for run in changed_runs(original, corrected) {
        if let Some(pair) = evaluate_run(&run, ctx) {
            let dup = out
                .iter()
                .any(|p| p.from.to_lowercase() == pair.from.to_lowercase() && p.to == pair.to);
            if !dup {
                out.push(pair);
            }
        }
    }
    out
}

/// Classify one stored pair with no sentence around it, as if both sides
/// sat mid-sentence. Used to re-check pairs that older builds stored.
pub fn classify_pair(from: &str, to: &str, ctx: &LearnContext) -> Option<LearnedPair> {
    evaluate_run(
        &ChangedRun {
            wrong: from.to_string(),
            right: to.to_string(),
            wrong_at_start: false,
            right_at_start: false,
        },
        ctx,
    )
}

/// The language a rule for `from` should keep to by default: the
/// dictation's language when `from` is a common word in another spoken
/// language (decision D5), otherwise none.
pub fn scope_language(from: &str, spoken: &[String], language: Option<&str>) -> Option<String> {
    guard_language(
        from,
        &LearnContext {
            spoken,
            language,
            ..Default::default()
        },
    )
}

/// Every changed run of an edit as `(before, after)`, edge punctuation and
/// a shared possessive removed, without any gate. Used to see whether an
/// edit put a rule's output back to what was heard.
pub fn changed_pairs(original: &str, corrected: &str) -> Vec<(String, String)> {
    changed_runs(original, corrected)
        .into_iter()
        .filter_map(|run| {
            let mut wrong = trim_edges(&run.wrong).trim();
            let mut right = trim_edges(&run.right).trim();
            if let (Some(w), Some(r)) = (without_possessive(wrong), without_possessive(right)) {
                (wrong, right) = (w, r);
            }
            (!wrong.is_empty() && !right.is_empty() && wrong != right)
                .then(|| (wrong.to_string(), right.to_string()))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Observation: rules on the whole reading (learning review, section 3.2)
// ---------------------------------------------------------------------------

/// Text that stood still this long closes a capture as final
/// ([`Close::Stable`]).
pub const STABLE_CLOSE_MS: u64 = 30_000;
/// The last change came less than this before the close: the person may
/// still be typing.
pub const STILL_TYPING_MS: u64 = 1_000;
/// A capture that changes more runs than this is a rewrite.
const SCOPE_MAX_RUNS: usize = 2;
/// A capture with two or more runs that changes more than this share of
/// the words is a rewrite.
const SCOPE_MAX_SHARE: f64 = 0.3;

/// Where the caret was when a snapshot was read, relative to the snapshot's
/// text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caret {
    /// Not read (a replay). The judge takes the end of the last change.
    Unknown,
    /// Read, and not inside the pasted span.
    Outside,
    /// Read: a character index into the snapshot's text.
    At(usize),
}

/// One read of the pasted span while capture watched it. Snapshots live in
/// memory only; they never reach disk or the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Milliseconds since the paste.
    pub at_ms: u64,
    /// The pasted span as read, aligned and trimmed.
    pub text: String,
    pub caret: Caret,
}

/// The reads of one capture, oldest first. The last snapshot is the text
/// judged.
#[derive(Debug, Clone, Copy)]
pub struct Trajectory<'a> {
    pub snapshots: &'a [Snapshot],
    /// When the anchor closed, in milliseconds since the paste.
    pub close_at_ms: u64,
    /// No older snapshot was dropped: the first one follows the paste.
    pub from_paste: bool,
}

/// One rule on the whole observation, as the correction lab shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleCheck {
    /// "final", "scope", "still_typing", "in_progress", or "bulk".
    pub rule: &'static str,
    /// The rule found what it looks for.
    pub fired: bool,
    /// Machine code of the outcome.
    pub reason: &'static str,
    /// English debug text.
    pub detail: String,
}

/// What [`judge`] found in one observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgement {
    /// The text judged: the last snapshot, or the corrected text given.
    pub corrected: String,
    /// Every changed run, its gates and decision, after the rules below.
    pub traces: Vec<RunTrace>,
    /// The rules on the whole observation. Empty unless the source is
    /// capture.
    pub rules: Vec<RuleCheck>,
}

fn char_vec(s: &str) -> Vec<char> {
    s.chars().collect()
}

/// The end, in `new`, of what changed from `old` to `new`: where a typing
/// caret stands after that change. `None` when nothing changed.
fn change_end(old: &str, new: &str) -> Option<usize> {
    let (old, new) = (char_vec(old), char_vec(new));
    if old == new {
        return None;
    }
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let max_suffix = old.len().min(new.len()) - prefix;
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();
    Some(new.len() - suffix)
}

/// The word the caret stands in, or at the end of, lowercased. `None` when
/// the caret stands before a word or between words.
fn word_at_caret(text: &str, caret: usize) -> Option<String> {
    let chars = char_vec(text);
    if caret == 0 || caret > chars.len() || !chars[caret - 1].is_alphanumeric() {
        return None;
    }
    let start = (0..caret)
        .rev()
        .take_while(|&i| chars[i].is_alphanumeric())
        .last()?;
    let end = (caret..chars.len())
        .take_while(|&i| chars[i].is_alphanumeric())
        .last()
        .map_or(caret, |i| i + 1);
    Some(chars[start..end].iter().collect::<String>().to_lowercase())
}

/// How many words a step from `old` to `new` wrote: the new side of every
/// changed run. Removed words do not count: selecting a phrase and typing
/// over it removes two words in one step and writes one letter.
fn words_written(old: &str, new: &str) -> usize {
    diff_runs(old, new)
        .iter()
        .filter(|(kind, _)| *kind != RunKind::Delete)
        .map(|(_, run)| run.right.split_whitespace().count())
        .sum()
}

/// The rules on the whole observation, and the word the caret still stands
/// on at the close, if any.
fn reading_rules(
    original: &str,
    corrected: &str,
    trajectory: Option<&Trajectory>,
    close: Close,
) -> (Vec<RuleCheck>, Option<String>) {
    let mut rules = vec![RuleCheck {
        rule: "final",
        fired: !close.is_final(),
        reason: if close.is_final() {
            close.code()
        } else {
            "not_final"
        },
        detail: if close.is_final() {
            format!("closed by {}: the text the person left", close.code())
        } else {
            "no next dictation and no 30 s of still text: maybe mid-edit".to_string()
        },
    }];

    // Scope: a rewrite is not a list of corrections.
    let runs = diff_runs(original, corrected);
    let total = original.split_whitespace().count().max(1);
    let changed: usize = runs
        .iter()
        .map(|(_, run)| {
            run.wrong
                .split_whitespace()
                .count()
                .max(run.right.split_whitespace().count())
        })
        .sum();
    let share = changed as f64 / total as f64;
    let rewrite = runs.len() > SCOPE_MAX_RUNS || (runs.len() >= 2 && share > SCOPE_MAX_SHARE);
    rules.push(RuleCheck {
        rule: "scope",
        fired: rewrite,
        reason: if rewrite { "rewrite" } else { "ok" },
        detail: format!(
            "{} changed run(s), {changed} of {total} words ({:.0}%)",
            runs.len(),
            share * 100.0
        ),
    });

    let Some(trajectory) = trajectory.filter(|t| !t.snapshots.is_empty()) else {
        return (rules, None);
    };
    let snaps = trajectory.snapshots;
    let last = snaps.len() - 1;
    // The reads at the end that already showed the final text.
    let first_final = (0..=last)
        .rev()
        .take_while(|&i| snaps[i].text == snaps[last].text)
        .last()
        .unwrap_or(last);
    // The state just before the final text, when it is known.
    let before_final: Option<&str> = if first_final > 0 {
        Some(snaps[first_final - 1].text.as_str())
    } else if trajectory.from_paste {
        Some(original)
    } else {
        None
    };

    // Still typing: the final text was first read less than a second before
    // the close. A read lags its change, so this errs toward "still typing".
    // A send is judged only on text that settled (see [`Close::Sent`]): the
    // person had stopped typing, however soon the send came.
    let since = trajectory
        .close_at_ms
        .saturating_sub(snaps[first_final].at_ms);
    let sent = close == Close::Sent;
    let typing = !sent && since < STILL_TYPING_MS;
    rules.push(RuleCheck {
        rule: "still_typing",
        fired: typing,
        reason: if typing { "still_typing" } else { "ok" },
        detail: if sent {
            format!("sent {since} ms after the final text was first read; it had settled")
        } else {
            format!("the final text was first read {since} ms before the close")
        },
    });

    // In progress: the caret still stands on a word the edit wrote. A
    // half-typed name ("Verc") left there when the next dictation starts
    // looks final by every other test. `judge` decides per pair whether the
    // word belongs to its target.
    let caret = match snaps[last].caret {
        Caret::At(at) => Some(at),
        Caret::Outside => None,
        Caret::Unknown => before_final.and_then(|old| change_end(old, &snaps[last].text)),
    };
    // A send counts too: a caret on a half-typed word ("Supab") looks the
    // same when Enter comes next.
    let word = caret.and_then(|at| word_at_caret(&snaps[last].text, at));
    rules.push(RuleCheck {
        rule: "in_progress",
        fired: false,
        reason: "ok",
        detail: match (&word, snaps[last].caret) {
            (Some(word), _) => format!("the caret stands on \"{word}\""),
            (None, Caret::Outside) => "the caret left the pasted text".to_string(),
            (None, _) => "the caret stands between words".to_string(),
        },
    });

    // Bulk: a step that wrote more than one word at once was not typed.
    let mut previous = trajectory.from_paste.then_some(original);
    let mut bulk = None;
    for snap in snaps {
        if let Some(old) = previous.filter(|old| *old != snap.text) {
            let written = words_written(old, &snap.text);
            if written > 1 {
                bulk = Some((snap.at_ms, written));
                break;
            }
        }
        previous = Some(snap.text.as_str());
    }
    rules.push(RuleCheck {
        rule: "bulk",
        fired: bulk.is_some(),
        reason: if bulk.is_some() { "bulk" } else { "ok" },
        detail: match bulk {
            Some((at, written)) => format!("{written} words written in one step at {at} ms"),
            None => "every step wrote at most one word".to_string(),
        },
    });

    (rules, word)
}

/// Judges one observation: the gates and decision table on the final text
/// ([`explain_edit`]), then, for a capture, the rules on the whole reading
/// (learning review section 3.2). Pure: no store, no clock, no system call.
///
/// - **Final**: capture never acts at a first sighting (it holds for a
///   second dictation). Of the rules below, any one that fires also keeps a
///   [`Decision::Term`] from adding its Custom Word.
/// - **Still typing**: the final text was first read less than
///   [`STILL_TYPING_MS`] before the close: hold at most.
/// - **In progress**: the caret still stands on a word of the pair's
///   target at the close: hold at most.
/// - **Bulk**: one step wrote more than one word (a paste, a program):
///   hold at most.
/// - **Scope**: more than two changed runs, or two runs over 30% of the
///   words: a rewrite. Only `Known` or `Name` targets survive, held.
///
/// "Hold at most" turns `Act` into `Hold` and drops a `Term`. A `HoldAsk` stays as it is, so a
/// repeat still asks instead of acting.
pub fn judge(
    original: &str,
    corrected: &str,
    trajectory: Option<&Trajectory>,
    ctx: &LearnContext,
) -> Judgement {
    let corrected = trajectory
        .and_then(|t| t.snapshots.last())
        .map_or(corrected, |snap| snap.text.as_str())
        .to_string();
    let mut traces = explain_edit(original, &corrected, ctx);
    if ctx.source != Source::Capture {
        return Judgement {
            corrected,
            traces,
            rules: Vec::new(),
        };
    }
    let (mut rules, caret_word) = reading_rules(original, &corrected, trajectory, ctx.close);
    let fired = |name: &str| rules.iter().any(|r| r.rule == name && r.fired);
    let rewrite = fired("scope");
    let caps: Vec<&'static str> = ["final", "still_typing", "bulk", "scope"]
        .into_iter()
        .filter(|name| fired(name))
        .collect();
    let mut in_progress = false;
    for trace in &mut traces {
        let Some(pair) = trace.pair.as_mut() else {
            continue;
        };
        let mut caps = caps.clone();
        let on_target = caret_word.as_ref().is_some_and(|word| {
            pair.to
                .split(|c: char| !c.is_alphanumeric())
                .any(|token| token.to_lowercase() == *word)
        });
        if on_target {
            in_progress = true;
            caps.push("in_progress");
        }
        if rewrite && !pair.to_class.is_term() && pair.decision != Decision::Term {
            trace.steps.push(GateStep {
                gate: "scope",
                passed: false,
                reason: "rewrite",
                detail: "a rewrite keeps only name-like targets".to_string(),
            });
            trace.pair = None;
            continue;
        }
        // A Custom Word added from a read that may be mid-edit would have
        // no notice and no Undo: a term waits for a read the rules pass.
        if pair.decision == Decision::Term && !caps.is_empty() {
            for cap in &caps {
                trace.steps.push(GateStep {
                    gate: cap,
                    passed: false,
                    reason: "term_not_final",
                    detail: format!("{cap}: the read may not be final; no Custom Word"),
                });
            }
            trace.pair = None;
            continue;
        }
        // A clean final read already waits for a repeat; the rules still
        // say why a read that may be mid-edit would have waited anyway.
        let waits_for_repeat = pair.decision == Decision::Hold
            && trace
                .steps
                .iter()
                .rev()
                .find(|step| step.gate == "decision")
                .is_some_and(|step| step.reason == "needs_repeat");
        if (pair.decision == Decision::Act || waits_for_repeat) && !caps.is_empty() {
            for cap in &caps {
                trace.steps.push(GateStep {
                    gate: cap,
                    passed: false,
                    reason: "hold_at_most",
                    detail: format!("{cap}: the read may not be final; hold at most"),
                });
            }
            pair.decision = Decision::Hold;
            trace.steps.push(GateStep {
                gate: "decision",
                passed: true,
                reason: "hold_at_most",
                detail: format!("hold from capture ({})", caps.join(", ")),
            });
        }
    }
    if in_progress {
        if let Some(rule) = rules.iter_mut().find(|r| r.rule == "in_progress") {
            rule.fired = true;
            rule.reason = "in_progress";
        }
    }
    Judgement {
        corrected,
        traces,
        rules,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // ------------------------------ learn ---------------------------------

    fn en() -> Vec<String> {
        vec!["en".to_string()]
    }

    fn en_es() -> Vec<String> {
        vec!["en".to_string(), "es".to_string()]
    }

    fn learn(original: &str, corrected: &str) -> Vec<LearnedPair> {
        let spoken = en();
        classify_edit(
            original,
            corrected,
            &LearnContext {
                spoken: &spoken,
                language: None,
                ..Default::default()
            },
        )
    }

    fn learn_in(original: &str, corrected: &str, language: &str) -> Vec<LearnedPair> {
        let spoken = en_es();
        classify_edit(
            original,
            corrected,
            &LearnContext {
                spoken: &spoken,
                language: Some(language),
                ..Default::default()
            },
        )
    }

    fn ask(guard: Option<&str>) -> Verdict {
        Verdict::Ask {
            guard_language: guard.map(str::to_string),
        }
    }

    #[test]
    fn learns_misheard_word() {
        let pairs = learn("I pushed to Maine yesterday", "I pushed to main yesterday");
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].from, "Maine");
        assert_eq!(pairs[0].to, "main");
        assert_eq!(pairs[0].verdict, Verdict::Act);
        // A capital mid-sentence: the rule keeps that casing.
        assert!(pairs[0].match_case);
        assert!(!pairs[0].namey);
    }

    #[test]
    fn learns_name_correction_as_namey() {
        let pairs = learn("ask Klein about it", "ask Cline about it");
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].from, "Klein");
        assert_eq!(pairs[0].to, "Cline");
        assert!(pairs[0].namey);
        assert!(pairs[0].match_case);
    }

    #[test]
    fn capital_at_sentence_start_is_not_a_name() {
        let pairs = learn("Catapult ships today", "Katapult ships today");
        assert_eq!(pairs.len(), 1);
        assert!(!pairs[0].match_case, "position explains the capital");
        assert!(!pairs[0].namey);
        let pairs = learn("It works. Catapult ships", "It works. Katapult ships");
        assert!(!pairs[0].match_case);
        let pairs = learn("we use Catapult", "we use Katapult");
        assert!(pairs[0].match_case);
        assert!(pairs[0].namey);
    }

    #[test]
    fn namey_test() {
        assert!(is_namey("Katapult", false));
        assert!(!is_namey("Katapult", true));
        assert!(is_namey("GitHub", true));
        assert!(is_namey("UX/UI", true));
        assert!(is_namey("5G", true));
        assert!(is_namey("C++", true));
        assert!(is_namey("Claude Design", true), "second word's capital");
        assert!(!is_namey("main", false));
        assert!(!is_namey("end-to-end", false));
        assert!(!is_namey("asadón", false));
        assert!(is_namey("Katapult's", false));
    }

    #[test]
    fn case_only_fix_with_inner_capital_is_a_term() {
        let pairs = learn("check the github repo", "check the GitHub repo");
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].verdict, Verdict::TermOnly);
        assert!(pairs[0].namey);
    }

    #[test]
    fn fold_equal_pairs_become_terms() {
        for (wrong, right) in [
            ("UXUI", "UX/UI"),
            ("Medellin", "Medellín"),
            ("nodejs", "node.js"),
            ("Work flowy", "WorkFlowy"),
        ] {
            let pairs = learn(&format!("the {wrong} team"), &format!("the {right} team"));
            assert_eq!(pairs.len(), 1, "{wrong}");
            assert_eq!(pairs[0].verdict, Verdict::TermOnly, "{wrong}");
            assert!(pairs[0].namey, "{wrong}");
        }
    }

    #[test]
    fn first_letter_capitalization_asks() {
        let pairs = learn("we ran the marathon today", "we ran the Marathon today");
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].verdict, ask(None));
        assert!(!pairs[0].match_case);
        assert!(!pairs[0].namey, "the term waits for the answer");
        // At a sentence start it is sentence casing: nothing to learn.
        assert!(learn("marathon today", "Marathon today").is_empty());
    }

    #[test]
    fn accent_fix_of_an_ordinary_word_asks() {
        let pairs = learn_in("vamos a la reunion", "vamos a la reunión", "es");
        assert_eq!(pairs.len(), 1, "{pairs:?}");
        assert_eq!(pairs[0].verdict, ask(None));
    }

    #[test]
    fn learn_spanish_fix_that_adds_an_accent() {
        // From a real capture: accents used to fail both similarity gates.
        let pairs = learn(
            "then I'm going to go grab the acylon to do some work.",
            "then I'm going to go grab the asadón to do some work.",
        );
        assert_eq!(pairs.len(), 1, "{pairs:?}");
        assert_eq!(pairs[0].from, "acylon");
        assert_eq!(pairs[0].to, "asadón");
        assert_eq!(pairs[0].verdict, Verdict::Act);
        // Folding does not loosen the gates: different words stay rejected.
        assert!(learn("grab the acylon now", "grab the hammer now").is_empty());
    }

    #[test]
    fn learns_split_name() {
        let pairs = learn("we use char gebee here", "we use ChargeBee here");
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].from, "char gebee");
        assert_eq!(pairs[0].to, "ChargeBee");
        // Fold-equal: the Custom Word joins the pieces back by itself.
        assert_eq!(pairs[0].verdict, Verdict::TermOnly);
    }

    #[test]
    fn rejects_rewrite() {
        assert!(learn("the meeting went well", "our sync went well").is_empty());
        assert!(learn("that is good", "that is great").is_empty());
    }

    #[test]
    fn rejects_contraction_of_common_words() {
        assert!(learn("we are going to ship", "we're going to ship").is_empty());
    }

    #[test]
    fn rejects_contraction_of_a_name() {
        assert!(learn("Handy is learning", "Handy's learning").is_empty());
    }

    #[test]
    fn rejects_grammar_fix_between_common_words() {
        assert!(learn("over there house", "over their house").is_empty());
        assert!(learn("more then that", "more than that").is_empty());
        assert!(learn("over their by the door", "over there by the door").is_empty());
    }

    #[test]
    fn common_words_count_in_every_spoken_language() {
        // Spanish grammar: both sides are Spanish stop words. English-only
        // lists saw "porque" -> "por qué" as a correction.
        assert!(learn_in("no sé porque vino", "no sé por qué vino", "es").is_empty());
        let english_only = learn("no sé porque vino", "no sé por qué vino");
        assert!(
            !english_only.is_empty(),
            "the English list alone does not know it"
        );
    }

    #[test]
    fn rejects_sentence_case_of_common_word() {
        assert!(learn("the plan works", "The plan works").is_empty());
    }

    #[test]
    fn rejects_punctuation_inside_multi_word_run() {
        assert!(learn("I said so there we go", "I said so, their we go").is_empty());
        assert!(learn("a hand created thing", "a hand-created thing").is_empty());
    }

    #[test]
    fn possessive_pairs_learn_the_bare_word() {
        let pairs = learn("ask about Catapult's build", "ask about Katapult's build");
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].from, "Catapult");
        assert_eq!(pairs[0].to, "Katapult");
    }

    #[test]
    fn learns_badly_misheard_proper_noun() {
        let pairs = learn(
            "I'm gonna be in Bededa for the rest of the day",
            "I'm gonna be in Pereira for the rest of the day",
        );
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].from, "Bededa");
        assert_eq!(pairs[0].to, "Pereira");
    }

    #[test]
    fn rejects_pure_insertion_and_deletion() {
        assert!(learn("push the branch", "push the new branch").is_empty());
        assert!(learn("push the new branch", "push the branch").is_empty());
        assert!(learn("sense again.", "sense.").is_empty());
        assert!(learn("please sense again!", "please, sense!").is_empty());
    }

    #[test]
    fn rejects_contextual_preference_rewrite() {
        assert!(learn("enabled", "end-to-end").is_empty());
        assert!(learn(
            "Keep enabled in this workflow",
            "Keep end-to-end contextual preference in this workflow",
        )
        .is_empty());
    }

    #[test]
    fn rejects_full_rewrite_of_paragraph() {
        let orig = "This is a long paragraph about one topic entirely.";
        let edit = "Something different altogether, restructured and rephrased fully.";
        assert!(learn(orig, edit).is_empty());
    }

    #[test]
    fn strips_edge_punctuation_from_pairs() {
        let pairs = learn("deployed to Maine.", "deployed to main.");
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].from, "Maine");
        assert_eq!(pairs[0].to, "main");
    }

    #[test]
    fn dedupes_repeated_pairs() {
        assert_eq!(
            learn("Maine here and Maine there", "main here and main there").len(),
            1
        );
    }

    #[test]
    fn cjk_change_uses_distance_gate_only() {
        assert_eq!(learn("我用 微软 系统", "我用 微轮 系统").len(), 1);
    }

    #[test]
    fn empty_edit_learns_nothing() {
        assert!(learn("same text", "same text").is_empty());
        assert!(learn("", "").is_empty());
    }

    #[test]
    fn truncation_gate_drops_dropped_letters() {
        for (wrong, right) in [
            ("Something", "omething"),
            ("Nice", "ice"),
            ("Where", "ere"),
            ("Telegram", "elegram"),
        ] {
            let pairs = learn(
                &format!("we said {wrong} again"),
                &format!("we said {right} again"),
            );
            assert!(pairs.is_empty(), "{wrong} -> {right}: {pairs:?}");
        }
    }

    #[test]
    fn charset_gate_drops_editing_artifacts() {
        for corrected in [
            "automatically? ● Y",
            "automatically? • Y",
            "automatically?\n• Y",
            "automatically? ⏺ Y",
        ] {
            assert!(learn("automatically", corrected).is_empty(), "{corrected}");
        }
        assert!(learn("please confirma ya", "please confirmar´å ya").is_empty());
        // Word punctuation stays allowed.
        assert_eq!(learn("the UXUI team", "the UX/UI team").len(), 1);
        assert_eq!(learn("I use nodejs", "I use node.js").len(), 1);
    }

    #[test]
    fn common_misheard_form_asks_with_a_guard_in_another_language() {
        // "los" is a Spanish stop word: never act on it. In English the
        // rule can be kept to English.
        let pairs = learn_in("we shop at los today", "we shop at Lowes today", "en");
        assert_eq!(pairs.len(), 1, "{pairs:?}");
        assert_eq!(pairs[0].verdict, ask(Some("en")));
        assert!(pairs[0].namey);
        // Unknown language: no guard to offer.
        let spoken = en_es();
        let pairs = classify_edit(
            "we shop at los today",
            "we shop at Lowes today",
            &LearnContext {
                spoken: &spoken,
                language: None,
                ..Default::default()
            },
        );
        assert_eq!(pairs[0].verdict, ask(None));
        // Common only in the dictation's own language: scoping protects
        // nothing, so no guard.
        let pairs = learn_in("he wants the cake", "he wants the Kake", "en");
        assert_eq!(pairs[0].verdict, Verdict::Act, "cake is not a stop word");
    }

    #[test]
    fn unknown_spoken_language_has_no_common_words() {
        let spoken = vec!["xx".to_string()];
        let pairs = classify_edit(
            "we use Catapult",
            "we use Katapult",
            &LearnContext {
                spoken: &spoken,
                language: None,
                ..Default::default()
            },
        );
        assert_eq!(pairs.len(), 1);
    }

    // --------------------------- decision table ---------------------------

    /// The one pair an edit teaches from `source`, read as `close`, with
    /// `custom` as the Custom Words. `None` when it is dropped.
    fn judged(
        original: &str,
        corrected: &str,
        source: Source,
        close: Close,
        custom: &[&str],
    ) -> Option<LearnedPair> {
        let spoken = en_es();
        let custom: Vec<String> = custom.iter().map(|w| w.to_string()).collect();
        let ctx = LearnContext {
            spoken: &spoken,
            language: Some("en"),
            custom_words: &custom,
            source,
            close,
        };
        let pairs = classify_edit(original, corrected, &ctx);
        assert!(pairs.len() <= 1, "{pairs:?}");
        pairs.into_iter().next()
    }

    fn decision(original: &str, corrected: &str, source: Source, close: Close) -> Option<Decision> {
        judged(original, corrected, source, close, &[]).map(|p| p.decision)
    }

    use Close::{NextDictation, Saved, Unknown};
    use Source::{Capture, Fuzzy, History};

    #[test]
    fn classes_of_both_sides() {
        let p = judged(
            "open super base now",
            "open Supabase now",
            History,
            Saved,
            &[],
        )
        .unwrap();
        assert_eq!(
            (p.to_class, p.from_class),
            (ToClass::Name, FromClass::Phrase)
        );
        let p = judged("ask Klein today", "ask Cline today", History, Saved, &[]).unwrap();
        assert_eq!(
            (p.to_class, p.from_class),
            (ToClass::Name, FromClass::RealWord)
        );
        let p = judged("we deploy daily", "we deployed daily", History, Saved, &[]).unwrap();
        assert_eq!(
            (p.to_class, p.from_class),
            (ToClass::Plain, FromClass::RealWord)
        );
        let p = judged(
            "run cube control now",
            "run kubectl now",
            History,
            Saved,
            &["kubectl"],
        )
        .unwrap();
        assert_eq!(p.to_class, ToClass::Known, "a Custom Word is a known term");
        // Only common words: a phrase people say, so a real word.
        let p = judged(
            "we shop at los today",
            "we shop at Lowes today",
            History,
            Saved,
            &[],
        )
        .unwrap();
        assert_eq!(p.from_class, FromClass::RealWord);
    }

    #[test]
    fn top_left_acts_from_history_and_holds_from_capture() {
        let edit = ("open super base now", "open Supabase now");
        assert_eq!(
            decision(edit.0, edit.1, History, Saved),
            Some(Decision::Act)
        );
        // One capture, even a final read, waits for a second dictation.
        assert_eq!(
            decision(edit.0, edit.1, Capture, NextDictation),
            Some(Decision::Hold)
        );
        assert_eq!(
            decision(edit.0, edit.1, Capture, Unknown),
            Some(Decision::Hold)
        );
        assert_eq!(
            decision(edit.0, edit.1, Fuzzy, Unknown),
            Some(Decision::Hold)
        );
    }

    #[test]
    fn a_term_over_a_real_word_asks_only_on_a_repeat() {
        let edit = ("the cortex team shipped", "the Kortyx team shipped");
        assert_eq!(
            decision(edit.0, edit.1, History, Saved),
            Some(Decision::Act)
        );
        // Final or not, capture never acts on a single heard word.
        assert_eq!(
            decision(edit.0, edit.1, Capture, NextDictation),
            Some(Decision::HoldAsk)
        );
        assert_eq!(
            decision(edit.0, edit.1, Capture, Unknown),
            Some(Decision::HoldAsk)
        );
        assert_eq!(
            decision(edit.0, edit.1, Fuzzy, Unknown),
            Some(Decision::Hold)
        );
    }

    #[test]
    fn an_ordinary_target_is_offered_in_history_and_dropped_by_capture() {
        for (original, corrected) in [
            ("we deploy the service", "we deployed the service"),
            ("it will affect the launch", "it will effect the launch"),
            ("we ran the marathon today", "we ran the Marathon today"),
        ] {
            assert_eq!(
                decision(original, corrected, History, Saved),
                Some(Decision::Offer),
                "{corrected}"
            );
            assert_eq!(decision(original, corrected, Capture, NextDictation), None);
        }
        let spoken = en_es();
        let ctx = LearnContext {
            spoken: &spoken,
            language: Some("es"),
            source: Capture,
            close: NextDictation,
            ..Default::default()
        };
        assert!(classify_edit("vamos a la reunion", "vamos a la reunión", &ctx).is_empty());
    }

    #[test]
    fn a_case_only_fix_of_a_custom_word_holds_in_capture() {
        let p = judged(
            "we use neon here",
            "we use Neon here",
            Capture,
            NextDictation,
            &["Neon"],
        )
        .unwrap();
        assert_eq!((p.to_class, p.decision), (ToClass::Known, Decision::Hold));
    }

    #[test]
    fn a_name_respelled_is_a_word_only() {
        assert_eq!(
            decision("the UXUI team", "the UX/UI team", Capture, Unknown),
            Some(Decision::Term)
        );
        assert_eq!(
            decision("the UXUI team", "the UX/UI team", Fuzzy, Unknown),
            None
        );
    }

    #[test]
    fn capture_and_fuzzy_drop_a_cut_end_but_history_keeps_it() {
        for (original, corrected) in [
            ("open the Vercel console", "open the Verc console"),
            ("the meeting is tomorrow", "the meetin is tomorrow"),
            ("send it to Jonathan", "send it to Jonath"),
        ] {
            for source in [Capture, Fuzzy] {
                let spoken = en_es();
                let ctx = LearnContext {
                    spoken: &spoken,
                    language: Some("en"),
                    source,
                    close: NextDictation,
                    ..Default::default()
                };
                let traces = explain_edit(original, corrected, &ctx);
                let last = traces[0].steps.last().unwrap();
                assert_eq!(
                    (last.gate, last.passed, last.reason),
                    ("fragment", false, "cut_end"),
                    "{corrected}"
                );
            }
        }
        // A saved History edit is final: "Maine" → "main" is a real fix.
        assert_eq!(
            decision(
                "push it to Maine now",
                "push it to main now",
                History,
                Saved
            ),
            Some(Decision::Offer)
        );
    }

    #[test]
    fn every_kept_run_ends_with_its_decision_step() {
        let spoken = en_es();
        let ctx = LearnContext {
            spoken: &spoken,
            language: Some("en"),
            source: Capture,
            close: Unknown,
            ..Default::default()
        };
        let traces = explain_edit("open super base now", "open Supabase now", &ctx);
        let gates: Vec<&str> = traces[0].steps.iter().map(|s| s.gate).collect();
        assert!(
            gates.ends_with(&["fragment", "target", "heard", "decision"]),
            "{gates:?}"
        );
        let last = traces[0].steps.last().unwrap();
        assert_eq!((last.reason, last.passed), ("read_not_final", true));
        // A dropped decision is the failing last step.
        let traces = explain_edit("we deploy daily", "we deployed daily", &ctx);
        let last = traces[0].steps.last().unwrap();
        assert_eq!(
            (last.gate, last.passed, last.reason),
            ("decision", false, "plain_target")
        );
    }

    // ------------------------- replay fixture H ----------------------------
    //
    // The shapes of the 33 rows in a real `dictionary.db` after about two
    // months of daily use, replayed through the gates. Pairs are as stored;
    // each is dictated mid-sentence. The plan's hand count expected 15 of the
    // 23 unaccepted rows dropped; the gates drop 17 (see `fixture_h_gates`).

    /// (from, to, source, the user's decision, seen count, language)
    pub(crate) const FIXTURE_H: &[(&str, &str, &str, &str, u32, &str)] = &[
        ("Matthias", "Matías", "capture", "rejected", 1, ""),
        ("Maine", "main", "manual", "active", 1, ""),
        ("Pereda", "Pereira", "capture", "active", 1, ""),
        ("UXUI", "UX/UI", "capture", "active", 1, ""),
        ("Verselle", "Vercel", "history", "active", 1, ""),
        ("claw design", "Claude Design", "history", "active", 1, ""),
        ("Catapult's", "Katapult's", "history", "active", 1, ""),
        ("catapult", "Katapult", "history", "active", 4, ""),
        (
            "automatically",
            "automatically? ⏺ Y",
            "capture",
            "rejected",
            1,
            "",
        ),
        ("Los", "os", "capture", "rejected", 1, ""),
        ("want", "want…", "capture", "rejected", 1, ""),
        (
            "stakeholders with",
            "stakeholders, at",
            "capture",
            "rejected",
            1,
            "",
        ),
        ("Work OS", "WorkOS", "capture", "rejected", 1, ""),
        ("control", "controler", "capture", "rejected", 1, "en"),
        ("cerritos", "Cerritos", "capture", "active", 1, "es"),
        ("Omar key", "Omarchy", "capture", "active", 1, ""),
        ("Bloomer", "Blumer", "history", "active", 1, "en"),
        ("Something", "omething", "capture", "proposed", 2, "en"),
        ("Nice", "ice", "capture", "proposed", 2, "en"),
        ("Alright", "lright", "capture", "proposed", 1, "en"),
        ("Close", "lose", "capture", "proposed", 1, "en"),
        ("Here's", "ere's", "capture", "proposed", 1, "en"),
        ("They", "hey", "capture", "proposed", 1, "en"),
        (
            "dueños slash socios",
            "dueñossocios",
            "capture",
            "proposed",
            1,
            "es",
        ),
        ("That's", "hat's", "capture", "proposed", 1, "en"),
        ("We're", "e're", "capture", "proposed", 1, "en"),
        ("Where", "ere", "capture", "proposed", 1, "en"),
        ("Telegram", "elegram", "capture", "proposed", 1, "en"),
        ("del U", "de Lu", "capture", "proposed", 1, "es"),
        ("marathon", "Marathon", "capture", "proposed", 1, "en"),
        ("That", "hat", "capture", "proposed", 1, "en"),
        ("confirma", "confirmar´å", "capture", "proposed", 1, "es"),
        ("neon", "Neon", "capture", "proposed", 1, "en"),
    ];

    /// The edit that taught a fixture row: the pair, mid-sentence.
    pub(crate) fn fixture_edit(from: &str, to: &str) -> (String, String) {
        (
            format!("we talked about {from} today"),
            format!("we talked about {to} today"),
        )
    }

    #[test]
    fn fixture_h_gates() {
        let spoken = en_es();
        let mut dropped = Vec::new();
        let mut kept = Vec::new();
        for &(from, to, _, decision, _, language) in FIXTURE_H {
            let (original, corrected) = fixture_edit(from, to);
            let ctx = LearnContext {
                spoken: &spoken,
                language: (!language.is_empty()).then_some(language),
                ..Default::default()
            };
            let pairs = classify_edit(&original, &corrected, &ctx);
            assert!(pairs.len() <= 1, "{from}: {pairs:?}");
            match pairs.into_iter().next() {
                None => dropped.push((from, decision)),
                Some(pair) => kept.push((from, decision, pair.verdict)),
            }
        }
        let verdict_of = |name: &str| {
            kept.iter()
                .find(|(from, _, _)| *from == name)
                .map(|(_, _, verdict)| verdict.clone())
        };

        // Every accepted row survives the gates.
        let accepted_dropped: Vec<_> = dropped.iter().filter(|(_, d)| *d == "active").collect();
        assert!(accepted_dropped.is_empty(), "{accepted_dropped:?}");
        assert_eq!(verdict_of("UXUI"), Some(Verdict::TermOnly));
        assert_eq!(verdict_of("cerritos"), Some(ask(None)));
        for name in [
            "Maine",
            "Pereda",
            "Verselle",
            "claw design",
            "Catapult's",
            "catapult",
            "Omar key",
            "Bloomer",
        ] {
            assert_eq!(verdict_of(name), Some(Verdict::Act), "{name}");
        }

        // Of the 23 rows the user did not accept, 17 never reach them: the
        // 12 dropped first letters, 4 editing artifacts, and "del U" ->
        // "de Lu", common words on both sides.
        let unaccepted = FIXTURE_H.iter().filter(|r| r.3 != "active").count();
        assert_eq!(unaccepted, 23);
        let unaccepted_dropped = dropped.iter().filter(|(_, d)| *d != "active").count();
        assert_eq!(unaccepted_dropped, 17, "{dropped:?}");
        assert!(dropped.iter().any(|(from, _)| *from == "del U"));
        // The other six reach the decision table, and none of them acts from
        // the source it came from: the owner rejected or never accepted
        // them. A capture waits for a second dictation, or drops wording.
        for &(from, to, source, decision, _, language) in FIXTURE_H {
            if decision == "active" || source != "capture" {
                continue;
            }
            let (original, corrected) = fixture_edit(from, to);
            let ctx = LearnContext {
                spoken: &spoken,
                language: (!language.is_empty()).then_some(language),
                source: Source::Capture,
                close: Close::NextDictation,
                ..Default::default()
            };
            let decided: Vec<Decision> = classify_edit(&original, &corrected, &ctx)
                .into_iter()
                .map(|pair| pair.decision)
                .collect();
            assert!(
                !decided.contains(&Decision::Act) && !decided.contains(&Decision::Term),
                "{from} -> {to} ({decision}): {decided:?}"
            );
        }
        for name in ["Matthias", "control", "dueños slash socios"] {
            assert!(verdict_of(name).is_some(), "{name} reaches the table");
        }
        for name in ["Work OS", "marathon", "neon"] {
            assert!(
                matches!(verdict_of(name), Some(Verdict::Ask { .. })),
                "{name}: {:?}",
                verdict_of(name)
            );
        }
        // The two rows seen twice, which would have activated without gate 1.
        assert!(dropped.iter().any(|(from, _)| *from == "Something"));
        assert!(dropped.iter().any(|(from, _)| *from == "Nice"));
    }

    #[test]
    fn explain_edit_passes_exactly_what_classify_edit_returns() {
        let spoken = en_es();
        let mut edits: Vec<(String, String, &str)> = FIXTURE_H
            .iter()
            .map(|&(from, to, _, _, _, language)| {
                let (original, corrected) = fixture_edit(from, to);
                (original, corrected, language)
            })
            .collect();
        edits.push((
            "I think we should ship catapult and catapult".into(),
            "we should ship Katapult and Katapult".into(),
            "en",
        ));
        edits.push((
            "Something broke. ok".into(),
            "omething broke! ok".into(),
            "",
        ));
        for (original, corrected, language) in &edits {
            let ctx = LearnContext {
                spoken: &spoken,
                language: (!language.is_empty()).then_some(*language),
                ..Default::default()
            };
            let explained: Vec<LearnedPair> = explain_edit(original, corrected, &ctx)
                .into_iter()
                .filter_map(|trace| {
                    let passed = trace.pair.is_some();
                    let last = trace.steps.last().expect("every run has a step");
                    assert_eq!(last.passed, passed, "{original}: {:?}", trace.steps);
                    trace.pair
                })
                .collect();
            assert_eq!(
                explained,
                classify_edit(original, corrected, &ctx),
                "{original} -> {corrected}"
            );
        }
    }

    // --------------------------- observation rules ---------------------------

    fn snap(at_ms: u64, text: &str) -> Snapshot {
        Snapshot {
            at_ms,
            text: text.to_string(),
            caret: Caret::Unknown,
        }
    }

    /// Typing `word` letter by letter over `heard` in `template` (`{}` marks
    /// the spot), one read every 400 ms from 1 s after the paste.
    fn typing(template: &str, word: &str) -> Vec<Snapshot> {
        let chars: Vec<char> = word.chars().collect();
        (1..=chars.len())
            .map(|n| {
                let partial: String = chars[..n].iter().collect();
                snap(
                    1_000 + 400 * (n as u64 - 1),
                    &template.replace("{}", &partial),
                )
            })
            .collect()
    }

    fn judged_reading(
        original: &str,
        snapshots: &[Snapshot],
        close: Close,
        close_after_ms: u64,
    ) -> Judgement {
        let spoken = en();
        let close_at_ms = snapshots.last().map_or(0, |s| s.at_ms) + close_after_ms;
        judge(
            original,
            "",
            Some(&Trajectory {
                snapshots,
                close_at_ms,
                from_paste: true,
            }),
            &LearnContext {
                spoken: &spoken,
                source: Source::Capture,
                close,
                ..Default::default()
            },
        )
    }

    fn decisions_of(judgement: &Judgement) -> Vec<(String, Decision)> {
        judgement
            .traces
            .iter()
            .filter_map(|t| t.pair.as_ref())
            .map(|p| (p.to.clone(), p.decision))
            .collect()
    }

    /// Why the first pair got its decision: "needs_repeat" for a clean read
    /// that waits for a second dictation, "hold_at_most" for a read a rule
    /// on the whole reading held back.
    fn why(judgement: &Judgement) -> &'static str {
        judgement
            .traces
            .iter()
            .find(|t| t.pair.is_some())
            .and_then(|t| t.steps.iter().rev().find(|s| s.gate == "decision"))
            .map_or("", |step| step.reason)
    }

    fn fired(judgement: &Judgement) -> Vec<&'static str> {
        judgement
            .rules
            .iter()
            .filter(|r| r.fired)
            .map(|r| r.rule)
            .collect()
    }

    const PHRASE: &str = "open the super base console";
    const TEMPLATE: &str = "open the {} console";

    #[test]
    fn a_half_typed_name_left_at_the_next_dictation_is_held_not_learned() {
        // The person typed "Supa", stopped, and dictated again 5 s later.
        let snapshots = typing(TEMPLATE, "Supa");
        let j = judged_reading(PHRASE, &snapshots, Close::NextDictation, 5_000);
        assert_eq!(decisions_of(&j), [("Supa".to_string(), Decision::Hold)]);
        assert_eq!(fired(&j), ["in_progress"]);
        assert_eq!(why(&j), "hold_at_most");
        // Without the trajectory the read looks clean: it still only waits
        // for a second dictation, never acts at once.
        let spoken = en();
        let without = judge(
            PHRASE,
            "open the Supa console",
            None,
            &LearnContext {
                spoken: &spoken,
                source: Source::Capture,
                close: Close::NextDictation,
                ..Default::default()
            },
        );
        assert_eq!(
            decisions_of(&without),
            [("Supa".to_string(), Decision::Hold)]
        );
        assert_eq!(why(&without), "needs_repeat");
    }

    #[test]
    fn a_finished_fix_is_clean_once_the_caret_moved_on() {
        let mut snapshots = typing(TEMPLATE, "Supabase");
        // The caret went to the end of the text before the next dictation:
        // no rule holds it back; it waits only for a second dictation.
        let end = snapshots.last().unwrap().text.chars().count();
        snapshots.last_mut().unwrap().caret = Caret::At(end);
        let j = judged_reading(PHRASE, &snapshots, Close::NextDictation, 5_000);
        assert_eq!(decisions_of(&j), [("Supabase".to_string(), Decision::Hold)]);
        assert_eq!(why(&j), "needs_repeat");
        assert!(fired(&j).is_empty(), "{:?}", j.rules);
        // Out of the pasted text altogether: the same.
        snapshots.last_mut().unwrap().caret = Caret::Outside;
        let j = judged_reading(PHRASE, &snapshots, Close::Stable, STABLE_CLOSE_MS);
        assert_eq!(why(&j), "needs_repeat");
        // Left on the word, a rule holds it back too.
        snapshots.last_mut().unwrap().caret = Caret::At("open the Supabase".len());
        let j = judged_reading(PHRASE, &snapshots, Close::NextDictation, 5_000);
        assert_eq!(decisions_of(&j), [("Supabase".to_string(), Decision::Hold)]);
        assert_eq!(why(&j), "hold_at_most");
    }

    #[test]
    fn a_sent_message_skips_still_typing_but_not_a_caret_on_the_word() {
        // Review finding 3: a send used to switch off the caret rule, so a
        // half-typed "Supab" sent with Enter acted at first sight.
        let mut snapshots = typing(TEMPLATE, "Supab");
        snapshots.last_mut().unwrap().caret = Caret::At("open the Supab".len());
        let j = judged_reading(PHRASE, &snapshots, Close::Sent, 200);
        assert_eq!(decisions_of(&j), [("Supab".to_string(), Decision::Hold)]);
        assert_eq!(fired(&j), ["in_progress"]);
        // The finished name with the caret still on it: a rule holds it.
        let mut snapshots = typing(TEMPLATE, "Supabase");
        snapshots.last_mut().unwrap().caret = Caret::At("open the Supabase".len());
        let j = judged_reading(PHRASE, &snapshots, Close::Sent, 200);
        assert_eq!(decisions_of(&j), [("Supabase".to_string(), Decision::Hold)]);
        assert_eq!(why(&j), "hold_at_most");
        // Settled and sent with the caret moved on: no rule fires, however
        // quick the send, and capture still waits for a second dictation.
        snapshots.last_mut().unwrap().caret = Caret::Outside;
        let j = judged_reading(PHRASE, &snapshots, Close::Sent, 200);
        assert_eq!(decisions_of(&j), [("Supabase".to_string(), Decision::Hold)]);
        assert_eq!(why(&j), "needs_repeat");
        assert!(fired(&j).is_empty(), "{:?}", j.rules);
        // A clear that capture could not call a send is not final.
        let j = judged_reading(PHRASE, &snapshots, Close::Unknown, 200);
        assert_eq!(decisions_of(&j), [("Supabase".to_string(), Decision::Hold)]);
        assert_eq!(why(&j), "read_not_final");
    }

    #[test]
    fn a_change_read_just_before_the_close_is_still_typing() {
        let mut snapshots = typing(TEMPLATE, "Supabase");
        snapshots.last_mut().unwrap().caret = Caret::Outside;
        let j = judged_reading(
            PHRASE,
            &snapshots,
            Close::NextDictation,
            STILL_TYPING_MS - 1,
        );
        assert_eq!(decisions_of(&j), [("Supabase".to_string(), Decision::Hold)]);
        assert_eq!(fired(&j), ["still_typing"]);
        let j = judged_reading(PHRASE, &snapshots, Close::NextDictation, STILL_TYPING_MS);
        assert!(fired(&j).is_empty());
    }

    #[test]
    fn a_read_that_is_not_final_never_acts() {
        let mut snapshots = typing(TEMPLATE, "Supabase");
        snapshots.last_mut().unwrap().caret = Caret::Outside;
        let j = judged_reading(PHRASE, &snapshots, Close::Unknown, 5_000);
        assert_eq!(decisions_of(&j), [("Supabase".to_string(), Decision::Hold)]);
        assert_eq!(fired(&j), ["final"]);
    }

    #[test]
    fn words_written_in_one_step_are_bulk() {
        // Two words appear at once: a paste or a program, not typing.
        let mut snapshots = vec![snap(1_000, "open the Supa Base console")];
        snapshots[0].caret = Caret::Outside;
        let j = judged_reading(PHRASE, &snapshots, Close::NextDictation, 5_000);
        assert_eq!(
            decisions_of(&j),
            [("Supa Base".to_string(), Decision::Hold)]
        );
        assert_eq!(fired(&j), ["bulk"]);
        // Typed, the same words leave states in between.
        let mut snapshots = typing(TEMPLATE, "Supa");
        snapshots.push(snap(3_000, "open the Supa B console"));
        snapshots.push(snap(3_400, "open the Supa Base console"));
        snapshots.last_mut().unwrap().caret = Caret::Outside;
        let j = judged_reading(PHRASE, &snapshots, Close::NextDictation, 5_000);
        assert_eq!(
            decisions_of(&j),
            [("Supa Base".to_string(), Decision::Hold)]
        );
        assert_eq!(why(&j), "needs_repeat");
        // One word pasted over a selection is not bulk.
        let mut snapshots = vec![snap(1_000, "open the Supabase console")];
        snapshots[0].caret = Caret::Outside;
        let j = judged_reading(PHRASE, &snapshots, Close::NextDictation, 5_000);
        assert!(!fired(&j).contains(&"bulk"));
    }

    #[test]
    fn a_rewrite_keeps_only_name_like_targets_and_holds_them() {
        let original = "the super base sync with jon went fine and the deploy was quick";
        let corrected = "the Supabase call with Jon went well and the release was quick";
        let mut snapshots = vec![snap(1_000, corrected)];
        snapshots[0].caret = Caret::Outside;
        let j = judged_reading(original, &snapshots, Close::NextDictation, 5_000);
        assert!(fired(&j).contains(&"scope"), "{:?}", j.rules);
        for (to, decision) in decisions_of(&j) {
            assert!(
                to.chars().next().unwrap().is_uppercase(),
                "{to} survived a rewrite"
            );
            assert_ne!(decision, Decision::Act, "{to} acted in a rewrite");
        }
        // Two fixes in a long paste are not a rewrite.
        let original = "we moved the super base tables and told jon about it after the call";
        let corrected = "we moved the Supabase tables and told Jon about it after the call";
        let mut snapshots = vec![snap(1_000, corrected)];
        snapshots[0].caret = Caret::Outside;
        let j = judged_reading(original, &snapshots, Close::NextDictation, 5_000);
        assert!(!fired(&j).contains(&"scope"), "{:?}", j.rules);
    }

    #[test]
    fn the_rules_apply_to_capture_only() {
        let spoken = en();
        let j = judge(
            PHRASE,
            "open the Supa console",
            None,
            &LearnContext {
                spoken: &spoken,
                source: Source::History,
                close: Close::Saved,
                ..Default::default()
            },
        );
        assert!(j.rules.is_empty());
        assert_eq!(decisions_of(&j), [("Supa".to_string(), Decision::Act)]);
    }

    #[test]
    fn the_caret_helpers_find_the_word_being_typed() {
        assert_eq!(
            change_end("open the Ver console", "open the Verc console"),
            Some(13)
        );
        assert_eq!(change_end("same", "same"), None);
        assert_eq!(
            word_at_caret("open the Verc console", 13).as_deref(),
            Some("verc")
        );
        assert_eq!(
            word_at_caret("open the Verc console", 11).as_deref(),
            Some("verc")
        );
        assert_eq!(word_at_caret("open the Verc console", 14), None);
        assert_eq!(word_at_caret("open the Verc console", 0), None);
        assert_eq!(
            words_written("open the console", "open the Supa Base console"),
            2
        );
        assert_eq!(
            words_written("open the super base console", "open the S console"),
            1
        );
    }

    // ---- review findings 7 (learner side) ------------------------------

    #[test]
    fn a_custom_word_waits_for_a_read_the_rules_pass() {
        // "char gebee" -> "Chargebee" at Close::Unknown with every rule
        // fired still returned Term: a Custom Word with no notice, no Undo.
        let spoken = en();
        let capture = |close: Close| {
            judge(
                "open the char gebee page",
                "open the Chargebee page",
                None,
                &LearnContext {
                    spoken: &spoken,
                    source: Source::Capture,
                    close,
                    ..Default::default()
                },
            )
        };
        let unsure = capture(Close::Unknown);
        assert!(decisions_of(&unsure).is_empty(), "{:?}", unsure.traces);
        let last = unsure.traces[0].steps.last().unwrap();
        assert_eq!((last.gate, last.reason), ("final", "term_not_final"));
        assert_eq!(
            decisions_of(&capture(Close::NextDictation)),
            [("Chargebee".to_string(), Decision::Term)]
        );
        // A half-typed read with the caret on the word: no word either.
        let mut snapshots = typing("open the {} page", "Chargebe");
        snapshots.push(snap(9_000, "open the Chargebee page"));
        snapshots.last_mut().unwrap().caret = Caret::At("open the Chargebee".len());
        let j = judged_reading(
            "open the char gebee page",
            &snapshots,
            Close::NextDictation,
            200,
        );
        assert!(decisions_of(&j).is_empty(), "{:?}", j.rules);
    }

    #[test]
    fn spanish_openers_and_curly_quotes_are_edges_not_artifacts() {
        let ctx = LearnContext {
            spoken: &["en".to_string(), "es".to_string()],
            ..Default::default()
        };
        for (original, corrected) in [
            ("¿JFR está listo?", "¿Yoifer está listo?"),
            ("¡JFR llegó!", "¡Yoifer llegó!"),
            ("dijo «JFR» ayer", "dijo «Yoifer» ayer"),
            ("dijo ‘JFR’ ayer", "dijo ‘Yoifer’ ayer"),
            ("dijo [JFR] ayer", "dijo [Yoifer] ayer"),
        ] {
            let pairs = classify_edit(original, corrected, &ctx);
            assert_eq!(pairs.len(), 1, "{original}");
            assert_eq!(
                (pairs[0].from.as_str(), pairs[0].to.as_str()),
                ("JFR", "Yoifer")
            );
        }
        // A capital after "¿" or "¡" starts a sentence.
        let pairs = classify_edit("y luego ¿JFR viene?", "y luego ¿Yoifer viene?", &ctx);
        assert!(!pairs[0].namey, "sentence casing, not a name");
    }

    #[test]
    fn a_fix_that_stops_inside_the_heard_word_is_mid_edit() {
        // Case 31: "Timo Brenner" -> "Thimo Bre".
        assert!(is_fragment("Timo Brenner", "Thimo Bre"));
        assert!(!is_fragment("Timo Brenner", "Thimo Brener"));
        assert!(!is_fragment("Jon Doe", "John Dough"));
        assert!(!is_fragment("lang chain", "LangChain"));
        // History keeps it: a saved edit is final.
        assert_eq!(
            decision(
                "ask Timo Brenner about it",
                "ask Thimo Bre about it",
                Source::History,
                Close::Saved
            ),
            Some(Decision::Act)
        );
        assert_eq!(
            decision(
                "ask Timo Brenner about it",
                "ask Thimo Bre about it",
                Source::Capture,
                Close::NextDictation
            ),
            None
        );
    }
}
