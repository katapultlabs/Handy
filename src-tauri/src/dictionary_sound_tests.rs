//! Tests of the sound tier. Every name here is invented: "Yoifer" stands for
//! a Spanish name the model writes as letter clumps ("JFE", "JFR", "JFER").

use super::*;
use crate::settings::{get_default_settings, WordReplacement};

fn settings(words: &[&str], rules: &[(&str, &str)]) -> AppSettings {
    let mut s = get_default_settings();
    s.experimental_enabled = true;
    s.spoken_languages = vec!["en".into(), "es".into()];
    s.custom_words = words.iter().map(|w| w.to_string()).collect();
    s.word_replacements = rules
        .iter()
        .map(|(from, to)| WordReplacement {
            from: from.to_string(),
            to: to.to_string(),
            language: None,
            match_case: false,
        })
        .collect();
    s
}

fn key(s: &str) -> String {
    String::from_utf8(s.as_bytes().to_vec()).unwrap()
}

fn k(bytes: Key) -> String {
    String::from_utf8(bytes).unwrap()
}

fn fix(matcher: &SoundMatcher, text: &str) -> String {
    matcher.apply(text).0
}

// --- keys ------------------------------------------------------------------

#[test]
fn english_and_spanish_keys_share_one_alphabet() {
    assert_eq!(k(key_es("Yoifer")), key("YVFVR"));
    assert_eq!(k(key_en("Yoifer")), key("YVFVR"));
    // English j and Spanish y meet in Y; Spanish j and English h in H.
    assert_eq!(k(key_en("Jeifer")), key("YVFVR"));
    assert_eq!(k(key_es("Yeyfer")), key("YVFVR"));
    assert_eq!(k(key_es("Jaime")), key("HVMV"));
    assert_eq!(k(key_en("Haime")), key("HVM"));
    // Spanish: silent h, v = b, z and soft c = s, ll = y, qu = k, ñ.
    assert_eq!(k(key_es("Hernán")), key("VRNVN"));
    assert_eq!(k(key_es("Valle")), key("BVYV"));
    assert_eq!(k(key_es("Zuleta")), k(key_es("Suleta")));
    assert_eq!(k(key_es("Cecilia")), key("SVSVLV"));
    assert_eq!(k(key_es("Quique")), key("KVKV"));
    assert_eq!(k(key_es("Muñoz")), key("MVNYVS"));
    assert_eq!(k(key_es("Guillermo")), key("GVYVRMV"));
    // English: ph = f, soft c, th, silent k and final e.
    assert_eq!(k(key_en("Philippe")), key("FVLVP"));
    assert_eq!(k(key_en("Knight")), key("NVT"));
    assert_eq!(k(key_en("Blake")), key("BLVK"));
}

#[test]
fn a_letter_clump_is_also_read_as_its_spelled_letters() {
    let langs = [Lang::En, Lang::Es];
    let readings = readings_of(&["JFR"], &langs, &[true]);
    let readings: Vec<String> = readings.into_iter().map(k).collect();
    // jay-ef-ar
    assert!(readings.contains(&key("YVFVR")), "{readings:?}");
    // jota-efe-erre
    assert!(readings.contains(&key("HVTVFVRV")), "{readings:?}");
    // As a word, too.
    assert!(readings.contains(&key("YFR")), "{readings:?}");
}

#[test]
fn similarity_needs_the_same_first_sound_and_enough_length() {
    assert_eq!(similarity(b"YVFVR", b"YVFVR"), 1.0);
    assert!((similarity(b"YVFV", b"YVFVR") - 0.8).abs() < 1e-6);
    assert_eq!(similarity(b"HVFVR", b"YVFVR"), 0.0);
    assert_eq!(similarity(b"YV", b"YV"), 0.0);
}

#[test]
fn token_kinds() {
    let langs = [Lang::En, Lang::Es];
    assert_eq!(token_kind("JFE", false, &langs), TokenKind::Clump);
    assert_eq!(token_kind("JFr", false, &langs), TokenKind::Clump);
    assert_eq!(token_kind("jfer", false, &langs), TokenKind::Odd);
    assert_eq!(token_kind("Jeifer", false, &langs), TokenKind::Name);
    assert_eq!(token_kind("Jeifer", true, &langs), TokenKind::Plain);
    // Stop words, common acronyms, numbers, and plain words never change.
    for plain in [
        "DE", "LA", "IT", "API", "CEO", "OK", "hmm", "R2D2", "casa", "versal",
    ] {
        assert_eq!(
            token_kind(plain, false, &langs),
            TokenKind::Plain,
            "{plain}"
        );
    }
}

