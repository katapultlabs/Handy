#!/usr/bin/env python3
"""Measure how well Handy writes names and jargon, and what it breaks.

Three subcommands, all reading a private data directory (see README.md):

  generate  synthesize the clips in DATA/spec.json with macOS `say`
  run       transcribe every clip with each model x configuration through
            the headless CLI of a portable copy of the binary, then score
  score     score (again) a finished run

A configuration is only a settings overlay (DATA/configs/<name>.json). The
harness does not know which pipeline stages exist; it writes the settings,
runs the binary, and reads what comes out.

Python 3 standard library only. Run with `python3 -I`.
"""
import argparse
import datetime as dt
import difflib
import hashlib
import json
import os
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import unicodedata
from concurrent.futures import ThreadPoolExecutor

PORTABLE_MARKER = "Handy Portable Mode"
DEFAULT_BASELINE = "raw"


# --------------------------------------------------------------------------
# Data directory


def load_json(path):
    with open(path, encoding="utf-8") as f:
        return json.load(f)


def dump_json(path, value):
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(value, f, ensure_ascii=False, indent=1)
        f.write("\n")
    os.replace(tmp, path)


def load_spec(data):
    spec = load_json(os.path.join(data, "spec.json"))
    for key in ("terms", "voices", "sets"):
        if key not in spec:
            sys.exit(f"spec.json: missing '{key}'")
    return spec


def resolve_includes(value, base_dir):
    """Replace {"$include": "file.json"} with that file's JSON, recursively."""
    if isinstance(value, dict):
        if set(value) == {"$include"}:
            return resolve_includes(load_json(os.path.join(base_dir, value["$include"])), base_dir)
        return {k: resolve_includes(v, base_dir) for k, v in value.items()}
    if isinstance(value, list):
        return [resolve_includes(v, base_dir) for v in value]
    return value


def load_configs(data, names):
    cdir = os.path.join(data, "configs")
    base_path = os.path.join(cdir, "base.json")
    base = resolve_includes(load_json(base_path), data) if os.path.exists(base_path) else {}
    available = sorted(f[:-5] for f in os.listdir(cdir) if f.endswith(".json") and f != "base.json")
    names = names or available
    configs = {}
    for name in names:
        if name not in available:
            sys.exit(f"unknown configuration '{name}'; have: {', '.join(available)}")
        configs[name] = resolve_includes(load_json(os.path.join(cdir, name + ".json")), data)
    return base, configs


# --------------------------------------------------------------------------
# generate


def slug(s):
    s = unicodedata.normalize("NFKD", s).encode("ascii", "ignore").decode()
    return re.sub(r"[^A-Za-z0-9]+", "-", s).strip("-").lower()


def installed_voices():
    out = subprocess.run(["say", "-v", "?"], capture_output=True, text=True, check=True).stdout
    names = set()
    for line in out.splitlines():
        m = re.match(r"^(.*?)\s+[a-z]{2}_[A-Z0-9]+\s+#", line)
        if m:
            # "Samantha (English (US))" is also reachable as plain "Samantha".
            full = m.group(1).strip()
            names.update({full, full.split(" (")[0]})
    return names


def spoken_form(text, say_map):
    for written in sorted(say_map, key=len, reverse=True):
        text = text.replace(written, say_map[written])
    return text


def manifest_entries(spec):
    say_map = spec.get("say_map", {})
    for set_name, s in spec["sets"].items():
        kind = s.get("kind", "terms")
        for clip in s["clips"]:
            voices = clip.get("voices") or spec["voices"].get(clip["lang"])
            if not voices:
                sys.exit(f"{set_name}/{clip['id']}: no voices for language '{clip['lang']}'")
            for voice in voices:
                yield {
                    "id": f"{set_name}/{clip['id']}__{slug(voice)}",
                    "set": set_name,
                    "kind": kind,
                    "clip": clip["id"],
                    "lang": clip["lang"],
                    "voice": voice,
                    "text": clip["text"],
                    "say": clip.get("say") or spoken_form(clip["text"], say_map),
                    "wav": f"wav/{set_name}/{clip['id']}__{slug(voice)}.wav",
                }


