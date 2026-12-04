//! Tests of the sound tier. Every name here is invented or generic: "Yoifer"
//! stands for a Spanish name the model writes as letter clumps ("JFE",
//! "JFR", "JFER").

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

/// Per term, forms the person taught (stored evidence, no rule).
fn taught(forms: &[(&str, &str)]) -> SoundState {
    let mut state = SoundState::default();
    for (term, form) in forms {
        state
            .terms
            .entry(fold_key(term))
            .or_default()
            .forms
            .push(SoundForm::taught(form));
    }
    state
}

/// Per term, forms that were only seen: no evidence.
fn seen(forms: &[(&str, &str)]) -> SoundState {
    let mut state = SoundState::default();
    for (term, form) in forms {
        state
            .terms
            .entry(fold_key(term))
            .or_default()
            .forms
            .push(SoundForm::seen(form));
    }
    state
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

fn assert_unchanged(matcher: &SoundMatcher, texts: &[&str]) {
    for text in texts {
        assert_eq!(fix(matcher, text), *text);
    }
}

/// The owner-style word list: a company, products, places, and people.
const WORDS: &[&str] = &[
    "Katapult", "Vercel", "Pereira", "Cerritos", "Tamés", "Méndez", "Leeds", "Berta", "Rhodes",
    "Darío", "Yoifer",
];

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
    let spelled: Vec<String> = readings
        .iter()
        .filter(|r| r.spelled)
        .map(|r| k(r.key.clone()))
        .collect();
    let words: Vec<String> = readings
        .iter()
        .filter(|r| !r.spelled)
        .map(|r| k(r.key.clone()))
        .collect();
    // jay-ef-ar, jota-efe-erre
    assert!(spelled.contains(&key("YVFVR")), "{spelled:?}");
    assert!(spelled.contains(&key("HVTVFVRV")), "{spelled:?}");
    // As a word, too.
    assert!(words.contains(&key("YFR")), "{words:?}");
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
    assert_eq!(token_kind("TMS", false, &langs), TokenKind::Clump);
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

/// Review finding 1: digraphs count as one sound, abbreviations and plural
/// acronyms are words, and an acronym people can say is no letter clump.
#[test]
fn sayable_words_abbreviations_and_plural_acronyms_are_plain() {
    let langs = [Lang::En, Lang::Es];
    for plain in [
        // Consonant digraphs: one sound each.
        "months",
        "lights",
        "nights",
        "rights",
        "birthday",
        "strength",
        "thoughts",
        "twelfths",
        "highlights",
        "instrucciones",
        "construcción",
        "transcripción",
        "abstracto",
        "workshop",
        // Abbreviations.
        "Dr",
        "Mr",
        "Mrs",
        "Ms",
        "Sr",
        "Sra",
        "Srta",
        "St",
        "Jr",
        "Ltd",
        "km",
        "kg",
        "lbs",
        // Plural acronyms keep their s.
        "PRs",
        "PDFs",
        "KPIs",
        "IDs",
        "URLs",
        "SDKs",
        "LLMs",
        // Acronyms people can say.
        "REST",
        "SEO",
        "IDE",
        "UE",
        "NASA",
        "SENA",
        "DANE",
        "YAML",
        "CRUD",
        "POST",
    ] {
        assert_eq!(
            token_kind(plain, false, &langs),
            TokenKind::Plain,
            "{plain}"
        );
    }
    // Still not words: the model's letter clumps.
    for odd in ["jfr", "jfer", "kntro", "rwz"] {
        assert_eq!(token_kind(odd, false, &langs), TokenKind::Odd, "{odd}");
    }
}

#[test]
fn an_opening_mark_starts_a_sentence() {
    assert!(sentence_start("Hola. ¿Vienes mañana?", 8));
    assert!(sentence_start("dijo ¡Vienes!", 7));
    assert!(sentence_start("Hola. «Vienes» dijo.", 8));
    assert!(sentence_start("Hola. \"Vienes\" dijo.", 7));
    assert!(!sentence_start("I asked Vienes", 8));
}

#[test]
fn vowels_tell_names_with_the_same_consonants_apart() {
    let same = |a: &str, b: &str| {
        vowel_skeletons(a)
            .iter()
            .any(|v| vowel_skeletons(b).contains(v))
    };
    // English spellings of a Spanish ei keep the term's vowels.
    assert!(same("Jeifer", "Yeifer"));
    assert!(same("Jaifer", "Yeifer"));
    assert!(same("Jayfer", "Yeifer"));
    assert!(same("Yeyfer", "Yeifer"));
    assert!(same("Joifer", "Yoifer"));
    // Different vowels: different names.
    assert!(!same("Paris", "Pérez"));
    assert!(!same("Dumas", "Tamés"));
    assert!(!same("Sierra", "Sara"));
    assert!(!same("Louis", "Luis"));
    assert!(!same("Marty", "Marta"));
}

// --- evidence ------------------------------------------------------------------

/// Review findings 1 and 4: with no stored evidence for a term, the tier
/// writes nothing, letter clumps included.
#[test]
fn no_term_is_written_without_evidence() {
    let m = SoundMatcher::new(&settings(WORDS, &[]), &SoundState::default());
    assert_unchanged(
        &m,
        &[
            "I reviewed the PRs this morning.",
            "Abrí dos PRs en el repo.",
            "The TMS integration is done.",
            "El CRT está en el taller.",
            "I saw him three months ago.",
            "Turn off the lights please.",
            "Happy birthday to you.",
            "They have rights too.",
            "Hablé con el Dr. García ayer.",
            "Y JFR está programado para ejecutar.",
            "Y JFE está programado.",
        ],
    );
}

/// A form the store only saw (held, offered, a fuzzy guess) is no evidence.
#[test]
fn a_seen_form_is_no_evidence() {
    let s = settings(&["Yoifer", "Rust", "Knights"], &[]);
    let state = seen(&[("Yoifer", "JFE"), ("Rust", "REST"), ("Knights", "nights")]);
    let m = SoundMatcher::new(&s, &state);
    assert_unchanged(
        &m,
        &[
            "Y JFE está.",
            "Y JFR está.",
            "We expose a REST endpoint.",
            "I need some rest today.",
            "We worked three nights in a row.",
        ],
    );
}

/// Review finding 4: a taught clump matches with its case only, and a
/// taught word people say never matches by itself (that takes a rule).
#[test]
fn a_taught_form_matches_exactly_and_keeps_its_case() {
    let s = settings(&["Rust", "Knights"], &[]);
    let state = taught(&[("Rust", "REST"), ("Knights", "nights")]);
    let m = SoundMatcher::new(&s, &state);
    assert_unchanged(
        &m,
        &[
            "I need some rest today.",
            "The rest is easy.",
            "We worked three nights in a row.",
        ],
    );
    // The person fixed exactly "REST" to "Rust": that one comes back.
    assert_eq!(
        fix(&m, "We expose a REST endpoint."),
        "We expose a Rust endpoint."
    );
}

/// Taught from a word ("Tames" -> "Tamés"), a term is not one the model
/// spells, so a clump's spelled letters are not compared with it.
#[test]
fn ordinary_acronyms_stay_for_terms_taught_from_words() {
    let rules = [
        ("Pereda", "Pereira"),
        ("Tames", "Tamés"),
        ("cerritos", "Cerritos"),
        ("catapult", "Katapult"),
    ];
    let m = SoundMatcher::new(&settings(WORDS, &rules), &SoundState::default());
    assert_unchanged(
        &m,
        &[
            "I reviewed the PRs this morning.",
            "Abrí dos PRs en el repo.",
            "The TMS integration is done.",
            "El CRT está en el taller.",
            "El DMS y el TMS fallaron.",
        ],
    );
}

/// Review finding 1, the strictest case: each term taught from letters.
#[test]
fn sayable_words_stay_even_for_terms_taught_from_letters() {
    let state = taught(&[
        ("Méndez", "MNDZ"),
        ("Leeds", "LDS"),
        ("Berta", "BRT"),
        ("Rhodes", "RDS"),
        ("Darío", "DRY"),
        ("Pereira", "PRR"),
    ]);
    let m = SoundMatcher::new(&settings(WORDS, &[]), &state);
    assert_unchanged(
        &m,
        &[
            "I saw him three months ago.",
            "Turn off the lights please.",
            "Happy birthday to you.",
            "Feliz birthday, amigo.",
            "They have rights too.",
            "Hablé con el Dr. García ayer.",
            "I saw Dr Lee.",
            "La Sra García llamó.",
            "I reviewed the PRs this morning.",
        ],
    );
}

#[test]
fn plural_acronyms_keep_their_s() {
    let words = [
        "TV", "PDF", "KPI", "SDK", "MCP", "GPU", "API", "LLM", "Opus",
    ];
    let state = taught(&[("PDF", "PDQ"), ("KPI", "KPQ"), ("Opus", "PS")]);
    let m = SoundMatcher::new(&settings(&words, &[]), &state);
    assert_unchanged(
        &m,
        &[
            "Two TVs, three PDFs, our KPIs, both SDKs, the MCPs, four GPUs, the APIs, and LLMs.",
            "Our KPIs look fine.",
        ],
    );
}

// --- the motivating case ---------------------------------------------------

/// One fix ("JFER" -> "Yoifer", a rule from History) and the spellings the
/// model has not shown yet change too.
#[test]
fn one_fix_covers_unseen_spellings() {
    let s = settings(&["Yoifer"], &[("JFER", "Yoifer")]);
    let m = SoundMatcher::new(&s, &SoundState::default());
    for (heard, want) in [
        ("Y JFE está programado.", "Y Yoifer está programado."),
        ("e JFR está programado.", "e Yoifer está programado."),
        ("Le dije a Joifer que sí.", "Le dije a Yoifer que sí."),
        ("Le dije a Yoyfer que sí.", "Le dije a Yoifer que sí."),
        ("I told jfr about it.", "I told Yoifer about it."),
    ] {
        assert_eq!(fix(&m, heard), want, "{heard}");
    }
    // The taught form itself, in any casing, is the exact tier's rule: the
    // sound tier leaves it.
    assert_eq!(fix(&m, "Y JFER está."), "Y JFER está.");
    assert_eq!(fix(&m, "I told jfer."), "I told jfer.");
}

/// The same with the fix kept as stored evidence instead of a rule.
#[test]
fn a_stored_taught_form_teaches_like_a_rule() {
    let s = settings(&["Yoifer"], &[]);
    let m = SoundMatcher::new(&s, &taught(&[("Yoifer", "JFE")]));
    assert_eq!(fix(&m, "Y JFE está."), "Y Yoifer está.");
    assert_eq!(fix(&m, "Y JFR está."), "Y Yoifer está.");
    assert_eq!(
        fix(&m, "Le dije a Joifer que sí."),
        "Le dije a Yoifer que sí."
    );
}

#[test]
fn the_changes_are_traced_as_sound() {
    let s = settings(&["Yoifer"], &[("JFER", "Yoifer")]);
    let m = SoundMatcher::new(&s, &SoundState::default());
    let (out, spans, hits) = m.apply("Y JFR está.");
    assert_eq!(out, "Y Yoifer está.");
    assert_eq!(spans.len(), 1);
    assert_eq!(&out[spans[0].start..spans[0].end], "Yoifer");
    assert_eq!(spans[0].heard, "JFR");
    assert_eq!(spans[0].kind, ChangeKind::Sound);
    assert_eq!(hits[0].term, "Yoifer");
}

/// Review design concern: a dictation in a known language is read in that
/// language only. "Joifer" sounds like "Yoifer" only read in English.
#[test]
fn the_dictation_language_limits_the_readings() {
    let s = settings(&["Yoifer"], &[("JFER", "Yoifer")]);
    let m = SoundMatcher::new(&s, &SoundState::default());
    let text = "Le dije a Joifer que sí.";
    assert_eq!(m.apply_in(text, None).0, "Le dije a Yoifer que sí.");
    assert_eq!(m.apply_in(text, Some("en")).0, "Le dije a Yoifer que sí.");
    assert_eq!(m.apply_in(text, Some("es")).0, text);
    // The spelled letters of a clump stay compared in every language, for
    // a term taught from letters: the model spells with English names in
    // Spanish.
    assert_eq!(m.apply_in("Y JFR está.", Some("es")).0, "Y Yoifer está.");
    // "Yoyfer" reads the same in Spanish.
    assert_eq!(
        m.apply_in("Le dije a Yoyfer que sí.", Some("es")).0,
        "Le dije a Yoifer que sí."
    );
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
        "I reviewed the PRs this morning.",
        "The TMS integration is done.",
        "El CRT está en el taller.",
    ];
    // As configured, and with every term taught a non-word, so a
    // capitalized word may be taken for a misspelling and a clump is read
    // as letters (the strictest case).
    for state in [SoundState::default(), hard_terms(&words)] {
        let m = SoundMatcher::new(&settings(&words, &rules), &state);
        assert_unchanged(&m, &controls);
    }
}

