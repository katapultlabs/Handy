//! The sound tier of word correction: spans of the model's text that sound
//! like one of the person's Custom Words, and are not an ordinary word in
//! any spoken language, are written as that word, once the person has
//! taught the tier that word.
//!
//! The model writes a word it has never heard in many ways: one name came
//! back as "JNE", "JNR", and "JNER" in three dictations. An exact rule fixes
//! only the spelling it was taught. This tier compares sounds instead:
//!
//! - **Keys.** A word becomes a string of sound classes, by English rules
//!   ([`key_en`]) and by Spanish rules ([`key_es`]). Both use one alphabet
//!   (below), so a reading in one language can be compared with a reading in
//!   the other. Classes merge where the model confuses English and Spanish
//!   sounds: English J and soft G (/dʒ/) share `Y` with Spanish Y and LL
//!   (/ʝ/); Spanish J and soft G share `H` with English H.
//! - **Readings.** A span gets one key per spoken language. A letter clump
//!   ("JNE", "JFr") is also read as its spelled letter names in each
//!   language ("jay ef ee", "jota efe e"), since that is how the model got
//!   there. A term is read in each language too, and so is every form the
//!   person taught for it (a rule's `from`, a heard form in the store).
//! - **Score.** The best normalized edit similarity between a span's keys
//!   and a term's keys. The first sound must agree.
//!
//! Safety comes before recall (a wrong change costs more than a miss):
//!
//! - **Evidence.** The tier writes a term only after the person fixed a
//!   heard form to it: the `from` of a rule to the term, or a form the
//!   store marks as taught ([`SoundForm::evidence`]). A Custom Word with no
//!   evidence is never written by sound.
//! - **Spans.** A span may change only when none of its words is a stop
//!   word, a Custom Word (or its plural), or a rule's side, and when each
//!   word is a letter clump ("JNE", never a sayable acronym like "REST"), a
//!   token no language can say ("jfer"; digraphs count as one sound, so
//!   "months" is sayable), or the whole span is a form the person taught.
//!   Abbreviations ("Dr", "Sra") and plural acronyms ("PRs") are words. A
//!   span has as many words as the term, so no neighbour is deleted and no
//!   word is added.
//! - **Spelled letters.** A clump's letter-name reading ("jay ef ee") is
//!   compared only with a term the person taught from letters that spell
//!   like it.
//! - **Language.** When the dictation's language is known, spans and terms
//!   are read in that language only.
//! - **Names.** A capitalized, pronounceable word mid-sentence ("Jeiner")
//!   may change only for a term the model has written as a non-word, on a
//!   stricter score, when it also sounds like that non-word and keeps the
//!   term's vowels: "Sarah", "Sierra", and "Syria" stay for "Sara".
//!
//! [`is_known_word`] is the hook for a lexicon (a later phase); it knows
//! nothing yet, and a short built-in list covers common acronyms.
//!
//! Each term has its own threshold, kept in `dictionary.db` (see
//! `dictionary_store`): it starts at [`START_THRESHOLD`], rises when the
//! person reverts a change (and that surface never matches again, whatever
//! its score), falls by [`MISS_STEP`] toward [`FLOOR`] when the person
//! fixes a span the tier scored just below it, and drifts down a little
//! with each change the person kept.
//!
//! Alphabet: `V` a vowel run, `P` p, `B` b and v, `T` t, d, th, `K` k, hard
//! c, q, `G` hard g, `S` s, z, soft c, `F` f, ph, `H` h (English) and j, soft
//! g (Spanish), `Y` y and ll (Spanish) and j, soft g, dg (English), `X` sh,
//! ch, `M`, `N` n, ñ, `L`, `R`, `W`.

use crate::audio_toolkit::replacements::{
    at_sentence_start, capitalize_first, fold_key, is_word_char, language_key, AppliedSpan,
    ChangeKind,
};
use crate::settings::AppSettings;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// A new term's threshold: conservative.
pub const START_THRESHOLD: f32 = 0.80;
/// The lowest a missed correction can bring a threshold.
pub const FLOOR: f32 = 0.72;
/// The highest reverts can push a threshold. A term at the ceiling stops
/// matching by sound; only its exact taught forms still change.
pub const CEILING: f32 = 1.0;
/// How much one revert raises a threshold.
pub const UNDO_STEP: f32 = 0.05;
/// How much one missed correction lowers a threshold.
pub const MISS_STEP: f32 = 0.02;
/// How much one kept change lowers a threshold.
pub const ACCEPT_STEP: f32 = 0.005;
/// Kept changes alone never bring a threshold below this.
pub const ACCEPT_FLOOR: f32 = 0.76;
/// A capitalized, pronounceable word needs this much more than the
/// threshold, and at least [`NAME_MIN`].
pub const NAME_MARGIN: f32 = 0.10;
pub const NAME_MIN: f32 = 0.90;
/// Two terms scoring this close on one span: too ambiguous to change.
const AMBIGUITY_MARGIN: f32 = 0.05;
/// A key needs this many sound classes to be compared.
const MIN_KEY: usize = 3;
/// The longest span compared, in words.
const MAX_WINDOW: usize = 3;
/// Skip the pass for very long texts, as the exact tier does.
const MAX_TEXT_BYTES: usize = 128 * 1024;

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// Lowercase ASCII letters of `word`, accents removed; other characters
/// dropped. Spanish keeps ñ apart first (see [`key_es`]).
fn ascii_letters(word: &str) -> Vec<u8> {
    word.nfd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .filter(char::is_ascii_lowercase)
        .map(|c| c as u8)
        .collect()
}

fn is_vowel(c: u8) -> bool {
    matches!(c, b'a' | b'e' | b'i' | b'o' | b'u')
}

/// Appends sound classes, merging a class with the same one before it.
#[derive(Default)]
struct KeyBuf(Vec<u8>);

impl KeyBuf {
    fn push(&mut self, class: u8) {
        if self.0.last() != Some(&class) {
            self.0.push(class);
        }
    }

    fn extend(&mut self, key: &[u8]) {
        for &class in key {
            self.push(class);
        }
    }

    fn into_key(self) -> Key {
        self.0
    }
}

/// A string of sound classes (ASCII).
pub type Key = Vec<u8>;

