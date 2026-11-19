#!/usr/bin/env bash
# Investigates why LiveKit's first video frame arrives later than its first
# audio. Runs the LiveKit connect test (WARP on) in several configurations,
# interleaved, with the 20 ms video stats trace on, then prints the summary.
#
#   ./scripts/video-experiments.sh            # 20 runs per configuration
#   RUNS=50 ./scripts/video-experiments.sh
#
# Configurations (variant name: what changes from the headline setup):
#   lk-video-base       none (software H.264 encoder, audio then video, SDK default PC mode)
#   lk-video-hwenc      LK_BENCH_VIDEO_ENCODER=auto (platform encoder, VideoToolbox on macOS)
#   lk-video-parallel   LK_BENCH_PUBLISH=parallel (publish audio and video together)
#   lk-video-first      LK_BENCH_PUBLISH=video-first
#   lk-video-dualpc     LK_BENCH_SINGLE_PC=0 (separate publisher/subscriber peer connections)
#
# The trace polls WebRTC stats during connect, which adds some load, so compare
# these variants with each other, not with headline runs.
set -euo pipefail
cd "$(dirname "$0")/.."
[ -f .env ] || { echo "missing .env"; exit 1; }
set -a; . ./.env; set +a
export NET_PROFILE=${NET_PROFILE:-clean}
RUNS=${RUNS:-20}

(cd lk-next && cargo build --release)
LK=lk-next/target/release/lk-bench-next
OUT="results/$(date +%Y%m%d-%H%M%S)-${NET_PROFILE}-video"
mkdir -p "$OUT"
LOG="$OUT/stderr.log"
{ echo "date: $(date -u +%FT%TZ)"; echo "host: $(uname -a)"; echo "livekit_url: ${LIVEKIT_URL}"
  echo "net_profile: $NET_PROFILE"; echo "runs: $RUNS (video experiments)"; } > "$OUT/meta.txt"

run() { # variant, env assignments...
  local v=$1; shift
  if ! env LK_BENCH_WARP=1 LK_BENCH_VIDEO_TRACE=1 "$@" "$LK" --variant "$v" connect >> "$OUT/connect.jsonl" 2>>"$LOG"; then
    echo "{\"ok\":false,\"profile\":\"$NET_PROFILE\",\"error\":\"process exited non-zero\",\"cmd\":\"--variant $v\"}" >> "$OUT/connect.jsonl"
  fi
}

for i in $(seq 1 "$RUNS"); do
  run lk-video-base
  run lk-video-hwenc LK_BENCH_VIDEO_ENCODER=auto
  run lk-video-parallel LK_BENCH_PUBLISH=parallel
  run lk-video-first LK_BENCH_PUBLISH=video-first
  run lk-video-dualpc LK_BENCH_SINGLE_PC=0
  printf "\r    %d/%d" "$i" "$RUNS"
  sleep 0.5
done
echo
python3 analyze.py "$OUT"
echo "==> results in $OUT"
