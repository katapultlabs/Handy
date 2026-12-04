# Word Correction and Learning Design

This document is written in Simplified Technical English (STE).
It describes how this fork corrects words in a transcription and how it
learns new corrections from the user's edits. Read `docs/ARCHITECTURE.md`
first. The module comments in the code have the details.

Earlier fork builds had a separate "Dictionary": a table of entries with its
own settings page. That design is removed. Its active entries were copied
into the word list once (section 6).

## 1. Purpose

Speech-to-text models make the same mistakes many times: names, product
names, technical words, and words from a second language. The user fixes a
mistake once. Handy must then write the word correctly in later
transcriptions, and must not change correct text.

A wrong automatic change costs more than a missed fix. Every design decision
below follows from this rule.

## 2. What the user sees

All corrections are in Settings -> Advanced -> Transcription:

- **Custom Words**: names and terms (upstream feature). Each word can show
  its "sounds like" forms and the suggestions that wait for approval.
- **Word Replacements**: "when you hear X, write Y" rules. A rule can have a
  language and "Match case".
- **Learn from edits (macOS)**: shows only when Experimental features are on.

The learner writes into these two lists. It has no list of its own.

## 3. Correction tiers

Each transcription goes through these steps, in this order
(`managers/transcription.rs`):

1. **Fuzzy correction** (upstream). Only while Experimental features are
   off. While they are on, fuzzy correction only proposes a pair to the
   learner (source `fuzzy`) and changes nothing.
2. **Sound tier** (`dictionary_sound.rs`). It writes a Custom Word over a
   span that sounds like the word and that no spoken language says ("JNE"
   for "Yoiner"). It writes a word only after the user taught it a heard
   form. Each word has its own threshold. A form the user puts back never
   matches again.
3. **Exact tier** (`audio_toolkit/replacements.rs`). Custom Words by fold
   (case, accents, spaces, punctuation ignored: "work os" -> "WorkOS"), then
   the word replacements. No edit distance and no phonetics. It runs last,
   so a stored rule always has the last word. It runs again on the reply of
   LLM post-processing.

## 4. Learning

Three sources give the learner an edit:

- **History**: the pencil on a History entry, or the tray item "Correct Last
  Transcript...". A saved edit is final.
- **Capture** (macOS, `dictionary_capture.rs`): after a paste, Handy reads a
  small window of the target field through Accessibility and keeps the
  edited text in memory. It judges the edit at the next dictation, when the
  text stands still for 30 s, or when a message is sent.
- **Fuzzy**: the proposals of step 1 above.

The gates (`dictionary.rs`) find the changed words and drop what is not a
misheard word: dropped first letters from a read in the middle of typing,
editing artifacts, grammar and style edits between common words, rewrites,
and contractions. Each pair that passes gets a decision.

The store (`dictionary_store.rs`) applies the decision:

| Decision | What happens                                                |
| -------- | ----------------------------------------------------------- |
| Act      | A word replacement now, and a "Learned" notice with Undo.   |
| Hold     | Kept, shown nowhere; acts when a second dictation shows it. |
| HoldAsk  | Kept, shown nowhere; one question when a second dictation   |
|          | shows it.                                                   |
| Offer    | History only: a one-click line under the entry.             |
| Term     | Only a Custom Word, no pair.                                |

Rules:

- Capture never acts at the first sighting. It waits for a second dictation.
- At most one question per dictation, and at most 3 questions wait.
- A pair the user rejected stays rejected.
- Undo and demotion remove only a rule that the learner wrote. A rule the
  user typed stays.
- Questions and notices show in the recording overlay (`correction_notices.rs`).

## 5. Local data

`dictionary.db` (next to `history.db`) keeps the learner's evidence:

- `learning`: one row per pair, with its state and up to 16 short dictation
  ids (hashes, not text).
- `sound_forms`, `sound_terms`: heard forms per Custom Word, and the sound
  tier's threshold per word.
- `usage`, `usage_daily`: how often each word and rule applied; counts per
  day.
- `counters`: counts per day of learner events. Capture counters also have a
  per-application copy, named with the application's bundle id.

No dictated text and no field text is stored. Capture's snapshots stay in
memory. Logs show counts, not words.

At each start, Handy deletes old data: daily counts after 90 days, expired
or held pairs and heard forms after 180 days, and rejected pairs after 365
days. A rejected form is never deleted, because it stops a match.

Schema rule: never raise `user_version`. Add a column to `ADDED_COLUMNS` or
`LEARNING_ADDED_COLUMNS`, or a table with `CREATE TABLE IF NOT EXISTS`. See
`docs/FORK.md` section 3.

## 6. Old Dictionary data

On the first start of a build with the current design,
`dictionary_import.rs` copies each active, enabled entry of the old
`dictionary` table that the user made into Custom Words or Word
Replacements, one time. A marker in `dictionary.db` stops a second copy.
Entries that the old automatic learner activated become held pairs instead.
The old table is only read.

## 7. Test tools (debug mode)

- **Playground** (`playground.rs`, `Playground.tsx`): while its text box has
  focus, a dictation lands in the box and is not pasted. Fix the text in the
  box to see what the learner does. It uses a sandbox copy of the lists.
  "Keep what it learned" copies the result into the real lists.
- **Correction Lab** (`dictionary_bench.rs`, `CorrectionLab.tsx`): runs any
  edit through the real learner on its own sandbox.

## 8. Tests

- `src-tauri/tests/fixtures/learning_cases.json` and
  `src-tauri/tests/fixtures/capture_traces.json`: invented edits and capture
  traces.
  The bar tests fail with the case named when a gate moves a decision.
- Fixture H in `dictionary.rs`: 33 invented rows shaped like real use.
- All names and words in fixtures are invented or generic. Never put real
  user data in a fixture: the repository is public.