/// The English key of one word: an approximation of how an English reader
/// says it, good enough for names.
pub fn key_en(word: &str) -> Key {
    let w = ascii_letters(word);
    let mut n = w.len();
    // A silent final e: "Blake", "Jose" read in English.
    if n > 3 && w[n - 1] == b'e' && !is_vowel(w[n - 2]) {
        n -= 1;
    }
    let at = |i: usize| if i < n { w[i] } else { 0 };
    let mut out = KeyBuf::default();
    let mut i = 0;
    while i < n {
        let (c, next, next2) = (w[i], at(i + 1), at(i + 2));
        let prev = if i > 0 { w[i - 1] } else { 0 };
        let soft = matches!(next, b'e' | b'i' | b'y');
        let mut step = 1;
        match c {
            b'a' | b'e' | b'i' | b'o' | b'u' => out.push(b'V'),
            b'y' => out.push(if i == 0 && is_vowel(next) { b'Y' } else { b'V' }),
            b'b' => {
                if !(i + 1 == n && prev == b'm') {
                    out.push(b'B');
                }
            }
            b'c' => {
                if next == b'h' {
                    out.push(if next2 == b'r' { b'K' } else { b'X' });
                    step = 2;
                } else if next == b'k' {
                    out.push(b'K');
                    step = 2;
                } else {
                    out.push(if soft { b'S' } else { b'K' });
                }
            }
            b'd' => {
                if next == b'g' && matches!(next2, b'e' | b'i' | b'y') {
                    out.push(b'Y');
                    step = 2;
                } else {
                    out.push(b'T');
                }
            }
            b'f' => out.push(b'F'),
            b'g' => {
                if next == b'h' {
                    if i == 0 {
                        out.push(b'G');
                    }
                    step = 2;
                } else if next == b'n' && (i == 0 || i + 2 >= n) {
                    // "gnome", "sign": silent g.
                } else {
                    out.push(if soft { b'Y' } else { b'G' });
                }
            }
            b'h' => {
                if (i == 0 || is_vowel(prev)) && is_vowel(next) {
                    out.push(b'H');
                }
            }
            b'j' => out.push(b'Y'),
            b'k' => {
                if !(i == 0 && next == b'n') {
                    out.push(b'K');
                }
            }
            b'l' => out.push(b'L'),
            b'm' => out.push(b'M'),
            b'n' => {
                out.push(b'N');
                if next == b'g' && !is_vowel(next2) {
                    step = 2;
                }
            }
            b'p' => {
                if next == b'h' {
                    out.push(b'F');
                    step = 2;
                } else {
                    out.push(b'P');
                }
            }
            b'q' => {
                out.push(b'K');
                if next == b'u' {
                    step = 2;
                }
            }
            b'r' => out.push(b'R'),
            b's' => {
                if next == b'h' {
                    out.push(b'X');
                    step = 2;
                } else if next == b'c' && next2 == b'h' {
                    out.push(b'S');
                    out.push(b'K');
                    step = 3;
                } else {
                    out.push(b'S');
                }
            }
            b't' => {
                if next == b'h' {
                    out.push(b'T');
                    step = 2;
                } else if next == b'c' && next2 == b'h' {
                    out.push(b'X');
                    step = 3;
                } else {
                    out.push(b'T');
                }
            }
            b'v' => out.push(b'B'),
            b'w' => {
                if next == b'h' {
                    out.push(b'W');
                    step = 2;
                } else if next == b'r' {
                    // "write": silent w.
                } else if is_vowel(next) {
                    out.push(b'W');
                } else {
                    out.push(b'V');
                }
            }
            b'x' => {
                if i == 0 {
                    out.push(b'S');
                } else {
                    out.push(b'K');
                    out.push(b'S');
                }
            }
            b'z' => out.push(b'S'),
            _ => {}
        }
        i += step;
    }
    out.into_key()
}

/// The Spanish key of one word, by Colombian Spanish rules (seseo: z and
/// soft c sound as s; yeísmo: ll sounds as y).
pub fn key_es(word: &str) -> Key {
    let lowered: String = word
        .chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ñ' { '\u{1}' } else { c })
        .collect();
    // ñ as "ny", kept apart from accent folding.
    let w: Vec<u8> = lowered
        .nfd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(|c| {
            if c == '\u{1}' {
                vec![b'n', b'y']
            } else if c.is_ascii_lowercase() {
                vec![c as u8]
            } else {
                Vec::new()
            }
        })
        .collect();
    let n = w.len();
    let at = |i: usize| if i < n { w[i] } else { 0 };
    let mut out = KeyBuf::default();
    let mut i = 0;
    while i < n {
        let (c, next, next2) = (w[i], at(i + 1), at(i + 2));
        let soft = matches!(next, b'e' | b'i');
        let mut step = 1;
        match c {
            b'a' | b'e' | b'i' | b'o' | b'u' => out.push(b'V'),
            b'y' => out.push(if is_vowel(next) { b'Y' } else { b'V' }),
            b'b' | b'v' => out.push(b'B'),
            b'w' => out.push(b'W'),
            b'c' => {
                if next == b'h' {
                    out.push(b'X');
                    step = 2;
                } else {
                    out.push(if soft { b'S' } else { b'K' });
                }
            }
            b'd' | b't' => out.push(b'T'),
            b'f' => out.push(b'F'),
            b'g' => {
                if soft {
                    out.push(b'H');
                } else if next == b'u' && matches!(next2, b'e' | b'i') {
                    out.push(b'G');
                    step = 2;
                } else {
                    out.push(b'G');
                }
            }
            b'h' => {
                // Silent, except "hu" before a vowel at the start ("Huila").
                if i == 0 && next == b'u' && is_vowel(next2) {
                    out.push(b'W');
                    step = 2;
                }
            }
            b'j' => out.push(b'H'),
            b'k' => out.push(b'K'),
            b'l' => {
                if next == b'l' {
                    out.push(b'Y');
                    step = 2;
                } else {
                    out.push(b'L');
                }
            }
            b'm' => out.push(b'M'),
            b'n' => out.push(b'N'),
            b'p' => out.push(b'P'),
            b'q' => {
                out.push(b'K');
                if next == b'u' {
                    step = 2;
                }
            }
            b'r' => out.push(b'R'),
            b's' | b'z' => out.push(b'S'),
            b'x' => {
                if i == 0 {
                    out.push(b'S');
                } else {
                    out.push(b'K');
                    out.push(b'S');
                }
            }
            _ => {}
        }
        i += step;
    }
    out.into_key()
}

/// A language the tier has reading rules for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    En,
    Es,
}

impl Lang {
    fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Es => "es",
        }
    }

    fn key(self, word: &str) -> Key {
        match self {
            Self::En => key_en(word),
            Self::Es => key_es(word),
        }
    }

    /// How the letter is named when spelled out.
    fn letter_name(self, letter: char) -> &'static str {
        let en = [
            "ay", "bee", "see", "dee", "ee", "ef", "jee", "aych", "ai", "jay", "kay", "el", "em",
            "en", "oh", "pee", "kyu", "ar", "es", "tee", "yu", "vee", "dubelyu", "eks", "wai",
            "zee",
        ];
        let es = [
            "a", "be", "ce", "de", "e", "efe", "ge", "hache", "i", "jota", "ka", "ele", "eme",
            "ene", "o", "pe", "cu", "erre", "ese", "te", "u", "ve", "doble ve", "equis", "ye",
            "zeta",
        ];
        let lower = letter.to_ascii_lowercase();
        if lower == 'ñ' {
            return if self == Self::Es { "eñe" } else { "en" };
        }
        if !lower.is_ascii_lowercase() {
            return "";
        }
        let index = (lower as u8 - b'a') as usize;
        match self {
            Self::En => en[index],
            Self::Es => es[index],
        }
    }

    /// The key of `token` spelled out letter by letter.
    fn letters_key(self, token: &str) -> Key {
        let mut out = KeyBuf::default();
        for letter in token.chars() {
            out.extend(&self.key(self.letter_name(letter)));
        }
        out.into_key()
    }
}

