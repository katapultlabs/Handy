//! The sound tier's evidence in `dictionary.db`: per term, its threshold
//! and every heard form, and what a read of a paste says about the tier.
//! Part of `dictionary_store`; tables in `dictionary_db`.

use super::{contains_term, count, dictation_id, has_rule, Close, LearnedPair, ToClass};
use crate::dictionary_sound::{self as sound_tier, SoundForm, SoundMatcher, SoundState};
use crate::settings::AppSettings;
use anyhow::Result;
use log::info;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;

/// How many dictation ids a form remembers.
const MAX_DICTATIONS: usize = 16;

fn sound_key(s: &str) -> String {
    crate::audio_toolkit::replacements::fold_key(s)
}

/// The store's per-term state for the sound tier.
pub(crate) fn load_sound_state(conn: &Connection) -> Result<SoundState> {
    let mut state = SoundState::default();
    let mut stmt = conn.prepare("SELECT term_key, threshold FROM sound_terms")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
    })?;
    for row in rows {
        let (term, threshold) = row?;
        state.terms.entry(term).or_default().threshold = Some(threshold as f32);
    }
    let mut stmt = conn.prepare(
        "SELECT term_key, form, polarity FROM sound_forms ORDER BY first_seen, form_key",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (term, form, polarity) = row?;
        let entry = state.terms.entry(term).or_default();
        match polarity.as_str() {
            REJECTED => entry.rejected.push(form),
            TAUGHT => entry.forms.push(SoundForm::taught(&form)),
            _ => entry.forms.push(SoundForm::seen(&form)),
        }
    }
    Ok(state)
}

/// `sound_forms.polarity` of a form only seen: no evidence.
const HEARD: &str = "heard";
/// `sound_forms.polarity` of the person's own fix: evidence that lets the
/// sound tier write the term ([`SoundForm::evidence`]).
const TAUGHT: &str = "taught";
/// `sound_forms.polarity` of a surface the person put back: it never
/// matches again, and is no evidence.
const REJECTED: &str = "rejected";

/// Records `heard` as a form of `term` taught in `dictation`: the person's
/// explicit fix, or the pair of a rule that reached active. From now on
/// the sound tier may write `term` (see [`SoundForm::evidence`]). A
/// rejected surface stays rejected.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn teach_form(
    conn: &Connection,
    term: &str,
    heard: &str,
    spoken: &[String],
    dictation: &str,
    now: i64,
) -> Result<()> {
    note_form(conn, term, heard, spoken, dictation, now)?;
    conn.execute(
        "UPDATE sound_forms SET polarity = ?3
         WHERE term_key = ?1 AND form_key = ?2 AND polarity = ?4",
        params![sound_key(term), sound_key(heard), TAUGHT, HEARD],
    )?;
    Ok(())
}

/// Records `heard` as a form of `term` seen in `dictation`. A seen form is
/// no evidence: the tier does not write the term for it. A taught or
/// rejected surface keeps its polarity.
pub(super) fn note_form(
    conn: &Connection,
    term: &str,
    heard: &str,
    spoken: &[String],
    dictation: &str,
    now: i64,
) -> Result<()> {
    let (term_key, form_key) = (sound_key(term), sound_key(heard));
    if term_key.is_empty() || form_key.is_empty() || term_key == form_key {
        return Ok(());
    }
    let class = sound_tier::heard_class(heard, spoken).code();
    let existing: Option<(String, String)> = conn
        .query_row(
            "SELECT polarity, dictations FROM sound_forms WHERE term_key = ?1 AND form_key = ?2",
            params![term_key, form_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match existing {
        Some((polarity, _)) if polarity == REJECTED => {}
        Some((_, dictations)) => {
            let mut ids: Vec<String> = serde_json::from_str(&dictations).unwrap_or_default();
            if !ids.iter().any(|id| id == dictation) {
                ids.push(dictation.to_string());
            }
            if ids.len() > MAX_DICTATIONS {
                ids.drain(..ids.len() - MAX_DICTATIONS);
            }
            conn.execute(
                "UPDATE sound_forms SET seen_count = seen_count + 1, dictations = ?3,
                     last_seen = ?4, class = ?5
                 WHERE term_key = ?1 AND form_key = ?2",
                params![term_key, form_key, serde_json::to_string(&ids)?, now, class],
            )?;
        }
        None => {
            conn.execute(
                "INSERT INTO sound_forms (term_key, form_key, form, polarity, class, seen_count,
                     dictations, first_seen, last_seen)
                 VALUES (?1, ?2, ?3, 'heard', ?4, 1, ?5, ?6, ?6)",
                params![
                    term_key,
                    form_key,
                    heard.trim(),
                    class,
                    serde_json::to_string(&[dictation])?,
                    now
                ],
            )?;
        }
    }
    Ok(())
}

/// Marks `surface` as never to be written as `term` again: it never
/// matches, whatever its score, and is no evidence. Undo of a learned
/// rule and its demotion should call this for the rule's `from`.
pub(super) fn reject_form(conn: &Connection, term: &str, surface: &str, now: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO sound_forms (term_key, form_key, form, polarity, class, seen_count,
             dictations, first_seen, last_seen)
         VALUES (?1, ?2, ?3, 'rejected', 'word', 1, '[]', ?4, ?4)
         ON CONFLICT(term_key, form_key) DO UPDATE SET polarity = 'rejected',
             seen_count = seen_count + 1, last_seen = excluded.last_seen",
        params![sound_key(term), sound_key(surface), surface.trim(), now],
    )?;
    Ok(())
}

