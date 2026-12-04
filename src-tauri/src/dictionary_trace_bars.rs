//! The observation rules (learning review sections 3.2 and 4.4), measured
//! on invented capture traces in `tests/fixtures/capture_traces.json`, and
//! the review's mid-edit shapes replayed as typing. A change to a rule that
//! moves a trace's decision fails here with the trace named.

use super::*;
use crate::dictionary::{Caret, Snapshot};
use serde::Deserialize;

#[derive(Deserialize)]
struct Traces {
    traces: Vec<TraceCase>,
}

#[derive(Deserialize, Clone)]
struct TraceCase {
    name: String,
    language: String,
    original: String,
    steps: Vec<Step>,
    close: String,
    close_at_ms: u64,
    expect: String,
    fired: Vec<String>,
}

#[derive(Deserialize, Clone)]
struct Step {
    at_ms: u64,
    text: String,
    #[serde(default)]
    caret: Option<serde_json::Value>,
}

fn traces() -> Vec<TraceCase> {
    let raw = include_str!("../tests/fixtures/capture_traces.json");
    serde_json::from_str::<Traces>(raw).unwrap().traces
}

fn caret(value: &Option<serde_json::Value>) -> Caret {
    match value {
        None => Caret::Unknown,
        Some(serde_json::Value::String(s)) if s == "outside" => Caret::Outside,
        Some(serde_json::Value::Number(n)) => Caret::At(n.as_u64().unwrap() as usize),
        Some(other) => panic!("bad caret {other}"),
    }
}

fn close(code: &str) -> Close {
    match code {
        "next_dictation" => Close::NextDictation,
        "stable" => Close::Stable,
        "sent" => Close::Sent,
        "unknown" => Close::Unknown,
        other => panic!("bad close {other}"),
    }
}

