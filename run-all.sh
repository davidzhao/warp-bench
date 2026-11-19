#!/usr/bin/env bash
# Runs the full benchmark on the three network profiles, one after another,
# then writes the combined report (report.md, results.json) for all of them.
#
#   ./run-all.sh                     connection + latency test on clean, mobile and bad
#   ./run-all.sh connect             connection test only
#   ./run-all.sh full mobile bad     only these profiles
#
# Redo one profile inside an existing set (the old folder is moved aside, not deleted):
#   SET=results/20261118-001446-set ./run-all.sh full mobile
#
# Before each profile it stops and tells you what to set in your network
# simulator. Shape upload only: both peers run on this machine, so every packet
# crosses the shaped link once.
set -euo pipefail
cd "$(dirname "$0")"
MODE=${1:-full}; shift || true
case "$MODE" in full|connect) ;; *) echo "usage: ./run-all.sh [full|connect] [clean] [mobile] [bad]"; exit 1;; esac
desc_of() {
  case "$1" in
    clean)  echo "no shaping (wired connection if you can; Wi-Fi adds noise)";;
    mobile) echo "+100 ms delay, 1% packet loss, upload only";;
    bad)    echo "+200 ms delay, 3% packet loss, upload only";;
    *) echo "unknown profile: $1" >&2; exit 1;;
  esac
}
PROFILES=("$@"); [ ${#PROFILES[@]} -eq 0 ] && PROFILES=(clean mobile bad)
SET=${SET:-"results/$(date +%Y%m%d-%H%M%S)-set"}
mkdir -p "$SET"
for name in "${PROFILES[@]}"; do
  desc=$(desc_of "$name")
  out="$SET/${name}-${MODE}"
  if [ -e "$out" ]; then
    aside="$out.replaced-$(date +%H%M%S)"
    mv -n "$out" "$aside"
    echo "    moved the earlier $name run aside: $aside"
  fi
  echo
  echo "=================================================================="
  echo "  Profile: $name   ($desc)"
  echo "=================================================================="
  NET_PROFILE=$name NET_PROFILE_DESC="$desc" OUT="$out" ./run.sh "$MODE"
done
# Stats over every profile folder in the set (skips folders moved aside).
DIRS=(); for d in "$SET"/*-full "$SET"/*-connect; do [ -d "$d" ] && DIRS+=("$d"); done
python3 analyze.py "${DIRS[@]}" > "$SET/details.md"
echo
python3 report.py --json "$SET/results.json" "${DIRS[@]}" | tee "$SET/report.md"
echo "==> done: $SET (report.md, results.json; diagnostics in details.md)"
