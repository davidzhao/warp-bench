#!/usr/bin/env python3
"""Per-run signaling timeline for LiveKit runs recorded with debug logs.

    NET_PROFILE=bad RUNS=3 RUST_LOG=livekit=debug,libwebrtc=info ./run.sh connect
    python3 scripts/signal_timeline.py results/<run>/stderr.log [--variant warp]

Shows, per LiveKit process (both peers interleaved), ms since the signal
connection started: join response, the server's MediaSectionsRequirement
(its request for a new client offer so it can add the other side's tracks),
each client offer and server answer, and when the remote audio and video
tracks appear (the SDK's TrackSubscribed). LiveKit processes run in the order
baseline, warp-connect, warp (see run.sh).
"""
import datetime
import re
import sys

PAT = re.compile(r'^\[(\S+)Z (\w+) +([^\]]+)\] (.*)')
KEYS = [("received JoinResponse", "join response"),
        ("negotiating the publisher", "client sends offer"),
        ("already waiting for answer", "  offer needed, queued behind a pending answer"),
        ("MediaSectionsRequirement", "server asks for a new offer (MediaSectionsRequirement)"),
        ("synthesizing MediaTrack for mid=0, stream_id=PA_", "remote audio track added"),
        ("synthesizing MediaTrack for mid=3, stream_id=PA_", "remote video track added")]
ORDER = ["baseline", "warp-connect", "warp"]


def main(path, want=None):
    groups, cur = [], None
    for line in open(path, errors="replace"):
        m = PAT.match(line)
        if not m:
            continue
        ts, _, _, msg = m.groups()
        if "connecting to wss" in msg:
            if cur is None or len(cur["starts"]) >= 2:
                cur = {"starts": [], "ev": []}
                groups.append(cur)
            cur["starts"].append(ts)
            continue
        if cur is None:
            continue
        if "received publisher answer" in msg:
            lite = "a=ice-lite" in msg
            cur["ev"].append((ts, "answer from server" + (" (server in ICE Lite)" if lite else " (server running full ICE)")))
            continue
        for k, label in KEYS:
            if k in msg:
                cur["ev"].append((ts, label))
                break
    for i, g in enumerate(groups):
        variant = ORDER[i % 3]
        if want and variant != want:
            continue
        t0 = datetime.datetime.fromisoformat(g["starts"][0])
        print(f"== process {i} ({variant})")
        for ts, label in g["ev"]:
            dt = (datetime.datetime.fromisoformat(ts) - t0).total_seconds() * 1000
            print(f"  {dt:7.0f} ms  {label}")
            if "video track added" in label and sum("track added" in l for _, l in g["ev"][: g["ev"].index((ts, label)) + 1]) >= 4:
                break


if __name__ == "__main__":
    args = sys.argv[1:]
    want = None
    if "--variant" in args:
        i = args.index("--variant"); want = args[i + 1]; del args[i:i + 2]
    main(args[0], want)