/// The snapshots and close the learner gets for `case`. A "cleared" or
/// "sent" trace goes through capture's own rule for an emptied field
/// ([`crate::dictionary_capture::judge_on_clear`]): only text read standing
/// twice is a send. A "sent" trace must be one.
fn reading(case: &TraceCase) -> (Vec<Snapshot>, Close) {
    let steps = || case.steps.iter();
    if !matches!(case.close.as_str(), "cleared" | "sent") {
        let snapshots = steps()
            .map(|step| Snapshot {
                at_ms: step.at_ms,
                text: step.text.clone(),
                caret: caret(&step.caret),
            })
            .collect();
        return (snapshots, close(&case.close));
    }
    let reads: Vec<(u64, String, Caret)> = steps()
        .map(|step| (step.at_ms, step.text.clone(), caret(&step.caret)))
        .collect();
    let (snapshots, judged) =
        crate::dictionary_capture::judge_on_clear(&case.original, &reads, case.close_at_ms)
            .unwrap_or_else(|| panic!("{}: capture judged nothing", case.name));
    if case.close == "sent" {
        assert_eq!(
            judged,
            Close::Sent,
            "{}: capture does not call this a send",
            case.name
        );
    }
    (snapshots, judged)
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

fn codes(out: &Outcome) -> String {
    let codes: Vec<&str> = out
        .traces
        .iter()
        .filter_map(|t| t.pair.as_ref())
        .map(|p| p.decision.code())
        .collect();
    if codes.is_empty() {
        "drop".into()
    } else {
        codes.join("+")
    }
}

fn fired(out: &Outcome) -> Vec<String> {
    out.rules
        .iter()
        .filter(|r| r.fired)
        .map(|r| r.rule.to_string())
        .collect()
}

/// Observes one capture trace in `dictation`, in the store given.
fn observe_trace(
    conn: &Connection,
    s: &mut AppSettings,
    case: &TraceCase,
    dictation: &str,
) -> Outcome {
    let (snapshots, close) = reading(case);
    let trajectory = Trajectory {
        snapshots: &snapshots,
        close_at_ms: case.close_at_ms,
        from_paste: true,
    };
    observe_capture(
        conn,
        s,
        &case.original,
        &trajectory,
        Some(&case.language),
        close,
        dictation,
        1_000,
    )
    .unwrap()
}

#[test]
fn every_trace_keeps_its_expected_decisions_and_rules() {
    let mut moved = Vec::new();
    for case in traces() {
        let (conn, mut s) = (fresh(), settings());
        let out = observe_trace(&conn, &mut s, &case, "d1");
        let (got, rules) = (codes(&out), fired(&out));
        if got != case.expect || rules != case.fired {
            moved.push(format!(
                "{}: expected {} {:?}, got {got} {rules:?}",
                case.name, case.expect, case.fired
            ));
        }
    }
    assert!(moved.is_empty(), "traces moved:\n{}", moved.join("\n"));
}

#[test]
fn a_half_typed_name_shows_nothing_and_needs_the_same_half_word_twice() {
    let cases = traces();
    let case = cases
        .iter()
        .find(|c| c.name.starts_with("half-typed name over a phrase"))
        .unwrap();
    let (conn, mut s) = (fresh(), settings());
    let out = observe_trace(&conn, &mut s, case, "d1");
    assert!(out.notices.is_empty(), "nothing shows");
    assert!(s.word_replacements.is_empty() && s.custom_words.is_empty());
    let row = &out.report.added[0];
    assert_eq!(require(&conn, row.id).unwrap().state, HELD);
    assert_eq!(counter(&conn, "capped_in_progress"), 1);
    assert_eq!(counter(&conn, "close_next_dictation"), 1);
    // Finished in the next dictation, the real name is its own pair: held
    // at first, a rule when a third dictation shows it again.
    let finished = cases
        .iter()
        .find(|c| c.name.starts_with("look up a spelling, come back"))
        .unwrap();
    let out = observe_trace(&conn, &mut s, finished, "d2");
    assert!(out.notices.is_empty());
    let out = observe_trace(&conn, &mut s, finished, "d3");
    assert_eq!(out.notices.len(), 1);
    assert!(s.word_replacements.iter().any(|r| r.to == "Supabase"));
    assert!(!s.word_replacements.iter().any(|r| r.to == "Supa"));
}

/// The owner's case: fix a name in a chat app and send it. Sent quickly,
/// before the fix was read twice, or with the caret still on the name, the
/// first send holds; the same fix sent in a second dictation is learned.
/// Capture never writes a rule at first sight, so every case waits for the
/// second send.
#[test]
fn a_name_fixed_and_sent_is_learned_by_the_second_send_at_the_latest() {
    let cases = traces();
    let find = |prefix: &str| {
        cases
            .iter()
            .find(|c| c.name.starts_with(prefix))
            .unwrap_or_else(|| panic!("no trace {prefix}"))
            .clone()
    };
    let learned = |s: &AppSettings| s.word_replacements.iter().any(|r| r.to == "Supabase");
    for name in [
        "select-all and delete right after a fix",
        "fix, pause, Enter with the caret still on the name",
        "fix, pause, caret to the end, Enter",
    ] {
        let case = find(name);
        let (conn, mut s) = (fresh(), settings());
        observe_trace(&conn, &mut s, &case, "d1");
        assert!(!learned(&s), "{name}: nothing at the first send");
        observe_trace(&conn, &mut s, &case, "d2");
        assert!(learned(&s), "{name}: learned at the second send");
    }
    // A half-typed word sent at once never becomes a rule.
    let case = find("half-typed name, then Enter");
    let (conn, mut s) = (fresh(), settings());
    observe_trace(&conn, &mut s, &case, "d1");
    assert!(s.word_replacements.is_empty());
}

fn counter(conn: &Connection, name: &str) -> i64 {
    conn.query_row(
        "SELECT COALESCE(SUM(n), 0) FROM counters WHERE name = ?1",
        [name],
        |r| r.get(0),
    )
    .unwrap()
}

// -------------------- the review's mid-edit shapes, typed --------------------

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
}

fn corpus() -> Vec<Case> {
    let raw = include_str!("../tests/fixtures/learning_cases.json");
    serde_json::from_str::<Corpus>(raw).unwrap().cases
}

