//! The exact tier of word correction: deterministic, word-bounded, one pass.
//!
//! Two kinds of match run together in [`Replacer::apply`]:
//!
//! - **Custom Words by fold.** A span of the text that equals a Custom Word
//!   once case, accents, spaces, and punctuation are ignored is written in
//!   the word's own spelling: "work os" → "WorkOS", "medellin" → "Medellín",
//!   "uxui" / "ux ui" → "UX/UI". Nothing else matches: no edit distance, no
//!   phonetics, so an ordinary word that only resembles a term is left alone.
//! - **Word replacements.** "When you hear `from`, write `to`", whole words,
//!   case-insensitive unless `match_case`. A trailing `s` after a match is
//!   carried onto the replacement ("Catapults" → "Katapults"); a trailing
//!   `'s` stays in the text as it is. An empty `to` deletes the words, and
//!   one of the spaces around them goes too ("it is basically done" →
//!   "it is done"). An empty or blank `from` matches nothing.
//!
//! On overlap a replacement beats a Custom Word (so "Maine → main" has the
//! last word over a Custom Word "Maine"), then the longest match wins.
//! Replaced text is never matched again. Nothing here reads a database or
//! calls a model; build a [`Replacer`] once and reuse it.

use aho_corasick::AhoCorasick;
use std::collections::BTreeMap;
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

// Bound pathological overlapping pattern sets. Skip the whole pass rather
// than apply an incomplete set of corrections or stall a dictation.
pub(crate) const MAX_MATCHES: usize = 16_384;
pub(crate) const MAX_TRANSCRIPT_BYTES: usize = 128 * 1024;

pub(crate) fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Primary language subtag, lowercase: "EN-us" → "en".
pub fn language_key(code: &str) -> String {
    code.trim()
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_lowercase()
}

/// Case-insensitive haystack with a byte map back into the original text.
pub(crate) struct FoldedText {
    pub(crate) lower: String,
    /// For every byte of `lower`, the byte offset in the original text of the
    /// character it came from.
    map: Vec<usize>,
    orig_len: usize,
}

impl FoldedText {
    pub(crate) fn new(text: &str) -> Self {
        let mut lower = String::with_capacity(text.len());
        let mut map = Vec::with_capacity(text.len());
        for (oi, ch) in text.char_indices() {
            for lch in ch.to_lowercase() {
                let start = lower.len();
                lower.push(lch);
                for _ in start..lower.len() {
                    map.push(oi);
                }
            }
        }
        Self {
            lower,
            map,
            orig_len: text.len(),
        }
    }

    /// Original byte offset of the character a `lower` byte belongs to.
    pub(crate) fn orig_start(&self, lower_idx: usize) -> usize {
        self.map[lower_idx]
    }

    /// Original byte offset just past the character the last `lower` byte of
    /// a match belongs to.
    pub(crate) fn orig_end(&self, lower_end: usize, text: &str) -> usize {
        if lower_end >= self.map.len() {
            return self.orig_len;
        }
        let start = self.map[lower_end - 1];
        // Advance one char from `start` in the original text.
        text[start..]
            .chars()
            .next()
            .map(|c| start + c.len_utf8())
            .unwrap_or(self.orig_len)
    }
}

fn start_boundary_ok(text: &str, start: usize, pattern: &str) -> bool {
    !pattern.chars().next().is_some_and(is_word_char)
        || !text[..start].chars().next_back().is_some_and(is_word_char)
}

fn end_boundary_ok(text: &str, end: usize, pattern: &str) -> bool {
    !pattern.chars().last().is_some_and(is_word_char)
        || !text[end..].chars().next().is_some_and(is_word_char)
}

/// True when `start` (original byte offset) is at a sentence start: the
/// beginning of the text, or preceded (ignoring whitespace) by `.`, `!`, `?`,
/// `…`, or a line break.
pub(crate) fn at_sentence_start(text: &str, start: usize) -> bool {
    for c in text[..start].chars().rev() {
        if c == '\n' || c == '\r' {
            // A line break starts a new sentence.
            return true;
        }
        if c.is_whitespace() {
            continue;
        }
        return matches!(c, '.' | '!' | '?' | '…');
    }
    // Only whitespace (or nothing) before the match.
    true
}

pub(crate) fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// `replacement` as written, except that an all-lowercase one gets a capital
/// at a sentence start ("main" → "Main"). Anything carrying its own casing
/// (iPhone, eBay, macOS) is inserted verbatim.
fn sentence_cased(replacement: &str, sentence_start: bool) -> String {
    if sentence_start && !replacement.chars().any(char::is_uppercase) {
        capitalize_first(replacement)
    } else {
        replacement.to_string()
    }
}

/// Runs `matcher` over `haystack`, reporting matches as `(pattern, start,
/// end)`; overlaps are all reported and [`claim`] settles them. With
/// `leftmost_per_pattern`, a pattern's match that overlaps its own previous
/// raw match is skipped, as `str::match_indices` would. `false` when the
/// match budget ran out, in which case the caller must skip the pass.
pub(crate) fn scan(
    matcher: &AhoCorasick,
    haystack: &str,
    patterns: usize,
    leftmost_per_pattern: bool,
    mut on_match: impl FnMut(usize, usize, usize),
) -> bool {
    let mut pattern_ends = vec![0; patterns];
    for (count, found) in matcher.find_overlapping_iter(haystack).enumerate() {
        if count >= MAX_MATCHES {
            return false;
        }
        let index = found.pattern().as_usize();
        if leftmost_per_pattern {
            if found.start() < pattern_ends[index] {
                continue;
            }
            pattern_ends[index] = found.end();
        }
        on_match(index, found.start(), found.end());
    }
    true
}