/// How many of the person's dictations showed any heard form of `term`.
pub(crate) fn term_dictations(conn: &Connection, term: &str) -> Result<usize> {
    let mut stmt = conn
        .prepare("SELECT dictations FROM sound_forms WHERE term_key = ?1 AND polarity IN ('heard', 'taught')")?;
    let rows = stmt.query_map(params![sound_key(term)], |row| row.get::<_, String>(0))?;
    let mut ids: HashSet<String> = HashSet::new();
    for row in rows {
        let list: Vec<String> = serde_json::from_str(&row?).unwrap_or_default();
        ids.extend(list);
    }
    Ok(ids.len())
}

/// A term's threshold, or the starting one.
pub(crate) fn sound_threshold(conn: &Connection, term: &str) -> Result<f32> {
    Ok(conn
        .query_row(
            "SELECT threshold FROM sound_terms WHERE term_key = ?1",
            params![sound_key(term)],
            |row| row.get::<_, f64>(0),
        )
        .optional()?
        .map_or(sound_tier::START_THRESHOLD, |t| t as f32))
}

/// Which counter of `sound_terms` an update adds one to.
#[derive(Clone, Copy)]
enum Counter {
    Applied,
    Accepted,
    Undone,
    Missed,
}

impl Counter {
    fn column(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Accepted => "accepted",
            Self::Undone => "undone",
            Self::Missed => "missed",
        }
    }
}

/// Sets a term's threshold, within the floor and the ceiling, and adds one
/// to `counter`.
fn set_sound_threshold(
    conn: &Connection,
    term: &str,
    threshold: f32,
    counter: Counter,
    now: i64,
) -> Result<()> {
    let threshold = f64::from(threshold.clamp(sound_tier::FLOOR, sound_tier::CEILING));
    let column = counter.column();
    conn.execute(
        &format!(
            "INSERT INTO sound_terms (term_key, threshold, {column}, updated_at)
             VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(term_key) DO UPDATE SET threshold = excluded.threshold,
                 {column} = {column} + 1, updated_at = excluded.updated_at"
        ),
        params![sound_key(term), threshold, now],
    )?;
    Ok(())
}

/// Counts what the sound tier wrote in one pasted dictation, and remembers
/// it so a later read of that paste can tell whether the person kept it.
pub(crate) fn record_sound_applied(
    conn: &Connection,
    text: &str,
    sound: &[(String, String)],
    now: i64,
) -> Result<()> {
    if sound.is_empty() {
        return Ok(());
    }
    for (term, _) in sound {
        let threshold = sound_threshold(conn, term)?;
        set_sound_threshold(conn, term, threshold, Counter::Applied, now)?;
    }
    count(conn, now, "sound_applied", sound.len() as i64)?;
    sound_tier::remember(
        &dictation_id(text),
        sound
            .iter()
            .map(|(term, heard)| sound_tier::SoundHit {
                term: term.clone(),
                heard: heard.clone(),
                score: 0.0,
            })
            .collect(),
    );
    Ok(())
}

/// What one read of a paste says about the sound tier, worked out before
/// the read's own forms are stored.
pub(super) struct SoundFeedback {
    matcher: SoundMatcher,
    /// `(term, surface)`: a word the tier wrote that the person put back.
    pub(super) reverts: Vec<(String, String)>,
    /// What the tier wrote in this paste, when the app remembers it.
    recent: Vec<sound_tier::SoundHit>,
}

impl SoundFeedback {
    /// A word the person changed from a Custom Word back to a surface the
    /// tier writes as that word is a revert, whether the app remembers
    /// writing it in this paste or the tier would write it now.
    pub(super) fn read(
        conn: &Connection,
        settings: &AppSettings,
        original: &str,
        corrected: &str,
        dictation: &str,
    ) -> Result<Self> {
        let matcher = SoundMatcher::new(settings, &load_sound_state(conn)?);
        let recent = sound_tier::take_recent(dictation);
        let mut reverts = Vec::new();
        for (before, after) in crate::dictionary::changed_pairs(original, corrected) {
            let is_term = settings
                .custom_words
                .iter()
                .any(|word| sound_key(word) == sound_key(&before));
            if !is_term || has_rule(settings, &after, &before) {
                continue;
            }
            let remembered = recent.iter().any(|hit| {
                sound_key(&hit.term) == sound_key(&before)
                    && sound_key(&hit.heard) == sound_key(&after)
            });
            let would = matcher
                .would_write(&after)
                .is_some_and(|term| sound_key(term) == sound_key(&before));
            if remembered || would {
                reverts.push((before, after));
            }
        }
        Ok(Self {
            matcher,
            reverts,
            recent,
        })
    }

