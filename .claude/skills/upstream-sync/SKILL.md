---
name: upstream-sync
description: Bring upstream Handy (cjpais/Handy) changes into the Katapult fork and release them. Use when the user asks "any upstream updates worth including?", "update from upstream", "merge upstream", "bring in upstream changes", "one final check upstream before we release", or asks how upstream changes fit with the fork's features. Covers triage, the merge, the fit review, the test build, the release, the update check, and the team announcement.
---

# Upstream sync for the Katapult fork

The procedure that the merges of v0.9.8 (2026-10-08), v0.9.8-25 (2026-10-21),
v0.9.8-31 (2026-10-30), and v0.10.0 (2026-11-04/13) used. Read
`docs/FORK.md` §1–§4 first. Read the memory file `handy-upstream-merges.md`
for the log of earlier merges.

The user always works in this order. Do not skip a stop point.

1. **Triage** (read-only). Tell the user what upstream has and recommend. **Stop.**
2. **Merge** on `feat/upstream-<version>` in a worktree, after the user says go.
3. **Fit review**: how upstream's changes fit with the fork, in code and in UX.
4. **Test build** for the user to try. **Stop** while the user tests and asks for polish.
5. **Land on `main` and release**, after the user's OK.
6. **Update check**: the user's installed build updates itself.
7. **Announcement drafts**, then clean up and record what was learned.

The user often runs steps 1–2 again ("one final check upstream") before the
release. Then do a short triage of only the new commits.

## 1. Triage (no changes)

```bash
git status                       # another session can leave work here
git fetch upstream --tags -q
git fetch origin -q
git log --oneline origin/main..upstream/main
git log -1 --format='%h %ci' upstream/main
git merge-base origin/main upstream/main | xargs git log -1 --format='%h %ci %s'
git diff --stat origin/main...upstream/main | tail -20
gh release list -R cjpais/Handy -L 5      # was there a new upstream release?
```

For each commit with a PR number, read `gh pr view <n> -R cjpais/Handy`
when the title is not enough. A transcribe-cpp bump has an empty PR; read
the engine's own commits instead:
`gh api repos/handy-computer/transcribe.cpp/compare/v<old>...v<new> -q '.commits[].commit.message | split("\n")[0]'`.
New engine features (for example Parakeet phrase boosting in 0.5.0) can
matter more than any Handy change. Then do a dry-run merge that changes nothing:

```bash
git merge-tree --write-tree --name-only origin/main upstream/main   # conflicted files
T=$(git merge-tree --write-tree origin/main upstream/main | head -1)
git show "$T:<file>" | sed -n '/^<<<<<<</,/^>>>>>>>/p'                # one file's hunks
git merge-tree --write-tree origin/main upstream/main | grep -E 'CONFLICT \((modify/delete|rename)'
```

Look at the fork's high-risk areas even when they merge cleanly:

- `src-tauri/src/managers/history.rs`: did `MIGRATIONS` or `user_version` change?
- `managers/transcription.rs`, `post_process_transcription_text`: the fork's
  word passes must keep their order (fuzzy proposal, then the sound tier, then
  the exact tier), and the exact tier must run again after the LLM.
- Files that upstream deleted or rewrote and that fork features hook into
  (onboarding, overlay, notices/toasts, `lib.rs` command lists, the app menu).
- `settings.rs` defaults and setting migrations. A fork setting that resets is
  a regression for the user.
- `src-tauri/tauri.conf.json` `plugins.updater` and `bundle`.
- The model catalog (`src-tauri/src/catalog/`). The user dictates English and
  Spanish all day; judge new models on both.

**Report** in this form, then stop and wait for "go":

- One line: how many commits since the last merge, and the date range.
- A table `Upstream change | Why we want it`, most useful first, with PR numbers.
  Say what matters for this user (English + Spanish, the word list and learner, macOS).
- **What the dry run showed**: the real work (deleted files that fork
  features hook into, large hunks) and what has a known answer (§3 below).
