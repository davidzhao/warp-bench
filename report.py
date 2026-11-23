#!/usr/bin/env python3
"""The benchmark's standard results: three stacks, five metrics, per network profile.

    python3 report.py results/<run>                 # one profile
    python3 report.py results/<set>/*-full          # several profiles side by side
    python3 report.py --json results.json <dirs>    # also write machine-readable results

Stacks (columns):
    baseline   LiveKit without WARP (WARP off, DTLS 1.2)
    warp       LiveKit with WARP (DTLS 1.3, SPED, SNAP)
    moq        MoQ (Cloudflare relay, draft-16 over WebTransport)

Metrics (rows), all medians with the 95th percentile in parentheses:
    Time to connect       until the client can send media: LiveKit has joined the
                          room with its transport up; MoQ has finished QUIC,
                          WebTransport and MoQ setup. Measured before publishing.
    First audio / data /  until each side gets the other's first audio packet,
    video                 data message and decoded video frame.
    End-to-end latency    sender app producing a frame to receiver app decoding it.

Each number comes from one run variant (see SOURCES). The connection test runs
LiveKit with WARP twice, interleaved with everything else: once publishing after
connecting (`warp-connect`), which gives WARP's pure time to connect, and once
publishing tracks with the join request (`warp`), which gives first audio, data
and video with every speedup on. Without WARP, one variant (`baseline`) gives
both, since it already publishes after connecting.

For detailed diagnostics (every milestone, failures, run facts) use analyze.py.
"""
import json
import sys
from collections import defaultdict
from pathlib import Path

STACKS = [("baseline", "LiveKit without WARP"), ("warp", "LiveKit with WARP"), ("moq", "MoQ")]
METRICS = [("connect", "Time to connect"), ("first_audio", "First audio"), ("first_data", "First data"),
           ("first_video", "First video"), ("latency", "End-to-end latency")]
# metric -> stack -> (test, variant, field)
SOURCES = {
    "connect":     {"baseline": ("connect", "baseline", "both_connected_ms"), "warp": ("connect", "warp-connect", "both_connected_ms"), "moq": ("connect", "moq", "both_connected_ms")},
    "first_audio": {s: ("connect", s, "both_audio_ms") for s in ("baseline", "warp", "moq")},
    "first_data":  {s: ("connect", s, "both_data_ms") for s in ("baseline", "warp", "moq")},
    "first_video": {s: ("connect", s, "both_video_ms") for s in ("baseline", "warp", "moq")},
    "latency":     {s: ("latency", s, "samples_ms") for s in ("baseline", "warp", "moq")},
}
# Latency variant names used by runs before November 18, 2026.
LEGACY_LATENCY = {"lk-lowlat": "warp"}
PROFILE_ORDER = ["clean", "mobile", "bad"]


def pct(xs, p):  # nearest rank, same as analyze.py
    xs = sorted(xs)
    return xs[min(len(xs) - 1, round(p * (len(xs) - 1)))] if xs else None


def load(dirs):
    rows = defaultdict(list)  # (test, profile, variant) -> rows
    meta = {}
    for d in dirs:
        d = Path(d)
        m = d / "meta.txt"
        if m.exists():
            kv = dict(l.split(": ", 1) for l in m.read_text().splitlines() if ": " in l)
            meta.setdefault(kv.get("net_profile", "clean"), kv)
        for test in ("connect", "latency"):
            f = d / f"{test}.jsonl"
            if not f.exists():
                continue
            for line in f.read_text().splitlines():
                if not line.startswith("{"):
                    continue
                try:
                    r = json.loads(line)
                except json.JSONDecodeError:
                    continue
                v = r.get("variant")
                if not v and "--variant" in r.get("cmd", ""):
                    parts = r["cmd"].split(); v = parts[parts.index("--variant") + 1]
                if test == "latency":
                    v = LEGACY_LATENCY.get(v, v)
                rows[(test, r.get("profile", "clean"), v)].append(r)
    return rows, meta


