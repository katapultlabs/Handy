//! Correction lab commands (debug mode). Every command works on the sandbox
//! in `dictionary_bench::BenchState`; none reads `dictionary.db` or writes
//! settings. `bench_reset` with a seed only reads a copy of settings.

use crate::dictionary_bench::{parse_close, parse_read, BenchReport, BenchSnapshot, BenchState};
use tauri::{AppHandle, State};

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
    seed_from_settings: bool,
) -> Result<BenchSnapshot, String> {
    let seed = seed_from_settings.then(|| crate::settings::get_settings(&app));
    bench.reset(seed.as_ref()).map_err(text)
}

/// Learns from one edit in the sandbox and explains every step.
/// `source` is "history", "capture", or "fuzzy". `close` is how a capture
/// was read: "next_dictation" is final; "focus_change", "idle", or none
/// may be mid-edit. A History edit is always final.
#[tauri::command]
#[specta::specta]
pub async fn bench_observe(
    bench: State<'_, BenchState>,
    original: String,
    corrected: String,
    source: String,
    dictation_id: Option<String>,
    language: Option<String>,
    close: Option<String>,
) -> Result<BenchReport, String> {
    let close = parse_read(close.as_deref()).map_err(text)?;
    bench
        .with(|sandbox| {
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
/// closes by `close` ("next_dictation", "focus_change", or "idle").
#[tauri::command]
#[specta::specta]
pub async fn bench_capture(
    bench: State<'_, BenchState>,
    snapshots: Vec<String>,
    close: String,
    pasted: String,
    dictation_id: Option<String>,
    language: Option<String>,
) -> Result<BenchReport, String> {
    let close = parse_close(&close).map_err(text)?;
    bench
        .with(|sandbox| {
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
    bench: State<'_, BenchState>,
    pair_id: i64,
    action: String,
) -> Result<BenchSnapshot, String> {
    bench
        .with(|sandbox| sandbox.act(pair_id, &action))
        .map_err(text)
}

/// What the exact tier writes for `text` with the sandbox's rules.
#[tauri::command]
#[specta::specta]
pub async fn bench_apply(
    bench: State<'_, BenchState>,
    text: String,
    language: Option<String>,
) -> Result<String, String> {
    bench
        .with(|sandbox| Ok(sandbox.apply(&text, language.as_deref())))
        .map_err(self::text)
}

/// The sandbox's learning rows, rules, and words.
#[tauri::command]
#[specta::specta]
pub async fn bench_state(bench: State<'_, BenchState>) -> Result<BenchSnapshot, String> {
    bench.with(|sandbox| sandbox.snapshot()).map_err(text)
}