/// Every term taught a letter clump, so it counts as one the model
/// mishears and spells: the strictest setting for the controls.
fn hard_terms(words: &[&str]) -> SoundState {
    let mut state = SoundState::default();
    for (i, word) in words.iter().enumerate() {
        let letter = (b'B' + i as u8) as char;
        state.terms.insert(
            fold_key(word),
            TermState {
                threshold: None,
                forms: vec![SoundForm::taught(&format!("QX{letter}Z"))],
                rejected: Vec::new(),
            },
        );
    }
    state
}

/// Review finding 4: one non-word form must not open a term to real names
/// and words that sound like it.
#[test]
fn one_non_word_form_does_not_open_real_names() {
    let cases: &[(&str, &str, &[&str])] = &[
        (
            "Sara",
            "SRH",
            &[
                "We hiked the Sierra Nevada.",
                "The war in Syria continues.",
                "I bought it at Zara yesterday.",
                "I asked Sarah about it.",
                "OpenAI released Sora today.",
            ],
        ),
        (
            "Marta",
            "MRT",
            &["I asked Marty about it.", "I asked Martha about it."],
        ),
        (
            "Luis",
            "LWS",
            &["She bought a Louis Vuitton bag.", "I met Lois today."],
        ),
        ("Tamés", "TMS", &["I read Alexandre Dumas in school."]),
        ("Pérez", "PRZ", &["Next week I fly to Paris."]),
        ("Matías", "MTS", &["I met Matthias in Berlin."]),
        ("Ana", "NNH", &["I asked Annie about it."]),
    ];
    for (term, form, texts) in cases {
        for state in [taught(&[(term, form)]), SoundState::default()] {
            let m = SoundMatcher::new(&settings(&[term], &[]), &state);
            assert_unchanged(&m, texts);
        }
        // Taught as a rule, too.
        let m = SoundMatcher::new(&settings(&[term], &[(form, term)]), &SoundState::default());
        assert_unchanged(&m, texts);
    }
}