def term_count(text, term):
    return len(re.findall(rf"(?<!\w){re.escape(term)}(?!\w)", text))


def cmd_generate(args):
    data = os.path.abspath(args.data)
    spec = load_spec(data)
    have = installed_voices()
    wanted = {v for vs in spec["voices"].values() for v in vs}
    wanted |= {v for s in spec["sets"].values() for c in s["clips"] for v in c.get("voices", [])}
    missing = sorted(wanted - have)
    if missing:
        sys.exit(f"voices not installed: {', '.join(missing)} (see `say -v '?'`)")

    entries = list(manifest_entries(spec))
    made = 0
    for e in entries:
        wav = os.path.join(data, e["wav"])
        if os.path.exists(wav) and not args.force:
            continue
        os.makedirs(os.path.dirname(wav), exist_ok=True)
        with tempfile.TemporaryDirectory() as tmp:
            aiff = os.path.join(tmp, "clip.aiff")
            subprocess.run(["say", "-v", e["voice"], "-o", aiff, e["say"]], check=True)
            subprocess.run(["afconvert", "-f", "WAVE", "-d", "LEI16@16000", "-c", "1", aiff, wav],
                           check=True)
        made += 1
        if made % 25 == 0:
            print(f"  {made} clips synthesized", file=sys.stderr)
    dump_json(os.path.join(data, "wav", "manifest.json"), entries)
    print(f"{len(entries)} clips in the manifest, {made} synthesized now")

    # Coverage: how often each term is written in each set (per sentence, not per voice).
    print("\nterm instances per set (sentences, before voices):")
    sets = list(spec["sets"])
    print("  " + "term".ljust(20) + "".join(s.rjust(6) for s in sets))
    for term in spec["terms"]:
        counts = [sum(term_count(c["text"], term) for c in spec["sets"][s]["clips"]) for s in sets]
        flag = "  <3" if sum(counts[i] for i, s in enumerate(sets)
                            if spec["sets"][s].get("kind", "terms") == "terms") < 3 else ""
        print("  " + term.ljust(20) + "".join(str(c).rjust(6) for c in counts) + flag)


# --------------------------------------------------------------------------
# run


def find_git_root(path):
    d = os.path.dirname(os.path.abspath(path))
    while d != os.path.dirname(d):
        if os.path.exists(os.path.join(d, ".git")):
            return d
        d = os.path.dirname(d)
    return None