/// The languages the tier reads in, from `spoken_languages`. Languages it
/// has no rules for read as English, the closest default for Latin script.
pub fn langs_of(spoken: &[String]) -> Vec<Lang> {
    let mut out = Vec::new();
    for code in spoken {
        let lang = match language_key(code).as_str() {
            "es" => Lang::Es,
            _ => Lang::En,
        };
        if !out.contains(&lang) {
            out.push(lang);
        }
    }
    if out.is_empty() {
        out.push(Lang::En);
    }
    out
}

/// Edit distance between two keys.
fn distance(a: &[u8], b: &[u8]) -> usize {
    if a.is_empty() || b.is_empty() {
        return a.len().max(b.len());
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, &ca) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if ca == cb {
                diagonal
            } else {
                1 + diagonal.min(above).min(row[j])
            };
            diagonal = above;
        }
    }
    row[b.len()]
}

/// How alike two keys sound, from 0 to 1. Keys that start with different
/// sounds, or that are too short to tell apart, score 0.
pub fn similarity(a: &[u8], b: &[u8]) -> f32 {
    let longer = a.len().max(b.len());
    if a.len().min(b.len()) < 2 || longer < MIN_KEY || a.first() != b.first() {
        return 0.0;
    }
    1.0 - distance(a, b) as f32 / longer as f32
}

// ---------------------------------------------------------------------------
// What may change
// ---------------------------------------------------------------------------

/// The lexicon hook: whether `token` is a word of `language`. `None` when
/// unknown. Nothing is known yet; a later phase answers from the system
/// spell checker. `Some(true)` keeps a span as it is; `Some(false)` in every
/// spoken language makes it a non-word.
pub fn is_known_word(_token: &str, _language: &str) -> Option<bool> {
    None
}

/// Common acronyms and interjections, standing in for a lexicon: a letter
/// clump or a token without vowels that people do write.
const BUILTIN_WORDS: &[&str] = &[
    "ai", "am", "api", "asap", "atm", "aws", "bbc", "ceo", "cfo", "cia", "cnn", "coo", "cpu",
    "css", "cto", "cv", "dian", "diy", "dna", "eeuu", "eps", "eta", "eu", "faq", "fbi", "fyi",
    "gps", "gpu", "hr", "html", "http", "https", "ia", "id", "iva", "json", "ltda", "nasa", "nit",
    "ok", "ong", "pc", "pdf", "pm", "pr", "qa", "ram", "sas", "sms", "sql", "tv", "ui", "uk", "un",
    "url", "usa", "usb", "ux", "vip", "hmm", "hm", "mm", "mhm", "shh", "psst", "pfft", "tsk",
    "brr", "grr", "zzz", "nth", "pst",
];

/// Two-consonant word starts that English or Spanish allow.
const ONSETS: &[&str] = &[
    "bl", "br", "ch", "cl", "cr", "dj", "dr", "dw", "fl", "fr", "gh", "gl", "gn", "gr", "kh", "kl",
    "kn", "kr", "ll", "ph", "pl", "pr", "ps", "pt", "rh", "sc", "sh", "sk", "sl", "sm", "sn", "sp",
    "sq", "st", "sv", "sw", "th", "tr", "tw", "vl", "wh", "wr", "zh",
];

/// What a single token of the model's text is, for the tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    /// 2 to 5 letters with at least two capitals that no language can say:
    /// "JNE", "JFr", "TMS".
    Clump,
    /// No spoken language can say it ("jfer", "xqz"), or the lexicon says
    /// it is no word.
    Odd,
    /// Capitalized and pronounceable, mid-sentence ("Jeiner"): the model
    /// took it for a name. May be a real name.
    Name,
    /// An ordinary word, a stop word, a number: never changed.
    Plain,
}

/// 2 to 5 letters with at least two capitals: the shape of a letter clump.
fn clump_shaped(token: &str) -> bool {
    let letters = token.chars().count();
    let capitals = token.chars().filter(|c| c.is_uppercase()).count();
    (2..=5).contains(&letters) && token.chars().all(char::is_alphabetic) && capitals >= 2
}

/// A letter clump: clump-shaped, and no language can say it ("JNE", "JFr",
/// "TMS"). A clump people can say ("REST", "SEO", "IDE", "NASA") is an
/// acronym: a word.
fn is_clump(token: &str) -> bool {
    clump_shaped(token) && unpronounceable(token)
}

/// `w` with each consonant digraph or trigraph that spells one sound
/// (th, sh, ch, ck, gh, ght, ng, ph, qu, wh, ll, rr) as one consonant
/// (`#`), so a consonant run counts sounds, not letters: "months",
/// "lights", "birthday" stay sayable.
fn collapse_digraphs(w: &[u8]) -> Vec<u8> {
    const GROUPS: &[&[u8]] = &[
        b"ght", b"th", b"sh", b"ch", b"ck", b"gh", b"ng", b"ph", b"qu", b"wh", b"ll", b"rr",
    ];
    let mut out = Vec::with_capacity(w.len());
    let mut i = 0;
    'outer: while i < w.len() {
        for group in GROUPS {
            if w[i..].starts_with(group) {
                out.push(b'#');
                i += group.len();
                continue 'outer;
            }
        }
        out.push(w[i]);
        i += 1;
    }
    out
}

/// True when no English or Spanish word could be spelled this way: no
/// vowel, a start no word has ("jf", "tx"), four consonant sounds at the
/// start, or five anywhere. A digraph counts once ([`collapse_digraphs`]),
/// so "strength", "instrucciones", and "twelfths" are sayable.
fn unpronounceable(token: &str) -> bool {
    let w = ascii_letters(token);
    if w.len() < 2 {
        return false;
    }
    let vowelish = |c: u8| is_vowel(c) || c == b'y';
    if !w.iter().any(|&c| vowelish(c)) {
        return true;
    }
    if !vowelish(w[0]) && !vowelish(w[1]) {
        let onset = std::str::from_utf8(&w[..2]).unwrap_or_default();
        if !ONSETS.contains(&onset) {
            return true;
        }
    }
    let mut run = 0;
    let mut leading = true;
    for c in collapse_digraphs(&w) {
        if vowelish(c) {
            run = 0;
            leading = false;
            continue;
        }
        run += 1;
        if run >= 5 || (leading && run >= 4) {
            return true;
        }
    }
    false
}

/// Abbreviations people write with few or no vowels: titles and units.
/// Plain words, never letters read out.
const ABBREVIATIONS: &[&str] = &[
    "dr", "dra", "mr", "mrs", "ms", "mx", "sr", "sra", "srta", "sres", "st", "jr", "ltd", "vs",
    "ud", "uds", "vd", "av", "km", "kg", "cm", "mm", "ml", "mg", "ft", "lb", "lbs", "px", "hrs",
    "pts", "hz", "khz", "mhz", "ghz", "kb", "mb", "gb", "tb", "pp", "pg", "tel",
];

