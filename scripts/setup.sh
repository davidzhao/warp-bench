#!/usr/bin/env bash
# One-time setup after cloning: fetches the LiveKit Rust SDK submodule (rust-sdks
# PR #1050, pinned in vendor/rust-sdks) with its own submodules, then applies
# patches/rust-sdks-warp-bench.patch, which adds the LK_BENCH_WARP switch used
# to build the "without WARP" baseline from the same SDK.
#
#   ./scripts/setup.sh
#
# Safe to run again: the patch is skipped if it's already applied.
set -euo pipefail
cd "$(dirname "$0")/.."
SDK=vendor/rust-sdks
PATCH=patches/rust-sdks-warp-bench.patch

if ! git submodule update --init "$SDK" 2>/dev/null; then
  # The pinned commit is the head of PR #1050, which may only be reachable
  # through the pull request ref.
  git submodule init "$SDK"
  git -C "$SDK" fetch origin "pull/1050/head" 2>/dev/null || git clone https://github.com/livekit/rust-sdks.git "$SDK"
  git submodule update "$SDK"
fi
git -C "$SDK" submodule update --init --recursive

if git -C "$SDK" apply --reverse --check "../../$PATCH" 2>/dev/null; then
  echo "patch already applied"
else
  git -C "$SDK" apply "../../$PATCH"
  echo "applied $PATCH"
fi
echo "SDK at $(git -C "$SDK" rev-parse --short HEAD) with the warp-bench patch. Next: cp .env.example .env, then ./run.sh smoke"