/// One accepted match, in original byte offsets.
pub(crate) struct Candidate<K> {
    /// Lower sorts first and wins an overlap.
    pub(crate) rank: K,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) id: usize,
}

/// Settles overlaps: the best-ranked candidate claims its span, and a
/// candidate that overlaps a claim is dropped. Returns `start → (end, id)`.
pub(crate) fn claim<K: Ord>(mut candidates: Vec<Candidate<K>>) -> BTreeMap<usize, (usize, usize)> {
    candidates.sort_unstable_by(|a, b| a.rank.cmp(&b.rank).then(a.start.cmp(&b.start)));
    let mut claims: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    for Candidate { start, end, id, .. } in candidates {
        let overlaps_before = claims
            .range(..end)
            .next_back()
            .is_some_and(|(_, (previous_end, _))| *previous_end > start);
        if !overlaps_before {
            claims.insert(start, (end, id));
        }
    }
    claims
}

/// `text` with each claimed span replaced by what `render` returns for it.
pub(crate) fn splice(
    text: &str,
    claims: &BTreeMap<usize, (usize, usize)>,
    mut render: impl FnMut(usize, usize, usize) -> String,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (&start, &(end, id)) in claims {
        out.push_str(&text[cursor..start]);
        out.push_str(&render(id, start, end));
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Lowercase, without accents: "Medellín" → "medellin".
fn fold(s: &str) -> String {
    s.nfd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .collect()
}

/// What a Custom Word matches by: its words folded and glued together,
/// without the spaces or punctuation between them ("UX/UI" → "uxui").
pub(crate) fn fold_key(s: &str) -> String {
    word_runs(s).iter().map(|&(a, b)| fold(&s[a..b])).collect()
}

/// Byte ranges of the runs of word characters in `s`.
fn word_runs(s: &str) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut start = None;
    for (i, c) in s.char_indices() {
        if is_word_char(c) {
            start.get_or_insert(i);
        } else if let Some(begin) = start.take() {
            runs.push((begin, i));
        }
    }
    if let Some(begin) = start {
        runs.push((begin, s.len()));
    }
    runs
}

/// The span a deletion removes: the match and the spaces after it, or, when
/// none follow (end of text, punctuation), the spaces before it. So
/// "it is basically done" → "it is done" and "done basically." → "done.".
fn deletion_span(text: &str, start: usize, end: usize) -> (usize, usize) {
    let is_space = |c: char| c == ' ' || c == '\t';
    let after = text[end..].len() - text[end..].trim_start_matches(is_space).len();
    if after > 0 {
        return (start, end + after);
    }
    let before = text[..start].len() - text[..start].trim_end_matches(is_space).len();
    (start - before, end)
}

/// What may join the pieces of one spoken term: a run of spaces on one line,
/// or one connector with no spaces ("ux/ui", "work-os", "o'neil").
fn joins_a_term(between: &str) -> bool {
    let all_spaces = !between.is_empty() && between.chars().all(|c| c == ' ' || c == '\t');
    let mut chars = between.chars();
    let one_connector = matches!(
        (chars.next(), chars.next()),
        (Some('-' | '/' | '.' | '&' | '+' | '\'' | '’' | '·'), None)
    );
    all_spaces || one_connector
}

/// A Custom Word as the fold matcher sees it.
struct Term {
    canonical: String,
    /// How many runs of word characters the canonical spelling has.
    pieces: usize,
    /// The spelling marks where its pieces meet (WorkOS, GitHub, iPhone, 5G),
    /// so text that splits it ("work os") may be joined back.
    may_join: bool,
}

impl Term {
    fn new(canonical: &str) -> Option<(Self, String)> {
        let canonical = canonical.trim();
        let runs = word_runs(canonical);
        let key = fold_key(canonical);
        // One letter folds onto too many ordinary words ("C++" → "c").
        if key.chars().count() < 2 {
            return None;
        }
        let may_join = runs.iter().any(|&(s, e)| {
            let piece: Vec<char> = canonical[s..e].chars().collect();
            piece.iter().any(char::is_ascii_digit)
                || piece
                    .windows(2)
                    .any(|w| w[1].is_uppercase() && !w[0].is_uppercase())
        });
        Some((
            Self {
                canonical: canonical.to_string(),
                pieces: runs.len(),
                may_join,
            },
            key,
        ))
    }
}

/// A word replacement as the matcher sees it.
struct Rule {
    from: String,
    to: String,
    /// Primary language subtag; `None` applies in every language.
    language: Option<String>,
    match_case: bool,
    /// Length of `from` in characters; the longer rule wins an overlap.
    len: usize,
}

/// A "when you hear `from`, write `to`" rule, as given to [`Replacer::new`].
pub struct ReplacementRule<'a> {
    pub from: &'a str,
    pub to: &'a str,
    /// Apply only in this language; `None` applies in every language.
    pub language: Option<&'a str>,
    /// Match `from` only with its exact casing.
    pub match_case: bool,
}

/// Which list a match came from. Replacements sort first, so they win.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Source {
    Replacement,
    CustomWord,
}

/// Why the exact tier changed a span.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChangeKind {
    /// A Custom Word, matched by fold.
    Word,
    /// A replacement that writes a Custom Word (a "sounds like" form).
    Form,
    /// Any other replacement, including a deletion.
    Rule,
    /// The fork's sound tier (`dictionary_sound`): a span that sounds like
    /// a Custom Word. The exact tier itself never reports it.
    Sound,
}