/// "Dr", "Mrs", "Sra": a known abbreviation, or a title-case token of at
/// most four letters with no vowel.
fn is_abbreviation(token: &str, lower: &str) -> bool {
    if ABBREVIATIONS.contains(&lower) {
        return true;
    }
    let mut chars = token.chars();
    let titlecase = chars.next().is_some_and(char::is_uppercase) && chars.all(char::is_lowercase);
    titlecase
        && token.chars().count() <= 4
        && !lower
            .chars()
            .any(|c| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y'))
}

/// "PRs", "PDFs", "KPIs": an acronym in capitals with a plural s. It stays
/// the plural of that acronym, never a different word.
fn is_plural_acronym(token: &str) -> bool {
    let Some(stem) = token.strip_suffix('s') else {
        return false;
    };
    stem.chars().count() >= 2 && stem.chars().all(char::is_uppercase)
}

/// A stop word of `language`, from the `stop_words` crate.
fn is_stop_word(token: &str, language: &str) -> bool {
    crate::dictionary::is_common_word(token, language)
}

/// What `token` is, in a text where it does (or does not) start a sentence.
pub fn token_kind(token: &str, sentence_start: bool, langs: &[Lang]) -> TokenKind {
    if token.is_empty() || !token.chars().all(char::is_alphabetic) {
        return TokenKind::Plain;
    }
    let lower = token.to_lowercase();
    if BUILTIN_WORDS.contains(&lower.as_str())
        || is_abbreviation(token, &lower)
        || is_plural_acronym(token)
        || (clump_shaped(token) && !unpronounceable(token))
    {
        return TokenKind::Plain;
    }
    let mut unknown_somewhere = false;
    for lang in langs {
        if is_stop_word(&lower, lang.code()) {
            return TokenKind::Plain;
        }
        match is_known_word(token, lang.code()) {
            Some(true) => return TokenKind::Plain,
            Some(false) => {}
            None => unknown_somewhere = true,
        }
    }
    if is_clump(token) {
        return TokenKind::Clump;
    }
    if !unknown_somewhere || unpronounceable(token) {
        return TokenKind::Odd;
    }
    let mut chars = token.chars();
    let capitalized = chars.next().is_some_and(char::is_uppercase) && chars.any(char::is_lowercase);
    if capitalized && !sentence_start && !COMMON_NAMES.contains(&lower.as_str()) {
        TokenKind::Name
    } else {
        TokenKind::Plain
    }
}

/// Capitalized words people write often that the cross-language classes
/// read like a Spanish name (English j and soft g share `Y` with Spanish y:
/// "German" sounds like "Yorman", "Jason" like "Yeison"), or that sound
/// like a common Spanish name ("Nicholas", "Nicolás"). They stay as written
/// until the lexicon hook ([`is_known_word`]) can say so for every word.
const COMMON_NAMES: &[&str] = &[
    "gene",
    "george",
    "georgia",
    "gerald",
    "german",
    "germany",
    "gina",
    "ginger",
    "jack",
    "jackson",
    "jacob",
    "jade",
    "jake",
    "james",
    "jamie",
    "jane",
    "janet",
    "janice",
    "january",
    "japan",
    "japanese",
    "jared",
    "jason",
    "java",
    "javier",
    "jay",
    "jean",
    "jeff",
    "jefferson",
    "jenkins",
    "jennifer",
    "jenny",
    "jeremy",
    "jerry",
    "jersey",
    "jesse",
    "jessica",
    "jesus",
    "jewish",
    "jill",
    "jim",
    "jimmy",
    "jira",
    "joan",
    "joe",
    "joel",
    "john",
    "johnny",
    "johnson",
    "jonathan",
    "jones",
    "jordan",
    "jose",
    "joseph",
    "josh",
    "joshua",
    "joy",
    "joyce",
    "juan",
    "judy",
    "julia",
    "julian",
    "julie",
    "july",
    "june",
    "jupiter",
    "justin",
    "nicholas",
    "thomas",
    "yahoo",
    "yale",
    "york",
    "yoga",
    "young",
    "youtube",
];

/// How a heard form the person corrected is classed, for the learner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FormClass {
    /// Every word is a letter clump or a token no language can say.
    NotAWord,
    /// Two or three words, not all of them stop words.
    Phrase,
    /// Anything else: it may be a word people say.
    Word,
}

impl FormClass {
    pub fn code(self) -> &'static str {
        match self {
            Self::NotAWord => "not_a_word",
            Self::Phrase => "phrase",
            Self::Word => "word",
        }
    }
}

/// The class of a heard form, judged mid-sentence.
pub fn heard_class(heard: &str, spoken: &[String]) -> FormClass {
    let langs = langs_of(spoken);
    let tokens: Vec<&str> = heard.split_whitespace().collect();
    if tokens.is_empty() {
        return FormClass::Word;
    }
    let not_a_word = tokens.iter().all(|token| {
        matches!(
            token_kind(trim_punct(token), false, &langs),
            TokenKind::Clump | TokenKind::Odd
        )
    });
    if not_a_word {
        return FormClass::NotAWord;
    }
    let all_stop = tokens.iter().all(|token| {
        let lower = trim_punct(token).to_lowercase();
        langs.iter().any(|lang| is_stop_word(&lower, lang.code()))
    });
    if tokens.len() >= 2 && !all_stop {
        FormClass::Phrase
    } else {
        FormClass::Word
    }
}

/// How alike `a` and `b` sound, from 0 to 1: the best similarity of their
/// readings in the spoken languages, letter clumps also spelled out.
pub fn sounds_alike(a: &str, b: &str, spoken: &[String]) -> f32 {
    let langs = langs_of(spoken);
    let (a, b) = (readings_of_text(a, &langs), readings_of_text(b, &langs));
    best_score(&keys_of(a.iter()), &keys_of(b.iter()))
}

/// True when the tier could take `heard` mid-sentence at all, score aside:
/// a non-word, or one capitalized pronounceable word.
pub fn could_take(heard: &str, spoken: &[String]) -> bool {
    let langs = langs_of(spoken);
    let tokens: Vec<&str> = heard.split_whitespace().map(trim_punct).collect();
    match tokens.as_slice() {
        [one] => matches!(
            token_kind(one, false, &langs),
            TokenKind::Clump | TokenKind::Odd | TokenKind::Name
        ),
        _ => heard_class(heard, spoken) == FormClass::NotAWord,
    }
}

fn trim_punct(token: &str) -> &str {
    token.trim_matches(|c: char| !c.is_alphanumeric())
}

// ---------------------------------------------------------------------------
// Per-term state (persisted by dictionary_store)
// ---------------------------------------------------------------------------

/// A heard form the store holds for a term.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundForm {
    /// The heard form as the model wrote it ("JNE").
    pub form: String,
    /// The person's own fix: an explicit edit, or the pair of a rule that
    /// reached active (`polarity = 'taught'` in `sound_forms`). Only such a
    /// form lets the tier write the term. A form that was only seen (held,
    /// offered, a fuzzy guess) is not evidence and changes nothing.
    pub evidence: bool,
}

impl SoundForm {
    pub fn taught(form: &str) -> Self {
        Self {
            form: form.to_string(),
            evidence: true,
        }
    }

    pub fn seen(form: &str) -> Self {
        Self {
            form: form.to_string(),
            evidence: false,
        }
    }
}

