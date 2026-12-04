//! Correction Lab and playground commands (debug mode). Every command works
//! on one of the two sandboxes in `dictionary_bench::BenchState`, named by
//! its `sandbox` argument; none reads `dictionary.db`. Every command
//! refuses while debug mode is off. `bench_reset` with a seed and
//! `bench_apply_traced` only read settings. `bench_keep`, which the
//! playground calls on an explicit click, is the one write to settings,
//! and it copies only the playground's sandbox: nothing done in the
//! Correction Lab ever reaches the real settings.

use crate::dictionary_bench::{
    parse_close, parse_read, BenchReport, BenchSandbox, BenchSnapshot, BenchState,
};
use crate::playground::{require_debug_mode, TraceChange};
use crate::settings::WordReplacement;
use serde::Serialize;
use specta::Type;
use tauri::{AppHandle, Emitter, State};

fn text(err: anyhow::Error) -> String {
    err.to_string()
}

/// A new, empty sandbox; with `seed_from_settings`, it starts with a copy
/// of the current Custom Words, word replacements, spoken languages, and
/// Experimental switch.
#[tauri::command]
#[specta::specta]
pub async fn bench_reset(
    app: AppHandle,
    bench: State<'_, BenchState>,
    sandbox: BenchSandbox,
    seed_from_settings: bool,
) -> Result<BenchSnapshot, String> {
    require_debug_mode(&app)?;
    let seed = seed_from_settings.then(|| crate::settings::get_settings(&app));
    bench.reset(sandbox, seed.as_ref()).map_err(text)
}

/// Learns from one edit in the sandbox and explains every step.
/// `source` is "history", "capture", or "fuzzy". `close` is how a capture
/// was read: "next_dictation" and "stable" are final; "focus_change",
/// "idle", or none may be mid-edit. A History edit is always final. With no
/// snapshots, only the Final and Scope rules can apply.
#[tauri::command]
#[specta::specta]
#[allow(clippy::too_many_arguments)]
pub async fn bench_observe(
    app: AppHandle,
    bench: State<'_, BenchState>,
    sandbox: BenchSandbox,
    original: String,
    corrected: String,
    source: String,
    dictation_id: Option<String>,
    language: Option<String>,
    close: Option<String>,
) -> Result<BenchReport, String> {
    require_debug_mode(&app)?;
    let close = parse_read(close.as_deref()).map_err(text)?;
    bench
        .with(sandbox, |sandbox| {
            sandbox.observe(
                &original,
                &corrected,
                &source,
                dictation_id.as_deref(),
                language.as_deref(),
                close,
            )
        })
        .map_err(text)
}

/// Replays a capture anchor in the sandbox: `pasted` lands in an empty
/// field, each snapshot is the field after one edit step, and the anchor
/// closes by `close`: "next_dictation" (a few seconds later),
/// "next_dictation_now" (right after the last step), "focus_change" (read
/// once, then 30 s of still text), or "idle" (30 s of still text). The
/// report shows the snapshots, the close, and the rules on the reading.
#[tauri::command]
#[specta::specta]
#[allow(clippy::too_many_arguments)]
pub async fn bench_capture(
    app: AppHandle,
    bench: State<'_, BenchState>,
    sandbox: BenchSandbox,
    snapshots: Vec<String>,
    close: String,
    pasted: String,
    dictation_id: Option<String>,
    language: Option<String>,
) -> Result<BenchReport, String> {
    require_debug_mode(&app)?;
    let close = parse_close(&close).map_err(text)?;
    bench
        .with(sandbox, |sandbox| {
            sandbox.capture(
                &pasted,
                &snapshots,
                close,
                dictation_id.as_deref(),
                language.as_deref(),
            )
        })
        .map_err(text)
}

/// Answers a sandbox row as the overlay would: "accept", "reject", "undo",
/// or "accept_in_language".
#[tauri::command]
#[specta::specta]
pub async fn bench_act(
    app: AppHandle,
    bench: State<'_, BenchState>,
    sandbox: BenchSandbox,
    pair_id: i64,
    action: String,
) -> Result<BenchSnapshot, String> {
    require_debug_mode(&app)?;
    bench
        .with(sandbox, |sandbox| sandbox.act(pair_id, &action))
        .map_err(text)
}

