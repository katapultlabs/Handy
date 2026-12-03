"""Key-level three-way merge of locale JSON files during `git merge upstream/main`.

A line merge breaks JSON when both sides add keys near each other. This merges
the parsed trees instead: base = merge-base, ours = HEAD (fork), theirs =
MERGE_HEAD (upstream). The output keeps UPSTREAM's key order; a fork-only key
follows its fork-side predecessor. Upstream order keeps the diff against
upstream to pure additions (fork order once made a 6800-line noisy diff).

Usage, from the repo root, with the merge in progress:
  python3 -I .claude/skills/upstream-sync/scripts/merge_locales.py \
      "$(git merge-base HEAD MERGE_HEAD)" src/i18n/locales/*/translation.json

Prints the dotted paths of real conflicts (both sides changed one leaf
differently). On a conflict it keeps the fork value; review each one by hand.
Check afterwards: `git diff --stat MERGE_HEAD -- src/i18n/locales/` should be
almost only additions (the fork keys).
"""

import json
import subprocess
import sys

BASE = sys.argv[1]
conf = []
MISSING = object()


def show(rev, p):
    r = subprocess.run(["git", "show", f"{rev}:{p}"], capture_output=True, text=True)
    return json.loads(r.stdout) if r.returncode == 0 else {}


def merge(b, o, t, path):
    if isinstance(o, dict) and isinstance(t, dict):
        b = b if isinstance(b, dict) else {}
        out = {}
        # Upstream's order; a fork-only key follows its fork-side predecessor.
        keys = list(t.keys())
        prev = None
        for k in o.keys():
            if k not in keys:
                keys.insert(keys.index(prev) + 1 if prev in keys else 0, k)
            prev = k
        for k in keys:
            r = merge(b.get(k, MISSING), o.get(k, MISSING), t.get(k, MISSING), path + [k])
            if r is not MISSING:
                out[k] = r
        return out
    if o == t:
        return o
    if o == b:
        return t
    if t == b:
        return o
    conf.append(".".join(path))
    return o


for p in sys.argv[2:]:
    b, o, t = show(BASE, p), show("HEAD", p), show("MERGE_HEAD", p)
    res = merge(b, o, t, [])
    with open(p, "w") as f:
        f.write(json.dumps(res, ensure_ascii=False, indent=2) + "\n")
print("conflicts:", conf)