/// What the store knows about one term.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TermState {
    /// The term's own threshold; `None`: [`START_THRESHOLD`].
    pub threshold: Option<f32>,
    /// Heard forms of this term. The matcher reads only those with
    /// `evidence`, and judges their class itself.
    pub forms: Vec<SoundForm>,
    /// Surfaces the person put back after this tier wrote the term: they
    /// never match again, and are no evidence.
    pub rejected: Vec<String>,
}

/// Per-term state, keyed by the term's [`fold_key`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SoundState {
    pub terms: HashMap<String, TermState>,
}

impl SoundState {
    #[cfg(test)]
    pub fn term(&self, term: &str) -> Option<&TermState> {
        self.terms.get(&fold_key(term))
    }
}

// ---------------------------------------------------------------------------
// The matcher
// ---------------------------------------------------------------------------

/// One reading of a span, a term, or a form: its key in one language, and
/// whether some token in it was spelled out letter by letter.
#[derive(Clone, Debug, PartialEq)]
struct Reading {
    lang: Lang,
    spelled: bool,
    key: Key,
}

/// One evidence form of a term, read.
struct FormEntry {
    /// The form as taught, one space between words.
    surface: String,
    fold: String,
    /// Every word is clump-shaped: an exact match keeps its case ("REST"
    /// is not "rest").
    clump: bool,
    /// A stored form the exact tier does not own (no rule has it as
    /// `from`), and no word people say unless a clump: when it comes back
    /// exactly, this tier writes the term.
    exact: bool,
    readings: Vec<Reading>,
}

/// One Custom Word, read.
struct TermEntry {
    canonical: String,
    fold: String,
    words: usize,
    /// The term read in each language.
    readings: Vec<Reading>,
    /// The person's evidence for this term: the `from` of every rule to it,
    /// and every form they taught. Empty: the tier never writes the term.
    forms: Vec<FormEntry>,
    /// Some evidence form, read as letters, sounds like the term ("JNE"),
    /// so the model spells this term: only then is a span's spelled reading
    /// compared with it.
    spells: bool,
    /// Fold keys the person put back: never written as this term.
    rejected: HashSet<String>,
    threshold: f32,
    /// Some evidence form is a non-word, so the model mishears this term
    /// and a capitalized word may be a misspelling of it.
    hard: bool,
    /// The term's vowels ([`vowel_skeletons`]).
    vowels: Vec<Vec<u8>>,
    /// The first sounds of all its readings ([`first_sounds`]).
    firsts: u32,
}

impl TermEntry {
    fn has_evidence(&self) -> bool {
        !self.forms.is_empty()
    }
}

/// A bit per sound class that starts one of `readings`. Keys with
/// different first sounds score 0, so a window and a term that share no
/// bit are never compared.
fn first_sounds<'r>(readings: impl IntoIterator<Item = &'r Reading>) -> u32 {
    readings
        .into_iter()
        .filter_map(|reading| reading.key.first())
        .filter(|class| class.is_ascii_uppercase())
        .fold(0, |mask, class| mask | 1 << (class - b'A'))
}

/// One change the tier made: which term, from what, and how sure.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundHit {
    pub term: String,
    pub heard: String,
    pub score: f32,
}

/// The compiled sound tier. Build it when settings or the store change
/// ([`matcher_for`] caches it); applying it reads no database.
#[derive(Default)]
pub struct SoundMatcher {
    terms: Vec<TermEntry>,
    langs: Vec<Lang>,
    /// Fold keys of every Custom Word and both sides of every rule: the
    /// exact tier owns them.
    protected: HashSet<String>,
    /// Fold keys of every term's exact forms ([`FormEntry::exact`]).
    learned: HashSet<String>,
    /// Some term is [`TermEntry::hard`].
    any_hard: bool,
    max_words: usize,
}

/// The readings of a run of words: per language, the words' keys joined;
/// for a clump, its spelled letters as well.
fn readings_of(tokens: &[&str], langs: &[Lang], clumps: &[bool]) -> Vec<Reading> {
    let mut out: Vec<Reading> = Vec::new();
    for &lang in langs {
        // Each token read as a word, or (a clump) spelled; every mix of the
        // two, at most 2^3.
        let mut partial: Vec<(KeyBuf, bool)> = vec![(KeyBuf::default(), false)];
        for (token, &clump) in tokens.iter().zip(clumps) {
            let word = lang.key(token);
            let spelled = clump.then(|| lang.letters_key(token));
            let mut next = Vec::with_capacity(partial.len() * 2);
            for (buf, was_spelled) in partial {
                if let Some(spelled) = &spelled {
                    let mut other = KeyBuf(buf.0.clone());
                    other.extend(spelled);
                    next.push((other, true));
                }
                let mut same = buf;
                same.extend(&word);
                next.push((same, was_spelled));
            }
            partial = next;
        }
        for (buf, spelled) in partial {
            let key = buf.into_key();
            if key.is_empty() {
                continue;
            }
            match out.iter_mut().find(|r| r.lang == lang && r.key == key) {
                // The same key read as words and spelled: it is a word reading.
                Some(existing) => existing.spelled &= spelled,
                None => out.push(Reading { lang, spelled, key }),
            }
        }
    }
    out
}

fn keys_of<'r>(readings: impl Iterator<Item = &'r Reading>) -> Vec<&'r Key> {
    readings.map(|reading| &reading.key).collect()
}

fn words_of(s: &str) -> Vec<&str> {
    s.split(|c: char| !is_word_char(c))
        .filter(|w| !w.is_empty())
        .collect()
}