/// One change [`Replacer::apply_traced`] made, in byte offsets of its output.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AppliedSpan {
    pub start: usize,
    pub end: usize,
    /// The words as they were, trimmed.
    pub heard: String,
    /// The words as written; empty for a deletion.
    pub wrote: String,
    pub kind: ChangeKind,
}

/// One claimed span: which list, which entry, and any `s` it carries.
struct Hit {
    source: Source,
    index: usize,
    suffix: Option<char>,
}

/// The compiled exact tier: Custom Words by fold, and word replacements.
#[derive(Default)]
pub struct Replacer {
    terms: Vec<Term>,
    term_matcher: Option<AhoCorasick>,
    rules: Vec<Rule>,
    rule_matcher: Option<AhoCorasick>,
}

impl Replacer {
    pub fn new<'a>(
        custom_words: impl IntoIterator<Item = &'a str>,
        replacements: impl IntoIterator<Item = ReplacementRule<'a>>,
    ) -> Self {
        let (terms, term_keys): (Vec<_>, Vec<_>) =
            custom_words.into_iter().filter_map(Term::new).unzip();
        let rules: Vec<Rule> = replacements
            .into_iter()
            .filter(|rule| !rule.from.trim().is_empty())
            .map(|rule| {
                let from = rule.from.trim();
                Rule {
                    from: from.to_string(),
                    to: rule.to.to_string(),
                    language: rule
                        .language
                        .map(language_key)
                        .filter(|code| !code.is_empty()),
                    match_case: rule.match_case,
                    len: from.chars().count(),
                }
            })
            .collect();
        let build = |patterns: Vec<String>| {
            if patterns.is_empty() {
                return None;
            }
            AhoCorasick::new(patterns)
                .inspect_err(|e| log::warn!("Word corrections could not be compiled: {e}"))
                .ok()
        };
        let term_matcher = build(term_keys);
        let rule_matcher = build(rules.iter().map(|rule| rule.from.to_lowercase()).collect());
        Self {
            terms,
            term_matcher,
            rules,
            rule_matcher,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.term_matcher.is_none() && self.rule_matcher.is_none()
    }

    /// True when some replacement applies in one language only, so the
    /// utterance's language can change the outcome.
    pub fn has_language_rules(&self) -> bool {
        self.rules.iter().any(|rule| rule.language.is_some())
    }

    /// Applies every Custom Word and the replacements for `language`. An
    /// unknown language (`None`) applies every replacement.
    pub fn apply(&self, text: &str, language: Option<&str>) -> String {
        self.apply_and_report(text, language).0
    }

    /// [`Replacer::apply`], also returning where each change landed in the
    /// output. A span that writes the text as it was is not a change and is
    /// left out. A deletion is an empty span where the words were.
    pub fn apply_traced(&self, text: &str, language: Option<&str>) -> (String, Vec<AppliedSpan>) {
        let mut spans = Vec::new();
        let out = self.apply_inner(text, language, &mut Vec::new(), Some(&mut spans));
        (out, spans)
    }

    /// [`Replacer::apply`], also naming each replacement that fired, as
    /// `(from, to)`, once per firing. Custom Words are not reported.
    pub fn apply_and_report(
        &self,
        text: &str,
        language: Option<&str>,
    ) -> (String, Vec<(String, String)>) {
        let mut fired = Vec::new();
        let out = self.apply_inner(text, language, &mut fired, None);
        let applied = fired
            .into_iter()
            .map(|index| {
                let rule = &self.rules[index];
                (rule.from.clone(), rule.to.clone())
            })
            .collect();
        (out, applied)
    }

    /// [`Replacer::apply_and_report`], also returning what each change
    /// wrote, once per change, Custom Words included. A deletion writes "".
    /// The rules are what usage counts; the writes are the "words fixed".
    pub fn apply_and_report_fixes(
        &self,
        text: &str,
        language: Option<&str>,
    ) -> (String, Vec<(String, String)>, Vec<String>) {
        let mut fired = Vec::new();
        let mut spans = Vec::new();
        let out = self.apply_inner(text, language, &mut fired, Some(&mut spans));
        let applied = fired
            .into_iter()
            .map(|index| {
                let rule = &self.rules[index];
                (rule.from.clone(), rule.to.clone())
            })
            .collect();
        let fixes = spans.into_iter().map(|span| span.wrote).collect();
        (out, applied, fixes)
    }

    fn apply_inner(
        &self,
        text: &str,
        language: Option<&str>,
        fired: &mut Vec<usize>,
        spans: Option<&mut Vec<AppliedSpan>>,
    ) -> String {
        if self.is_empty() || text.is_empty() || text.len() > MAX_TRANSCRIPT_BYTES {
            return text.to_string();
        }
        let language = language.map(language_key);
        let mut hits = Vec::new();
        let mut candidates = Vec::new();
        let ok = self.rule_candidates(text, language.as_deref(), &mut hits, &mut candidates)
            && self.term_candidates(text, &mut hits, &mut candidates);
        if !ok {
            log::warn!("Word corrections skipped: too many overlapping matches");
            return text.to_string();
        }
        let claims = claim(candidates);
        let render = |id: usize, start: usize, end: usize, fired: &mut Vec<usize>| {
            let hit = &hits[id];
            let sentence_start = at_sentence_start(text, start);
            match hit.source {
                Source::Replacement => {
                    fired.push(hit.index);
                    let to = &self.rules[hit.index].to;
                    if to.trim().is_empty() {
                        // Deleted, with any carried `s`.
                        return String::new();
                    }
                    let mut out = sentence_cased(to, sentence_start);
                    out.extend(hit.suffix);
                    out
                }
                Source::CustomWord => {
                    let canonical = &self.terms[hit.index].canonical;
                    if &text[start..end] == canonical {
                        canonical.clone()
                    } else {
                        sentence_cased(canonical, sentence_start)
                    }
                }
            }
        };
        let Some(spans) = spans else {
            return splice(text, &claims, |id, start, end| {
                render(id, start, end, fired)
            });
        };
        // The same splice, also noting where each change lands.
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0;
        for (&start, &(end, id)) in &claims {
            out.push_str(&text[cursor..start]);
            let written = render(id, start, end, fired);
            let heard = &text[start..end];
            if written != heard {
                let at = out.len();
                out.push_str(&written);
                spans.push(AppliedSpan {
                    start: at,
                    end: out.len(),
                    heard: heard.trim().to_string(),
                    wrote: written,
                    kind: self.kind_of(&hits[id]),
                });
            } else {
                out.push_str(&written);
            }
            cursor = end;
        }
        out.push_str(&text[cursor..]);
        out
    }

    /// What kind of change a hit made, for [`Replacer::apply_traced`].
    fn kind_of(&self, hit: &Hit) -> ChangeKind {
        match hit.source {
            Source::CustomWord => ChangeKind::Word,
            Source::Replacement => {
                let to = fold_key(&self.rules[hit.index].to);
                let writes_a_term =
                    !to.is_empty() && self.terms.iter().any(|t| fold_key(&t.canonical) == to);
                if writes_a_term {
                    ChangeKind::Form
                } else {
                    ChangeKind::Rule
                }
            }
        }
    }

    fn rule_candidates(
        &self,
        text: &str,
        language: Option<&str>,
        hits: &mut Vec<Hit>,
        candidates: &mut Vec<Candidate<(Source, std::cmp::Reverse<usize>, usize)>>,
    ) -> bool {
        let Some(matcher) = &self.rule_matcher else {
            return true;
        };
        let folded = FoldedText::new(text);
        scan(
            matcher,
            &folded.lower,
            self.rules.len(),
            false,
            |index, s, e| {
                let rule = &self.rules[index];
                if let (Some(only), Some(spoken)) = (&rule.language, language) {
                    if only != spoken {
                        return;
                    }
                }
                let start = folded.orig_start(s);
                let mut end = folded.orig_end(e, text);
                if rule.match_case && text[start..end] != rule.from {
                    return;
                }
                if !start_boundary_ok(text, start, &rule.from) {
                    return;
                }
                let mut suffix = None;
                if !end_boundary_ok(text, end, &rule.from) {
                    // Carry a plural or verb `s` past the end of a word.
                    let mut rest = text[end..].chars();
                    match (rest.next(), rest.next()) {
                        (Some(s @ ('s' | 'S')), next)
                            if rule.from.chars().last().is_some_and(char::is_alphabetic)
                                && !next.is_some_and(is_word_char) =>
                        {
                            suffix = Some(s);
                            end += 1;
                        }
                        _ => return,
                    }
                }
                let (start, end) = if rule.to.trim().is_empty() {
                    deletion_span(text, start, end)
                } else {
                    (start, end)
                };
                candidates.push(Candidate {
                    rank: (Source::Replacement, std::cmp::Reverse(rule.len), index),
                    start,
                    end,
                    id: hits.len(),
                });
                hits.push(Hit {
                    source: Source::Replacement,
                    index,
                    suffix,
                });
            },
        )
    }

    fn term_candidates(
        &self,
        text: &str,
        hits: &mut Vec<Hit>,
        candidates: &mut Vec<Candidate<(Source, std::cmp::Reverse<usize>, usize)>>,
    ) -> bool {
        let Some(matcher) = &self.term_matcher else {
            return true;
        };
        // The text's words, folded and glued together, so a term matches
        // whatever spaces or connectors the text put between its pieces.
        let runs = word_runs(text);
        let mut glued = String::with_capacity(text.len());
        let mut piece_starts = Vec::with_capacity(runs.len());
        let mut piece_ends = Vec::with_capacity(runs.len());
        for &(s, e) in &runs {
            piece_starts.push(glued.len());
            glued.push_str(&fold(&text[s..e]));
            piece_ends.push(glued.len());
        }
        scan(matcher, &glued, self.terms.len(), false, |index, s, e| {
            // Whole pieces only: never part of a word.
            let (Ok(first), Ok(last)) =
                (piece_starts.binary_search(&s), piece_ends.binary_search(&e))
            else {
                return;
            };
            if last < first {
                return;
            }
            let term = &self.terms[index];
            let pieces = last - first + 1;
            if pieces > term.pieces && !term.may_join {
                return;
            }
            let joined = (first..last).all(|i| joins_a_term(&text[runs[i].1..runs[i + 1].0]));
            if !joined {
                return;
            }
            if heard_as_ordinary_word(&text[runs[first].0..runs[last].1], &term.canonical) {
                return;
            }
            candidates.push(Candidate {
                rank: (Source::CustomWord, std::cmp::Reverse(e - s), index),
                start: runs[first].0,
                end: runs[last].1,
                id: hits.len(),
            });
            hits.push(Hit {
                source: Source::CustomWord,
                index,
                suffix: None,
            });
        })
    }
}

