//! Candidate extraction and matching primitives for Dictionary corrections.
//!
//! [`classify_edit`] uses a bounded word diff and the learning gates
//! (truncation, charset, common words in every spoken language, fold-equal,
//! spelling and sound) to find plausible corrections, and says for each
//! whether it may act, must ask, or only adds a word.
//! [`crate::dictionary_learning`] adds stricter trust and context checks for
//! automatic activation; uncertain candidates remain inactive suggestions.
//! [`crate::dictionary_matcher`] compiles the active snapshot off the paste
//! path and reuses the Unicode/casing primitives here. The test-only original
//! matcher remains a reference for longest-first, literal, non-cascading output.

#[cfg(test)]
use crate::audio_toolkit::replacements::{at_sentence_start, boundaries_ok, FoldedText};
use crate::audio_toolkit::replacements::{capitalize_first, fold_key, language_key};
use serde::{Deserialize, Serialize};
use specta::Type;

/// How the replacement text is cased when an entry matches.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Type)]
#[serde(rename_all = "snake_case")]
pub enum CaseMode {
    /// Copy the case pattern of the matched text onto `right`
    /// (matched `MAINE` -> `MAIN`, matched `Maine` -> `Main`).
    Smart,
    /// Insert `right` exactly as stored. If `right` is all lowercase and the
    /// match sits at a sentence start, the first letter is capitalized.
    Exact,
}

/// One correction: replace `wrong` with `right`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Type)]
pub struct DictionaryEntry {
    pub wrong: String,
    pub right: String,
    pub case_mode: CaseMode,
    /// Where the entry came from: "manual" or "history".
    pub source: String,
}

// ---------------------------------------------------------------------------
// Tier 1 exact matcher
// ---------------------------------------------------------------------------

// The fold, boundary, and sentence helpers live in
// `audio_toolkit::replacements`, the exact tier that replaces this matcher.

/// Classify a run's case pattern for `learn_pairs` and smart casing.
#[derive(PartialEq, Debug, Clone, Copy)]
enum CasePattern {
    AllLower,
    FirstUpper,
    AllUpper,
    Mixed,
}

fn case_pattern(s: &str) -> CasePattern {
    let letters: Vec<char> = s.chars().filter(|c| c.is_alphabetic()).collect();
    if letters.is_empty() {
        return CasePattern::AllLower;
    }
    let uppers = letters.iter().filter(|c| c.is_uppercase()).count();
    if uppers == 0 {
        CasePattern::AllLower
    } else if uppers == letters.len() {
        if letters.len() == 1 {
            CasePattern::FirstUpper
        } else {
            CasePattern::AllUpper
        }
    } else if uppers == 1 && letters[0].is_uppercase() {
        CasePattern::FirstUpper
    } else {
        CasePattern::Mixed
    }
}

/// Render the replacement for one match.
// Only the old DictionaryMatcher uses it; see dictionary_matcher.rs.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn render_replacement(
    matched: &str,
    entry: &DictionaryEntry,
    sentence_start: bool,
) -> String {
    match entry.case_mode {
        CaseMode::Exact => {
            // Sentence-start capitalization applies only to an entirely
            // lowercase `right` ("main" -> "Main"). Anything carrying its own
            // casing (iPhone, eBay, macOS) is inserted verbatim.
            let all_lowercase = !entry.right.chars().any(|c| c.is_uppercase());
            if sentence_start && all_lowercase {
                capitalize_first(&entry.right)
            } else {
                entry.right.clone()
            }
        }
        CaseMode::Smart => match case_pattern(matched) {
            CasePattern::AllUpper => entry.right.to_uppercase(),
            CasePattern::FirstUpper => capitalize_first(&entry.right),
            _ => entry.right.clone(),
        },
    }
}