/// Common capitalized words that the cross-language classes read like a
/// Spanish name stay, even for a term the model mishears. A misspelling of
/// that term still changes.
#[test]
fn common_names_stay_but_misspellings_change() {
    let words = ["Yorman", "Yeison", "Tomás"];
    let state = taught(&[("Yorman", "JRMN"), ("Yeison", "JSN"), ("Tomás", "TMS")]);
    let m = SoundMatcher::new(&settings(&words, &[]), &state);
    assert_unchanged(
        &m,
        &[
            "The German team won the match.",
            "Ask Jason to send the invoice.",
            "My neighbor Thomas fixes old motorcycles.",
        ],
    );
    assert_eq!(
        fix(&m, "Hablé con Jorman sobre el presupuesto."),
        "Hablé con Yorman sobre el presupuesto."
    );
    // At a sentence start a capital says nothing, so it stays.
    assert_eq!(fix(&m, "Jorman llegó."), "Jorman llegó.");
}

/// Review finding 15: "¿" and "¡" start a sentence, so the capital after
/// them says nothing.
#[test]
fn a_capital_after_an_opening_mark_is_no_name() {
    let m = SoundMatcher::new(&settings(&["Venus"], &[]), &taught(&[("Venus", "VNS")]));
    assert_unchanged(
        &m,
        &[
            "Hola. ¿Vienes mañana?",
            "Hola. Vienes mañana.",
            "Hola. ¡Vienes mañana!",
        ],
    );
}

