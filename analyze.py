#!/usr/bin/env python3
"""Summarize one or more results/<run> directories. Stdlib only.

  python3 analyze.py results/<run>        # one run -> also writes <run>/details.md

Diagnostics: every variant, every milestone, failures and run facts. For the
standard results table (three stacks, five metrics) use report.py.
  python3 analyze.py results/*            # compare all runs, grouped by network profile

Rows are grouped by (network profile, variant). The profile comes from each
row's "profile" field (NET_PROFILE at run time).
"""
import json
import statistics
import sys
from collections import defaultdict
from pathlib import Path

VARIANT_ORDER = ["baseline", "warp-connect", "warp", "lk-warp", "lk-legacy", "lk-default", "lk-lowlat", "moq", "moq-dev", "websocket",
                 "lk-video-base", "lk-video-hwenc", "lk-video-parallel", "lk-video-first", "lk-video-dualpc"]
PROFILE_ORDER = ["clean", "mobile", "bad", "constrained"]


def order(key, ref):
    return (ref.index(key) if key in ref else len(ref), key)


def pct(xs, p):
    if not xs:
        return float("nan")
    xs = sorted(xs)
    return xs[min(len(xs) - 1, round(p / 100 * (len(xs) - 1)))]


def load(paths, name):
    rows = []
    for d in paths:
        f = Path(d) / name
        if not f.exists():
            continue
        for line in f.read_text().splitlines():
            line = line.strip()
            if line.startswith("{"):
                try:
                    r = json.loads(line)
                except json.JSONDecodeError:
                    continue
                r.setdefault("profile", "clean")
                if "variant" not in r and "--variant" in r.get("cmd", ""):
                    parts = r["cmd"].split()
                    r["variant"] = parts[parts.index("--variant") + 1]
                r.setdefault("variant", "?")
                rows.append(r)
    return rows


HEADLINE = [("connected", "both_connected_ms"), ("first audio", "both_audio_ms"),
            ("first data", "both_data_ms"), ("first video", "both_video_ms")]
COUNT_MARKS = ("namespace_discovery",)


def is_count(name):
    return name.endswith("_attempts") or name in COUNT_MARKS


def connect_section(rows):
    out = ["## Test 1: connection (slower of the two peers, ms since both started connecting)\n"]
    head = "| profile | variant | ok/total | " + " | ".join(f"{n} p50 | {n} p95" for n, _ in HEADLINE) + " |"
    out.append(head)
    out.append("|" + "---|" * (3 + 2 * len(HEADLINE)))
    ok, tot = defaultdict(list), defaultdict(int)
    marks = defaultdict(lambda: defaultdict(list))
    errors = {}
    for r in rows:
        k = (r["profile"], r["variant"])
        tot[k] += 1
        if r.get("ok"):
            ok[k].append(r)
            for side in ("a_marks", "b_marks"):
                for name, t in r.get(side, []):
                    marks[k][name].append(t)
        else:
            errors.setdefault(k, r.get("error"))
    keys = sorted(tot, key=lambda k: (order(k[0], PROFILE_ORDER), order(k[1], VARIANT_ORDER)))
    for k in keys:
        cells = []
        for _, field in HEADLINE:
            xs = [r[field] for r in ok[k] if r.get(field) is not None]
            cells.append(f"{pct(xs,50):.0f} | {pct(xs,95):.0f}")
        out.append(f"| {k[0]} | {k[1]} | {len(ok[k])}/{tot[k]} | " + " | ".join(cells) + " |")
    out.append("\n**Median milestones (ms since t0; both peers pooled, in time order)**\n")
    for k in keys:
        if marks[k]:
            timed = sorted(((statistics.median(x), n) for n, x in marks[k].items() if not is_count(n)))
            parts = [f"{n} {t:.0f}" for t, n in timed]
            counts = [f"{n} {statistics.median(x):g}" for n, x in marks[k].items() if is_count(n)]
            line = f"- **{k[0]} / {k[1]}**: " + " → ".join(parts)
            if counts:
                line += " (medians: " + ", ".join(counts) + ")"
            out.append(line)
    info = defaultdict(lambda: defaultdict(int))
    for r in rows:
        for name, val in r.get("info", []):
            if name == "dtls_version":
                info[(r["profile"], r["variant"])][val] += 1
    if info:
        out.append("\n**Negotiated DTLS version (LiveKit)**\n")
        for k in keys:
            if info[k]:
                out.append(f"- {k[0]} / {k[1]}: " + ", ".join(f"{v} ×{n}" for v, n in info[k].items()))
    # Other run facts: experiment knobs, and (with LK_BENCH_VIDEO_TRACE=1) the
    # video encoder/decoder implementations in the order they were used.
    facts = defaultdict(lambda: defaultdict(int))
    for r in rows:
        seqs = defaultdict(list)
        for name, val in r.get("info", []):
            if name in ("dtls_version", "dtls_cipher"):
                continue
            seqs[name].append(val.split(" @ ")[0])
        for name, vals in seqs.items():
            facts[(r["profile"], r["variant"])][f"{name}: {' → '.join(vals)}"] += 1
    if facts:
        out.append("\n**Other run facts (count of runs)**\n")
        for k in keys:
            for fact, n in sorted(facts[k].items()):
                out.append(f"- {k[0]} / {k[1]}: {fact} ×{n}")
    if errors:
        out.append("\n**Failures (first error per variant)**\n")
        for k in keys:
            if k in errors:
                out.append(f"- {k[0]} / {k[1]}: {tot[k] - len(ok[k])} failed: `{errors[k]}`")
    return out