/// What the exact tier writes for `text` with the sandbox's rules.
#[tauri::command]
#[specta::specta]
pub async fn bench_apply(
    app: AppHandle,
    bench: State<'_, BenchState>,
    sandbox: BenchSandbox,
    text: String,
    language: Option<String>,
) -> Result<String, String> {
    require_debug_mode(&app)?;
    bench
        .with(sandbox, |sandbox| {
            Ok(sandbox.apply(&text, language.as_deref()))
        })
        .map_err(self::text)
}

/// The sandbox's learning rows, rules, and words.
#[tauri::command]
#[specta::specta]
pub async fn bench_state(
    app: AppHandle,
    bench: State<'_, BenchState>,
    sandbox: BenchSandbox,
) -> Result<BenchSnapshot, String> {
    require_debug_mode(&app)?;
    bench
        .with(sandbox, |sandbox| sandbox.snapshot())
        .map_err(text)
}

/// What the playground shows for a dictation: the text the pipeline writes
/// for the model's text with the sandbox's words and rules, and each change
/// as a span of that text.
#[derive(Serialize, Debug, Clone, Type)]
pub struct BenchTraced {
    pub text: String,
    pub changes: Vec<TraceChange>,
}

/// [`bench_apply`] for the playground: runs the model's text `heard` through
/// the exact tier, filler removal, and normalization with the sandbox's
/// rules, and says where each change landed.
#[tauri::command]
#[specta::specta]
pub async fn bench_apply_traced(
    app: AppHandle,
    bench: State<'_, BenchState>,
    sandbox: BenchSandbox,
    heard: String,
    language: Option<String>,
) -> Result<BenchTraced, String> {
    require_debug_mode(&app)?;
    let base = crate::settings::get_settings(&app);
    bench
        .with(sandbox, |sandbox| {
            let (text, changes) = sandbox.apply_traced(&heard, language.as_deref(), &base);
            let changes = crate::playground::for_frontend(&text, changes);
            Ok(BenchTraced { text, changes })
        })
        .map_err(self::text)
}

/// Removes a Custom Word from the sandbox.
#[tauri::command]
#[specta::specta]
pub async fn bench_remove_word(
    app: AppHandle,
    bench: State<'_, BenchState>,
    sandbox: BenchSandbox,
    word: String,
) -> Result<BenchSnapshot, String> {
    require_debug_mode(&app)?;
    bench
        .with(sandbox, |sandbox| sandbox.remove_word(&word))
        .map_err(text)
}

/// Removes a word replacement from the sandbox.
#[tauri::command]
#[specta::specta]
pub async fn bench_remove_rule(
    app: AppHandle,
    bench: State<'_, BenchState>,
    sandbox: BenchSandbox,
    rule: WordReplacement,
) -> Result<BenchSnapshot, String> {
    require_debug_mode(&app)?;
    bench
        .with(sandbox, |sandbox| sandbox.remove_rule(&rule))
        .map_err(text)
}

/// What [`bench_keep`] copied into the real settings.
#[derive(Serialize, Debug, Clone, Type)]
pub struct BenchKept {
    pub words: Vec<String>,
    pub rules: Vec<WordReplacement>,
}

/// Copies the playground sandbox's new Custom Words and word replacements
/// into the real settings. A kept rule replaces a real one for the same
/// heard words and language. This is the only bench command that writes
/// real data; the playground calls it only on an explicit click. The
/// Correction Lab's sandbox is never copied.
#[tauri::command]
#[specta::specta]
pub async fn bench_keep(app: AppHandle, bench: State<'_, BenchState>) -> Result<BenchKept, String> {
    require_debug_mode(&app)?;
    let mut settings = crate::settings::get_settings(&app);
    let (words, rules) = bench
        .with(BenchSandbox::Playground, |sandbox| {
            Ok(sandbox.additions(&settings))
        })
        .map_err(text)?;
    if words.is_empty() && rules.is_empty() {
        return Ok(BenchKept { words, rules });
    }
    settings.custom_words.extend(words.iter().cloned());
    for rule in &rules {
        let from = rule.from.trim().to_lowercase();
        settings
            .word_replacements
            .retain(|r| !(r.from.trim().to_lowercase() == from && r.language == rule.language));
        settings.word_replacements.push(rule.clone());
    }
    crate::settings::write_settings(&app, settings);
    // The settings window reloads settings on this event.
    let _ = app.emit(crate::dictionary_store::ENTRIES_CHANGED_EVENT, ());
    Ok(BenchKept { words, rules })
}