/// Review finding 15: a span never has more words than the term, so a
/// neighbour is never deleted or merged.
#[test]
fn a_span_never_swallows_a_neighbour() {
    let m = SoundMatcher::new(
        &settings(&["Aida"], &[("Ayda", "Aida")]),
        &taught(&[("Aida", "ADH")]),
    );
    assert_unchanged(&m, &["la IDE UE es", "el IDE OEA dijo"]);
    let m = SoundMatcher::new(
        &settings(&["Yoifer"], &[("JFER", "Yoifer")]),
        &SoundState::default(),
    );
    assert_eq!(fix(&m, "Y JFR RR vino."), "Y Yoifer RR vino.");
    assert_eq!(fix(&m, "JFR HH came"), "Yoifer HH came");
}

#[test]
fn a_stop_word_is_never_deleted_or_merged() {
    let m = SoundMatcher::new(
        &settings(&["Yoifer"], &[("JFER", "Yoifer")]),
        &SoundState::default(),
    );
    // "a" and "Y" stay; only the clump changes.
    assert_eq!(fix(&m, "a JFR y a JFE"), "a Yoifer y a Yoifer");
    // Neighbouring ordinary words are never part of a span.
    assert_eq!(fix(&m, "casa JFR fue"), "casa Yoifer fue");
}

