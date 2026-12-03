"""List fork-only English locale keys and flag the ones no source file names.

After a merge, upstream may have removed the UI that a fork key served, or the
fork may have stopped using a key. Run from the repo root:
  python3 -I .claude/skills/upstream-sync/scripts/fork_only_keys.py [upstream-rev]
upstream-rev defaults to upstream/main. "Not literally referenced" is a hint,
not proof: keys built at run time (t(`x.${y}`)) and tray keys read through
build.rs also show up.
"""

import json
import pathlib
import re
import subprocess
import sys

rev = sys.argv[1] if len(sys.argv) > 1 else "upstream/main"
path = "src/i18n/locales/en/translation.json"
ours = json.load(open(path))
theirs = json.loads(
    subprocess.run(
        ["git", "show", f"{rev}:{path}"], capture_output=True, text=True, check=True
    ).stdout
)


def leaves(d, p=""):
    for k, v in d.items():
        q = f"{p}.{k}" if p else k
        if isinstance(v, dict):
            yield from leaves(v, q)
        else:
            yield q


upstream_keys = set(leaves(theirs))
fork = [k for k in leaves(ours) if k not in upstream_keys]
text = ""
for root, exts in (("src", (".ts", ".tsx")), ("src-tauri/src", (".rs",))):
    for f in pathlib.Path(root).rglob("*"):
        if f.suffix in exts and "i18n" not in f.parts:
            text += f.read_text(errors="ignore")
words = set(re.findall(r"[A-Za-z0-9_.]+", text))
print(len(fork), "fork-only keys")
print("not literally referenced:")
for k in fork:
    if k not in words:
        print("  ", k)