- **Recommendation**: merge all of `upstream/main`. Do not cherry-pick:
  FORK.md says merge, and later upstream commits build on earlier ones.
  Name the branch and the version, for example `0.10.0-katapult.2`.
- "I haven't changed anything yet."
- A `result:` line.

## 2. Merge

Work in a worktree on `feat/upstream-<version>` from `origin/main`
(FORK.md §6). Run git commands one per call: the worktree guard refuses
compound shell commands that run git.

```bash
git merge --no-ff upstream/main -m "Merge upstream/main (<version>: <highlights>) into main"
git diff --name-only --diff-filter=U
```

Resolve in this order: mechanical first, the real work last.

1. **Locale JSON**: never take a line merge. Run the bundled script, then check
   that the diff against upstream is almost only additions:
   ```bash
   python3 -I .claude/skills/upstream-sync/scripts/merge_locales.py "$(git merge-base HEAD MERGE_HEAD)" src/i18n/locales/*/translation.json
   git diff --stat MERGE_HEAD -- src/i18n/locales/ | tail -1
   ```
   A new upstream locale needs every fork-only key (`bun run check:translations`).
   Extract the missing English keys to one JSON file, give each language to a
   translation subagent (Read/Write only; tell it to reuse that locale's own
   terms), then check that keys and `{{placeholders}}` match before you apply.
   Watch for a word that also means "recording" (Hungarian _rögzítés_).
2. **Lockfiles**: take upstream's `bun.lock` and `Cargo.lock`
   (`git checkout --theirs`), then `bun install` and a cargo build put the fork's
   dependencies back. `postinstall` regenerates `.nix/bun-lock-hash` and `.nix/bun.nix`.
3. **Version and config**: FORK.md §3 has fixed answers (`tauri.conf.json`
   version and updater, `tauri.windows.conf.json` `wix.version`, `build.yml`
   inputs, `history.rs`).
4. **Known code conflicts**: §3 below.
5. **`src/bindings.ts`**: keep both sides, then regenerate it (§4).
6. **New conflicts**: read both sides in full before you decide. When upstream
   deleted a file that a fork feature lived in, move the feature into upstream's
   replacement; do not restore the deleted file.

Commit the merge with an STE message that lists what the fork side had to change.

## 3. Known conflict answers

In addition to FORK.md §3:

| File | Answer |
| --- | --- |
| `src/overlay/RecordingOverlay.tsx` | Take the fork side (its `register(...)` list with a `disposed` flag). Port upstream's new listeners and render changes into it. |
| `src-tauri/src/overlay.rs` | Keep the fork's "learned" state, `OVERLAY_NOTICE` size, and `WINDOWS_OVERLAY_STATE` (learned=2, live=1), and the main-thread show path that calls `correction_notices`. Add upstream's new flags. `hide_recording_overlay` = upstream's flag resets + the fork's `recording_finished_on_main` hand-off. |
| `managers/transcription.rs` | Keep the fork's word passes in order (fuzzy proposal off the paste path, sound tier, exact tier), wherever upstream moves its custom-words pass. Keep the exact tier after the LLM. Upstream's `apply_custom_words` stays wrapped in `catch_unwind`. |
| `managers/history.rs` | Upstream's `MIGRATIONS` and `ADDED_COLUMNS` exactly. The fork adds only the `dictionary_db::move_out_of_history` call, directly before upstream's migrations run. |
| `src-tauri/src/lib.rs` | Keep both sides of `collect_commands!`, `collect_events!`, and the `mod` lines. Keep `quit_shortcut::build_app_menu` in the macOS builder chain. In the window `CloseRequested` handler, take upstream's body (since v0.10.3 it decides tray vs Dock vs quit) and keep only the fork's `playground::clear()` in front. The fork's `live_in_tray` and `quit_shortcut.rs` use upstream's `tray::tray_enabled_for`. |
| Fork tests that build engine structs (`LoadedInfo` in `managers/transcription.rs`) | Add the new upstream fields (v0.10.3 added `device_uuid`). |
| `src/App.tsx` | Keep both import sets. Upstream removed `listen` once; fork listeners need it back. `PermissionHelper` stays a global layer. |
| Onboarding | The Accessibility drag tile hooks live in `src/components/onboarding/usePermissions.ts` (`openAccessibilitySetup`, `showMainWindowCommand` on grant). |
| Toasts / errors | The only toast is `notify()` in `stores/noticeStore.ts` (Error/Warning). Background failures use `notices::raise` (AGENTS.md). Success feedback goes inline. |
| `HistorySettings.tsx` | Fork "Learn from History edits" sits next to upstream's controls. Watch hook order (a `useState` used by an effect must come before it). |
| `src/components/ui/Button.tsx` | Upstream's classes inside the fork's `forwardRef` shape. |
| `.gitattributes`, `AGENTS.md` | Keep both sides. In the CLI flag table, take upstream's wording and keep the fork's `--transcribe-file` row; run Prettier on the table. |
| `.github/workflows/build.yml` signing variables | The fork builds without `sign-binaries`, so every upstream signing variable is an empty string there. Tauri treats an empty value as set and fails (Apple certificate import; since #2624 the RPM key: "failed to parse bytes as ascii armored key"). When upstream adds a signing variable, add it to the `env -u` list in `tauriScript` for unsigned builds. A green merge does not test this: only a release run does. |
| `src/components/onboarding/usePermissions.ts` | Keep `openAccessibilitySetup()` (the drag tile). Since v0.10.2, no `resetMacosPermission` call before it. |

When a merge teaches you a new recurring answer, add a row here (see §8).

## 4. Verify

Prefix every native build with
`MISE_SCCACHE_VERSION=0.18.0 CMAKE_POLICY_VERSION_MINIMUM=3.5`. Without the
first, ggml's CMake finds the mise `sccache` shim and every C++ compile fails
with "No version is set for shim: sccache". Run long builds in the background.
A fresh worktree compiles Rust for about 15 minutes.

```bash
cd src-tauri && MISE_SCCACHE_VERSION=0.18.0 CMAKE_POLICY_VERSION_MINIMUM=3.5 cargo build
cd src-tauri && ./target/debug/handy --list-models     # exports bindings; run FROM src-tauri/
git diff --stat -- src/bindings.ts                      # both sides' commands present
cd src-tauri && MISE_SCCACHE_VERSION=0.18.0 CMAKE_POLICY_VERSION_MINIMUM=3.5 cargo test
bun run build
bun run lint
bun run format:check
bun run check:translations
python3 -I .claude/skills/upstream-sync/scripts/fork_only_keys.py   # orphaned fork keys
```

`cargo test` does not rebuild the app binary. Run `cargo build` before you
export bindings again. Use bun, never pnpm (pnpm breaks `node_modules`).
Clippy is not in CI; old upstream warnings are not merge failures.

Then check the parts git merged without conflicts that matter to the fork:
the order of the word passes, the macOS app menu, the overlay notices,
`move_out_of_history` order, and the updater config.

## 5. Fit review (code and UX)

The user asks this every time: "do they merge cleanly not only on code, but
also in terms of user experience, usability, features?" Answer it without
being asked, from the merged code, with file:line evidence. Group by:

- **Fix before releasing**: things the merge broke or made wrong (for example, a
  fork feature that bypasses a new upstream query).
- **Worth rethinking**: upstream now has something a fork feature could use or
  that overlaps it (for example, a per-entry language that the word list ignored).
- **Changes how we pitch fork features upstream**: overlap with upstream's own
  features; update `docs/UPSTREAM.md` when it changes.
- **Cosmetic**: fork screens that do not use upstream's newer tokens and patterns.
- **Fits as-is**: what you checked and found fine.

Propose fixes; do not make design changes without the user's decision. For
open choices, offer a quick mock-up and use AskUserQuestion. Record decisions
in memory.

## 6. Test build

- For permissions or anything a real user sees, build an ad-hoc `.app`:
  `MISE_SCCACHE_VERSION=0.18.0 CMAKE_POLICY_VERSION_MINIMUM=3.5 bun run tauri build --bundles app --config '{"bundle":{"createUpdaterArtifacts":false}}'`.
  A `tauri dev` build from a Rex-hosted session inherits Rex's permissions.
- `bun run tauri dev` and test builds use the **real app data** (same
  identifier). Schema changes in a dev build reach the user's database.
- After a test build, fork settings (Experimental, capture) have shown up
  turned off. Ask the user to check them; find the cause before release if a
  persisted setting really reset.
- `tccutil reset Accessibility com.pais.handy` clears the grant for every build
  with that identifier. Upstream's `resetMacosPermission` did this until v0.10.2
  reverted it (#2552); do not bring it back.
- The single-instance socket `/tmp/com_pais_handy*_si.sock` means the user's
  Handy must quit before a second copy starts.

Give the user a short test list: the new upstream features, then the fork's
features (the word list with Experimental on, the Debug playground, in-place
capture in Notes and a chat app, Learn from History edits,
paste last transcript, ⌘Q to menu bar, double-tap lock, the drag tile via
Debug `Cmd+Shift+D` → onboarding preview). Then stop and wait. Small polish
requests usually follow; do them on the same branch.

## 7. Land and release

1. Bump `version` in `src-tauri/tauri.conf.json` (`<upstream>-katapult.N`;
   `.1` on a new upstream version) and `bundle.windows.wix.version` in
   `src-tauri/tauri.windows.conf.json` (`<upstream>.N`).
2. Update `docs/FORK.md` §4 if a fork-only part moved or upstream took one.
3. Land: `git fetch origin`, `git merge origin/main`, run the §4 checks,
   `git push origin HEAD:main`.
4. When the user asks for the release, run the dispatch yourself:
   `gh api -X POST repos/katapultlabs/Handy/actions/workflows/katapult-release.yml/dispatches -f ref=main`.
   The permission check allows it when the user asked for it in this
   conversation. If it is refused, give the user the same command with `! `
   in front to paste.
5. Watch the run (`gh run list -R katapultlabs/Handy --workflow katapult-release.yml -L 1`,
   `gh run watch <id>`). Known failures:
   - `422 Actions has been disabled for this repository` while settings say
     enabled: GitHub disabled Actions at another level. Ask the user to look
     for a banner on the repo or Actions page and click it. The four
     `disabled_manually` upstream workflows are intentional (FORK.md §2.3).
   - "job was not acquired by Runner of type hosted": `gh run rerun <id> --failed`.
   - A failed run leaves only a draft. Delete it, fix, dispatch again.
6. When it publishes, add a short human summary to the release notes.

## 8. Update check

The user opens their installed Handy and waits for the in-app update. Confirm:
it offers the update, installs, starts, keeps the user's data and settings,
and asks for no permissions (Developer ID signing since 0.9.8-katapult.3).
If it does not start, run `/Applications/Handy.app/Contents/MacOS/handy` from
a shell for the error, and `codesign -dv` it (team `8T7NBWB34M` = ours,
`UWFLB4GC25` = upstream's). Users never read release notes: a release must be
safe for someone who just clicks Update. Never raise the history or
Dictionary `user_version` (new columns go in `ADDED_COLUMNS`): older builds
stop with `DatabaseTooFarAhead`.

## 9. Announce, clean up, record

- On request, draft a Slack announcement for the Katapult team (what's new and
  why it matters to them, how to update). It opens with
  "🤖 Drafted by Claude for Tomás". Never send it.
- For a WhatsApp version, use the `whatsapp-markdown` skill. For people outside
  the team, the user wants a short question first ("Anyone want to try…?"),
  not an announcement.
- Clean up: remove the worktree, delete merged remote `feat/*` branches the
  user agrees to, `git worktree prune`.
- Record: append the merge (upstream commit, merge commit, version, run id,
  new conflicts, gotchas) to memory `handy-upstream-merges.md`. A new
  recurring conflict answer or gotcha also goes into §3 or §4 of this file in
  the same pull request or commit, so the next session starts from it.
- End with a `result:` line: what merged, the version, and what is still the
  user's to do.