// --- the motivating case ---------------------------------------------------

#[test]
fn letter_clumps_become_the_word_before_any_fix() {
    let m = SoundMatcher::new(&settings(&["Yoifer"], &[]), &SoundState::default());
    assert_eq!(
        fix(&m, "Y JFR está programado para ejecutar."),
        "Y Yoifer está programado para ejecutar."
    );
    assert_eq!(
        fix(&m, "Y JFE está programado."),
        "Y Yoifer está programado."
    );
    // A pronounceable spelling waits for evidence that the model mishears
    // this word: it could be a real name.
    assert_eq!(
        fix(&m, "Le dije a Jeifer que sí."),
        "Le dije a Jeifer que sí."
    );
}

#[test]
fn one_fix_covers_unseen_spellings() {
    // The person fixed "JFER" once (a History edit made this rule).
    let s = settings(&["Yoifer"], &[("JFER", "Yoifer")]);
    let m = SoundMatcher::new(&s, &SoundState::default());
    for (heard, want) in [
        ("Y JFE está programado.", "Y Yoifer está programado."),
        ("Y JFE está programado.", "Y Yoifer está programado."),
        ("e JFR está programado.", "e Yoifer está programado."),
        ("Le dije a Jeifer que sí.", "Le dije a Yoifer que sí."),
        ("Le dije a Yeyfer que sí.", "Le dije a Yoifer que sí."),
        ("I told jfr about it.", "I told Yoifer about it."),
    ] {
        assert_eq!(fix(&m, heard), want, "{heard}");
    }
    // The taught form itself, in any casing, is the exact tier's rule: the
    // sound tier leaves it.
    assert_eq!(fix(&m, "Y JFER está."), "Y JFER está.");
    assert_eq!(fix(&m, "I told jfer."), "I told jfer.");
}

#[test]
fn the_changes_are_traced_as_sound() {
    let m = SoundMatcher::new(&settings(&["Yoifer"], &[]), &SoundState::default());
    let (out, spans, hits) = m.apply("Y JFR está.");
    assert_eq!(out, "Y Yoifer está.");
    assert_eq!(spans.len(), 1);
    assert_eq!(&out[spans[0].start..spans[0].end], "Yoifer");
    assert_eq!(spans[0].heard, "JFR");
    assert_eq!(spans[0].kind, ChangeKind::Sound);
    assert_eq!(hits[0].term, "Yoifer");
}

// --- safety ----------------------------------------------------------------

/// The controls of the evaluation: ordinary words and real names that sound
/// like a term must stay as the model wrote them.
#[test]
fn the_controls_stay_untouched() {
    let words = [
        "Katapult",
        "Vercel",
        "Claude Design",
        "UX/UI",
        "Omarchy",
        "Pereira",
        "Blumer",
        "Cerritos",
        "WorkOS",
        "Medellín",
        "Tomás",
    ];
    let rules = [
        ("catapult", "Katapult"),
        ("Verselle", "Vercel"),
        ("claw design", "Claude Design"),
        ("Bloomer", "Blumer"),
        ("Pereda", "Pereira"),
        ("cerritos", "Cerritos"),
    ];
    let controls = [
        "She was a late bloomer, but now she runs the whole department.",
        "That rose bush is a slow bloomer this year.",
        "Good cloud design starts with clear limits on cost.",
        "We are moving our servers to the cloud, and the design is almost done.",
        "Le pedí a Pereira que me ayudara con la mudanza.",
        "Le dije a Pereira que llegaba tarde.",
        "Escribe el título en versal y el resto en minúscula.",
        "Thomas Edison did not invent the light bulb alone.",
        "My neighbor Thomas fixes old motorcycles.",
        "Thomas es el nuevo profesor de inglés del colegio.",
        "Subimos a los cerritos para ver el atardecer.",
        "The kids built a small catapult out of popsicle sticks.",
        "Los niños hicieron una catapulta con cucharas de palo.",
        "Mi tía vende ropa interior: blúmer, medias y pijamas.",
        "I bought a versatile wrench at the hardware store.",
        "The verse in that song is better than the chorus.",
        "Claude Monet painted the same pond many times.",
        "We shipped the API and the CEO signed it OK.",
    ];
    // As configured, and with every term already written once as a
    // non-word, so a capitalized word may be taken for a misspelling (the
    // strictest case).
    for state in [SoundState::default(), hard_terms(&words)] {
        let m = SoundMatcher::new(&settings(&words, &rules), &state);
        for text in controls {
            assert_eq!(fix(&m, text), text);
        }
    }
}