/// A token that may be letters read out: a clump, or 2 to 5 letters with
/// no vowel ("jnr").
fn spellable(token: &str) -> bool {
    let count = token.chars().count();
    is_clump(token)
        || ((2..=5).contains(&count)
            && token.chars().all(|c| c.is_ascii_alphabetic())
            && !token
                .chars()
                .any(|c| matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u' | 'y')))
}

fn readings_of_text(s: &str, langs: &[Lang]) -> Vec<Reading> {
    let tokens = words_of(s);
    let clumps: Vec<bool> = tokens.iter().map(|t| spellable(t)).collect();
    readings_of(&tokens, langs, &clumps)
}

/// The best score of any of `keys` against `targets`.
fn best_score(keys: &[&Key], targets: &[&Key]) -> f32 {
    let mut best = 0.0f32;
    for key in keys {
        for target in targets {
            best = best.max(similarity(key, target));
            if best >= 1.0 {
                return best;
            }
        }
    }
    best
}

/// The vowels of `word`, one class per vowel run, to tell apart names that
/// share their consonants ("Paris" and "Pérez", "Dumas" and "Tamés"). y is
/// a vowel unless a vowel follows it; ay, ey, oy, uy read as ai, ei, oi,
/// ui; ai and ei are one class (an English spelling of a Spanish ei, as in
/// "Jainer" for "Yeiner"). A second variant drops a silent final e.
fn vowel_skeletons(word: &str) -> Vec<Vec<u8>> {
    let w = ascii_letters(word);
    let mut runs: Vec<Vec<u8>> = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    for (i, &c) in w.iter().enumerate() {
        let next = w.get(i + 1).copied().unwrap_or(0);
        if is_vowel(c) || (c == b'y' && !is_vowel(next)) {
            current.push(if c == b'y' { b'i' } else { c });
        } else if !current.is_empty() {
            runs.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }
    let index = |c: u8| match c {
        b'a' => 0u8,
        b'e' => 1,
        b'i' => 2,
        b'o' => 3,
        _ => 4,
    };
    let class = |run: &Vec<u8>| match run.as_slice() {
        [one] => *one,
        [b'a' | b'e', b'i', ..] => b'D',
        [a, b, ..] => 0x80 + 5 * index(*a) + index(*b),
        [] => 0,
    };
    let skeleton: Vec<u8> = runs.iter().map(class).collect();
    let mut out = vec![skeleton.clone()];
    let n = w.len();
    if n > 3 && w[n - 1] == b'e' && !is_vowel(w[n - 2]) && w[n - 2] != b'y' {
        let mut silent = skeleton;
        silent.pop();
        out.push(silent);
    }
    out
}

/// [`at_sentence_start`], looking past opening marks: quotes, brackets,
/// "«". An opening "¿" or "¡" starts a sentence itself.
fn sentence_start(text: &str, start: usize) -> bool {
    let before = &text[..start];
    let trimmed = before.trim_end_matches(|c: char| {
        matches!(c, '¿' | '¡' | '«' | '"' | '“' | '‘' | '\'' | '(' | '[')
            || (c.is_whitespace() && c != '\n' && c != '\r')
    });
    if before[trimmed.len()..].contains(['¿', '¡']) {
        return true;
    }
    at_sentence_start(text, trimmed.len())
}

/// The languages a dictation in `language` is read in: that language when
/// it is known, else every spoken one.
fn utterance_langs(language: Option<&str>, spoken: &[Lang]) -> Vec<Lang> {
    match language.map(str::trim).filter(|code| !code.is_empty()) {
        Some(code) if language_key(code) != "auto" => langs_of(&[code.to_string()]),
        _ => spoken.to_vec(),
    }
}

/// The words of one text, read once.
struct Tokens<'t> {
    text: &'t str,
    runs: Vec<(usize, usize)>,
    folds: Vec<String>,
    kinds: Vec<TokenKind>,
}

/// A span the tier may change, and how.
struct Window {
    start: usize,
    end: usize,
    words: usize,
    /// Every word is a clump or odd.
    not_a_word: bool,
    /// The one word is a [`TokenKind::Name`].
    name: bool,
    fold: String,
    /// The words as written, one space between them.
    surface: String,
    readings: Vec<Reading>,
    /// Only for a name: its vowels ([`vowel_skeletons`]).
    vowels: Vec<Vec<u8>>,
    firsts: u32,
}

impl SoundMatcher {
    /// Reads every Custom Word of `settings`, with the evidence its rules
    /// and `state` hold for it.
    pub fn new(settings: &AppSettings, state: &SoundState) -> Self {
        let spoken = &settings.spoken_languages;
        let langs = langs_of(spoken);
        let mut protected: HashSet<String> = HashSet::new();
        for word in &settings.custom_words {
            protected.insert(fold_key(word));
        }
        for rule in &settings.word_replacements {
            protected.insert(fold_key(&rule.from));
            protected.insert(fold_key(&rule.to));
        }
        protected.remove("");
        let mut terms = Vec::new();
        let mut seen = HashSet::new();
        for word in &settings.custom_words {
            let canonical = word.trim();
            let fold = fold_key(canonical);
            if fold.chars().count() < 2 || !seen.insert(fold.clone()) {
                continue;
            }
            let readings: Vec<Reading> = readings_of_text(canonical, &langs)
                .into_iter()
                .filter(|reading| reading.key.len() >= MIN_KEY)
                .collect();
            if readings.is_empty() {
                continue;
            }
            let stored = state.terms.get(&fold);
            let rejected: HashSet<String> = stored
                .map(|s| s.rejected.iter().map(|r| fold_key(r)).collect())
                .unwrap_or_default();
            // Evidence: the `from` of every rule to this term (the person
            // typed it, or it reached active), and every stored form the
            // person taught. A form that was only seen is none.
            let mut taught: Vec<(String, bool)> = settings
                .word_replacements
                .iter()
                .filter(|rule| fold_key(&rule.to) == fold)
                .map(|rule| {
                    (
                        rule.from.split_whitespace().collect::<Vec<_>>().join(" "),
                        false,
                    )
                })
                .collect();
            if let Some(stored) = stored {
                taught.extend(
                    stored
                        .forms
                        .iter()
                        .filter(|form| form.evidence)
                        .map(|form| {
                            (
                                form.form.split_whitespace().collect::<Vec<_>>().join(" "),
                                true,
                            )
                        }),
                );
            }
            let mut forms = Vec::new();
            let mut form_seen = HashSet::new();
            let (mut hard, mut spells) = (false, false);
            for (form, from_store) in taught {
                let form_fold = fold_key(&form);
                if form_fold.is_empty()
                    || form_fold == fold
                    || rejected.contains(&form_fold)
                    || !form_seen.insert(form_fold.clone())
                {
                    continue;
                }
                // The class is judged now, not as stored: older rows were
                // classed by older rules.
                let class = heard_class(&form, spoken);
                let tokens = words_of(&form);
                let clump = tokens.iter().all(|token| clump_shaped(token));
                hard |= class == FormClass::NotAWord;
                let form_readings: Vec<Reading> = readings_of_text(&form, &langs)
                    .into_iter()
                    .filter(|reading| reading.key.len() >= 2)
                    .collect();
                // The model spells this term when a taught form, read as
                // letters, sounds like it ("JNE": "jay ef ee"). A clump
                // that does not (an abbreviation the person expands) says
                // nothing about how the model writes the term.
                spells |= best_score(
                    &keys_of(form_readings.iter().filter(|r| r.spelled)),
                    &keys_of(readings.iter()),
                ) >= FLOOR;
                forms.push(FormEntry {
                    clump,
                    // A clump the person taught keeps its case, so even a
                    // sayable one ("REST") never takes the word ("rest").
                    exact: from_store
                        && (class != FormClass::Word || clump)
                        && !protected.contains(&form_fold),
                    surface: form,
                    fold: form_fold,
                    readings: form_readings,
                });
            }
            let threshold = stored
                .and_then(|s| s.threshold)
                .unwrap_or(START_THRESHOLD)
                .clamp(FLOOR, CEILING);
            terms.push(TermEntry {
                canonical: canonical.to_string(),
                fold,
                words: words_of(canonical).len().max(1),
                firsts: first_sounds(
                    readings
                        .iter()
                        .chain(forms.iter().flat_map(|form| &form.readings)),
                ),
                vowels: vowel_skeletons(canonical),
                readings,
                forms,
                spells,
                rejected,
                threshold,
                hard,
            });
        }
        let max_words = terms
            .iter()
            .map(|t| t.words)
            .chain(
                terms
                    .iter()
                    .flat_map(|t| t.forms.iter().filter(|f| f.exact))
                    .map(|f| words_of(&f.surface).len()),
            )
            .max()
            .unwrap_or(1)
            .min(MAX_WINDOW);
        let learned = terms
            .iter()
            .flat_map(|t| t.forms.iter().filter(|f| f.exact).map(|f| f.fold.clone()))
            .collect();
        let any_hard = terms.iter().any(|t| t.hard);
        Self {
            terms,
            langs,
            protected,
            learned,
            any_hard,
            max_words,
        }
    }

    /// The score `window` gets against term `index` when read in `langs`,
    /// and the bar it must reach; `None` when the term may not take it at
    /// all. A term without evidence is scored too, with every reading, so
    /// it can make a span ambiguous; it never takes one ([`Self::resolve`]).
    fn judge(&self, window: &Window, index: usize, langs: &[Lang]) -> Option<(f32, f32)> {
        let term = &self.terms[index];
        if window.fold == term.fold || term.rejected.contains(&window.fold) {
            return None;
        }
        let exact = term.forms.iter().any(|form| {
            form.exact
                && if form.clump {
                    form.surface == window.surface
                } else {
                    form.fold == window.fold
                }
        });
        if exact {
            // The person already fixed exactly this to the term.
            return Some((1.0, 0.0));
        }
        if (!window.not_a_word && !window.name)
            || window.words != term.words
            || window.firsts & term.firsts == 0
        {
            return None;
        }
        let open = !term.has_evidence();
        if !open && term.threshold >= CEILING - 1e-4 {
            // Reverted so often that only exact forms still change.
            return None;
        }
        // Word readings in the dictation's language; a span's spelled
        // reading, in any language, only for a term the model spells.
        let window_keys = keys_of(window.readings.iter().filter(|r| {
            open || if r.spelled {
                term.spells
            } else {
                langs.contains(&r.lang)
            }
        }));
        let term_keys = keys_of(
            term.readings
                .iter()
                .filter(|r| open || langs.contains(&r.lang)),
        );
        let form_keys = keys_of(
            term.forms
                .iter()
                .flat_map(|form| &form.readings)
                .filter(|r| open || r.spelled || langs.contains(&r.lang)),
        );
        let to_term = best_score(&window_keys, &term_keys);
        let to_form = best_score(&window_keys, &form_keys);
        if window.name {
            if !term.hard {
                return None;
            }
            // A capitalized word may be a real name ("Sarah" for "Sara"):
            // it must sound like the term, sound like what the model wrote
            // for it before, and keep the term's vowels.
            let bar = (term.threshold + NAME_MARGIN).max(NAME_MIN);
            let anchored = to_form >= term.threshold;
            let vowels = window.vowels.iter().any(|v| term.vowels.contains(v));
            let score = if anchored && vowels { to_term } else { 0.0 };
            return Some((score, bar));
        }
        Some((to_term.max(to_form), term.threshold))
    }

    /// The term this window becomes, with its score, if any. Only a term
    /// with evidence takes a window. Ambiguous windows (two terms within
    /// [`AMBIGUITY_MARGIN`]) become nothing.
    fn resolve(&self, window: &Window, langs: &[Lang]) -> Option<(usize, f32)> {
        let mut best: Option<(usize, f32)> = None;
        let mut scores = Vec::new();
        for index in 0..self.terms.len() {
            let Some((score, bar)) = self.judge(window, index, langs) else {
                continue;
            };
            scores.push((index, score));
            if self.terms[index].has_evidence()
                && score >= bar
                && best.is_none_or(|(_, top)| score > top)
            {
                best = Some((index, score));
            }
        }
        let (index, score) = best?;
        let runner_up = scores
            .iter()
            .filter(|(other, _)| *other != index)
            .map(|(_, s)| *s)
            .fold(0.0f32, f32::max);
        (score - runner_up >= AMBIGUITY_MARGIN).then_some((index, score))
    }

    /// The words of `text`, each read once: where it is, its fold key,
    /// and what kind of token it is there (a word the exact tier owns, or
    /// its plural, is [`TokenKind::Plain`]).
    fn tokens<'t>(&self, text: &'t str) -> Tokens<'t> {
        let runs = word_runs(text);
        let mut tokens = Tokens {
            text,
            folds: Vec::with_capacity(runs.len()),
            kinds: Vec::with_capacity(runs.len()),
            runs,
        };
        for &(start, end) in &tokens.runs {
            let token = &text[start..end];
            let fold = fold_key(token);
            let plural_of_protected = ["s", "es"].iter().any(|suffix| {
                fold.strip_suffix(suffix)
                    .is_some_and(|stem| self.protected.contains(stem))
            });
            let kind = if self.protected.contains(&fold) || plural_of_protected {
                TokenKind::Plain
            } else {
                token_kind(token, sentence_start(text, start), &self.langs)
            };
            tokens.folds.push(fold);
            tokens.kinds.push(kind);
        }
        tokens
    }

    /// Builds the window over words `first..=last`, or `None` when the span
    /// may not change.
    fn window(&self, tokens: &Tokens, first: usize, last: usize) -> Option<Window> {
        let (text, runs) = (tokens.text, &tokens.runs);
        let kinds = &tokens.kinds[first..=last];
        let not_a_word = kinds
            .iter()
            .all(|k| matches!(k, TokenKind::Clump | TokenKind::Odd));
        let name = self.any_hard && kinds.len() == 1 && kinds[0] == TokenKind::Name;
        if !not_a_word && !name && self.learned.is_empty() {
            return None;
        }
        // Pieces of one span: spaces on one line, or one connector.
        for i in first..last {
            let between = &text[runs[i].1..runs[i + 1].0];
            let spaces = !between.is_empty() && between.chars().all(|c| c == ' ' || c == '\t');
            let connector = between.chars().count() == 1
                && matches!(between, "-" | "/" | "." | "&" | "+" | "'" | "’" | "·");
            if !spaces && !connector {
                return None;
            }
        }
        let fold: String = tokens.folds[first..=last].concat();
        if fold.is_empty() || self.protected.contains(&fold) {
            return None;
        }
        // A stop word or an ordinary word is never part of a span, unless
        // the whole span is a non-word form the person taught.
        if !not_a_word && !name && !self.learned.contains(&fold) {
            return None;
        }
        let (start, end) = (runs[first].0, runs[last].1);
        let words: Vec<&str> = runs[first..=last]
            .iter()
            .map(|&(s, e)| &text[s..e])
            .collect();
        let clumps: Vec<bool> = words
            .iter()
            .zip(kinds)
            .map(|(word, kind)| *kind == TokenKind::Clump || spellable(word))
            .collect();
        let readings = readings_of(&words, &self.langs, &clumps);
        Some(Window {
            start,
            end,
            words: words.len(),
            not_a_word,
            name,
            firsts: first_sounds(&readings),
            vowels: if name {
                vowel_skeletons(words[0])
            } else {
                Vec::new()
            },
            surface: words.join(" "),
            readings,
            fold,
        })
    }

    /// [`Self::apply_in`] for a dictation whose language is unknown.
    #[cfg(test)]
    pub fn apply(&self, text: &str) -> (String, Vec<AppliedSpan>, Vec<SoundHit>) {
        self.apply_in(text, None)
    }

    /// Writes every span that sounds like a Custom Word the person taught
    /// as that word. `language` is the dictation's, when known: spans and
    /// terms are then read in it only. Returns the text, where each change
    /// landed (kind [`ChangeKind::Sound`]), and what each change was.
    pub fn apply_in(
        &self,
        text: &str,
        language: Option<&str>,
    ) -> (String, Vec<AppliedSpan>, Vec<SoundHit>) {
        if self.terms.is_empty() || text.is_empty() || text.len() > MAX_TEXT_BYTES {
            return (text.to_string(), Vec::new(), Vec::new());
        }
        let langs = utterance_langs(language, &self.langs);
        let tokens = self.tokens(text);
        let count = tokens.runs.len();
        // (score, words, start, end, term)
        let mut candidates: Vec<(f32, usize, usize, usize, usize)> = Vec::new();
        for first in 0..count {
            for last in first..count.min(first + self.max_words) {
                let Some(window) = self.window(&tokens, first, last) else {
                    continue;
                };
                if let Some((index, score)) = self.resolve(&window, &langs) {
                    candidates.push((score, window.words, window.start, window.end, index));
                }
            }
        }
        if candidates.is_empty() {
            return (text.to_string(), Vec::new(), Vec::new());
        }
        // Best score first, then the longer span, then the earlier one.
        candidates.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.1.cmp(&a.1))
                .then(a.2.cmp(&b.2))
        });
        let mut claimed: Vec<(usize, usize, usize, f32)> = Vec::new();
        for (score, _, start, end, index) in candidates {
            if claimed.iter().all(|&(s, e, _, _)| end <= s || start >= e) {
                claimed.push((start, end, index, score));
            }
        }
        claimed.sort_by_key(|c| c.0);
        let mut out = String::with_capacity(text.len() + 16);
        let mut spans = Vec::new();
        let mut hits = Vec::new();
        let mut cursor = 0;
        for (start, end, index, score) in claimed {
            out.push_str(&text[cursor..start]);
            let term = &self.terms[index].canonical;
            let written = if sentence_start(text, start) {
                capitalize_first(term)
            } else {
                term.clone()
            };
            let at = out.len();
            out.push_str(&written);
            let heard = text[start..end].to_string();
            spans.push(AppliedSpan {
                start: at,
                end: out.len(),
                heard: heard.clone(),
                wrote: written,
                kind: ChangeKind::Sound,
            });
            hits.push(SoundHit {
                term: term.clone(),
                heard,
                score,
            });
            cursor = end;
        }
        out.push_str(&text[cursor..]);
        (out, spans, hits)
    }

    /// The Custom Word this tier would write for `heard` standing alone
    /// mid-sentence, in a dictation of unknown language, if any.
    pub fn would_write(&self, heard: &str) -> Option<&str> {
        let text = format!("x {}", heard.trim());
        let tokens = self.tokens(&text);
        let count = tokens.runs.len();
        if count < 2 || count - 1 > MAX_WINDOW {
            return None;
        }
        let window = self.window(&tokens, 1, count - 1)?;
        self.resolve(&window, &self.langs)
            .map(|(index, _)| self.terms[index].canonical.as_str())
    }

    /// How `heard` scores against `term`, ignoring every safety rule and
    /// any form equal to `heard`; and the term's threshold. `None` when
    /// `term` is not a Custom Word here.
    pub fn score(&self, heard: &str, term: &str) -> Option<(f32, f32)> {
        let fold = fold_key(term);
        let entry = self.terms.iter().find(|t| t.fold == fold)?;
        let readings = readings_of_text(heard, &self.langs);
        let keys = keys_of(readings.iter());
        let forms: Vec<&Key> = entry
            .forms
            .iter()
            .flat_map(|form| &form.readings)
            .map(|reading| &reading.key)
            .filter(|key| !keys.contains(key))
            .collect();
        let score =
            best_score(&keys, &keys_of(entry.readings.iter())).max(best_score(&keys, &forms));
        Some((score, entry.threshold))
    }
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

