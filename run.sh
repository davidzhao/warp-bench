#!/usr/bin/env bash
# Runs the benchmark from this machine against the nearest LiveKit Cloud and
# Cloudflare MoQ PoPs, for one network profile. Variants are interleaved run by
# run so network drift affects every stack equally. Each run is a fresh process
# (cold connection, no session resumption).
#
#   ./run.sh              connection test + latency test
#   ./run.sh connect      connection test only
#   ./run.sh smoke        1 connection run + 1 short latency session per variant
#
# To run all three network profiles in one go, use ./run-all.sh.
#
# Results compare three stacks: baseline (LiveKit without WARP), warp (LiveKit
# with WARP) and moq. At the end, report.py prints the standard table: time to
# connect, first audio, first data, first video and end-to-end latency.
#
# Run variants behind that table (LiveKit ones from lk-next, the LiveKit Rust SDK 0.12.0):
#   connection test
#     baseline       WARP off (no SPED, no SNAP, DTLS 1.2), tracks published after connect
#     warp-connect   WARP on (SPED, SNAP, DTLS 1.3), tracks published after connect
#                    -> WARP's time to connect
#     warp           WARP on, tracks published with the join request
#                    -> WARP's first audio / data / video
#     moq            Cloudflare MoQ relay (MOQ_URL)
#   latency test (LiveKit with zero playout delay, MoQ rendering on decode)
#     baseline       WARP off
#     warp           WARP on
#     moq
#
# EXTRAS=1 also runs: websocket (WS_URL), moq-dev (MOQ_DEV_URL) and lk-default
# (latency with LiveKit's default playout delay). They appear in details.md only.
set -euo pipefail
cd "$(dirname "$0")"
[ -f .env ] || { echo "missing .env (copy .env.example)"; exit 1; }
set -a; . ./.env; set +a

MODE=${1:-full}
case "$MODE" in full|connect|smoke) ;; *) echo "usage: ./run.sh [full|connect|smoke]"; exit 1;; esac
export NET_PROFILE=${NET_PROFILE:-clean}
EXTRAS=${EXTRAS:-0}
RUNS=${RUNS:-100}; LAT_SESSIONS=${LAT_SESSIONS:-5}; LAT_DURATION=${LAT_DURATION:-30}
if [ "$MODE" = smoke ]; then RUNS=1; LAT_SESSIONS=1; LAT_DURATION=5; fi

echo "==> building (first build downloads libwebrtc, ~5-10 min)"
cargo build --release -p moq-bench $( [ "$EXTRAS" = 1 ] && echo "-p ws-bench" )
(cd lk-next && cargo build --release)

if [ -t 0 ] && [ "${NO_PROMPT:-0}" != 1 ]; then
  echo
  echo "    Network profile: '$NET_PROFILE' ${NET_PROFILE_DESC:+($NET_PROFILE_DESC)}"
  echo "    Make sure your network simulator is set accordingly."
  read -r -p "    Press Enter to start... " _
fi

LK=lk-next/target/release/lk-bench-next
MOQ=target/release/moq-bench
WS=target/release/ws-bench
OUT=${OUT:-"results/$(date +%Y%m%d-%H%M%S)-${NET_PROFILE}-$MODE"}
mkdir -p "$OUT"
LOG="$OUT/stderr.log"
{
  echo "date: $(date -u +%FT%TZ)"; echo "host: $(uname -a)"
  echo "livekit_url: ${LIVEKIT_URL}"; echo "moq_host: $(echo "$MOQ_URL" | cut -d/ -f3)"
  echo "net_profile: $NET_PROFILE"
  echo "net_profile_desc: ${NET_PROFILE_DESC:-}"
  echo "mode: $MODE  extras: $EXTRAS"
  echo "runs: $RUNS  lat_sessions: $LAT_SESSIONS  lat_duration: $LAT_DURATION"
  echo "sdk: livekit rust-sdks $(git -C vendor/rust-sdks describe --tags --match 'livekit/v*' 2>/dev/null || git -C vendor/rust-sdks rev-parse HEAD 2>/dev/null || echo unknown)"
} > "$OUT/meta.txt"

