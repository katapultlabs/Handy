# Test Build Guide

This document is written in Simplified Technical English (STE).
It explains how to install and test a Katapult build of Handy, and how to
test the word list and the learner. `docs/DICTIONARY_DESIGN.md` describes
the design.

## 1. What this build is

A team release has the version `<upstream>-katapult.N`, for example
`0.10.2-katapult.1`: upstream Handy plus the parts in `docs/FORK.md`
section 4. For word correction, it adds:

- **Word Replacements**: "when you hear X, write Y" rules, next to Custom
  Words in Settings -> Advanced -> Transcription.
- **A sound tier**: after you fix a misheard name once, Handy also writes
  that name when the model spells it in a new wrong way.
- **The learner** (Experimental): Handy learns corrections from your edits
  and writes them into Custom Words and Word Replacements.
- **The playground** (debug mode): dictate into a box and see what Handy
  changes and learns, without a paste.

Builds exist for macOS (Apple Silicon and Intel), Windows, and Linux.
Learning from edits in other applications works on macOS only.

## 2. Install

Download the file for your system from
https://github.com/katapultlabs/Handy/releases/latest. You do this one
time. Later releases arrive inside Handy (section 3).

- macOS: the `.dmg` (`aarch64` for Apple Silicon, `x64` for Intel).
  1. Quit Handy if it runs.
  2. Open the `.dmg` and drag `Handy.app` to `/Applications`. Replace the
     old one.
  3. Grant Accessibility and Microphone when macOS asks
     (System Settings -> Privacy & Security).
- Windows: the `-setup.exe`. The installer is not signed. SmartScreen
  warns about an unknown publisher. Click "More info" -> "Run anyway".
- Linux: the `.AppImage`, `.deb`, or `.rpm`. All three update
  themselves.

Your settings, models, and history stay.

## 3. Updates

Handy checks for updates when it starts. It gets them from the Katapult
releases, not from upstream. Keep Settings -> Advanced -> "Check for
updates" on. When an update is ready, Handy shows it in the footer. Click
it to download and restart.

macOS builds from 0.9.8-katapult.3 have a Developer ID signature, so the
permissions stay across updates. The first update from an older build asks
for them one last time. `docs/FORK.md` section 2 has the details.

## 4. Test the word list

These work without Experimental features.

1. Open Settings -> Advanced -> Transcription.
2. In **Custom Words**, add "WorkOS". Dictate "we moved auth to WorkOS".
   When the model writes "work os" or "workos", the result is "WorkOS".
3. In **Word Replacements**, add "maine" -> "main". Dictate "push it to
   Maine". The result is "push it to main".
4. Leave the replacement empty to remove a word, for example "basically".
5. Open the options of a replacement to set "Match case" (the rule then
   matches only that casing) or a language (the rule then applies only to
   text in that language).

## 5. Turn the learner on

1. Open Settings -> Advanced.
2. Turn on "Enable experimental features".
3. In the Transcription group, turn on "Learn from edits (macOS)" to learn
   from edits in other applications.

When Experimental features are off, Handy learns nothing.

## 6. Test the learner

Use a name the model gets wrong, for example a product or a person's name.

**From History** (all platforms):

1. Dictate a sentence with the name. Open History, click the pencil on the
   entry, fix the name, and click "Learn from correction". The tray item
   "Correct Last Transcript..." opens the same editor.
2. A misheard name usually becomes a rule at once. The overlay shows
   "Learned: wrong -> right" with Undo.
3. A fix of an ordinary word shows a one-click line under the entry
   instead.

**In place** (macOS):

1. Dictate into an application such as Notes or a chat application.
2. Fix the name where it landed. Then dictate again, or leave the text for
   30 s, or send the message.
3. The first time, nothing shows: capture waits for a second dictation with
   the same fix.
4. Make the same fix in a second dictation. Handy learns it ("Learned", with
   Undo) or asks once: "Always replace wrong with right?".

Questions also wait under Custom Words as "Suggested". The sidebar shows how
many wait. **Always replace** accepts a pair, **Ignore** rejects it. A
rejected pair is not suggested again.

Handy does not learn these edits, by design:

- Common words on both sides: "there" -> "their", "the" -> "The".
- Contractions: "we are" -> "we're".
- Punctuation or spacing between the same words.
- Rewrites of a sentence, and added or deleted words.

If in-place learning does not trigger (some applications do not expose
their text), use History.

## 7. The playground (debug mode)

1. Press Cmd+Shift+D (macOS) or Ctrl+Shift+D (Windows, Linux) to turn on
   debug mode. Open the Debug section.
2. Click the playground box and dictate. The text lands in the box and is
   not pasted. Handy marks each word it changed; hover a mark to see why.
3. Fix a word in the box. The feed under the box says what the learner did.
4. The playground uses a copy of your lists. "Keep what it learned" adds the
   new items to your real lists. "Start over" resets the copy.
5. "Details" opens the Correction Lab and the capture counts per
   application.

The playground needs Experimental features on to learn.

## 8. Paste the last transcript again

Handy restores your clipboard after each paste, so the transcript is gone
once it lands. Press Ctrl+Cmd+V to paste the most recent transcript again
at the cursor. Change the chord in Settings -> General -> "Paste Last
Transcript".

## 9. Build it yourself (macOS, Apple Silicon)

Team releases are tags `v<version>` on `main` of
https://github.com/katapultlabs/Handy. Work in progress is on `feat/*`
branches. A build takes about 5 minutes after the first compile, and
about 15 minutes the first time.

1. Install the tools once:

   ```bash
   xcode-select --install
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   curl -fsSL https://bun.sh/install | bash
   brew install cmake
   ```

2. Get the code (the VAD model is in the repository):

   ```bash
   git clone https://github.com/katapultlabs/Handy.git
   cd Handy
   git checkout <tag>
   bun install
   ```

3. Build the application bundle:

   ```bash
   CMAKE_POLICY_VERSION_MINIMUM=3.5 bun run tauri build --bundles app --config '{"bundle":{"createUpdaterArtifacts":false}}'
   ```

   This builds the application without an auto-update artifact or updater
   key. It has no Developer ID signature.

4. The application is at `src-tauri/target/release/bundle/macos/Handy.app`.
   Install it with the steps in section 2.

To run in development mode instead, with hot reload and debug logs, quit
the installed Handy first and run:

```bash
CMAKE_POLICY_VERSION_MINIMUM=3.5 bun run tauri dev
```

## 10. Local data

Learning runs on your computer. It makes no model or network calls. Handy
keeps the correction pairs and counts per day and per application id in
`dictionary.db`, next to `history.db`. It stores no dictated text and no
text from the field it reads. Old counts are deleted after 90 days.

## 11. Report problems

Tell us:

- What you dictated and what you expected.
- The application you pasted into.
- A screenshot of Custom Words and Word Replacements if a wrong rule was
  learned.

Debug logs: press Cmd+Shift+D in the settings window, open the log viewer,
and filter for "capture:" or "dictionary:". The log holds no dictated text.