def binary_info(path, snapshot):
    """Hash the snapshot that runs; read git state from the source checkout.

    The checkout's HEAD can move after the build, so the warning below and
    --binary-rev exist to keep the recorded revision honest."""
    h = hashlib.sha256()
    with open(snapshot, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    info = {
        "path": os.path.abspath(path),
        "sha256": h.hexdigest(),
        "mtime": dt.datetime.fromtimestamp(os.path.getmtime(path)).isoformat(timespec="seconds"),
    }
    root = find_git_root(path)
    if root:
        def git(*a):
            r = subprocess.run(["git", "-C", root, *a], capture_output=True, text=True)
            return r.stdout.strip() if r.returncode == 0 else None
        info["git_head"] = git("rev-parse", "HEAD")
        info["git_branch"] = git("rev-parse", "--abbrev-ref", "HEAD")
        info["git_dirty"] = bool(git("status", "--porcelain", "--untracked-files=no"))
        info["git_head_time"] = git("log", "-1", "--format=%cI")
        if info["git_head_time"]:
            head_t = dt.datetime.fromisoformat(info["git_head_time"]).timestamp()
            if os.path.getmtime(path) < head_t:
                info["warning"] = "binary is older than the HEAD commit of its checkout"
    return info


def prepare_scratch(scratch, binary, name, settings):
    d = os.path.join(scratch, slug(name) or "config")
    os.makedirs(os.path.join(d, "Data"), exist_ok=True)
    exe = os.path.join(d, "handy")
    shutil.copy2(binary, exe)
    with open(os.path.join(d, "portable"), "w") as f:
        f.write(PORTABLE_MARKER)
    dump_json(os.path.join(d, "Data", "settings_store.json"), {"settings": settings})
    return d


def dropped_keys(scratch_dir, overlay):
    """Overlay keys the app did not keep when it rewrote its settings file."""
    path = os.path.join(scratch_dir, "Data", "settings_store.json")
    try:
        kept = load_json(path).get("settings", {})
    except (OSError, ValueError):
        return []
    return sorted(k for k, v in overlay.items() if kept.get(k) != v)


def transcribe(scratch_dir, wav, model, repeat, timeout):
    cmd = [os.path.join(scratch_dir, "handy"), "--transcribe-file", wav, "--model", model,
           "--json", "--repeat", str(repeat)]
    t0 = time.monotonic()
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, cwd=scratch_dir,
                       stdin=subprocess.DEVNULL)
    wall_ms = round((time.monotonic() - t0) * 1000)
    for line in reversed(p.stdout.splitlines()):
        line = line.strip()
        if line.startswith("{"):
            try:
                out = json.loads(line)
                out["wall_ms"] = wall_ms
                return out
            except ValueError:
                pass
    return {"error": f"exit {p.returncode}: {(p.stderr or p.stdout)[-600:]}", "wall_ms": wall_ms}


def cmd_run(args):
    data = os.path.abspath(args.data)
    if not os.path.exists(os.path.join(data, "wav", "manifest.json")):
        sys.exit("no wav/manifest.json: run `generate` first")
    manifest = load_json(os.path.join(data, "wav", "manifest.json"))
    if args.set:
        manifest = [e for e in manifest if e["set"] in args.set]
    if args.limit:
        per_set = {}
        manifest = [e for e in manifest if per_set.setdefault(e["set"], []).append(1) or
                    len(per_set[e["set"]]) <= args.limit]
    base, configs = load_configs(data, args.config)

    run_name = args.run or dt.datetime.now().strftime("%Y%m%d-%H%M%S")
    run_dir = os.path.join(data, "runs", run_name)
    os.makedirs(run_dir, exist_ok=True)
    log_path = os.path.join(run_dir, "transcripts.jsonl")
    done = set()
    if os.path.exists(log_path):
        with open(log_path, encoding="utf-8") as f:
            for line in f:
                r = json.loads(line)
                if "error" not in r:
                    done.add((r["model"], r["config"], r["id"]))

    # Snapshot the binary once, so a rebuild during the run cannot mix builds.
    scratch = args.scratch or os.path.join(tempfile.gettempdir(), "handy-eval-words", run_name)
    snapshot = os.path.join(scratch, "_binary", "handy")
    os.makedirs(os.path.dirname(snapshot), exist_ok=True)
    shutil.copy2(args.binary, snapshot)
    binfo = binary_info(args.binary, snapshot)
    if args.binary_rev:
        binfo["declared_rev"] = args.binary_rev
    if binfo.get("warning"):
        print(f"warning: {binfo['warning']}", file=sys.stderr)
    meta_path = os.path.join(run_dir, "meta.json")
    meta = load_json(meta_path) if os.path.exists(meta_path) else {"sessions": []}
    old_sha = (meta.get("binary") or {}).get("sha256")
    if old_sha and old_sha != binfo["sha256"]:
        print("warning: resuming with a different binary than the run started with",
              file=sys.stderr)
    meta.update({"run": run_name, "binary": binfo, "repeat": args.repeat, "base_settings": base,
                 "configs": configs, "models": args.model})
    meta.setdefault("settings_dropped", {})
    session = {"started": dt.datetime.now().isoformat(timespec="seconds"),
               "binary_sha256": binfo["sha256"]}
    dump_json(meta_path, meta)  # record the binary before the long part starts

    t_run = time.monotonic()
    with open(log_path, "a", encoding="utf-8") as log:
        for model in args.model:
            for name, overlay in configs.items():
                settings = {**base, **overlay, "selected_model": model}
                sdir = prepare_scratch(scratch, snapshot, name, settings)
                todo = [e for e in manifest if (model, name, e["id"]) not in done]
                if not todo:
                    continue
                print(f"{model.split('/')[-1]} / {name}: {len(todo)} clips", file=sys.stderr)
                t0 = time.monotonic()
                checked = False

                def one(e):
                    out = transcribe(sdir, os.path.join(data, e["wav"]), model, args.repeat,
                                     args.timeout)
                    return {"model": model, "config": name, "id": e["id"], **out}

                with ThreadPoolExecutor(max_workers=args.jobs) as pool:
                    for i, r in enumerate(pool.map(one, todo), 1):
                        log.write(json.dumps(r, ensure_ascii=False) + "\n")
                        log.flush()
                        if "error" in r:
                            print(f"  error {r['id']}: {r['error']}", file=sys.stderr)
                        elif not checked:
                            checked = True
                            lost = dropped_keys(sdir, settings)
                            if lost:
                                meta["settings_dropped"][name] = lost
                                print(f"  warning: the app did not keep settings {lost}; this "
                                      f"configuration may not do what it says", file=sys.stderr)
                        if i % 50 == 0:
                            print(f"  {i}/{len(todo)}", file=sys.stderr)
                secs = time.monotonic() - t0
                session.setdefault("wall_secs", {})[f"{model} / {name}"] = round(secs, 1)
                print(f"  done in {secs:.0f} s", file=sys.stderr)
    session["wall_secs_total"] = round(time.monotonic() - t_run, 1)
    meta["sessions"].append(session)
    dump_json(meta_path, meta)
    if not args.keep_scratch:
        shutil.rmtree(scratch, ignore_errors=True)
    score_run(data, run_name, args.baseline)