# TCP connect time (about one network round trip) to each endpoint, so results
# can be read against how far away each provider is from here.
rtt() { # host
  local h=$1 out="" i t
  for i in 1 2 3; do
    t=$(curl -so /dev/null --connect-timeout 3 -w '%{time_connect}' "https://$h/" 2>/dev/null) || t=""
    out="$out $(python3 -c "print(round(float('${t:-0}')*1000))" 2>/dev/null)"
  done
  echo "$out"
}
host_of() { echo "$1" | sed -E 's#^[a-z]+://##; s#/.*##'; }
{
  echo "tcp_connect_ms livekit ($(host_of "$LIVEKIT_URL")):$(rtt "$(host_of "$LIVEKIT_URL")")"
  echo "(MoQ runs over UDP; its first milestone, transport_connected, is the closest equivalent)"
} | tee -a "$OUT/meta.txt"

run() { # name, cmd...
  local name=$1; shift
  if ! "$@" >> "$OUT/$name.jsonl" 2>>"$LOG"; then
    echo "{\"ok\":false,\"profile\":\"$NET_PROFILE\",\"error\":\"process exited non-zero\",\"cmd\":\"$*\"}" >> "$OUT/$name.jsonl"
  fi
}
extra() { [ "$EXTRAS" = 1 ]; }

echo "==> test 1: connection ($RUNS runs per variant)"
for i in $(seq 1 "$RUNS"); do
  LK_BENCH_WARP=0                        run connect "$LK" --variant baseline     connect
  LK_BENCH_WARP=1                        run connect "$LK" --variant warp-connect connect
  LK_BENCH_WARP=1 LK_BENCH_PUBLISH=join  run connect "$LK" --variant warp         connect
  run connect "$MOQ" --variant moq connect
  if extra && [ -n "${MOQ_DEV_URL:-}" ]; then run connect "$MOQ" --url "$MOQ_DEV_URL" --variant moq-dev connect; fi
  if extra && [ -n "${WS_URL:-}" ]; then run connect "$WS" --variant websocket connect; fi
  printf "\r    %d/%d" "$i" "$RUNS"
  sleep 0.5
done
echo

if [ "$MODE" != connect ]; then
  echo "==> test 2: end-to-end video latency ($LAT_SESSIONS sessions per variant, ${LAT_DURATION}s each)"
  for i in $(seq 1 "$LAT_SESSIONS"); do
    LK_BENCH_WARP=0 run latency "$LK" --variant baseline latency --duration-s "$LAT_DURATION" --low-latency
    LK_BENCH_WARP=1 run latency "$LK" --variant warp     latency --duration-s "$LAT_DURATION" --low-latency
    run latency "$MOQ" --variant moq latency --duration-s "$LAT_DURATION"
    if extra; then
      LK_BENCH_WARP=1 run latency "$LK" --variant lk-default latency --duration-s "$LAT_DURATION"
      if [ -n "${MOQ_DEV_URL:-}" ]; then run latency "$MOQ" --url "$MOQ_DEV_URL" --variant moq-dev latency --duration-s "$LAT_DURATION"; fi
      if [ -n "${WS_URL:-}" ]; then run latency "$WS" --variant websocket latency --duration-s "$LAT_DURATION"; fi
    fi
    printf "\r    %d/%d" "$i" "$LAT_SESSIONS"
  done
  echo
fi

python3 analyze.py "$OUT" > /dev/null          # writes $OUT/details.md (every milestone, failures, run facts)
python3 report.py --json "$OUT/results.json" "$OUT" | tee "$OUT/report.md"
echo "==> results in $OUT (report.md, results.json; diagnostics in details.md)"