/// Common capitalized words that the cross-language classes read like a
/// Spanish name stay, even for a term the model mishears. A misspelling of
/// that term still changes.
#[test]
fn common_names_stay_but_misspellings_change() {
    let words = ["Yorman", "Yeison", "Tomás"];
    let m = SoundMatcher::new(&settings(&words, &[]), &hard_terms(&words));
    for text in [
        "The German team won the match.",
        "Ask Jason to send the invoice.",
        "My neighbor Thomas fixes old motorcycles.",
    ] {
        assert_eq!(fix(&m, text), text);
    }
    assert_eq!(
        fix(&m, "Hablé con Jorman sobre el presupuesto."),
        "Hablé con Yorman sobre el presupuesto."
    );
    // At a sentence start a capital says nothing, so it stays.
    assert_eq!(fix(&m, "Jorman llegó."), "Jorman llegó.");
}

/// Every term with a non-word form, so it counts as one the model mishears:
/// the strictest setting for the controls.
fn hard_terms(words: &[&str]) -> SoundState {
    let mut state = SoundState::default();
    for (i, word) in words.iter().enumerate() {
        state.terms.insert(
            fold_key(word),
            TermState {
                threshold: None,
                forms: vec![(format!("QX{i}Z"), FormClass::NotAWord)],
                rejected: Vec::new(),
            },
        );
    }
    state
}

#[test]
fn a_stop_word_is_never_deleted_or_merged() {
    let m = SoundMatcher::new(&settings(&["Yoifer"], &[]), &SoundState::default());
    // "a" and "Y" stay; only the clump changes.
    assert_eq!(fix(&m, "a JFR y a JFE"), "a Yoifer y a Yoifer");
    // Neighbouring ordinary words are never part of a span.
    assert_eq!(fix(&m, "casa JFR fue"), "casa Yoifer fue");
}

#[test]
fn a_rejected_surface_never_matches_again() {
    let mut state = SoundState::default();
    state.terms.insert(
        "yoifer".into(),
        TermState {
            threshold: None,
            forms: Vec::new(),
            rejected: vec!["JFR".into()],
        },
    );
    let m = SoundMatcher::new(&settings(&["Yoifer"], &[]), &state);
    assert_eq!(fix(&m, "Y JFR está."), "Y JFR está.");
    assert_eq!(fix(&m, "Y JFE está."), "Y Yoifer está.");
}

#[test]
fn a_raised_threshold_drops_the_weaker_matches() {
    let mut state = SoundState::default();
    state.terms.insert(
        "yoifer".into(),
        TermState {
            threshold: Some(0.9),
            ..Default::default()
        },
    );
    let m = SoundMatcher::new(&settings(&["Yoifer"], &[]), &state);
    // JFR spells as "jay ef ar", exactly the word; JFE only 0.8.
    assert_eq!(fix(&m, "Y JFR está."), "Y Yoifer está.");
    assert_eq!(fix(&m, "Y JFE está."), "Y JFE está.");
}

#[test]
fn two_terms_that_sound_alike_leave_the_span_alone() {
    let m = SoundMatcher::new(
        &settings(&["Yoifer", "Yeifer"], &[]),
        &SoundState::default(),
    );
    assert_eq!(fix(&m, "Y JFR está."), "Y JFR está.");
}

#[test]
fn a_custom_word_or_a_rule_side_is_the_exact_tiers() {
    let m = SoundMatcher::new(
        &settings(&["Yoifer", "JFK"], &[("JFR", "Jefferson")]),
        &SoundState::default(),
    );
    assert_eq!(fix(&m, "JFK y JFR"), "JFK y JFR");
}

#[test]
fn a_multi_word_term_matches_a_split_non_word() {
    let m = SoundMatcher::new(&settings(&["Yoifer Ruiz"], &[]), &SoundState::default());
    assert_eq!(
        fix(&m, "hablé con JFR RWS ayer"),
        "hablé con Yoifer Ruiz ayer"
    );
    // Ordinary words around it never join.
    assert_eq!(fix(&m, "the ruins quintet"), "the ruins quintet");
    assert_eq!(fix(&m, "JFR ruiz"), "JFR ruiz");
}

