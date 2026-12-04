//! The learner's bars (learning review, sections 4.1 and 4.2, without a
//! lexicon), measured on the 86 invented edits in
//! `tests/fixtures/learning_cases.json`. A change to a gate that moves a
//! case's decision fails here with the case named.

use super::*;
use crate::correction_notices::CorrectionNoticeKind;
use crate::dictionary::explain_edit;
use serde::Deserialize;

#[derive(Deserialize)]
struct Corpus {
    cases: Vec<Case>,
}

#[derive(Deserialize, Clone)]
struct Case {
    kind: String,
    language: String,
    original: String,
    corrected: String,
    #[serde(default)]
    expect: Expect,
}

/// The decisions of the case's pairs, joined with `+`, or `drop` when no
/// pair survives the gates.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
struct Expect {
    history: String,
    capture_final: String,
    capture_unsure: String,
}

fn corpus() -> Vec<Case> {
    let raw = include_str!("../tests/fixtures/learning_cases.json");
    serde_json::from_str::<Corpus>(raw).unwrap().cases
}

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

fn decisions(case: &Case, source: Source, close: Close) -> String {
    let spoken = settings().spoken_languages;
    let ctx = LearnContext {
        spoken: &spoken,
        language: Some(case.language.as_str()),
        source,
        close,
        ..Default::default()
    };
    let codes: Vec<&str> = explain_edit(&case.original, &case.corrected, &ctx)
        .iter()
        .filter_map(|t| t.pair.as_ref())
        .map(|p| p.decision.code())
        .filter(|code| *code != "drop")
        .collect();
    if codes.is_empty() {
        "drop".into()
    } else {
        codes.join("+")
    }
}

/// What the person sees after one observation.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Seen {
    pill: usize,
    question: usize,
    /// Rows listed in Settings (`proposed`).
    suggestion: usize,
    /// One-click lines in History (`offered`).
    offer: usize,
    /// Custom Words added, silently.
    word: usize,
}

impl Seen {
    fn visible(&self) -> bool {
        self.pill + self.question + self.suggestion > 0
    }

    /// The term took effect: a rule with its pill, or a word alone.
    fn acted(&self) -> bool {
        self.pill + self.word > 0
    }
}

fn seen(conn: &Connection, out: &Outcome) -> Seen {
    let rows: Vec<&DictionaryRow> = out.report.added.iter().chain(&out.report.known).collect();
    let state = |s: &str| {
        rows.iter()
            .filter(|r| require(conn, r.id).unwrap().state == s)
            .count()
    };
    Seen {
        pill: out
            .notices
            .iter()
            .filter(|n| n.kind == CorrectionNoticeKind::Learned)
            .count(),
        question: out
            .notices
            .iter()
            .filter(|n| n.kind == CorrectionNoticeKind::Ask)
            .count(),
        suggestion: state("proposed"),
        offer: state(OFFERED),
        word: 0,
    }
}

/// Observes the case once, in the dictation numbered `n`.
fn observe(
    conn: &Connection,
    s: &mut AppSettings,
    case: &Case,
    source: &str,
    close: Close,
    n: usize,
) -> Seen {
    let words = s.custom_words.len();
    let original = format!("{} {n}", case.original);
    let corrected = format!("{} {n}", case.corrected);
    let out = observe_edit(
        conn,
        s,
        &original,
        &corrected,
        source,
        Some(&case.language),
        close,
        1_000,
    )
    .unwrap();
    Seen {
        word: s.custom_words.len().saturating_sub(words),
        ..seen(conn, &out)
    }
}

/// One case alone, in a fresh store: what each step shows.
struct Run {
    history: Seen,
    history_rules: usize,
    capture_first: Seen,
    capture_second: Seen,
    capture_rules: usize,
    unsure_first: Seen,
    unsure_rules: usize,
}