# --------------------------------------------------------------------------
# score


def wer_tokens(text):
    text = unicodedata.normalize("NFC", text).lower()
    text = re.sub(r"[^\w'/]+", " ", text)
    return [t.strip("'/") for t in text.split() if t.strip("'/")]


def surface_tokens(text):
    """Words as written (case and accents kept), outer punctuation removed."""
    toks = (re.sub(r"^[^\w]+|[^\w]+$", "", t) for t in unicodedata.normalize("NFC", text).split())
    return [t for t in toks if t]


def align(ref, hyp):
    """Levenshtein alignment; returns ops (op, ref_index or None, hyp_index or None)."""
    n, m = len(ref), len(hyp)
    d = [[0] * (m + 1) for _ in range(n + 1)]
    for i in range(n + 1):
        d[i][0] = i
    for j in range(m + 1):
        d[0][j] = j
    for i in range(1, n + 1):
        for j in range(1, m + 1):
            d[i][j] = min(d[i - 1][j - 1] + (ref[i - 1] != hyp[j - 1]),
                          d[i - 1][j] + 1, d[i][j - 1] + 1)
    ops, i, j = [], n, m
    while i or j:
        if i and j and d[i][j] == d[i - 1][j - 1] + (ref[i - 1] != hyp[j - 1]):
            ops.append(("eq" if ref[i - 1] == hyp[j - 1] else "sub", i - 1, j - 1))
            i, j = i - 1, j - 1
        elif i and d[i][j] == d[i - 1][j] + 1:
            ops.append(("del", i - 1, None))
            i -= 1
        else:
            ops.append(("ins", None, j - 1))
            j -= 1
    return ops[::-1]