#[test]
fn a_term_at_a_sentence_start_keeps_its_capital() {
    let m = SoundMatcher::new(&settings(&["Yoifer"], &[]), &SoundState::default());
    assert_eq!(fix(&m, "JFR llegó."), "Yoifer llegó.");
}

#[test]
fn would_write_and_score_answer_for_the_learner() {
    let s = settings(&["Yoifer"], &[("JFER", "Yoifer")]);
    let m = SoundMatcher::new(&s, &SoundState::default());
    assert_eq!(m.would_write("JFE"), Some("Yoifer"));
    assert_eq!(m.would_write("casa"), None);
    let (score, threshold) = m.score("JFE", "Yoifer").unwrap();
    assert!(score >= threshold);
    assert!(m.score("JFE", "Nobody").is_none());
}

#[test]
fn heard_classes() {
    let spoken = vec!["en".to_string(), "es".to_string()];
    assert_eq!(heard_class("JFER", &spoken), FormClass::NotAWord);
    assert_eq!(heard_class("jfr kntro", &spoken), FormClass::NotAWord);
    assert_eq!(heard_class("claw design", &spoken), FormClass::Phrase);
    assert_eq!(heard_class("Jeifer", &spoken), FormClass::Word);
    assert_eq!(heard_class("con el", &spoken), FormClass::Word);
}

// --- the learner, end to end ----------------------------------------------

mod learner {
    use super::*;
    use crate::dictionary::Close;
    use crate::dictionary_store::{load_sound_state, observe_edit, record_sound_applied};
    use rusqlite::Connection;

    fn fresh() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::dictionary_db::ensure_learning_tables(&conn).unwrap();
        conn
    }

    fn edit(
        conn: &Connection,
        s: &mut AppSettings,
        original: &str,
        corrected: &str,
        source: &str,
        close: Close,
        now: i64,
    ) {
        observe_edit(conn, s, original, corrected, source, Some("es"), close, now).unwrap();
    }

    fn matcher(conn: &Connection, s: &AppSettings) -> SoundMatcher {
        SoundMatcher::new(s, &load_sound_state(conn).unwrap())
    }

    #[test]
    fn one_history_fix_teaches_the_word_and_its_sound() {
        let (conn, mut s) = (fresh(), settings(&[], &[]));
        edit(
            &conn,
            &mut s,
            "Y JFE está programado para ejecutar.",
            "Y Yoifer está programado para ejecutar.",
            "history",
            Close::Saved,
            1_000,
        );
        assert!(s.custom_words.iter().any(|w| w == "Yoifer"), "{s:?}");
        let m = matcher(&conn, &s);
        for heard in ["Y JFR está.", "e JFER está.", "con Jeifer", "con Yeyfer"] {
            assert!(fix(&m, heard).contains("Yoifer"), "{heard}");
        }
        assert_eq!(
            fix(&m, "Le pedí a Pereira café."),
            "Le pedí a Pereira café."
        );
    }

    #[test]
    fn two_captures_with_different_spellings_make_the_word() {
        let (conn, mut s) = (fresh(), settings(&[], &[]));
        // Not final: each alone is held.
        edit(
            &conn,
            &mut s,
            "Y JFE está programado.",
            "Y Yoifer está programado.",
            "capture",
            Close::Unknown,
            1_000,
        );
        assert!(s.custom_words.is_empty());
        edit(
            &conn,
            &mut s,
            "e JFR está programado.",
            "e Yoifer está programado.",
            "capture",
            Close::Unknown,
            2_000,
        );
        assert!(s.custom_words.iter().any(|w| w == "Yoifer"), "{s:?}");
        let state = load_sound_state(&conn).unwrap();
        let forms = &state.term("Yoifer").unwrap().forms;
        assert_eq!(forms.len(), 2, "{forms:?}");
        assert!(fix(&matcher(&conn, &s), "con Yeyfer hoy").contains("Yoifer"));
    }

    #[test]
    fn a_revert_rejects_the_surface_and_raises_the_bar() {
        let (conn, mut s) = (fresh(), settings(&["Yoifer"], &[]));
        let before = matcher(&conn, &s);
        assert_eq!(fix(&before, "Y JFE está."), "Y Yoifer está.");
        record_sound_applied(
            &conn,
            "Y Yoifer está.",
            &[("Yoifer".into(), "JFE".into())],
            900,
        )
        .unwrap();
        edit(
            &conn,
            &mut s,
            "Y Yoifer está.",
            "Y JFE está.",
            "capture",
            Close::NextDictation,
            1_000,
        );
        // No pair "Yoifer → JFE" is learned.
        assert!(s.word_replacements.is_empty(), "{s:?}");
        let state = load_sound_state(&conn).unwrap();
        let term = state.term("Yoifer").unwrap();
        assert_eq!(term.rejected, vec!["JFE".to_string()]);
        assert!(term.threshold.unwrap() > START_THRESHOLD);
        let after = matcher(&conn, &s);
        assert_eq!(fix(&after, "Y JFE está."), "Y JFE está.");
    }

    #[test]
    fn a_kept_change_nudges_the_bar_down() {
        let (conn, mut s) = (fresh(), settings(&["Yoifer"], &[]));
        record_sound_applied(
            &conn,
            "Y Yoifer está listo.",
            &[("Yoifer".into(), "JFR".into())],
            900,
        )
        .unwrap();
        edit(
            &conn,
            &mut s,
            "Y Yoifer está listo.",
            "Y Yoifer está listo ya.",
            "capture",
            Close::Stable,
            1_000,
        );
        let threshold = load_sound_state(&conn)
            .unwrap()
            .term("Yoifer")
            .and_then(|t| t.threshold)
            .unwrap();
        assert!((ACCEPT_FLOOR..START_THRESHOLD).contains(&threshold));
    }

    #[test]
    fn a_fix_the_tier_scored_just_too_low_lowers_the_bar() {
        let (conn, mut s) = (fresh(), settings(&["Yoifer"], &[]));
        let raised = SoundState {
            terms: [(
                "yoifer".to_string(),
                TermState {
                    threshold: Some(0.9),
                    ..Default::default()
                },
            )]
            .into(),
        };
        // Start from a raised bar: JFE scores 0.8 and is missed.
        conn.execute(
            "INSERT INTO sound_terms (term_key, threshold, updated_at) VALUES ('yoifer', 0.9, 0)",
            [],
        )
        .unwrap();
        assert_eq!(
            fix(&SoundMatcher::new(&s, &raised), "Y JFE está."),
            "Y JFE está."
        );
        edit(
            &conn,
            &mut s,
            "Y JFE está.",
            "Y Yoifer está.",
            "history",
            Close::Saved,
            1_000,
        );
        let threshold = load_sound_state(&conn)
            .unwrap()
            .term("Yoifer")
            .and_then(|t| t.threshold)
            .unwrap();
        assert!((threshold - 0.8).abs() < 1e-4, "{threshold}");
        assert!(threshold >= FLOOR);
    }
}