fn run(case: &Case) -> Run {
    let (conn, mut s) = (fresh(), settings());
    let history = observe(&conn, &mut s, case, "history", Close::Saved, 0);
    let history_rules = s.word_replacements.len();

    let (conn, mut s) = (fresh(), settings());
    let capture_first = observe(&conn, &mut s, case, "capture", Close::NextDictation, 0);
    let capture_second = observe(&conn, &mut s, case, "capture", Close::NextDictation, 1);
    let capture_rules = s.word_replacements.len();

    let (conn, mut s) = (fresh(), settings());
    let unsure_first = observe(&conn, &mut s, case, "capture", Close::Unknown, 0);
    let unsure_rules = s.word_replacements.len();
    Run {
        history,
        history_rules,
        capture_first,
        capture_second,
        capture_rules,
        unsure_first,
        unsure_rules,
    }
}

#[test]
fn every_case_keeps_its_expected_decisions() {
    let mut moved = Vec::new();
    for (i, case) in corpus().iter().enumerate() {
        let got = Expect {
            history: decisions(case, Source::History, Close::Saved),
            capture_final: decisions(case, Source::Capture, Close::NextDictation),
            capture_unsure: decisions(case, Source::Capture, Close::Unknown),
        };
        if got != case.expect {
            moved.push(format!(
                "case {i} ({}: {:?} -> {:?}): expected {:?}, got {got:?}",
                case.kind, case.original, case.corrected, case.expect
            ));
        }
    }
    assert!(moved.is_empty(), "decisions moved:\n{}", moved.join("\n"));
}

/// Prints each case's decisions (index, history, capture final, capture
/// unsure), to refresh the `expect` fields after a deliberate change:
/// `cargo test --lib dump_learning_cases -- --ignored --nocapture`.
#[test]
#[ignore]
fn dump_learning_cases() {
    for (i, case) in corpus().iter().enumerate() {
        println!(
            "CASE|{i}|{}|{}|{}",
            decisions(case, Source::History, Close::Saved),
            decisions(case, Source::Capture, Close::NextDictation),
            decisions(case, Source::Capture, Close::Unknown),
        );
    }
}

