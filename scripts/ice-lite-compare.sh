#!/usr/bin/env bash
# A/B of the server's ICE Lite mode, in one session, connection test only.
# Each LiveKit variant runs twice, interleaved: with ICE Lite left on
# (LK_BENCH_ICE_LITE=1) and with it turned off (the default: disable_ice_lite in the JoinRequest).
#
#   NET_PROFILE=clean RUNS=50 ./scripts/ice-lite-compare.sh
#   NET_PROFILE=bad   RUNS=50 ./scripts/ice-lite-compare.sh
#
# Variants: baseline-lite, baseline-full, warp-connect-lite, warp-connect-full,
# warp-lite, warp-full ("full" = full ICE on the server). Results: details.md,
# including ice_checks_from_server (0 means the server was in ICE Lite).
set -euo pipefail
cd "$(dirname "$0")/.."
[ -f .env ] || { echo "missing .env"; exit 1; }
set -a; . ./.env; set +a
export NET_PROFILE=${NET_PROFILE:-clean}
RUNS=${RUNS:-50}
(cd lk-next && cargo build --release)
LK=lk-next/target/release/lk-bench-next
if [ -t 0 ] && [ "${NO_PROMPT:-0}" != 1 ]; then
  read -r -p "    Network profile '$NET_PROFILE': set your simulator, then press Enter... " _
fi
OUT="results/$(date +%Y%m%d-%H%M%S)-${NET_PROFILE}-icelite"
mkdir -p "$OUT"; LOG="$OUT/stderr.log"
{ echo "date: $(date -u +%FT%TZ)"; echo "net_profile: $NET_PROFILE"; echo "runs: $RUNS (ICE Lite A/B)"
  echo "sdk: livekit rust-sdks $(git -C vendor/rust-sdks describe --tags --match 'livekit/v*' 2>/dev/null || echo unknown)"; } > "$OUT/meta.txt"
run() { # variant, env assignments...
  local v=$1; shift
  if ! env "$@" "$LK" --variant "$v" connect >> "$OUT/connect.jsonl" 2>>"$LOG"; then
    echo "{\"ok\":false,\"profile\":\"$NET_PROFILE\",\"error\":\"process exited non-zero\",\"cmd\":\"--variant $v\"}" >> "$OUT/connect.jsonl"
  fi
}
for i in $(seq 1 "$RUNS"); do
  run baseline-lite      LK_BENCH_WARP=0 LK_BENCH_ICE_LITE=1
  run baseline-full      LK_BENCH_WARP=0
  run warp-connect-lite  LK_BENCH_WARP=1 LK_BENCH_ICE_LITE=1
  run warp-connect-full  LK_BENCH_WARP=1
  run warp-lite          LK_BENCH_WARP=1 LK_BENCH_PUBLISH=join LK_BENCH_ICE_LITE=1
  run warp-full          LK_BENCH_WARP=1 LK_BENCH_PUBLISH=join
  printf "\r    %d/%d" "$i" "$RUNS"; sleep 0.5
done
echo
python3 analyze.py "$OUT" > /dev/null
python3 - "$OUT" <<'PY'
import json, sys
rows = [json.loads(l) for l in open(sys.argv[1] + "/connect.jsonl") if l.strip()]
def p50(x):
    x = sorted(x); return round(x[round(.5 * (len(x) - 1))]) if x else None
print(f"{'variant':20s} {'ok':>4s} {'connect':>8s} {'audio':>6s} {'data':>6s} {'video':>6s}  server sent ICE checks")
for v in ["baseline-lite", "baseline-full", "warp-connect-lite", "warp-connect-full", "warp-lite", "warp-full"]:
    rs = [r for r in rows if r.get("variant") == v and r.get("ok")]
    chk = [int(dict(r.get("info", [])).get("ice_checks_from_server", "0")) for r in rs]
    f = lambda k: p50([r[k] for r in rs if r.get(k) is not None])
    print(f"{v:20s} {len(rs):4d} {f('both_connected_ms') or 0:8d} {f('both_audio_ms') or 0:6d} {f('both_data_ms') or 0:6d} {f('both_video_ms') or 0:6d}  in {sum(1 for c in chk if c > 0)} of {len(rs)} runs")
PY
echo "==> results in $OUT (details in details.md)"