def term_mask(ref_toks, terms):
    mask = [False] * len(ref_toks)
    for term in terms:
        tt = wer_tokens(term)
        if not tt:
            continue
        for i in range(len(ref_toks) - len(tt) + 1):
            if ref_toks[i:i + len(tt)] == tt:
                for k in range(i, i + len(tt)):
                    mask[k] = True
    return mask


def non_term_errors(ref_text, hyp_text, terms):
    """Word errors on reference words that are not part of a term.

    Insertions next to a term word are ignored: they are usually the term
    split in two ("Omar key"), which term recall already counts."""
    ref, hyp = wer_tokens(ref_text), wer_tokens(hyp_text)
    mask = term_mask(ref, terms)
    errors, prev = 0, None
    ops = align(ref, hyp)
    for k, (op, ri, _) in enumerate(ops):
        if op in ("sub", "del"):
            errors += not mask[ri]
        elif op == "ins":
            nxt = next((o[1] for o in ops[k + 1:] if o[1] is not None), None)
            near_term = any(x is not None and mask[x] for x in (prev, nxt))
            errors += not near_term
        if ri is not None:
            prev = ri
    return errors, sum(1 for x in mask if not x)


def false_changes(ref_text, raw_text, cfg_text, terms):
    """Words changed or deleted relative to the baseline transcript.

    A change is not counted when it writes a term the reference has and the
    baseline was missing (a correction, not a false replacement)."""
    a, b = surface_tokens(raw_text), surface_tokens(cfg_text)
    changed = deleted = 0
    examples = []
    for op, i1, i2, j1, j2 in difflib.SequenceMatcher(None, a, b, autojunk=False).get_opcodes():
        if op == "equal":
            continue
        new = " ".join(b[j1:j2])
        if any(term_count(new, t) and term_count(raw_text, t) < term_count(ref_text, t)
               and term_count(cfg_text, t) <= term_count(ref_text, t) for t in terms):
            continue
        changed += (i2 - i1) if op != "insert" else (j2 - j1)
        deleted += max(0, (i2 - i1) - (j2 - j1))
        examples.append({"from": " ".join(a[i1:i2]), "to": new})
    return changed, deleted, examples


def p50(xs):
    return statistics.median(xs) if xs else None


def pct(a, b):
    return f"{100 * a / b:.1f}%" if b else "n/a"


