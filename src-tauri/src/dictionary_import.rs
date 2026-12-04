//! One-time copy of the Dictionary's active rows into settings.
//!
//! The paste path now reads `custom_words` and `word_replacements` from
//! settings, not `dictionary.db`. On the first start of a build with this
//! module, every row that is `active` and enabled, and that the person put
//! there (not the old automatic learner), becomes a word replacement, a
//! Custom Word, or both.
//!
//! The marker that keeps it from running twice is `imported_to_settings` in
//! the `meta` table of `dictionary.db`. Settings can be rewritten by an older
//! build that does not know `dictionary_imported_to_settings`; the marker in
//! the database stays, so a rule the person deleted after the import never
//! comes back.
//!
//! Rows the old automatic learner activated (`auto_learned`) only fired near
//! their context words. A rule in settings has no context, so these rows are
//! not copied: `dictionary_store::carry_over_old_rows` holds them as learned
//! pairs that a new dictation must show again.
//!
//! The `dictionary` table is only read. It is not changed, and its
//! `user_version` stays as it is, so an older fork build still opens the
//! file. Proposed and rejected rows stay there for the learner.

use crate::audio_toolkit::replacements::fold_key;
use crate::settings::{AppSettings, WordReplacement};
use anyhow::Result;
use log::{info, warn};
use rusqlite::Connection;
#[cfg(test)]
use rusqlite::OpenFlags;

/// The `meta` key that says the import ran.
pub const IMPORT_MARKER: &str = "imported_to_settings";
#[cfg(test)]
use std::path::Path;
use tauri::AppHandle;

/// An active Dictionary row, as the import reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveRow {
    pub wrong: String,
    pub right: String,
    /// Primary language subtag; `None` for every language.
    pub language: Option<String>,
}

/// What one import added.
#[derive(Debug, Default, PartialEq)]
pub struct ImportReport {
    pub replacements: usize,
    pub custom_words: usize,
}

/// Copies the active rows of `conn` into settings, once (see
/// [`import_once`]).
pub fn run_once(app: &AppHandle, conn: &Connection) {
    let mut settings = crate::settings::get_settings(app);
    match import_once(conn, &mut settings) {
        Ok(Some((rows, report))) => {
            crate::settings::write_settings(app, settings);
            info!(
                "dictionary: copied {rows} active rows into settings ({} word replacements, {} \
                 custom words)",
                report.replacements, report.custom_words
            );
        }
        Ok(None) => {}
        Err(err) => warn!("dictionary: could not copy entries into settings: {err}"),
    }
}

/// Copies the active rows the person made into `settings` unless the
/// marker in `conn` says it already ran. Returns how many rows were read
/// and what was added when it ran; the caller writes settings. A build
/// that kept the marker only in settings gets it in the database, with no
/// import. A read that fails leaves the marker unset, so the next start
/// tries again.
pub fn import_once(
    conn: &Connection,
    settings: &mut AppSettings,
) -> Result<Option<(usize, ImportReport)>> {
    if crate::dictionary_db::meta_get(conn, IMPORT_MARKER)?.is_some() {
        return Ok(None);
    }
    if settings.dictionary_imported_to_settings {
        crate::dictionary_db::meta_set(conn, IMPORT_MARKER, "settings")?;
        return Ok(None);
    }
    let rows = read_active_rows_from(conn)?;
    let report = merge_into_settings(&rows, settings);
    settings.dictionary_imported_to_settings = true;
    crate::dictionary_db::meta_set(conn, IMPORT_MARKER, "imported")?;
    Ok(Some((rows.len(), report)))
}

/// The `active`, enabled rows, oldest first. Opens the file read-only, so
/// neither the rows nor the schema version can change.
#[cfg(test)]
pub fn read_active_rows(db_path: &Path) -> Result<Vec<ActiveRow>> {
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    read_active_rows_from(&conn)
}