/// True when the model wrote a plain name as an ordinary lowercase word:
/// "cerritos" (small hills) for "Cerritos", "tomas" (you take) for "Tomás".
/// A model capitalizes a name it recognizes, so lowercase is a sign it heard
/// the ordinary word, and capitalizing it would be a wrong change. Terms
/// with inner capitals or digits ("WorkOS", "UX/UI", "5G") still match.
pub(crate) fn heard_as_ordinary_word(heard: &str, canonical: &str) -> bool {
    let mut chars = canonical.chars();
    let plain_name = chars.next().is_some_and(char::is_uppercase)
        && chars.all(|c| c.is_alphabetic() && !c.is_uppercase());
    plain_name
        && heard
            .chars()
            .all(|c| c.is_alphabetic() && !c.is_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn rule<'a>(from: &'a str, to: &'a str) -> ReplacementRule<'a> {
        ReplacementRule {
            from,
            to,
            language: None,
            match_case: false,
        }
    }

    fn rules(pairs: &[(&str, &str)]) -> Replacer {
        Replacer::new([], pairs.iter().map(|(from, to)| rule(from, to)))
    }

    fn words(terms: &[&str]) -> Replacer {
        Replacer::new(terms.iter().copied(), [])
    }

    fn fix(replacer: &Replacer, text: &str) -> String {
        replacer.apply(text, None)
    }

    // ---------------- replacements (ported from the Dictionary) -------------

    #[test]
    fn replaces_case_insensitively() {
        let r = rules(&[("Maine", "main")]);
        assert_eq!(
            fix(&r, "I pushed to maine yesterday"),
            "I pushed to main yesterday"
        );
        assert_eq!(
            fix(&r, "I pushed to Maine yesterday"),
            "I pushed to main yesterday"
        );
    }

    #[test]
    fn keeps_brand_casing_at_sentence_start() {
        assert_eq!(
            fix(&rules(&[("iphone", "iPhone")]), "iphone is great."),
            "iPhone is great."
        );
        assert_eq!(
            fix(&rules(&[("mac os", "macOS")]), "mac os updated itself."),
            "macOS updated itself."
        );
    }

    #[test]
    fn capitalizes_a_lowercase_replacement_at_sentence_start() {
        let r = rules(&[("Maine", "main")]);
        assert_eq!(fix(&r, "Maine is the branch."), "Main is the branch.");
        assert_eq!(
            fix(&r, "Push it. Maine has the fix."),
            "Push it. Main has the fix."
        );
        assert_eq!(fix(&r, "first line\nMaine again"), "first line\nMain again");
    }

    #[test]
    fn word_boundaries_hold_for_alphanumeric_edges() {
        let r = rules(&[("main", "Maine")]);
        assert_eq!(fix(&r, "the mainland remains"), "the mainland remains");
        assert_eq!(fix(&r, "domain names"), "domain names");
    }

    #[test]
    fn non_alphanumeric_edges_need_no_boundary() {
        assert_eq!(
            fix(&rules(&[("C++", "C++23")]), "I write C++ daily"),
            "I write C++23 daily"
        );
        assert_eq!(
            fix(&rules(&[(".net", ".NET")]), "the .net runtime"),
            "the .NET runtime"
        );
    }

    #[test]
    fn longest_match_wins_and_nothing_cascades() {
        let r = rules(&[("new", "New"), ("new hampshire", "New Hampshire")]);
        assert_eq!(fix(&r, "moved to new hampshire"), "moved to New Hampshire");
        let r = rules(&[("aa", "aaa")]);
        assert_eq!(fix(&r, "aa aa"), "Aaa aaa");
        assert_eq!(fix(&r, "x aa aa"), "x aaa aaa");
        // Replacement output is never matched again.
        let r = rules(&[("deploy", "releases"), ("releases", "ships")]);
        assert_eq!(fix(&r, "x deploy releases"), "x releases ships");
    }

    #[test]
    fn inserts_replacements_literally() {
        assert_eq!(
            fix(
                &rules(&[("price", "$1 (raw $ and \\ kept)")]),
                "the price is right"
            ),
            "the $1 (raw $ and \\ kept) is right"
        );
    }

    #[test]
    fn whitespace_and_punctuation_survive() {
        let r = rules(&[("maine", "main")]);
        assert_eq!(
            fix(&r, "para one maine\n\npara  two   maine"),
            "para one main\n\npara  two   main"
        );
        assert_eq!(
            fix(&r, "push to maine, then rest"),
            "push to main, then rest"
        );
        assert_eq!(fix(&r, "(maine)"), "(main)");
    }

    #[test]
    fn multiword_and_unicode_phrases_match() {
        assert_eq!(
            fix(
                &rules(&[("char gebee", "ChargeBee")]),
                "we use char gebee here"
            ),
            "we use ChargeBee here"
        );
        let r = rules(&[("café", "Café Prüm")]);
        assert_eq!(
            fix(&r, "meet at café tomorrow"),
            "meet at Café Prüm tomorrow"
        );
        assert_eq!(fix(&r, "übung im café"), "übung im Café Prüm");
    }

    #[test]
    fn empty_inputs_are_identity() {
        assert_eq!(fix(&rules(&[("a", "b")]), ""), "");
        assert_eq!(fix(&rules(&[]), "text"), "text");
        assert_eq!(fix(&rules(&[("   ", "x")]), "text"), "text");
        assert!(Replacer::default().is_empty());
    }

    #[test]
    fn dense_repetition_resolves_longest_first() {
        let r = rules(&[("aa aa", "long"), ("aa", "short"), ("aaa", "wide")]);
        assert_eq!(fix(&r, "x aa aa aaa aa"), "x long wide short");
    }

    #[test]
    fn pathological_input_skips_the_pass_without_partial_edits() {
        let r = rules(&[("a", "b")]);
        let oversized = "a ".repeat(MAX_TRANSCRIPT_BYTES / 2 + 1);
        assert_eq!(fix(&r, &oversized), oversized);
        // Raw matches rejected by boundaries count toward the budget too.
        let too_many = "a".repeat(MAX_MATCHES + 1);
        assert_eq!(fix(&r, &too_many), too_many);
        let dense = "a ".repeat(MAX_MATCHES + 1);
        assert_eq!(fix(&r, &dense), dense);
    }

    // ------------------------ replacement rules ----------------------------

    #[test]
    fn a_trailing_s_or_possessive_is_carried() {
        let r = rules(&[("catapult", "Katapult")]);
        assert_eq!(
            fix(&r, "Catapult's release and two catapults."),
            "Katapult's release and two Katapults."
        );
        assert_eq!(fix(&r, "catapult’s"), "Katapult’s");
        // Only one `s`, and only at the end of a word.
        assert_eq!(fix(&r, "catapultss catapulted"), "catapultss catapulted");
    }

    #[test]
    fn an_empty_replacement_deletes_the_words_and_one_space() {
        let r = rules(&[("basically", ""), ("you know", " ")]);
        assert_eq!(fix(&r, "it is basically done"), "it is done");
        assert_eq!(fix(&r, "done basically."), "done.");
        assert_eq!(fix(&r, "Basically it works"), "it works");
        assert_eq!(fix(&r, "it is you know fine"), "it is fine");
        // Only spaces collapse; punctuation around the words stays.
        assert_eq!(fix(&r, "it is, you know, fine"), "it is,, fine");
        assert_eq!(fix(&r, "basically"), "");
        // Whole words only, and a carried `s` goes with the word.
        assert_eq!(fix(&r, "basicallyness stays"), "basicallyness stays");
        assert_eq!(fix(&r, "two basicallys here"), "two here");
    }

    #[test]
    fn a_blank_from_matches_nothing() {
        let r = rules(&[("", "x"), ("   ", "y"), ("\t", "z")]);
        assert!(r.is_empty());
        assert_eq!(fix(&r, "a b\tc"), "a b\tc");
    }

    #[test]
    fn apply_and_report_names_each_rule_that_fired() {
        let r = Replacer::new(
            ["Katapult"],
            [rule("catapult", "Katapult"), rule("Verselle", "Vercel")],
        );
        let (out, applied) = r.apply_and_report("catapult and Catapult on Katapult", None);
        assert_eq!(out, "Katapult and Katapult on Katapult");
        assert_eq!(
            applied,
            vec![
                ("catapult".to_string(), "Katapult".to_string()),
                ("catapult".to_string(), "Katapult".to_string()),
            ],
            "a Custom Word fold is no rule"
        );
    }

    #[test]
    fn apply_and_report_fixes_counts_custom_words_too() {
        let r = Replacer::new(["WorkOS"], [rule("catapult", "Katapult"), rule("um", "")]);
        let text = "catapult um moved to work os, then WorkOS";
        let (out, applied, fixes) = r.apply_and_report_fixes(text, None);
        assert_eq!(out, r.apply(text, None));
        assert_eq!(applied.len(), 2, "the two rules, not the Custom Word");
        // The rule, the deletion, and the Custom Word; "WorkOS" as written
        // is no change.
        assert_eq!(fixes.len(), 3, "{fixes:?}");
        assert!(fixes.contains(&"WorkOS".to_string()), "{fixes:?}");
        assert_eq!(fixes.iter().filter(|w| w.is_empty()).count(), 1);
    }

    #[test]
    fn match_case_rules_leave_other_casings_alone() {
        let r = Replacer::new(
            [],
            [ReplacementRule {
                from: "Bloomer",
                to: "Blumer",
                language: Some("en"),
                match_case: true,
            }],
        );
        assert_eq!(fix(&r, "She is a late bloomer."), "She is a late bloomer.");
        assert_eq!(fix(&r, "Ask Bloomer about it."), "Ask Blumer about it.");
        assert_eq!(fix(&r, "BLOOMER"), "BLOOMER");
    }

    #[test]
    fn language_rules_apply_only_in_their_language() {
        let r = Replacer::new(
            [],
            [
                ReplacementRule {
                    from: "con",
                    to: "Kahn",
                    language: Some("en"),
                    match_case: false,
                },
                rule("cloud code", "Claude Code"),
            ],
        );
        assert!(r.has_language_rules());
        assert_eq!(
            r.apply("call con about cloud code", Some("en")),
            "call Kahn about Claude Code"
        );
        // Region subtags and case do not matter.
        assert_eq!(r.apply("call con today", Some("EN-us")), "call Kahn today");
        assert_eq!(
            r.apply("voy con María a cloud code", Some("es")),
            "voy con María a Claude Code"
        );
        // Unknown language: every rule applies.
        assert_eq!(r.apply("call con", None), "call Kahn");
        assert!(!rules(&[("a", "b")]).has_language_rules());
    }

    #[test]
    fn spanish_rules_apply_with_accents_and_punctuation() {
        let r = Replacer::new(
            [],
            [
                ReplacementRule {
                    from: "cerritos",
                    to: "Cerritos",
                    language: Some("es"),
                    match_case: false,
                },
                rule("Pereda", "Pereira"),
            ],
        );
        assert_eq!(
            r.apply("¿Vamos a cerritos con Pereda?", Some("es")),
            "¿Vamos a Cerritos con Pereira?"
        );
        // An English utterance keeps the Spanish-only rule off.
        assert_eq!(
            r.apply("the cerritos with Pereda", Some("en")),
            "the cerritos with Pereira"
        );
    }

    // --------------------------- Custom Words -------------------------------

    #[test]
    fn custom_words_fix_case_accents_spaces_and_punctuation() {
        let r = words(&["WorkOS", "Medellín", "UX/UI", "Claude Design", "Cerritos"]);
        assert_eq!(
            fix(&r, "we moved auth to work os last week"),
            "we moved auth to WorkOS last week"
        );
        assert_eq!(fix(&r, "we use workos"), "we use WorkOS");
        assert_eq!(fix(&r, "Vivo en Medellin."), "Vivo en Medellín.");
        assert_eq!(fix(&r, "Vivo en MEDELLIN."), "Vivo en Medellín.");
        assert_eq!(fix(&r, "the uxui team"), "the UX/UI team");
        assert_eq!(fix(&r, "the ux ui team"), "the UX/UI team");
        assert_eq!(fix(&r, "the ux-ui team"), "the UX/UI team");
        assert_eq!(fix(&r, "open claude design now"), "open Claude Design now");
        assert_eq!(fix(&r, "en Cerritos hay sol"), "en Cerritos hay sol");
        // Already right: untouched.
        assert_eq!(fix(&r, "WorkOS and UX/UI"), "WorkOS and UX/UI");
    }

    #[test]
    fn a_plain_name_heard_as_a_lowercase_word_stays_as_said() {
        let r = words(&["Cerritos", "Tomás", "Medellín", "WorkOS", "UX/UI"]);
        // Ordinary words that fold to a name: the model wrote them lowercase.
        assert_eq!(fix(&r, "subimos a los cerritos"), "subimos a los cerritos");
        assert_eq!(fix(&r, "si tomas el bus"), "si tomas el bus");
        assert_eq!(fix(&r, "vivo en medellin"), "vivo en medellin");
        // Capitalized by the model: a name, so the accent is fixed.
        assert_eq!(fix(&r, "hola Tomas"), "hola Tomás");
        // Inner capitals mark a term, not a word: still fixed.
        assert_eq!(fix(&r, "we use workos"), "we use WorkOS");
        assert_eq!(fix(&r, "the uxui team"), "the UX/UI team");
    }

    #[test]
    fn custom_words_keep_a_possessive() {
        let r = words(&["Medellín", "WorkOS"]);
        assert_eq!(fix(&r, "Medellin's weather"), "Medellín's weather");
        assert_eq!(fix(&r, "work os's docs"), "WorkOS's docs");
    }

    #[test]
    fn custom_words_never_rewrite_part_of_a_word_or_a_lookalike() {
        let r = words(&["Katapult", "Blumer", "Vercel", "WorkOS"]);
        for text in [
            // Lookalikes are fuzzy correction's or a replacement's job.
            "she is a late bloomer",
            "a catapult launches rocks",
            "deployed on versal",
            // Part of a longer word.
            "workosity and reworkos",
            // Pieces across a sentence break or a comma.
            "we work. Os is next",
            "at work, os updates",
            "at work\nos updates",
        ] {
            assert_eq!(fix(&r, text), text, "{text}");
        }
    }

    #[test]
    fn split_pieces_join_only_for_terms_spelled_as_joined() {
        // "Into" carries no sign of being two pieces, so "in to" stays.
        let r = words(&["Into", "GitHub", "5G"]);
        assert_eq!(fix(&r, "log in to the site"), "log in to the site");
        assert_eq!(fix(&r, "push to git hub"), "push to GitHub");
        assert_eq!(fix(&r, "a 5 g phone"), "a 5G phone");
    }

    #[test]
    fn a_term_found_inside_a_word_still_matches_where_it_is_whole() {
        // "aba" first appears across the pieces "ab|aba"; the whole piece
        // after it must still match.
        let r = words(&["AbA"]);
        assert_eq!(fix(&r, "ab aba"), "ab AbA");
    }

    #[test]
    fn one_letter_terms_are_ignored() {
        let r = words(&["C++", "X"]);
        assert!(r.is_empty());
        assert_eq!(fix(&r, "c and x"), "c and x");
    }

    #[test]
    fn a_lowercase_custom_word_is_capitalized_only_at_a_sentence_start() {
        let r = words(&["kubectl"]);
        assert_eq!(
            fix(&r, "Kubectl is set. run KUBECTL"),
            "Kubectl is set. run kubectl"
        );
    }

    #[test]
    fn a_replacement_beats_a_custom_word_on_the_same_span() {
        let r = Replacer::new(["Maine"], [rule("Maine", "main")]);
        assert_eq!(fix(&r, "merge to maine"), "merge to main");
        // Longest first among custom words.
        let r = words(&["Claude", "Claude Design"]);
        assert_eq!(
            fix(&r, "Claude design and Claude"),
            "Claude Design and Claude"
        );
    }

    #[test]
    fn learned_forms_and_custom_words_together() {
        let r = Replacer::new(
            ["Katapult", "Vercel", "Claude Design", "UX/UI", "Omarchy"],
            [
                rule("catapult", "Katapult"),
                rule("Verselle", "Vercel"),
                rule("claw design", "Claude Design"),
                rule("Omar key", "Omarchy"),
                ReplacementRule {
                    from: "Bloomer",
                    to: "Blumer",
                    language: None,
                    match_case: true,
                },
            ],
        );
        assert_eq!(
            fix(
                &r,
                "Catapult's site runs on verselle. Open claw design, ask Bloomer, \
                 install omar key and the uxui kit. A late bloomer."
            ),
            "Katapult's site runs on Vercel. Open Claude Design, ask Blumer, \
             install Omarchy and the UX/UI kit. A late bloomer."
        );
    }

    /// Each traced change as `(written span, heard, wrote, kind)`.
    fn traced(r: &Replacer, text: &str) -> (String, Vec<(String, String, String, ChangeKind)>) {
        let (out, spans) = r.apply_traced(text, None);
        let rows = spans
            .into_iter()
            .map(|s| (out[s.start..s.end].to_string(), s.heard, s.wrote, s.kind))
            .collect();
        (out, rows)
    }

    #[test]
    fn apply_traced_writes_what_apply_writes() {
        let r = Replacer::new(
            ["Katapult", "WorkOS"],
            [rule("catapult", "Katapult"), rule("basically", "")],
        );
        for text in [
            "Catapult's site uses work os, basically.",
            "it is basically done",
            "nothing to change here",
            "",
        ] {
            assert_eq!(r.apply_traced(text, None).0, fix(&r, text), "{text}");
        }
    }

    #[test]
    fn apply_traced_reports_spans_in_the_output() {
        let r = Replacer::new(
            ["Katapult", "Claude Design", "WorkOS"],
            [
                rule("catapult", "Katapult"),
                rule("claw design", "Claude Design"),
                rule("Maine", "main"),
            ],
        );
        let (out, rows) = traced(
            &r,
            "the catapult team opened claw design on work os in maine",
        );
        assert_eq!(
            out,
            "the Katapult team opened Claude Design on WorkOS in main"
        );
        assert_eq!(
            rows,
            vec![
                (
                    "Katapult".into(),
                    "catapult".into(),
                    "Katapult".into(),
                    ChangeKind::Form
                ),
                (
                    "Claude Design".into(),
                    "claw design".into(),
                    "Claude Design".into(),
                    ChangeKind::Form
                ),
                (
                    "WorkOS".into(),
                    "work os".into(),
                    "WorkOS".into(),
                    ChangeKind::Word
                ),
                (
                    "main".into(),
                    "maine".into(),
                    "main".into(),
                    ChangeKind::Rule
                ),
            ]
        );
    }

    #[test]
    fn apply_traced_carries_a_suffix_and_keeps_a_possessive_outside() {
        let r = Replacer::new(["Katapult"], [rule("catapult", "Katapult")]);
        let (out, rows) = traced(&r, "two catapults and the catapult's logo");
        assert_eq!(out, "two Katapults and the Katapult's logo");
        assert_eq!(rows[0].0, "Katapults");
        assert_eq!(rows[0].1, "catapults");
        // The possessive stays in the text, outside the span.
        assert_eq!(rows[1].0, "Katapult");
        assert_eq!(rows[1].1, "catapult");
    }

    #[test]
    fn apply_traced_leaves_out_a_word_already_right() {
        let r = words(&["Katapult"]);
        let (out, rows) = traced(&r, "Katapult and KATAPULT");
        assert_eq!(out, "Katapult and Katapult");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "KATAPULT");
    }

    #[test]
    fn apply_traced_marks_a_deletion_as_an_empty_span() {
        let r = rules(&[("basically", "")]);
        let (out, spans) = r.apply_traced("it is basically done", None);
        assert_eq!(out, "it is done");
        assert_eq!(spans.len(), 1);
        let span = &spans[0];
        assert_eq!((span.start, span.end), (6, 6));
        assert_eq!(span.heard, "basically");
        assert_eq!(span.wrote, "");
        assert_eq!(span.kind, ChangeKind::Rule);
    }

    #[test]
    fn apply_traced_offsets_count_bytes_of_multibyte_text() {
        let r = words(&["Medellín"]);
        let (out, spans) = r.apply_traced("café en Medellin", None);
        assert_eq!(out, "café en Medellín");
        assert_eq!(&out[spans[0].start..spans[0].end], "Medellín");
    }

    #[test]
    #[ignore = "optimized performance measurement; run with --release --ignored --nocapture"]
    fn performance_budget() {
        let sample = [
            "the",
            "release",
            "is",
            "ready",
            "uniqueword42",
            "work",
            "os",
        ]
        .iter()
        .cycle()
        .take(1000)
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
        for size in [100, 1000, 10_000] {
            let froms: Vec<_> = (0..size).map(|i| format!("uniqueword{i}")).collect();
            let tos: Vec<_> = (0..size).map(|i| format!("Fixed{i}")).collect();
            let terms: Vec<_> = (0..size).map(|i| format!("Term{i}OS")).collect();
            let build_start = Instant::now();
            let r = Replacer::new(
                terms.iter().map(String::as_str),
                froms.iter().zip(&tos).map(|(f, t)| rule(f, t)),
            );
            let build = build_start.elapsed();
            let mut samples = Vec::new();
            for _ in 0..51 {
                let start = Instant::now();
                let out = std::hint::black_box(r.apply(std::hint::black_box(&sample), None));
                samples.push(start.elapsed());
                assert!(out.contains("Fixed42"));
            }
            samples.sort();
            let median = samples[25];
            println!(
                "{size} rules + {size} words, 1000 words of text: build={build:?}, \
                 apply median={median:?}, p95={:?}",
                samples[48]
            );
            if size == 1000 {
                assert!(median < Duration::from_millis(1), "{median:?}");
            }
        }
    }
}
