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
const EDGE_PUNCT: &[char] = &[',', '.', '!', '?', ';', ':', '"', '\'', '(', ')', '“', '”'];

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

/// What the learner knows about the person while it classifies an edit.
#[derive(Debug, Clone, Copy, Default)]
pub struct LearnContext<'a> {
    /// Every language the person dictates in (`spoken_languages`). Empty
    /// means English, the old default.
    pub spoken: &'a [String],
    /// The language of the dictation that was edited, when known.
    pub language: Option<&'a str>,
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
    /// `to` is namey: it joins the Custom Words at once, silently.
    pub namey: bool,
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

/// [`evaluate_run`], recording each gate in `trace`.
fn evaluate_run_traced(
    run: &ChangedRun,
    ctx: &LearnContext,
    trace: &mut Trace,
) -> Option<LearnedPair> {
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

    // Gate 5a, look similar: bounded character edit distance.
    let longer = nw.chars().count().max(nr.chars().count());
    let distance = strsim::levenshtein(&nw, &nr);
    if longer == 0 || (distance as f64) / (longer as f64) > 0.6 {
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
        if !close_keys && !(same_first_sound && named_right) {
            trace.fail("sound", "sounds_different", || {
                format!("sound keys {kw} and {kr} are too far apart")
            });
            return None;
        }
        trace.pass("sound", || format!("sound keys {kw} and {kr}"));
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
    guard_language(from, &LearnContext { spoken, language })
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
            },
        );
        assert_eq!(pairs.len(), 1);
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
        // The other six: three wait for a second sighting, three ask.
        for name in ["Matthias", "control", "dueños slash socios"] {
            assert_eq!(verdict_of(name), Some(Verdict::Act), "{name}");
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
}