/// Review finding 4: a rejected surface never matches again, whatever its
/// score, and is no evidence.
#[test]
fn a_rejected_surface_never_matches_again() {
    let mut state = SoundState::default();
    state.terms.insert(
        "yoifer".into(),
        TermState {
            threshold: None,
            forms: vec![SoundForm::taught("JFE")],
            // JFR scores 1.0 ("jay ef ar").
            rejected: vec!["JFR".into()],
        },
    );
    let m = SoundMatcher::new(&settings(&["Yoifer"], &[]), &state);
    assert_eq!(fix(&m, "Y JFR está."), "Y JFR está.");
    assert_eq!(fix(&m, "Y JFE está."), "Y Yoifer está.");
    // A rejected form is no evidence: with nothing else, nothing changes.
    state
        .terms
        .get_mut("yoifer")
        .unwrap()
        .rejected
        .push("JFE".into());
    let m = SoundMatcher::new(&settings(&["Yoifer"], &[]), &state);
    assert_unchanged(&m, &["Y JFE está.", "Y JFER está.", "Y JFR está."]);
}

/// Review finding 4: the ceiling stops every sound match, even one scoring
/// 1.0; the person's exact forms still change.
#[test]
fn a_term_at_the_ceiling_stops_matching_by_sound() {
    let state = SoundState {
        terms: [(
            "yoifer".to_string(),
            TermState {
                threshold: Some(CEILING),
                forms: vec![SoundForm::taught("JFE")],
                rejected: Vec::new(),
            },
        )]
        .into(),
    };
    let m = SoundMatcher::new(&settings(&["Yoifer"], &[]), &state);
    assert_eq!(fix(&m, "Y JFR está."), "Y JFR está.");
    assert_eq!(fix(&m, "Y JFE está."), "Y Yoifer está.");
    // Four reverts from the start reach it.
    let mut threshold = START_THRESHOLD;
    for _ in 0..4 {
        threshold = (threshold + UNDO_STEP).clamp(FLOOR, CEILING);
    }
    assert!(threshold >= CEILING - 1e-4, "{threshold}");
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
    let s = settings(&["Yoifer"], &[("JFER", "Yoifer")]);
    let m = SoundMatcher::new(&s, &state);
    // JFR spells as "jay ef ar", exactly the word; JFE only 0.8.
    assert_eq!(fix(&m, "Y JFR está."), "Y Yoifer está.");
    assert_eq!(fix(&m, "Y JFE está."), "Y JFE está.");
}

#[test]
fn two_terms_that_sound_alike_leave_the_span_alone() {
    // Only one is taught; the other still makes the span ambiguous.
    let m = SoundMatcher::new(
        &settings(&["Yoifer", "Yeifer"], &[("JFER", "Yoifer")]),
        &SoundState::default(),
    );
    assert_eq!(fix(&m, "Y JFR está."), "Y JFR está.");
}