// ---------------------------------------------------------------------------
// The app's copy: state from the store, a matcher per settings
// ---------------------------------------------------------------------------

static STATE: OnceLock<RwLock<(u64, Arc<SoundState>)>> = OnceLock::new();

fn state_cell() -> &'static RwLock<(u64, Arc<SoundState>)> {
    STATE.get_or_init(|| RwLock::new((0, Arc::new(SoundState::default()))))
}

/// The per-term state the store last published, with its version.
pub fn state() -> (u64, Arc<SoundState>) {
    match state_cell().read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Publishes the store's per-term state. Matchers built from an older one
/// are rebuilt on next use.
pub fn set_state(state: SoundState) {
    let mut guard = match state_cell().write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if *guard.1 != state {
        let version = guard.0 + 1;
        *guard = (version, Arc::new(state));
    }
}

type Cached = Option<(u64, Arc<SoundMatcher>)>;
static MATCHER: Mutex<Cached> = Mutex::new(None);

fn fingerprint(settings: &AppSettings, version: u64) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    version.hash(&mut hasher);
    settings.custom_words.hash(&mut hasher);
    settings.spoken_languages.hash(&mut hasher);
    for rule in &settings.word_replacements {
        rule.from.hash(&mut hasher);
        rule.to.hash(&mut hasher);
    }
    hasher.finish()
}

