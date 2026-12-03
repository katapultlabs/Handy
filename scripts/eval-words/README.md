# eval-words

Fork-only harness that measures how well Handy writes names and jargon
(term recall) and what it breaks while doing so (false replacements). It
runs a built binary through the headless CLI, so it measures the real
pipeline, whatever that pipeline is at the time.

This folder holds code only. Term lists, sentences, audio, and results are
personal and stay in a private data directory outside the repository. Every
command takes that directory as `--data`.

Requirements: macOS (`say`, `afconvert`), Python 3 standard library, a built
`handy` binary, and the models already in the Hugging Face cache. Run the
script with `python3 -I`.

## Data directory

```
DATA/
  spec.json                 terms, voices, sentences (you write this)
  configs/base.json         settings shared by every configuration (optional)
  configs/<name>.json       one settings overlay per configuration
  *.json                    any file a configuration includes
  wav/                      written by `generate`
  runs/<run>/               written by `run`
```

`spec.json`:

```json
{
  "terms": ["Acme", "Zürich"],
  "voices": {
    "en": ["Samantha", "Daniel"],
    "es": ["Paulina", "Mónica"],
    "mixed": ["Samantha", "Paulina"]
  },
  "say_map": { "API": "A P I" },
  "sets": {
    "S": {
      "kind": "terms",
      "clips": [{ "id": "en01", "lang": "en", "text": "Acme ships on Friday." }]
    },
    "C": {
      "kind": "control",
      "clips": [
        { "id": "c01", "lang": "en", "text": "The main reason was cost." }
      ]
    }
  }
}
```

- `terms`: what term recall counts. The expected terms of a clip are the
  terms written in its `text` (exact spelling, case, and accents, as whole
  words), so there is no second list to keep in sync.
- `voices`: every clip is spoken by every voice of its `lang`. A clip can set
  its own `voices`. Check what is installed with `say -v '?'`.
- `say_map`: what `say` reads instead of the written form. A clip can set its
  own `say`.
- `kind: control`: clips whose words must not change. False replacements are
  counted only on these.

A configuration is a settings overlay, merged over `configs/base.json` and
written as `Data/settings_store.json` of a portable copy. The harness does not
know which settings exist. To reuse a list, write `{"$include": "file.json"}`
in place of a value:

```json
{ "custom_words": { "$include": "custom_words.json" } }
```

After the first clip of each configuration, the harness reads the settings
file back. If the app dropped a key (a renamed or unknown field), it warns and
records the key in `results.json` under `settings_dropped`.

## Commands

```bash
H=scripts/eval-words/evalwords.py
DATA=/path/to/private/evaluation/words
BIN=/path/to/Handy/src-tauri/target/debug/handy   # or target/release/handy

# 1. Synthesize the clips (skips clips that exist; --force redoes them)
python3 -I $H generate --data $DATA

# 2. Transcribe and score. Every --model x --config x clip.
python3 -I $H run --data $DATA --binary $BIN \
  --model handy-computer/parakeet-ultra-gguf/parakeet-ultra-Q8_0.gguf \
  --config raw --config words --run baseline

# Smoke test: first 5 clips of each set
python3 -I $H run --data $DATA --binary $BIN --model <id> --limit 5 --run smoke

# 3. Score a run again (for example after a scoring change)
python3 -I $H score --data $DATA --run baseline
```

`run` copies the binary into a scratch directory (one per configuration, with
a `portable` marker), so the real app data is never read or written. It calls
`handy --transcribe-file <wav> --model <id> --json --repeat N` once per clip.
Results go to `DATA/runs/<run>/`:

- `transcripts.jsonl`: one CLI result per clip, appended as it runs. A run
  with the same `--run` name resumes and skips clips already done.
- `meta.json`: binary path, SHA-256, git HEAD, branch, dirty flag, settings
  per configuration, wall time per model and configuration.
- `results.json`: everything in `meta.json`, plus one row per model x
  configuration x set and one record per clip.
- `table.md`: the table that is printed.

A binary inside a worktree that another session builds in can change under
you. `run` copies it once at the start, so one run never mixes builds, but the
checkout's git HEAD may no longer be what the binary was built from (the run
warns when the binary is older than HEAD). For a baseline you want to keep,
copy the binary to a stable path first and pass `--binary-rev <commit>`.

Other options: `--set`, `--repeat` (default 3), `--jobs` (parallel clips per
configuration; default 1, because parallel decodes share the GPU and distort
latency), `--baseline` (default `raw`), `--timeout`, `--scratch`,
`--keep-scratch`.

## Metrics

- **Term recall**: per expected term instance, `min(times in reference,
times in output)`, matched as whole words with exact case and accents.
- **False replacements** (control clips only): the output of a configuration
  is compared word by word (case and accents kept, outer punctuation removed)
  with the output of the baseline configuration for the same model and clip.
  Every baseline word that is changed or deleted counts, and every inserted
  word. A change that writes a term the reference has and the baseline missed
  is a correction and does not count. Reported per 1,000 baseline words, with
  the counts of changed and deleted words. The changes themselves are in
  `results.json` (`clips[].changes`).
- **Non-term WER**: word error rate against the reference on the words that
  are not part of a term. Text is lowercased and punctuation is removed;
  accents are kept. Insertions next to a term word are not counted, because
  they are usually the term split in two, which term recall already counts.
- **Latency p50**: median of the CLI's `best_ms` (the fastest of `--repeat`
  decodes, model load excluded).

## Limits

- The CLI decodes in batch. The live (streaming) path is not covered.
- No LLM post-processing, paste, or capture: the CLI stops at the transcript.
- Synthetic speech is cleaner than a person, and TTS reads mixed sentences
  with one accent. Treat absolute numbers as indicative; compare
  configurations on the same clips.
- Clips are spoken one per process, so every clip pays a model load. Load
  time is excluded from latency but not from wall time.