// --- cost --------------------------------------------------------------------

/// Per-dictation cost with 100 terms. Run with
/// `cargo test --release dictionary_sound::tests::benchmark -- --ignored --nocapture`.
#[test]
#[ignore]
fn benchmark() {
    let mut words: Vec<String> = (0..96)
        .map(|i| {
            let syllables = ["ka", "lo", "mi", "ru", "te", "sa", "vo", "ni", "pe", "zu"];
            format!(
                "{}{}{}",
                capitalize_first(syllables[i % 10]),
                syllables[(i / 10) % 10],
                syllables[(i * 7) % 10]
            )
        })
        .collect();
    words.extend(["Yoifer", "Ruiz Quintero", "WorkOS", "Medellín"].map(String::from));
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let s = settings(&words, &[("JFER", "Yoifer")]);
    let text = "Bueno, entonces le dije a JFE que el informe de ventas está listo y que \
                Jeifer lo revise mañana con el equipo de Medellín, porque the quarterly \
                report is due next week and we need more data from the API before the \
                CEO signs off. Después hablamos con rwz kntro sobre el despliegue en \
                WorkOS y la reunión del jueves con Pereira en Bogotá.";
    let build = std::time::Instant::now();
    let m = SoundMatcher::new(&s, &SoundState::default());
    let build = build.elapsed();
    let rounds = 2_000;
    let start = std::time::Instant::now();
    let mut changed = 0;
    for _ in 0..rounds {
        changed += m.apply(std::hint::black_box(text)).2.len();
    }
    let per = start.elapsed() / rounds;
    println!(
        "sound tier: {} terms, build {:?}, {} words, {:?} per dictation ({} changes)",
        words.len(),
        build,
        text.split_whitespace().count(),
        per,
        changed / rounds as usize
    );
    assert!(per < std::time::Duration::from_millis(5));
}