/// Apply the dictionary to `text` in one pass.
///
/// The longest `wrong` wins on overlap. Spans that a replacement produced are
/// never re-matched. Insertion is literal: no regex, no `$` expansion.
/// Whitespace outside the matched spans is not changed.
#[cfg(test)]
pub fn apply_dictionary(text: &str, entries: &[DictionaryEntry]) -> String {
    if text.is_empty() || entries.is_empty() {
        return text.to_string();
    }

    let folded = FoldedText::new(text);

    // Longest pattern first so "New Hampshire" beats "New".
    let mut order: Vec<&DictionaryEntry> = entries
        .iter()
        .filter(|e| !e.wrong.trim().is_empty())
        .collect();
    order.sort_by_key(|e| std::cmp::Reverse(e.wrong.chars().count()));

    // Claimed spans in original byte offsets, kept sorted and non-overlapping.
    let mut claims: Vec<(usize, usize, String)> = Vec::new();

    for entry in order {
        let needle = entry.wrong.to_lowercase();
        if needle.is_empty() {
            continue;
        }
        for (pos, _) in folded.lower.match_indices(&needle) {
            let start = folded.orig_start(pos);
            let end = folded.orig_end(pos + needle.len(), text);
            if !boundaries_ok(text, start, end, &entry.wrong) {
                continue;
            }
            if claims.iter().any(|(s, e, _)| start < *e && *s < end) {
                continue; // overlaps an earlier (longer or same-length) claim
            }
            let replacement =
                render_replacement(&text[start..end], entry, at_sentence_start(text, start));
            claims.push((start, end, replacement));
        }
    }

    if claims.is_empty() {
        return text.to_string();
    }
    claims.sort_by_key(|(s, _, _)| *s);

    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end, replacement) in claims {
        out.push_str(&text[cursor..start]);
        out.push_str(&replacement);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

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

/// Compute changed runs with a word-level diff.
fn changed_runs(original: &str, corrected: &str) -> Vec<ChangedRun> {
    let old: Vec<&str> = original.split_whitespace().collect();
    let new: Vec<&str> = corrected.split_whitespace().collect();
    let diff = similar::TextDiff::from_slices(&old, &new);

    let mut runs = Vec::new();
    for op in diff.ops() {
        if let similar::DiffOp::Replace {
            old_index,
            old_len,
            new_index,
            new_len,
        } = *op
        {
            runs.push(ChangedRun {
                wrong: old[old_index..old_index + old_len].join(" "),
                right: new[new_index..new_index + new_len].join(" "),
                wrong_at_start: starts_sentence(&old, old_index),
                right_at_start: starts_sentence(&new, new_index),
            });
        }
        // Pure insertions and deletions are edits, not corrections. Skip.
    }
    runs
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

/// Decide whether one changed run is a learnable correction, and how.
fn evaluate_run(run: &ChangedRun, ctx: &LearnContext) -> Option<LearnedPair> {
    let mut wrong = trim_edges(&run.wrong).trim();
    let mut right = trim_edges(&run.right).trim();
    if wrong.is_empty() || right.is_empty() || wrong == right {
        return None;
    }
    let word_count = |s: &str| s.split_whitespace().count();
    if !(1..=3).contains(&word_count(wrong)) || !(1..=3).contains(&word_count(right)) {
        return None;
    }
    // The exact tier carries a trailing 's past a match, so the bare pair
    // covers the possessive too ("Catapult's" → "Katapult's").
    if let (Some(w), Some(r)) = (without_possessive(wrong), without_possessive(right)) {
        (wrong, right) = (w, r);
    }

    // Gate 2: editing artifacts, not words.
    if !has_word_charset(wrong) || !has_word_charset(right) {
        return None;
    }
    // Gate 1: a dropped first or last letter is a read in mid-edit.
    if is_truncation(wrong, right) {
        return None;
    }

    let languages = ctx.languages();
    // Style and grammar edits are not corrections of a misheard term. A rule
    // applies to every later transcription, so these must never become one.
    //
    // Gate 3. Every word on both sides is a common word of a spoken
    //    language: "there" -> "their", "were" -> "we're", "the" -> "The",
    //    "porque" -> "por qué".
    if all_common_in_any(wrong, &languages) && all_common_in_any(right, &languages) {
        return None;
    }
    // Contraction shape: two or more words become one with an apostrophe
    // (or the reverse): "we are" -> "we're", "Handy is" -> "Handy's".
    let multi_word = |s: &str| word_count(s) > 1;
    if (has_apostrophe(right) && !has_apostrophe(wrong) && multi_word(wrong))
        || (has_apostrophe(wrong) && !has_apostrophe(right) && multi_word(right))
    {
        return None;
    }
    // The same words on both sides, and only the punctuation or spacing
    // between them changed: "so there" -> "so, there", "hand created" ->
    // "hand-created". A merge into a new token ("char gebee" ->
    // "ChargeBee") or a split ("UXUI" -> "UX/UI") is not this case.
    if (multi_word(wrong) || multi_word(right)) && alnum_tokens(wrong) == alnum_tokens(right) {
        return None;
    }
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
        return None;
    }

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
                return None;
            }
            // "cerritos" -> "Cerritos" may be a name or plain casing. A
            // Custom Word would not fix it (the exact tier leaves a name
            // written as an ordinary lowercase word alone), so ask.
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
            return Some(pair(
                Verdict::Ask {
                    guard_language: guard_language(wrong, ctx),
                },
                false,
            ));
        }
        if namey {
            return Some(pair(Verdict::TermOnly, true));
        }
        // An accent or spacing fix of an ordinary word ("reunion" ->
        // "reunión") would rewrite that word everywhere as a term. Ask.
        return Some(pair(
            Verdict::Ask {
                guard_language: None,
            },
            false,
        ));
    }

    let (nw, nr) = (norm_key(wrong), norm_key(right));
    if nw.is_empty() || nr.is_empty() {
        return None;
    }

    // Gate 5a, look similar: bounded character edit distance.
    let longer = nw.chars().count().max(nr.chars().count());
    let distance = strsim::levenshtein(&nw, &nr);
    if longer == 0 || (distance as f64) / (longer as f64) > 0.6 {
        return None;
    }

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
            return None;
        }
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
    Some(pair(verdict, namey))
}