def build(rows, meta):
    profiles = sorted({p for _, p, _ in rows}, key=lambda p: (PROFILE_ORDER.index(p) if p in PROFILE_ORDER else 99, p))
    out = {}
    for prof in profiles:
        res = {"desc": meta.get(prof, {}).get("net_profile_desc", ""), "stacks": {}, "phases": {}, "runs": {}, "checks": []}
        for metric, by_stack in SOURCES.items():
            for stack, (test, variant, field) in by_stack.items():
                rs = rows.get((test, prof, variant), [])
                ok = [r for r in rs if r.get("ok")]
                res["runs"][f"{test}/{variant}"] = {"ok": len(ok), "total": len(rs)}
                if field == "samples_ms":
                    xs = [x for r in ok for x in r.get(field, [])]
                else:
                    xs = [r[field] for r in ok if r.get(field) is not None]
                if xs:
                    res["stacks"].setdefault(stack, {})[metric] = {
                        "p50": round(pct(xs, .5)), "p95": round(pct(xs, .95)), "p99": round(pct(xs, .99)),
                        "n": len(xs), "variant": variant}
        # Phases until first audio (median per milestone, slower of the two peers), for "where the time goes".
        for stack in ("baseline", "warp", "moq"):
            marks = defaultdict(list)
            for r in rows.get(("connect", prof, stack), []):
                if not r.get("ok"):
                    continue
                a, b = dict(r.get("a_marks", [])), dict(r.get("b_marks", []))
                for n in set(a) & set(b):
                    if not (n.endswith("_attempts") or n == "namespace_discovery"):
                        marks[n].append(max(a[n], b[n]))
            if marks:
                res["phases"][stack] = {n: round(pct(x, .5)) for n, x in sorted(marks.items(), key=lambda kv: pct(kv[1], .5))}
        # Sanity checks: the WARP switch did what it should, and nothing failed quietly.
        want = {"baseline": "DTLS 1.2", "warp": "DTLS 1.3", "warp-connect": "DTLS 1.3"}
        for v, expect in want.items():
            rs = [r for r in rows.get(("connect", prof, v), []) if r.get("ok")]
            got = [dict(r.get("info", [])).get("dtls_version") for r in rs]
            bad = sum(1 for g in got if g != expect)
            if rs and bad:
                res["checks"].append(f"{v}: {bad} of {len(rs)} runs did not negotiate {expect}")
        # ICE Lite: runs ask the server to turn it off (disable_ice_lite). A server
        # still in ICE Lite sends no connectivity checks, so 0 means it didn't take.
        for v in ("baseline", "warp", "warp-connect"):
            rs = [r for r in rows.get(("connect", prof, v), []) if r.get("ok")]
            infos = [dict(r.get("info", [])) for r in rs]
            asked = [i for i in infos if i.get("server_ice_lite") == "off"]
            lite = sum(1 for i in asked if i.get("ice_checks_from_server") == "0")
            if lite:
                res["checks"].append(f"{v}: server stayed in ICE Lite in {lite} of {len(asked)} runs")
            if rs and len(asked) < len(rs):
                res["checks"].append(f"{v}: {len(rs) - len(asked)} of {len(rs)} runs left the server in ICE Lite (LK_BENCH_ICE_LITE=1 or an older build)")
        for key, c in res["runs"].items():
            if c["total"] and c["ok"] < c["total"]:
                res["checks"].append(f"{key}: {c['total'] - c['ok']} of {c['total']} runs failed (see analyze.py)")
        res["checks"] = sorted(set(res["checks"]))
        out[prof] = res
    return out


def cell(m):
    return f"{m['p50']} ({m['p95']})" if m else "–"


def markdown(res):
    lines = []
    for prof, r in res.items():
        title = f"## {prof}" + (f" · {r['desc']}" if r["desc"] else "")
        lines += [title, "", "| median (p95), ms | " + " | ".join(n for _, n in STACKS) + " |", "|---|" + "---|" * len(STACKS)]
        has_lat = any(k.startswith("latency/") and c["total"] for k, c in r["runs"].items())
        for metric, name in METRICS:
            if metric == "latency" and not has_lat:
                continue
            lines.append(f"| {name} | " + " | ".join(cell(r["stacks"].get(s, {}).get(metric)) for s, _ in STACKS) + " |")
        n_conn = max((c["total"] for k, c in r["runs"].items() if k.startswith("connect/")), default=0)
        n_lat = max((c["total"] for k, c in r["runs"].items() if k.startswith("latency/")), default=0)
        lines.append("")
        lat_txt = f" Latency over {n_lat} sessions per stack, every decoded frame." if n_lat else " No latency test in this run."
        lines.append(f"{n_conn} cold connections per stack, slower of the two peers.{lat_txt}"
                     " LiveKit with WARP: time to connect from runs that publish after connecting, first audio/data/video from runs that publish with the join request.")
        lines.append("Checks: " + ("; ".join(r["checks"]) if r["checks"] else "all runs succeeded, DTLS versions as expected, server ICE Lite off."))
        lines.append("")
    return "\n".join(lines)


def main(argv):
    json_path = None
    if argv[:1] == ["--json"]:
        json_path, argv = argv[1], argv[2:]
    dirs = [d for d in argv if Path(d).is_dir()]
    if not dirs:
        sys.exit(__doc__)
    rows, meta = load(dirs)
    res = build(rows, meta)
    if json_path:
        Path(json_path).write_text(json.dumps(res, indent=1) + "\n")
    print(markdown(res))


if __name__ == "__main__":
    main(sys.argv[1:])