/// The case typed: each changed run of words is selected and retyped letter
/// by letter, run after run, one read every 400 ms. The caret is not given,
/// so it stands where typing stopped.
fn typed(case: &Case) -> Vec<Snapshot> {
    let old: Vec<&str> = case.original.split_whitespace().collect();
    let new: Vec<&str> = case.corrected.split_whitespace().collect();
    let diff = similar::TextDiff::from_slices(&old, &new);
    // Each op is a segment that shows its old words until it is typed.
    let mut segments: Vec<(String, String)> = Vec::new();
    for op in diff.ops() {
        let (o, n) = (op.old_range(), op.new_range());
        segments.push((old[o].join(" "), new[n].join(" ")));
    }
    let mut shown: Vec<String> = segments.iter().map(|(o, _)| o.clone()).collect();
    let text = |shown: &[String]| {
        shown
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut snapshots = Vec::new();
    let mut at_ms = 1_000;
    for (i, (before, after)) in segments.iter().enumerate() {
        if before == after {
            continue;
        }
        let chars: Vec<char> = after.chars().collect();
        // A deletion is one step; a replacement is typed letter by letter.
        let lengths: Vec<usize> = if chars.is_empty() {
            vec![0]
        } else {
            (1..=chars.len()).collect()
        };
        for n in lengths {
            shown[i] = chars[..n].iter().collect();
            snapshots.push(Snapshot {
                at_ms,
                text: text(&shown),
                caret: Caret::Unknown,
            });
            at_ms += 400;
        }
    }
    snapshots
}

/// What one capture of the case shows at first sight, and whether it acted.
#[derive(Default, Debug, Clone, Copy)]
struct FirstSight {
    acted: bool,
    visible: bool,
    stored: bool,
}

fn first_sight(case: &Case, trajectory: Option<Vec<Snapshot>>) -> FirstSight {
    let (conn, mut s) = (fresh(), settings());
    let rules_before = s.word_replacements.len();
    let out = match &trajectory {
        Some(snapshots) => observe_capture(
            &conn,
            &mut s,
            &case.original,
            &Trajectory {
                snapshots,
                close_at_ms: snapshots.last().unwrap().at_ms + 5_000,
                from_paste: true,
            },
            Some(&case.language),
            Close::NextDictation,
            "d1",
            1_000,
        ),
        None => observe_edit(
            &conn,
            &mut s,
            &case.original,
            &case.corrected,
            "capture",
            Some(&case.language),
            Close::NextDictation,
            1_000,
        ),
    }
    .unwrap();
    let proposed = out
        .report
        .added
        .iter()
        .filter(|r| require(&conn, r.id).unwrap().state == "proposed")
        .count();
    FirstSight {
        acted: s.word_replacements.len() > rules_before,
        visible: !out.notices.is_empty() || proposed > 0,
        stored: !out.report.added.is_empty(),
    }
}

/// Before (Phase A: the read at the next dictation judged as it stood) and
/// after (the typed snapshots with the observation rules): how many of the
/// review's 15 mid-edit shapes act, show, or are stored at first sight.
#[test]
fn mid_edit_shapes_left_before_the_next_dictation_no_longer_act() {
    let cases: Vec<Case> = corpus().into_iter().filter(|c| c.kind == "M").collect();
    assert_eq!(cases.len(), 15);
    let mut before = (0, 0, 0);
    let mut after = (0, 0, 0);
    let mut still_act = Vec::new();
    for case in &cases {
        // Phase A's path: the same final text, no snapshots.
        let b = first_sight(case, None);
        let a = first_sight(case, Some(typed(case)));
        before.0 += b.acted as usize;
        before.1 += b.visible as usize;
        before.2 += b.stored as usize;
        after.0 += a.acted as usize;
        after.1 += a.visible as usize;
        after.2 += a.stored as usize;
        if a.acted || a.visible {
            still_act.push(format!("{:?} -> {:?}", case.original, case.corrected));
        }
    }
    println!(
        "mid-edit shapes (15), first sight at the next dictation: before acted {} visible {} \
         stored {}; after acted {} visible {} stored {}",
        before.0, before.1, before.2, after.0, after.1, after.2
    );
    // Phase A acted on half-typed names read at the next dictation. Capture
    // now waits for a second dictation, with or without the reading.
    assert_eq!(before.0, 0, "acted on a half-typed name at first sight");
    assert!(still_act.is_empty(), "still act or show: {still_act:#?}");
}

/// The cost: term corrections typed and left with the caret on the word
/// wait for a second dictation; moved on, they act as before.
#[test]
fn typed_term_fixes_act_once_the_caret_moves_on() {
    let cases: Vec<Case> = corpus().into_iter().filter(|c| c.kind == "T").collect();
    let mut glued = 0;
    let mut moved = 0;
    let mut phase_a = 0;
    for case in &cases {
        phase_a += first_sight(case, None).acted as usize;
        glued += first_sight(case, Some(typed(case))).acted as usize;
        let mut snapshots = typed(case);
        snapshots.last_mut().unwrap().caret = Caret::Outside;
        moved += first_sight(case, Some(snapshots)).acted as usize;
    }
    println!(
        "term fixes (18), act at first sight: Phase A {phase_a}; typed, caret left on the \
         word {glued}; typed, caret moved on {moved}"
    );
    assert_eq!(moved, phase_a, "a finished fix acts as it did");
}