#[test]
fn a_custom_word_or_a_rule_side_is_the_exact_tiers() {
    let m = SoundMatcher::new(
        &settings(
            &["Yoifer", "JFK"],
            &[("JFR", "Jefferson"), ("JFER", "Yoifer")],
        ),
        &SoundState::default(),
    );
    assert_eq!(fix(&m, "JFK y JFR"), "JFK y JFR");
}

#[test]
fn a_multi_word_term_matches_a_split_non_word() {
    let m = SoundMatcher::new(
        &settings(&["Yoifer Ruiz"], &[("JFER RS", "Yoifer Ruiz")]),
        &SoundState::default(),
    );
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
    let m = SoundMatcher::new(
        &settings(&["Yoifer"], &[("JFER", "Yoifer")]),
        &SoundState::default(),
    );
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
    // Words people say, not letters: the learner must not act on them at
    // first sight as if they were.
    for word in ["REST", "SEO", "months", "lights", "nights", "Dr", "PRs"] {
        assert_eq!(heard_class(word, &spoken), FormClass::Word, "{word}");
    }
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
        for heard in ["Y JFR está.", "e JFER está.", "con Joifer", "con Yoyfer"] {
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
        // A held pair's form teaches the tier nothing yet.
        assert_eq!(
            fix(&matcher(&conn, &settings(&["Yoifer"], &[])), "Y JFR está."),
            "Y JFR está."
        );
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
        assert!(fix(&matcher(&conn, &s), "con Yoyfer hoy").contains("Yoifer"));
    }

    #[test]
    fn a_revert_rejects_the_surface_and_raises_the_bar() {
        let (conn, mut s) = (fresh(), settings(&["Yoifer"], &[("JFER", "Yoifer")]));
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
        assert!(
            !s.word_replacements.iter().any(|r| r.from == "Yoifer"),
            "{s:?}"
        );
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

    /// Review finding 4: a missed fix lowers the bar by one step only,
    /// never straight to the score.
    #[test]
    fn a_fix_the_tier_scored_just_too_low_lowers_the_bar_one_step() {
        let (conn, mut s) = (fresh(), settings(&["Yoifer"], &[("JFER", "Yoifer")]));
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
        assert!((threshold - (0.9 - MISS_STEP)).abs() < 1e-4, "{threshold}");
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
    let text = "Bueno, entonces le dije a JFE que el informe de ventas está listo y que \
                Jeifer lo revise mañana con el equipo de Medellín, porque the quarterly \
                report is due next week and we need more data from the API before the \
                CEO signs off. Después hablamos con rwz kntro sobre el despliegue en \
                WorkOS y la reunión del jueves con Pereira en Bogotá.";
    let run = |label: &str, s: &AppSettings| {
        let build = std::time::Instant::now();
        let m = SoundMatcher::new(s, &SoundState::default());
        let build = build.elapsed();
        let rounds = 2_000;
        let start = std::time::Instant::now();
        let mut changed = 0;
        for _ in 0..rounds {
            changed += m.apply(std::hint::black_box(text)).2.len();
        }
        let per = start.elapsed() / rounds;
        println!(
            "sound tier ({label}): {} terms, build {:?}, {} words, {:?} per dictation ({} changes)",
            words.len(),
            build,
            text.split_whitespace().count(),
            per,
            changed / rounds as usize
        );
        assert!(per < std::time::Duration::from_millis(5));
    };
    // As before: one term taught.
    run("one taught", &settings(&words, &[("JFER", "Yoifer")]));
    // Every term taught a clump, so every term is compared: the costliest.
    let rules: Vec<(String, String)> = words
        .iter()
        .enumerate()
        .map(|(i, word)| {
            let a = (b'B' + (i % 20) as u8) as char;
            let b = (b'B' + (i / 20) as u8) as char;
            (format!("Q{a}{b}Z"), word.to_string())
        })
        .collect();
    let mut rules: Vec<(&str, &str)> = rules
        .iter()
        .map(|(from, to)| (from.as_str(), to.as_str()))
        .collect();
    rules.push(("JFER", "Yoifer"));
    run("all taught", &settings(&words, &rules));
}