def latency_section(rows):
    out = ["\n## Test 2: end-to-end video latency (sender app frame to receiver app decoded frame)\n"]
    out.append("| profile | variant | sessions | frames | p50 ms | p95 ms | p99 ms | unreadable | skips / dropped (MoQ, WS) |")
    out.append("|---|---|---|---|---|---|---|---|---|")
    samples, sess, unread = defaultdict(list), defaultdict(int), defaultdict(int)
    skips, dropped, seen = defaultdict(int), defaultdict(int), set()
    for r in rows:
        k = (r["profile"], r["variant"])
        seen.add(k)
        if r.get("ok"):
            sess[k] += 1
            samples[k].extend(r.get("samples_ms", []))
            unread[k] += r.get("unreadable_frames", 0)
            skips[k] += r.get("skip_events") or 0
            dropped[k] += r.get("dropped_frames") or 0
    for k in sorted(seen, key=lambda k: (order(k[0], PROFILE_ORDER), order(k[1], VARIANT_ORDER))):
        xs = samples[k]
        moq = f"{skips[k]} / {dropped[k]}" if k[1] in ("moq", "moq-dev", "websocket") else "–"
        out.append(f"| {k[0]} | {k[1]} | {sess[k]} | {len(xs)} | {pct(xs,50):.0f} | {pct(xs,95):.0f} | {pct(xs,99):.0f} | {unread[k]} | {moq} |")
    errs = [r for r in rows if not r.get("ok")]
    if errs:
        out.append(f"\n{len(errs)} failed sessions; first error: `{errs[0].get('error')}`")
    return out


def main(dirs):
    dirs = [Path(d) for d in dirs if Path(d).is_dir()]
    if not dirs:
        sys.exit("no result directories given")
    out = []
    conn = load(dirs, "connect.jsonl")
    if conn:
        out += connect_section(conn)
    lat = load(dirs, "latency.jsonl")
    if lat:
        out += latency_section(lat)
    text = "\n".join(out) + "\n"
    if len(dirs) == 1:
        (dirs[0] / "details.md").write_text(text)
    print(text)


if __name__ == "__main__":
    args = sys.argv[1:]
    if not args:
        runs = sorted(p for p in Path("results").iterdir() if p.is_dir())
        args = [str(runs[-1])] if runs else []
    main(args)
