//! Dictionary commands. Thin wrappers over `dictionary_store::DictionaryManager`.
//!
//! Rules are edited in Settings (`word_replacements`, `custom_words`); these
//! commands only list the learner's pairs and answer them.

use crate::dictionary_store::{
    DictationStats, DictionaryManager, DictionaryRow, LearnReport, UsageReport,
};
use std::sync::Arc;
use tauri::{AppHandle, State};

#[tauri::command]
#[specta::specta]
pub async fn list_dictionary_entries(
    manager: State<'_, Arc<DictionaryManager>>,
) -> Result<Vec<DictionaryRow>, String> {
    let manager = Arc::clone(&manager);
    tauri::async_runtime::spawn_blocking(move || manager.list())
        .await
        .map_err(|err| format!("Dictionary list task panicked: {err}"))?
        .map_err(|err| err.to_string())
}

/// Accept a pair: the backend writes its rule into settings, kept to the
/// pair's language only when its heard form is a common word in another
/// spoken language.
#[tauri::command]
#[specta::specta]
pub async fn confirm_dictionary_entry(
    manager: State<'_, Arc<DictionaryManager>>,
    id: i64,
) -> Result<DictionaryRow, String> {
    let manager = Arc::clone(&manager);
    tauri::async_runtime::spawn_blocking(move || manager.confirm_dictionary_entry(id))
        .await
        .map_err(|err| format!("Dictionary confirmation task panicked: {err}"))?
        .map_err(|err| err.to_string())
}

/// Reject a pair for good. For an active pair this removes its rule.
#[tauri::command]
#[specta::specta]
pub async fn reject_dictionary_entry(
    manager: State<'_, Arc<DictionaryManager>>,
    id: i64,
) -> Result<DictionaryRow, String> {
    let manager = Arc::clone(&manager);
    tauri::async_runtime::spawn_blocking(move || manager.reject_dictionary_entry(id))
        .await
        .map_err(|err| format!("Dictionary rejection task panicked: {err}"))?
        .map_err(|err| err.to_string())
}

/// Use counts per Custom Word and replacement, and the last 30 days of
/// dictation (words, rules applied, corrections). Counted only while
/// Experimental is on.
#[tauri::command]
#[specta::specta]
pub async fn get_dictionary_usage(
    manager: State<'_, Arc<DictionaryManager>>,
) -> Result<UsageReport, String> {
    let manager = Arc::clone(&manager);
    tauri::async_runtime::spawn_blocking(move || manager.usage_report())
        .await
        .map_err(|err| format!("Dictionary usage task panicked: {err}"))?
        .map_err(|err| err.to_string())
}

/// Today's and the last 7 days' totals: dictations, words fixed, rules
/// learned. Counted only while Experimental is on.
#[tauri::command]
#[specta::specta]
pub async fn get_dictation_stats(
    manager: State<'_, Arc<DictionaryManager>>,
) -> Result<DictationStats, String> {
    let manager = Arc::clone(&manager);
    tauri::async_runtime::spawn_blocking(move || manager.dictation_stats())
        .await
        .map_err(|err| format!("Dictation stats task panicked: {err}"))?
        .map_err(|err| err.to_string())
}

/// Diff the text Handy pasted against the user's edit (History screen) and
/// learn from it. `language` is the History entry's language.
#[tauri::command]
#[specta::specta]
pub async fn learn_dictionary_from_edit(
    app: AppHandle,
    manager: State<'_, Arc<DictionaryManager>>,
    original: String,
    corrected: String,
    language: Option<String>,
) -> Result<LearnReport, String> {
    let manager = Arc::clone(&manager);
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<LearnReport> {
        let settings = crate::settings::get_settings(&app);
        if !settings.experimental_enabled {
            return Ok(LearnReport::default());
        }
        manager.learn_from_edit(
            &original,
            &corrected,
            "history",
            language.as_deref(),
            crate::dictionary::Close::Saved,
        )
    })
    .await
    .map_err(|err| format!("Dictionary learning task panicked: {err}"))?
    .map_err(|err| err.to_string())
}
