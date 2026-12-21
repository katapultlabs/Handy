# Sending the fork's work upstream

This document is written in Simplified Technical English (STE).
It is the working plan for the upstream pull requests listed in
`docs/FORK.md`, section 5. Update the status table as steps complete.

Upstream (https://github.com/cjpais/Handy) is in a feature freeze. A
feature needs community support in a Discussion before a pull request.
One fix or feature per pull request. Every pull request must fill
`.github/PULL_REQUEST_TEMPLATE.md`, including the Human Written
Description and the AI Assistance section.

Text that goes upstream is posted under the fork owner's name. Write it as
a draft first; post it only after the owner approves that text.

## 1. Status

| Step                                                    | Where                                            | Status                                                                                                                                                             |
| ------------------------------------------------------- | ------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Parakeet keeps fuzzy correction after a boost           | upstream PR #2700 (not ours)                     | Same fix as the fork's `Bias::Boost`. We confirmed it from daily use, 2026-12-21. When it merges, take upstream's version at the next merge.                       |
| Word replacements                                       | upstream PR #1533 (not ours)                     | Same shape as the fork's list. We posted our edge cases and offered tests, 2026-12-21. Do not open a competing pull request.                                       |
| Discussion: learn corrections from the user's own fixes | https://github.com/cjpais/Handy/discussions/2732 | Posted 2026-12-21. Waits for answers.                                                                                                                              |
| PR 1: Custom Words spelled exactly (fold match)         | `up/exact-words`                                 | Waits for #1533 and the Discussion                                                                                                                                 |
| PR 2: Sound-alike matching for taught words             | `up/sound-alike`                                 | Waits for PR 1                                                                                                                                                     |
| PR 3: Learn from History edits                          | `up/history-learn`                               | Waits for PR 1                                                                                                                                                     |
| PR 4: macOS learn from the pasted-into field            | `up/capture`                                     | Waits for PR 3                                                                                                                                                     |
| Smaller features, one Discussion each                   | none                                             | Not started: double-tap lock, ⌘Q to the menu bar, paste last transcript, Accessibility drag tile (after upstream PR #2709, which changes the same onboarding step) |
| PR: Architecture docs                                   | `up/docs`                                        | Can go now. Remove the fork-only parts of `docs/ARCHITECTURE.md` first.                                                                                            |

No standalone bug fix is pending. The fork's CI fix for an empty RPM key
(`tauriScript` in `.github/workflows/build.yml`) does not apply upstream:
every upstream build signs with the real key.

## 2. How to cut an `up/*` branch

1. `git fetch upstream`
2. `git checkout -b up/<topic> upstream/main`
3. `git cherry-pick <commits from main>`; squash to a few clear commits.
4. Remove fork-only parts from the result: the version suffix,
   `docs/TEST_BUILD.md`, `docs/FORK.md`, this file, the `CLAUDE.md`
   line, the learner's Experimental gates that the pull request does not
   need.
5. Run the full check set and push to `origin up/<topic>`.
6. Open the pull request against `cjpais/Handy:main` with the template.
   Leave the Human Written Description for a person to write.
7. After each review round, merge `up/<topic>` into `main`.

## 3. What the Discussion says

Discussion #2732 asks if upstream wants the learner, and proposes the split
in section 1. It builds on #1533: the learner writes only into Custom Words
and the word replacements. It gives the owner's numbers from 2026-12-03 to
2026-12-21: 853 dictations, about 40,000 words, 39 words fixed, 10 learned
rules active, 7 suggestions rejected, capture read the field after 509 of
837 pastes, and no learned rule had to be undone. Use newer numbers from
`dictionary.db` (counts only, never words) when you reply.
