# Notes for agents and new contributors

Start here, then read [docs/DESIGN.md](docs/DESIGN.md) (how it works and why). If `docs/FINDINGS.md` exists in your checkout, it holds local notes on past results; it isn't part of the public repo. The [README](README.md) covers setup and running.

## What this repo is

A benchmark comparing LiveKit Cloud (WebRTC, with and without WARP), Cloudflare's MoQ relay and a WebSocket baseline. It runs on a developer's Mac against production services and produces the numbers for LiveKit's WARP launch post. Fairness matters more than speed of iteration: read the fairness controls in DESIGN.md before changing anything that touches timing.

## Building and checking

- First, once: `./scripts/setup.sh` (checks out the `vendor/rust-sdks` submodule and applies `patches/rust-sdks-warp-bench.patch`).
- Build: `cargo build --release` for MoQ/WebSocket and `cd lk-next && cargo build --release` for LiveKit (the first LiveKit build downloads a prebuilt libwebrtc, 5–10 minutes). `run.sh` does both.
- The benchmark needs real UDP to the internet. Sandboxes without UDP can build and run the MoQ and WebSocket sides against local relays, but not the LiveKit side.
- Type-checking the LiveKit crate without compiling libwebrtc's C++ (for example on Linux without `clang-21`): `cd lk-next && DOCS_RS=1 cargo check`.
- Unit tests (timestamp codec, including downscaled reads): `cargo test -p bench-common`.
- macOS needs `-C link-args=-ObjC`; `.cargo/config.toml` already sets it.

## Testing without the cloud

```bash
# WebSocket: local relay
target/release/ws-bench relay --listen 127.0.0.1:8090 &
WS_URL=ws://127.0.0.1:8090 target/release/ws-bench connect

# MoQ: Cloudflare's open-source relay, from a clone of github.com/cloudflare/moq-rs
cargo run --release -p moq-relay-ietf -- --bind 127.0.0.1:4443 --tls-cert localhost.crt --tls-key localhost.key
MOQ_INSECURE=1 MOQ_URL=https://localhost:4443/ target/release/moq-bench connect

# Optional loss and delay on the MoQ path
python3 scripts/udp-impair.py 5443 127.0.0.1:4443 --delay-ms 25 --loss 0.03
```

A healthy local MoQ connect shows `namespace_discovery 1` and one attempt per track.

## Conventions

- **Milestone names are shared across stacks:** `connected`, `first_audio`, `first_data`, `first_video` (`bench_common::HEADLINE_MARKS`). Stack-specific phases use their own names. Counts end in `_attempts`.
- **Every connect result calls `res.finish()`**, which fills the `both_*_ms` fields from the two peers' marks.
- **Variants are interleaved run by run in `run.sh`.** Add new variants to both loops and to `VARIANT_ORDER` in `analyze.py`.
- **Exclude from t0 only what a real app would do ahead of time** (runtime creation, DNS, tokens), and do it the same way on every stack.
- **When a choice must favor one side, favor the competitor**, and document it in DESIGN.md.
- **Don't call the latency test "glass-to-glass."** It's end-to-end, from the sender's app to the receiver's decoded frame.

## Gotchas we hit

- **LiveKit runs turn off the server's ICE Lite mode** (`disable_ice_lite` in the JoinRequest's connection settings, set in `livekit-signaling/src/lib.rs` by `patches/rust-sdks-warp-bench.patch`; the server ignores it as a URL parameter). With ICE Lite on, WARP connections on lossy, high-latency networks stall about a second before the server marks the participant active. To check the server's mode, look for `a=ice-lite` in the server's answer in a debug-log run (`scripts/signal_timeline.py` marks it); `ice_checks_from_server` is only meaningful without WARP.

- **The WARP switch has three parts**, all in `patches/rust-sdks-warp-bench.patch` (applied to the `vendor/rust-sdks` submodule): SPED in `livekit/src/rtc_engine/lk_runtime.rs`, SNAP in `livekit/src/rtc_engine/rtc_session.rs`, and the DTLS 1.2 cap in `webrtc-sys/src/peer_connection_factory.cpp`. Changing only some of them gives a misleading baseline. To change the switch, edit the files in the submodule, then regenerate the patch with `git -C vendor/rust-sdks diff > patches/rust-sdks-warp-bench.patch`.
- **Check `info.dtls_version` in `connect.jsonl`** before drawing conclusions about connect time. Expect DTLS 1.3 for `warp` and DTLS 1.2 for `baseline`.
- **Changing `vendor/rust-sdks/webrtc-sys` rebuilds its C++ bindings** (a few minutes; needs Xcode's clang on macOS).
- **rustls needs an explicit crypto provider** because `ring` and `aws-lc-rs` are both enabled across the workspace. `lk` and `ws` install `ring` at startup; new binaries must too.
- **Use `rustls-tls-webpki-roots` for the livekit crate.** Native roots reload the macOS certificate store on every connection and add hundreds of milliseconds.
- **`.env` is sourced by bash.** Values can't contain `<` or `>`.
- **The Fly relay must run one machine** (`fly scale count 1`). Use `fly apps create` + `fly deploy --app`, not `fly launch`. Redeploy it whenever the WebSocket wire format changes.
- **VPNs and bad Wi-Fi distort everything.** Check the baseline round trip printed at the top of each run (and in `meta.txt`). From the Bay Area it should be around 10–20 ms.
- **Smoke mode always uses 1 run**, regardless of `RUNS`. Use `RUNS=10 LAT_SESSIONS=1 ./run.sh` for a quick multi-run check.
- **`./run-all.sh` produces the standard data set** (all three profiles, then `report.md` and `results.json` from `report.py`). The report has three stacks (baseline, warp, moq) and five metrics; the README's "How each number is measured" table maps each number to a run variant. If you add or rename a variant, update `SOURCES` in `report.py`. `EXTRAS=1` adds websocket, moq-dev and lk-default, which only appear in `details.md`.
- **Old results live in `results/archive/`** (local only; `results/` isn't in the repo).
- **Expect a quiet tone from the speakers during LiveKit runs.** That's the test audio. Expect a microphone permission prompt on the first run on macOS; either answer works.

## Two LiveKit SDK builds

- `lk-next/` (binary `lk-bench-next`) uses LiveKit's Rust SDK 0.12.0 (the `vendor/rust-sdks` submodule plus the patch). **`run.sh` uses this** for the `baseline`, `warp` and `warp-connect` variants and the latency test. `warp`'s `connected` includes publishing (tracks go with the join); use `warp-connect` for pure time to connect. It's a separate Cargo workspace: build it with `cd lk-next && cargo build --release`. Type-check without the C++: `cd lk-next && DOCS_RS=1 cargo check`.
- Earlier `lk-warp`/`lk-legacy` runs came from a harness on the released SDK 0.9.5, no longer in the repo.

## Where things live

| To change | Edit |
|---|---|
| Media settings, payload sizes, audio tone, timestamp codec, result types | `common/src/lib.rs` |
| OpenH264 pipeline and the MoQ/WebSocket receiver policy | `common/src/codec.rs` |
| LiveKit client | `lk-next/src/main.rs` |
| MoQ client, discovery and track mapping | `moq/src/main.rs` |
| WebSocket client, relay and wire format | `ws/src/main.rs` |
| Run order, baseline round trip, variants | `run.sh` |
| Tables and summaries | `analyze.py` |
| WARP on/off switch in the SDK | `patches/rust-sdks-warp-bench.patch` (applied to `vendor/rust-sdks`) |