/// Classify the corrections in an edit.
///
/// `original` is the text Handy produced (what was pasted); `corrected` is
/// the text after the user's edit. Returns deduplicated pairs that passed
/// every gate; what a pair's verdict lets the learner do depends on where
/// the edit came from (see `dictionary_store`).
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

/// Extract plausible dictionary candidates from an edit, for the older
/// store. Every classified pair is a candidate there, since that store
/// decides activation itself.
pub fn learn_pairs(original: &str, corrected: &str, ctx: &LearnContext) -> Vec<DictionaryEntry> {
    classify_edit(original, corrected, ctx)
        .into_iter()
        .map(|pair| DictionaryEntry {
            wrong: pair.from,
            right: pair.to,
            case_mode: CaseMode::Exact,
            source: "history".to_string(),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(wrong: &str, right: &str, case_mode: CaseMode) -> DictionaryEntry {
        DictionaryEntry {
            wrong: wrong.to_string(),
            right: right.to_string(),
            case_mode,
            source: "manual".to_string(),
        }
    }

    // ------------------------- apply_dictionary ---------------------------

    #[test]
    fn exact_replaces_case_insensitively() {
        let e = [entry("Maine", "main", CaseMode::Exact)];
        assert_eq!(
            apply_dictionary("I pushed to maine yesterday", &e),
            "I pushed to main yesterday"
        );
        assert_eq!(
            apply_dictionary("I pushed to Maine yesterday", &e),
            "I pushed to main yesterday"
        );
    }

    #[test]
    fn exact_preserves_brand_casing_at_sentence_start() {
        let e = [entry("iphone", "iPhone", CaseMode::Exact)];
        assert_eq!(apply_dictionary("iphone is great.", &e), "iPhone is great.");
        assert_eq!(
            apply_dictionary("I got an iphone today", &e),
            "I got an iPhone today"
        );
        let e = [entry("mac os", "macOS", CaseMode::Exact)];
        assert_eq!(
            apply_dictionary("mac os updated itself.", &e),
            "macOS updated itself."
        );
    }

    #[test]
    fn exact_capitalizes_at_sentence_start() {
        let e = [entry("Maine", "main", CaseMode::Exact)];
        assert_eq!(
            apply_dictionary("Maine is the branch.", &e),
            "Main is the branch."
        );
        assert_eq!(
            apply_dictionary("Push it. Maine has the fix.", &e),
            "Push it. Main has the fix."
        );
        assert_eq!(
            apply_dictionary("first line\nMaine again", &e),
            "first line\nMain again"
        );
    }

    #[test]
    fn smart_copies_case_pattern() {
        let e = [entry("cline", "Cline", CaseMode::Smart)];
        assert_eq!(
            apply_dictionary("ask CLINE about it", &e),
            "ask CLINE about it"
        );
        let e = [entry("klein", "cline", CaseMode::Smart)];
        assert_eq!(
            apply_dictionary("ask Klein about it", &e),
            "ask Cline about it"
        );
        assert_eq!(
            apply_dictionary("ask KLEIN about it", &e),
            "ask CLINE about it"
        );
        assert_eq!(
            apply_dictionary("ask klein about it", &e),
            "ask cline about it"
        );
    }

    #[test]
    fn word_boundaries_hold_for_alphanumeric_edges() {
        let e = [entry("main", "Maine", CaseMode::Exact)];
        assert_eq!(
            apply_dictionary("the mainland remains", &e),
            "the mainland remains"
        );
        assert_eq!(apply_dictionary("domain names", &e), "domain names");
    }

    #[test]
    fn non_alphanumeric_edges_need_no_boundary() {
        let e = [entry("C++", "C++23", CaseMode::Exact)];
        assert_eq!(
            apply_dictionary("I write C++ daily", &e),
            "I write C++23 daily"
        );
        let e = [entry(".net", ".NET", CaseMode::Exact)];
        assert_eq!(apply_dictionary("the .net runtime", &e), "the .NET runtime");
    }

    #[test]
    fn longest_match_wins_and_no_cascade() {
        let e = [
            entry("new", "New", CaseMode::Exact),
            entry("new hampshire", "New Hampshire", CaseMode::Exact),
        ];
        assert_eq!(
            apply_dictionary("moved to new hampshire", &e),
            "moved to New Hampshire"
        );
        // A replacement's output is never re-matched. (The first "aa" sits at
        // the start of the text, which is a sentence start, so an all-lowercase
        // Exact replacement gets its first letter capitalized there.)
        let e = [entry("aa", "aaa", CaseMode::Exact)];
        assert_eq!(apply_dictionary("aa aa", &e), "Aaa aaa");
        assert_eq!(apply_dictionary("x aa aa", &e), "x aaa aaa");
    }

    #[test]
    fn literal_insertion_no_expansion() {
        let e = [entry("price", "$1 (raw $ and \\ kept)", CaseMode::Exact)];
        assert_eq!(
            apply_dictionary("the price is right", &e),
            "the $1 (raw $ and \\ kept) is right"
        );
    }

    #[test]
    fn whitespace_and_newlines_survive() {
        let e = [entry("maine", "main", CaseMode::Exact)];
        assert_eq!(
            apply_dictionary("para one maine\n\npara  two   maine", &e),
            "para one main\n\npara  two   main"
        );
    }

    #[test]
    fn punctuation_around_match_survives() {
        let e = [entry("maine", "main", CaseMode::Exact)];
        assert_eq!(
            apply_dictionary("push to maine, then rest", &e),
            "push to main, then rest"
        );
        assert_eq!(apply_dictionary("(maine)", &e), "(main)");
    }

    #[test]
    fn multiword_phrase_matches() {
        let e = [entry("char gebee", "ChargeBee", CaseMode::Exact)];
        assert_eq!(
            apply_dictionary("we use char gebee here", &e),
            "we use ChargeBee here"
        );
    }

    #[test]
    fn unicode_text_is_safe() {
        let e = [entry("café", "Café Prüm", CaseMode::Exact)];
        assert_eq!(
            apply_dictionary("meet at café tomorrow", &e),
            "meet at Café Prüm tomorrow"
        );
        // Match at the very end, non-ASCII around it.
        assert_eq!(apply_dictionary("übung im café", &e), "übung im Café Prüm");
    }

    #[test]
    fn empty_inputs_are_identity() {
        assert_eq!(
            apply_dictionary("", &[entry("a", "b", CaseMode::Exact)]),
            ""
        );
        assert_eq!(apply_dictionary("text", &[]), "text");
        let blank = [entry("   ", "x", CaseMode::Exact)];
        assert_eq!(apply_dictionary("text", &blank), "text");
    }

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
        ("Thomas", "Tomás", "capture", "rejected", 1, ""),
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
        for name in ["Thomas", "control", "dueños slash socios"] {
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

    // --------------------------- performance -------------------------------

    #[test]
    fn matcher_stays_fast_at_scale() {
        // 1,000 entries x ~1,000 words. Budget from the design doc is 1 ms on
        // the oldest supported hardware; allow slack for debug builds and CI.
        let entries: Vec<DictionaryEntry> = (0..1000)
            .map(|i| {
                entry(
                    &format!("uniqueword{i}"),
                    &format!("Fixed{i}"),
                    CaseMode::Exact,
                )
            })
            .collect();
        let text = "the quick brown fox uniqueword42 jumps over the lazy dog ".repeat(100);
        let start = std::time::Instant::now();
        let out = apply_dictionary(&text, &entries);
        let elapsed = start.elapsed();
        assert!(out.contains("Fixed42"));
        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "matcher took {elapsed:?}"
        );
    }
}