    /// Updates each term's threshold: a revert raises it by
    /// [`sound_tier::UNDO_STEP`] and rejects the surface for good; a fix of
    /// a span the tier could take but scored below the threshold lowers it
    /// by [`sound_tier::MISS_STEP`], never under
    /// [`sound_tier::FLOOR`]; a change the person kept on a final read
    /// nudges it down by [`sound_tier::ACCEPT_STEP`], never under
    /// [`sound_tier::ACCEPT_FLOOR`].
    pub(super) fn apply(
        &self,
        conn: &Connection,
        settings: &AppSettings,
        pairs: &[LearnedPair],
        corrected: &str,
        close: Close,
        now: i64,
    ) -> Result<()> {
        for (term, surface) in &self.reverts {
            reject_form(conn, term, surface, now)?;
            let threshold = sound_threshold(conn, term)? + sound_tier::UNDO_STEP;
            set_sound_threshold(conn, term, threshold, Counter::Undone, now)?;
            count(conn, now, "sound_undone", 1)?;
            info!("dictionary: a sound-alike change was put back; that form is rejected");
        }
        for pair in pairs {
            if pair.to_class != ToClass::Known
                || !sound_tier::could_take(&pair.from, &settings.spoken_languages)
            {
                continue;
            }
            let Some((score, threshold)) = self.matcher.score(&pair.from, &pair.to) else {
                continue;
            };
            if score < threshold && score >= sound_tier::FLOOR {
                // One step per miss, never straight to the score: a single
                // fix must not open the term to everything that scores so.
                let lowered = threshold - sound_tier::MISS_STEP;
                set_sound_threshold(conn, &pair.to, lowered, Counter::Missed, now)?;
                count(conn, now, "sound_missed", 1)?;
            }
        }
        if close.is_final() {
            let lower = corrected.to_lowercase();
            for hit in &self.recent {
                let reverted = self
                    .reverts
                    .iter()
                    .any(|(term, _)| sound_key(term) == sound_key(&hit.term));
                if reverted || !contains_term(&lower, &hit.term) {
                    continue;
                }
                let threshold = sound_threshold(conn, &hit.term)?;
                let nudged = if threshold > sound_tier::ACCEPT_FLOOR {
                    (threshold - sound_tier::ACCEPT_STEP).max(sound_tier::ACCEPT_FLOOR)
                } else {
                    threshold
                };
                set_sound_threshold(conn, &hit.term, nudged, Counter::Accepted, now)?;
                count(conn, now, "sound_accepted", 1)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::get_default_settings;

    #[test]
    fn a_taught_form_is_evidence_and_a_rejected_one_is_not() {
        let conn = Connection::open_in_memory().unwrap();
        crate::dictionary_db::ensure_learning_tables(&conn).unwrap();
        let mut s = get_default_settings();
        s.experimental_enabled = true;
        s.spoken_languages = vec!["en".into(), "es".into()];
        s.custom_words = vec!["Yoifer".into()];
        let spoken = s.spoken_languages.clone();
        let fix = |conn: &Connection, text: &str| {
            SoundMatcher::new(&s, &load_sound_state(conn).unwrap())
                .apply(text)
                .0
        };
        // Seen only: no evidence.
        note_form(&conn, "Yoifer", "JFE", &spoken, "d0", 900).unwrap();
        assert_eq!(fix(&conn, "Y JFR está."), "Y JFR está.");
        // Taught: evidence.
        teach_form(&conn, "Yoifer", "JFE", &spoken, "d1", 1_000).unwrap();
        let state = load_sound_state(&conn).unwrap();
        assert_eq!(
            state.term("Yoifer").unwrap().forms,
            vec![SoundForm::taught("JFE")]
        );
        assert_eq!(term_dictations(&conn, "Yoifer").unwrap(), 2);
        assert_eq!(fix(&conn, "Y JFR está."), "Y Yoifer está.");
        // Seen again: still taught.
        note_form(&conn, "Yoifer", "JFE", &spoken, "d2", 1_100).unwrap();
        assert_eq!(fix(&conn, "Y JFR está."), "Y Yoifer está.");
        // Rejected: no evidence, and teaching it again leaves it rejected.
        reject_form(&conn, "Yoifer", "JFE", 2_000).unwrap();
        teach_form(&conn, "Yoifer", "JFE", &spoken, "d3", 3_000).unwrap();
        let state = load_sound_state(&conn).unwrap();
        assert!(state.term("Yoifer").unwrap().forms.is_empty());
        assert_eq!(fix(&conn, "Y JFR está."), "Y JFR está.");
    }
}