/// The matcher for `settings` and the published state, built once per
/// change of either.
pub fn matcher_for(settings: &AppSettings) -> Arc<SoundMatcher> {
    let (version, state) = state();
    let print = fingerprint(settings, version);
    let mut cached = MATCHER.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, matcher)) = cached.as_ref() {
        if *at == print {
            return Arc::clone(matcher);
        }
    }
    let matcher = Arc::new(SoundMatcher::new(settings, &state));
    *cached = Some((print, Arc::clone(&matcher)));
    matcher
}

/// True when the tier runs for these settings: learning is on (it is the
/// fork's), and there are Custom Words.
pub fn enabled(settings: &AppSettings) -> bool {
    settings.experimental_enabled && !settings.custom_words.is_empty()
}

// ---------------------------------------------------------------------------
// Recent changes, so a kept change can be counted
// ---------------------------------------------------------------------------

const MAX_RECENT: usize = 32;
static RECENT: Mutex<VecDeque<(String, Vec<SoundHit>)>> = Mutex::new(VecDeque::new());

/// Remembers what the tier changed in the dictation with id `dictation`.
pub fn remember(dictation: &str, hits: Vec<SoundHit>) {
    if hits.is_empty() {
        return;
    }
    let mut recent = RECENT.lock().unwrap_or_else(|p| p.into_inner());
    recent.retain(|(id, _)| id != dictation);
    recent.push_back((dictation.to_string(), hits));
    while recent.len() > MAX_RECENT {
        recent.pop_front();
    }
}

/// What the tier changed in `dictation`, forgotten once read.
pub fn take_recent(dictation: &str) -> Vec<SoundHit> {
    let mut recent = RECENT.lock().unwrap_or_else(|p| p.into_inner());
    match recent.iter().position(|(id, _)| id == dictation) {
        Some(at) => recent.remove(at).map(|(_, hits)| hits).unwrap_or_default(),
        None => Vec::new(),
    }
}

#[cfg(test)]
#[path = "dictionary_sound_tests.rs"]
mod tests;