#[test]
fn the_fixture_bars_hold_without_a_lexicon() {
    let cases = corpus();
    assert_eq!(cases.len(), 86);
    let runs: Vec<(Case, Run)> = cases.iter().map(|c| (c.clone(), run(c))).collect();
    let terms: Vec<&(Case, Run)> = runs.iter().filter(|(c, _)| c.kind == "T").collect();
    let others: Vec<&(Case, Run)> = runs.iter().filter(|(c, _)| c.kind != "T").collect();
    assert_eq!((terms.len(), others.len()), (18, 68));
    let name = |c: &Case| format!("{}: {:?} -> {:?}", c.kind, c.original, c.corrected);

    // 4.1: visible items from non-term edits at first sight, capture: at
    // most 3 of 68, all of them a half-typed name. A mid-edit read is taken
    // here as final, the worst case: Phase A has no Final rule yet.
    let visible: Vec<&(Case, Run)> = others
        .iter()
        .filter(|(_, r)| r.capture_first.visible())
        .copied()
        .collect();
    let named: Vec<String> = visible.iter().map(|(c, _)| name(c)).collect();
    assert!(visible.len() <= 3, "visible at first sight: {named:#?}");
    assert!(visible.iter().all(|(c, _)| c.kind == "M"), "{named:#?}");
    // Read before the next dictation, none of them shows.
    let unsure: Vec<String> = others
        .iter()
        .filter(|(_, r)| r.unsure_first.visible() || r.unsure_rules > 0)
        .map(|(c, _)| name(c))
        .collect();
    assert!(unsure.is_empty(), "visible when read mid-edit: {unsure:#?}");

    // 4.1: wrong automatic rules on fixtures: 0. No non-term edit becomes a
    // rule without a click, from History or from two final captures. A
    // mid-edit read cannot come from History, and a half-typed name read
    // final twice is the case only the Final rule (Phase B) removes.
    let wrong: Vec<String> = others
        .iter()
        .filter(|(c, _)| c.kind != "M")
        .filter(|(_, r)| r.history_rules + r.capture_rules > 0)
        .map(|(c, _)| name(c))
        .collect();
    assert!(wrong.is_empty(), "wrong automatic rules: {wrong:#?}");
    // A half-typed name read final in two dictations is the one shape the
    // fixtures cannot tell from a finished fix: no trajectory, so no rule on
    // the reading. Only "Supa" (for "super base") is left; "Thimo Bre" stops
    // inside the heard "Brenner" and drops. A real capture reads the caret.
    let half_typed: Vec<String> = others
        .iter()
        .filter(|(c, r)| c.kind == "M" && r.capture_rules > 0)
        .map(|(c, _)| name(c))
        .collect();
    let half_typed_rules = half_typed.len();
    assert_eq!(
        half_typed,
        ["M: \"open the super base console\" -> \"open the Supa console\""],
        "half-typed names that became rules"
    );

    // 4.1: no question at first sight, from any source.
    for (c, r) in &runs {
        assert_eq!(r.history.question, 0, "History asked: {}", name(c));
        assert_eq!(r.capture_first.question, 0, "capture asked: {}", name(c));
        assert_eq!(r.unsure_first.question, 0, "capture asked: {}", name(c));
    }

    // 4.1: prompt precision on fixtures. Every question over two capture
    // dictations is about a term: no unwanted prompt at all.
    let unwanted: Vec<String> = others
        .iter()
        .filter(|(c, r)| c.kind != "M" && r.capture_second.question > 0)
        .map(|(c, _)| name(c))
        .collect();
    assert!(unwanted.is_empty(), "unwanted prompts: {unwanted:#?}");

    // 4.2: term corrections, capture without the lexicon. A capture never
    // writes a rule at first sight; a term whose fix only changed case,
    // accents, or spacing becomes a Custom Word. By the second dictation at
    // least 14 act or ask.
    let first_rules: Vec<String> = runs
        .iter()
        .filter(|(_, r)| r.capture_first.pill > 0 || r.unsure_first.pill > 0)
        .map(|(c, _)| name(c))
        .collect();
    assert!(
        first_rules.is_empty(),
        "rules at first sight: {first_rules:#?}"
    );
    let act_first = terms
        .iter()
        .filter(|(_, r)| r.capture_first.acted())
        .count();
    let by_second = terms
        .iter()
        .filter(|(_, r)| {
            r.capture_first.acted() || r.capture_second.acted() || r.capture_second.question > 0
        })
        .count();
    assert_eq!(act_first, 3, "Custom Words at first sight");
    assert!(
        by_second >= 14,
        "capture acts or asks by the second on {by_second} of 18"
    );

    // 4.2: explicit (History). The review's bar, at least 17 act, needs the
    // lexicon; without it a lowercase or accented target is plain and only
    // offered. Every term at least acts or is offered, and none is lost.
    let explicit_act = terms.iter().filter(|(_, r)| r.history.acted()).count();
    let explicit_lost: Vec<String> = terms
        .iter()
        .filter(|(_, r)| !r.history.acted() && r.history.offer == 0)
        .map(|(c, _)| name(c))
        .collect();
    assert!(explicit_act >= 14, "History acts on {explicit_act} of 18");
    assert!(explicit_lost.is_empty(), "History lost: {explicit_lost:#?}");

    println!(
        "bars: visible non-term first sight {} of 68 (mid-edit read final; 0 read unsure); \
         wrong rules {} (half-typed names read final twice: {half_typed_rules}); \
         unwanted prompts {}; terms capture act first {act_first}, act or ask by second \
         {by_second}; History act {explicit_act}, offer {}",
        visible.len(),
        wrong.len(),
        unwanted.len(),
        terms.iter().filter(|(_, r)| r.history.offer > 0).count(),
    );
}

/// 4.1: waiting suggestions, at most 3. Every case, two capture dictations
/// each, in one store, and nobody answers.
#[test]
fn no_more_than_three_suggestions_wait_after_the_whole_corpus() {
    let (conn, mut s) = (fresh(), settings());
    let mut questions = 0;
    for case in corpus() {
        for n in 0..2 {
            questions += observe(&conn, &mut s, &case, "capture", Close::NextDictation, n).question;
        }
    }
    let waiting: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM learning WHERE state = 'proposed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(questions, 3, "the others stay held");
    assert!(waiting <= 3, "{waiting} suggestions wait");
}