fn read_active_rows_from(conn: &Connection) -> Result<Vec<ActiveRow>> {
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'dictionary')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT wrong, right, language FROM dictionary
         WHERE state = 'active' AND enabled = 1 AND {} ORDER BY id",
        person_owned_clause(conn)?
    ))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(ActiveRow {
                wrong: row.get(0)?,
                right: row.get(1)?,
                language: Some(row.get::<_, String>(2)?)
                    .map(|code| crate::audio_toolkit::replacements::language_key(&code))
                    .filter(|code| !code.is_empty()),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// A SQL condition on the old `dictionary` table: the row was not
/// activated by the old automatic learner. A file from before that column
/// has only rows the person made.
pub(crate) fn person_owned_clause(conn: &Connection) -> Result<&'static str> {
    let has_column = conn
        .prepare("SELECT 1 FROM pragma_table_info('dictionary') WHERE name = 'auto_learned'")?
        .exists([])?;
    Ok(if has_column {
        "auto_learned = 0"
    } else {
        "1 = 1"
    })
}

/// A replacement's `to` that names something (it has a capital: Katapult,
/// Claude Design, UX/UI) is also a word the model should be told about.
fn looks_like_a_name(to: &str) -> bool {
    to.chars().any(char::is_uppercase)
}

/// "Catapult's" → "Catapult", when both sides of a pair end in `'s`. The
/// exact tier keeps a trailing `'s`, so the bare pair covers both.
fn without_possessive(s: &str) -> Option<&str> {
    s.strip_suffix("'s").or_else(|| s.strip_suffix("’s"))
}

/// One capitalized word: "Bloomer", "Pereda", not "catapult" or "Omar key".
fn is_one_capitalized_word(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(char::is_uppercase)
        && chars.all(|c| c.is_alphabetic() && !c.is_uppercase())
}

/// Maps the rows onto `custom_words` and `word_replacements`, skipping what
/// is already there.
///
/// - A pair whose two sides differ only by fold (case, accents, spaces,
///   punctuation: "UXUI → UX/UI") needs no rule: its
///   `right` becomes a Custom Word, which the exact tier matches by fold.
/// - Any other pair becomes a word replacement for every language. A
///   capitalized one-word name fixed to another name ("Bloomer → Blumer")
///   matches only that casing, so "a late bloomer" stays as said.
/// - Each `right` that looks like a name becomes a Custom Word too.
pub fn merge_into_settings(rows: &[ActiveRow], settings: &mut AppSettings) -> ImportReport {
    let mut report = ImportReport::default();
    for row in rows {
        let (mut from, mut to) = (row.wrong.trim(), row.right.trim());
        if to.is_empty() {
            continue;
        }
        if let (Some(f), Some(t)) = (without_possessive(from), without_possessive(to)) {
            (from, to) = (f, t);
        }
        // A fold-equal pair needs no rule, unless the Custom Word alone would
        // leave it as said: "cerritos -> Cerritos" was taught on purpose.
        let needs_rule = fold_key(from) != fold_key(to)
            || crate::audio_toolkit::replacements::heard_as_ordinary_word(from, to);
        if !from.is_empty() && needs_rule {
            let rule = WordReplacement {
                from: from.to_string(),
                to: to.to_string(),
                // The old learner tagged rows with the dictation's language,
                // which mis-scoped names that cross languages. A rule is
                // scoped only when the user scopes it.
                language: None,
                match_case: is_one_capitalized_word(from) && is_one_capitalized_word(to),
            };
            if add_replacement(&mut settings.word_replacements, rule) {
                report.replacements += 1;
            }
            if !looks_like_a_name(to) {
                continue;
            }
        }
        if add_custom_word(&mut settings.custom_words, to) {
            report.custom_words += 1;
        }
    }
    report
}

/// Adds `rule` unless one with the same `from` (any case) and `to` exists.
/// Of two such, the one that matches any casing wins. True when added.
fn add_replacement(rules: &mut Vec<WordReplacement>, rule: WordReplacement) -> bool {
    let same = rules.iter_mut().find(|existing| {
        existing.from.to_lowercase() == rule.from.to_lowercase()
            && existing.to == rule.to
            && existing.language == rule.language
    });
    match same {
        Some(existing) => {
            if !rule.match_case && existing.match_case {
                *existing = rule;
            }
            false
        }
        None => {
            rules.push(rule);
            true
        }
    }
}

/// Adds `word` unless a Custom Word with the same fold is already listed.
fn add_custom_word(words: &mut Vec<String>, word: &str) -> bool {
    let key = fold_key(word);
    if key.is_empty() || words.iter().any(|w| fold_key(w) == key) {
        return false;
    }
    words.push(word.to_string());
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_toolkit::replacements::{ReplacementRule, Replacer};

    fn row(wrong: &str, right: &str, language: Option<&str>) -> ActiveRow {
        ActiveRow {
            wrong: wrong.into(),
            right: right.into(),
            language: language.map(String::from),
        }
    }

    /// Shaped like the active rows of a real dictionary.db.
    fn fixture() -> Vec<ActiveRow> {
        vec![
            row("catapult", "Katapult", None),
            row("Catapult's", "Katapult's", None),
            row("Verselle", "Vercel", None),
            row("claw design", "Claude Design", None),
            row("UXUI", "UX/UI", None),
            row("Maine", "main", None),
            row("Omar key", "Omarchy", None),
            row("cerritos", "Cerritos", Some("es")),
            row("Bloomer", "Blumer", Some("en")),
            row("Pereda", "Pereira", None),
        ]
    }

    fn rule(from: &str, to: &str, language: Option<&str>, match_case: bool) -> WordReplacement {
        WordReplacement {
            from: from.into(),
            to: to.into(),
            language: language.map(String::from),
            match_case,
        }
    }

    #[test]
    fn active_rows_map_onto_replacements_and_custom_words() {
        let mut settings = AppSettings::default();
        let report = merge_into_settings(&fixture(), &mut settings);
        assert_eq!(
            settings.word_replacements,
            vec![
                rule("catapult", "Katapult", None, false),
                rule("Verselle", "Vercel", None, true),
                rule("claw design", "Claude Design", None, false),
                rule("Maine", "main", None, false),
                rule("Omar key", "Omarchy", None, false),
                rule("cerritos", "Cerritos", None, false),
                rule("Bloomer", "Blumer", None, true),
                rule("Pereda", "Pereira", None, true),
            ]
        );
        assert_eq!(
            settings.custom_words,
            [
                "Katapult",
                "Vercel",
                "Claude Design",
                "UX/UI",
                "Omarchy",
                "Cerritos",
                "Blumer",
                "Pereira"
            ]
        );
        assert_eq!(
            report,
            ImportReport {
                replacements: 8,
                custom_words: 8
            }
        );
    }

    #[test]
    fn the_imported_lists_fix_what_the_rows_fixed() {
        let mut settings = AppSettings::default();
        merge_into_settings(&fixture(), &mut settings);
        let replacer = Replacer::new(
            settings.custom_words.iter().map(String::as_str),
            settings.word_replacements.iter().map(|r| ReplacementRule {
                from: &r.from,
                to: &r.to,
                language: r.language.as_deref(),
                match_case: r.match_case,
            }),
        );
        assert_eq!(
            replacer.apply(
                "Catapult's app on Verselle: open claw design, push to Maine, install \
                 Omar key, ask Bloomer and Pereda about the uxui kit. A late bloomer.",
                Some("en"),
            ),
            "Katapult's app on Vercel: open Claude Design, push to main, install \
             Omarchy, ask Blumer and Pereira about the UX/UI kit. A late bloomer."
        );
        assert_eq!(
            replacer.apply("Vamos a cerritos con Pereda.", Some("es")),
            "Vamos a Cerritos con Pereira."
        );
    }

    #[test]
    fn a_second_import_and_existing_entries_add_nothing() {
        let mut settings = AppSettings {
            custom_words: vec!["katapult".into(), "Medellín".into()],
            word_replacements: vec![rule("Maine", "main", None, false)],
            ..Default::default()
        };
        merge_into_settings(&fixture(), &mut settings);
        // The existing spelling of a Custom Word is kept.
        assert_eq!(settings.custom_words[0], "katapult");
        assert_eq!(
            settings
                .word_replacements
                .iter()
                .filter(|r| r.from == "Maine")
                .count(),
            1
        );
        let before = (
            settings.custom_words.clone(),
            settings.word_replacements.clone(),
        );
        assert_eq!(
            merge_into_settings(&fixture(), &mut settings),
            ImportReport::default()
        );
        assert_eq!((settings.custom_words, settings.word_replacements), before);
    }

    #[test]
    fn a_case_insensitive_pair_wins_over_a_match_case_one() {
        let mut settings = AppSettings::default();
        merge_into_settings(
            &[
                row("Catapult", "Katapult", None),
                row("catapult", "Katapult", None),
            ],
            &mut settings,
        );
        assert_eq!(
            settings.word_replacements,
            [rule("catapult", "Katapult", None, false)]
        );
    }

    #[test]
    fn a_term_without_a_heard_form_becomes_a_custom_word() {
        let mut settings = AppSettings::default();
        merge_into_settings(
            &[row("", "WorkOS", None), row(" ", " ", None)],
            &mut settings,
        );
        assert_eq!(settings.custom_words, ["WorkOS"]);
        assert!(settings.word_replacements.is_empty());
    }

    #[test]
    fn only_active_enabled_rows_are_read_and_the_file_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::dictionary_db::FILE_NAME);
        drop(crate::dictionary_db::open(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        for (wrong, right, state, enabled, language) in [
            ("catapult", "Katapult", "active", 1, ""),
            ("Matthias", "Matías", "rejected", 1, "es"),
            ("omething", "Something", "proposed", 1, ""),
            ("Maine", "main", "active", 0, ""),
            ("cerritos", "Cerritos", "active", 1, "es-CO"),
        ] {
            conn.execute(
                "INSERT INTO dictionary (wrong, right, source, state, enabled, language,
                     wrong_key, right_key, created_at, updated_at)
                 VALUES (?1, ?2, 'history', ?3, ?4, ?5, lower(?1), lower(?2), 0, 0)",
                rusqlite::params![wrong, right, state, enabled, language],
            )
            .unwrap();
        }
        let snapshot = |conn: &Connection| -> (i64, String) {
            let version = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            let rows = conn
                .query_row(
                    "SELECT group_concat(id || wrong || right || state || enabled || language, '|')
                     FROM dictionary",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            (version, rows)
        };
        let before = snapshot(&conn);

        let rows = read_active_rows(&path).unwrap();
        assert_eq!(
            rows,
            [
                row("catapult", "Katapult", None),
                row("cerritos", "Cerritos", Some("es")),
            ]
        );
        assert_eq!(snapshot(&conn), before);
        assert!(read_active_rows(&dir.path().join("missing.db"))
            .unwrap()
            .is_empty());
    }
}