def score_run(data, run_name, baseline=DEFAULT_BASELINE):
    run_dir = os.path.join(data, "runs", run_name)
    spec = load_spec(data)
    terms = spec["terms"]
    manifest = {e["id"]: e for e in load_json(os.path.join(data, "wav", "manifest.json"))}
    meta = load_json(os.path.join(run_dir, "meta.json"))
    results = {}
    with open(os.path.join(run_dir, "transcripts.jsonl"), encoding="utf-8") as f:
        for line in f:
            r = json.loads(line)
            if "error" not in r and r["id"] in manifest:
                results[(r["model"], r["config"], r["id"])] = r  # last attempt wins

    models = sorted({k[0] for k in results}, key=lambda m: meta.get("models", []).index(m)
                    if m in meta.get("models", []) else 99)
    configs = [c for c in meta.get("configs", {}) if any(k[1] == c for k in results)]
    sets = list(spec["sets"])
    # Groups: each set, each set split by language when it has several, all.
    groups = []
    for set_name in sets:
        groups.append((set_name, lambda e, s=set_name: e["set"] == s))
        langs = sorted({e["lang"] for e in manifest.values() if e["set"] == set_name})
        if len(langs) > 1:
            groups += [(f"{set_name}:{lang}", lambda e, s=set_name, g=lang: e["set"] == s
                        and e["lang"] == g) for lang in langs]
    groups.append(("all", lambda e: True))
    rows, per_clip, per_term = [], [], []
    for model in models:
        for config in configs:
            for t in terms:
                ids = [i for (m, c, i) in results if m == model and c == config]
                tot = sum(term_count(manifest[i]["text"], t) for i in ids)
                hit = sum(min(term_count(manifest[i]["text"], t),
                              term_count(results[(model, config, i)].get("text", ""), t))
                          for i in ids)
                if tot:
                    per_term.append({"model": model, "config": config, "term": t,
                                     "hits": hit, "total": tot})
            for set_name, member in groups:
                ids = [i for (m, c, i) in results if m == model and c == config
                       and member(manifest[i])]
                if not ids:
                    continue
                hits = total = errs = words = 0
                ctrl_words = ctrl_changed = ctrl_deleted = ctrl_clips_changed = 0
                lat, rtf = [], []
                for i in ids:
                    e, r = manifest[i], results[(model, config, i)]
                    text = r.get("text", "")
                    th = sum(min(term_count(e["text"], t), term_count(text, t)) for t in terms)
                    tt = sum(term_count(e["text"], t) for t in terms)
                    er, nw = non_term_errors(e["text"], text, terms)
                    hits, total, errs, words = hits + th, total + tt, errs + er, words + nw
                    lat.append(r.get("best_ms", 0))
                    if r.get("audio_secs") and r.get("best_ms"):
                        rtf.append(r["audio_secs"] * 1000 / r["best_ms"])
                    clip = {"model": model, "config": config, "id": i, "ref": e["text"],
                            "text": text, "term_hits": th, "term_total": tt,
                            "non_term_errors": er, "best_ms": r.get("best_ms")}
                    base = results.get((model, baseline, i))
                    if e["kind"] == "control" and base and config != baseline:
                        ch, de, ex = false_changes(e["text"], base.get("text", ""), text, terms)
                        ctrl_words += len(surface_tokens(base.get("text", "")))
                        ctrl_changed += ch
                        ctrl_deleted += de
                        ctrl_clips_changed += bool(ch)
                        clip.update({"baseline_text": base.get("text", ""), "false_changed": ch,
                                     "false_deleted": de, "changes": ex})
                    if set_name in sets:
                        per_clip.append(clip)
                has_ctrl = any(manifest[i]["kind"] == "control" for i in ids)
                rows.append({
                    "model": model, "config": config, "set": set_name, "clips": len(ids),
                    "term_hits": hits, "term_total": total,
                    "term_recall": hits / total if total else None,
                    "non_term_errors": errs, "non_term_words": words,
                    "non_term_wer": errs / words if words else None,
                    "control_words": ctrl_words if has_ctrl and config != baseline else None,
                    "false_changed": ctrl_changed if has_ctrl and config != baseline else None,
                    "false_deleted": ctrl_deleted if has_ctrl and config != baseline else None,
                    "false_per_1k": (1000 * ctrl_changed / ctrl_words) if ctrl_words else None,
                    "control_clips_changed": ctrl_clips_changed if ctrl_words else None,
                    "latency_p50_ms": p50(lat), "rtf_p50": p50(rtf),
                })

    table = render_table(rows, baseline) + "\n" + render_terms(per_term)
    summary = {
        "run": run_name, "scored": dt.datetime.now().isoformat(timespec="seconds"),
        "binary": meta.get("binary"), "repeat": meta.get("repeat"), "baseline": baseline,
        "models": models, "configs": {c: meta["configs"][c] for c in configs},
        "base_settings": meta.get("base_settings"),
        "settings_dropped": meta.get("settings_dropped", {}),
        "sessions": meta.get("sessions", []), "rows": rows,
        "per_term": per_term, "clips": per_clip,
    }
    dump_json(os.path.join(run_dir, "results.json"), summary)
    with open(os.path.join(run_dir, "table.md"), "w", encoding="utf-8") as f:
        f.write(table)
    print(table)
    print(f"results: {os.path.join(run_dir, 'results.json')}")


def render_table(rows, baseline):
    out = ["| model | config | set | clips | term recall | false repl. /1k words (changed, deleted) "
           "| non-term WER | latency p50 |",
           "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |"]
    for r in rows:
        recall = (f"{r['term_hits']}/{r['term_total']} ({pct(r['term_hits'], r['term_total'])})"
                  if r["term_total"] else "n/a")
        if r["false_per_1k"] is not None:
            false = f"{r['false_per_1k']:.1f} ({r['false_changed']}, {r['false_deleted']})"
        elif r["config"] == baseline:
            false = "baseline"
        else:
            false = "n/a"
        wer = f"{100 * r['non_term_wer']:.1f}%" if r["non_term_wer"] is not None else "n/a"
        lat = f"{r['latency_p50_ms']:.0f} ms" if r["latency_p50_ms"] is not None else "n/a"
        out.append(f"| {r['model'].split('/')[-1]} | {r['config']} | {r['set']} | {r['clips']} "
                   f"| {recall} | {false} | {wer} | {lat} |")
    return "\n".join(out) + "\n"


def render_terms(per_term):
    cols = []
    for r in per_term:
        if (r["model"], r["config"]) not in cols:
            cols.append((r["model"], r["config"]))
    cell = {(r["model"], r["config"], r["term"]): r for r in per_term}
    terms = list(dict.fromkeys(r["term"] for r in per_term))
    head = " | ".join(f"{m.split('/')[-1].removesuffix('.gguf')} {c}" for m, c in cols)
    out = [f"| term recall by term | {head} |", "| --- |" + " ---: |" * len(cols)]
    for t in terms:
        vals = []
        for m, c in cols:
            r = cell.get((m, c, t))
            vals.append(f"{r['hits']}/{r['total']}" if r else "n/a")
        out.append(f"| {t} | " + " | ".join(vals) + " |")
    return "\n".join(out) + "\n"


def cmd_score(args):
    score_run(os.path.abspath(args.data), args.run, args.baseline)


# --------------------------------------------------------------------------


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)

    g = sub.add_parser("generate", help="synthesize clips from DATA/spec.json")
    g.add_argument("--data", required=True, help="private data directory")
    g.add_argument("--force", action="store_true", help="re-synthesize existing clips")
    g.set_defaults(func=cmd_generate)

    r = sub.add_parser("run", help="transcribe and score")
    r.add_argument("--data", required=True, help="private data directory")
    r.add_argument("--binary", required=True, help="built handy binary (copied, never run in place)")
    r.add_argument("--binary-rev", help="git revision the binary was built from, if known; recorded")
    r.add_argument("--model", action="append", required=True, help="model id; repeatable")
    r.add_argument("--config", action="append",
                   help="configuration name from DATA/configs; repeatable (default: all)")
    r.add_argument("--set", action="append", help="set name from spec.json; repeatable (default: all)")
    r.add_argument("--repeat", type=int, default=3, help="--repeat passed to the CLI (default 3)")
    r.add_argument("--run", help="run name (default: timestamp); an existing run is resumed")
    r.add_argument("--baseline", default=DEFAULT_BASELINE,
                   help=f"configuration that false replacements compare to (default {DEFAULT_BASELINE})")
    r.add_argument("--jobs", type=int, default=1, help="parallel clips per configuration (default 1)")
    r.add_argument("--limit", type=int, help="only the first N clips of each set (smoke test)")
    r.add_argument("--timeout", type=int, default=600, help="seconds per clip (default 600)")
    r.add_argument("--scratch", help="scratch directory for portable copies (default: under $TMPDIR)")
    r.add_argument("--keep-scratch", action="store_true", help="keep the portable copies afterwards")
    r.set_defaults(func=cmd_run)

    s = sub.add_parser("score", help="score a finished run again")
    s.add_argument("--data", required=True, help="private data directory")
    s.add_argument("--run", required=True, help="run name under DATA/runs")
    s.add_argument("--baseline", default=DEFAULT_BASELINE)
    s.set_defaults(func=cmd_score)

    args = ap.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
