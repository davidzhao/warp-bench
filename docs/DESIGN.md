# warp-bench design

This document explains what warp-bench measures, how each part works, and why it was built the way it is. Read it before changing the harness or interpreting results. For how to run it, see the [README](../README.md).

## Purpose

warp-bench produces the numbers for LiveKit's WARP launch post. It answers three questions:

1. How much faster does a LiveKit connection get with WARP (WebRTC Abridged Roundtrip Protocol)?
2. How does LiveKit with WARP compare to MoQ (Media over QUIC) on connection time?
3. Once media is flowing, how do LiveKit, MoQ and a plain WebSocket compare on latency?

Every number has to survive scrutiny from people who know these protocols well, so fairness and reproducibility come first. Where a choice had to favor one side, the harness favors the competitor (MoQ's best-case receiver, LiveKit audio measured after the jitter buffer).

## WARP in one paragraph

WARP is an IETF draft (Justin Uberti, OpenAI; Philipp Hancke, Meta) that cuts the round trips WebRTC needs before media flows. It combines three techniques:

| Technique | What it does | Round trips saved |
|---|---|---|
| DTLS 1.3 | 1-RTT security handshake instead of 2 | 1 |
| SPED | Carries DTLS messages inside the ICE connectivity checks (STUN) | 1 |
| SNAP | Moves SCTP (data channel) setup parameters into the SDP, removing the SCTP handshake | 2 |

Signaling (TCP, TLS, WebSocket join) is unchanged by WARP and takes 3 round trips on LiveKit.

**Current state (November 2026):** the Rust SDK enables SPED and SNAP, and LiveKit's servers now accept DTLS 1.3. With WARP on, the client offers DTLS 1.3 (libwebrtc's default). With WARP off, the harness caps DTLS at 1.2, so the baseline matches LiveKit before WARP. Every LiveKit run records the negotiated DTLS version, so this is visible in the results.

## Components

```
run-all.sh        runs the three network profiles, then report.py over all of them
run.sh            one profile: build, baseline RTT, interleaved runs, report
report.py         the standard results table (three stacks, five metrics) and results.json
analyze.py        diagnostics: every variant and milestone, DTLS versions, failures
common/           bench-common crate: shared types, frame generator, timestamp codec,
                  OpenH264 encode/decode pipeline (feature "codec")
lk-next/          lk-bench-next: LiveKit Rust SDK client (two peers in one process)
moq/              moq-bench: Cloudflare moq-rs client (draft-16 over WebTransport)
ws/               ws-bench: WebSocket client AND relay server (EXTRAS=1 only)
relay/            Dockerfile + fly.toml to deploy the WebSocket relay on Fly.io
vendor/rust-sdks/ git submodule: LiveKit Rust SDK, release livekit/v0.12.0
patches/          rust-sdks-warp-bench.patch: the WARP on/off switch (see below)
scripts/          setup.sh (submodule + patch), cf-create-relay.sh, udp-impair.py,
                  signal_timeline.py, video-experiments.sh
```

Each benchmark binary runs one test per process and prints one JSON line to stdout. `run.sh` appends those lines to the results files. Every run is a fresh process, so there is no connection reuse, session resumption or warm cache between runs.

## Test 1: connection

### Procedure

1. The process creates two peers, A and B, in the same process.
2. Setup that a real app would do ahead of time happens before t0: WebRTC runtime creation (LiveKit), QUIC endpoint creation (MoQ), DNS resolution (all stacks), access token signing (LiveKit).
3. Both peers wait on a barrier, then record the same t0 and start connecting at the same moment.
4. Each peer connects, publishes audio, data and video, and subscribes to the other peer.
5. The run ends when both peers have received all three from the other, or after a 20 s timeout.

### Headline milestones

Each peer records these four, and results report the slower of the two peers (`both_*_ms` fields):

| Milestone | LiveKit | MoQ | WebSocket |
|---|---|---|---|
| `connected` | `Room::connect` returns: signaling done and the peer connection is connected (ICE + DTLS). Does not include the data channel. | MoQ CLIENT_SETUP/SERVER_SETUP done | WebSocket upgrade done |
| `first_audio` | First decoded audio frame from the peer whose peak exceeds the detection threshold | First object on the peer's `audio` track | First audio message |
| `first_data` | First reliable data message from the peer (`RoomEvent::DataReceived`) | First object on the peer's `data` track | First data message |
| `first_video` | First decoded video frame | First decoded video frame | First decoded video frame |

Every phase in between is also recorded (for example `audio_published`, `audio_subscribed`, `transport_connected`, `peer_published`, `video_first_bytes`). `analyze.py` prints the median of each, in time order, to show where the time goes. Marks ending in `_attempts` and `namespace_discovery` are counts, not times.

### What WARP affects, by milestone

This matters when reading results:

- `connected` covers signaling plus ICE and DTLS. SPED saves 1 round trip here; DTLS 1.3 would save 1 more. SNAP does not apply, because the data channel isn't part of `connected`.
- `first_data` depends on the data channel, so it shows SPED plus SNAP (about 3 round trips today).
- `first_audio` and `first_video` don't wait for the data channel. After connecting, the SDK still publishes the track and the server sets up the subscription, which takes several more round trips that WARP doesn't change.

### Audio and data payloads

- **LiveKit audio** is a real Opus track fed with a 440 Hz tone at about -20 dBFS, pushed in 10 ms frames through `NativeAudioSource`. Echo cancellation, noise suppression and auto gain are off. The receiver reads `NativeAudioStream` and marks `first_audio` on the first 10 ms frame with a sample of magnitude 500 or more. This is measured after decoding and the jitter buffer, so it is slightly conservative for LiveKit. The tone may be audible through the Mac's speakers; it doesn't affect results.
- **MoQ and WebSocket audio** is a synthetic 80-byte packet every 20 ms (about one Opus frame at 32 kbps). `first_audio` is the first packet's arrival. No codec is involved because only arrival time matters.
- **Data** on every stack is a small message every 20 ms. A single message isn't enough, because the other peer may not have joined when it's sent and the server would drop it.
- Payload format (`bench_common::small_packet`): `[seq u64 LE][send time µs u64 LE][padding to 80 bytes]`.

### MoQ discovery

A MoQ subscriber needs to know the peer's namespace exists before SUBSCRIBE succeeds. Early versions retried SUBSCRIBE every 10 ms, but Cloudflare's relay holds a SUBSCRIBE for an unknown namespace for about a second before failing it, which added a full second to MoQ that a real app wouldn't pay.

The client now sends SUBSCRIBE_NAMESPACE for the peer's namespace and waits for the relay to report it (`peer_published`), then subscribes to `audio`, `data` and `video` in parallel. This is MoQ's equivalent of LiveKit telling a client that a track was published. If the relay doesn't support SUBSCRIBE_NAMESPACE, the client falls back to retrying SUBSCRIBE and records `namespace_discovery = 0`.

## Test 2: end-to-end video latency

This is the delay from the sender's app producing a frame to the receiver's app having it decoded. It is **not** glass-to-glass: camera capture and screen rendering are excluded, and they add the same delay on every stack.

### Procedure

1. One publisher and one subscriber run in the same process, so they share a clock. Media still travels through the cloud.
2. The sender generates 1280×720 frames at 30 fps. Each frame has its generation time burned into the luma plane as 64 blocks of 32×32 pixels (56 bits of microseconds plus an 8-bit checksum), at the top left.
3. The receiver reads the timestamp from each decoded frame and records `now − timestamp`.
4. 5 s of warmup are discarded, then 30 s are measured (configurable).

WebRTC lowers resolution when bandwidth or quality calls for it, so the LiveKit receiver reads the timestamp scaled to the decoded frame's width (`read_timestamp_scaled`). The MoQ and WebSocket receivers always decode at full size. A unit test covers reading at 1/2 and 1/4 scale.

### Variants

| Variant | Settings |
|---|---|
| `baseline` | LiveKit without WARP, zero playout delay (`WebRTC-ForcePlayoutDelay` 0/0 via `enable_zero_playout_delay()`) |
| `warp` | LiveKit with WARP, zero playout delay |
| `moq` | MoQ, render-on-decode, no jitter buffer: its best case |
| `lk-default` (`EXTRAS=1`) | LiveKit with WARP and the default playout delay (adaptive jitter buffer) |
| `websocket` (`EXTRAS=1`) | Same receiver policy as MoQ, over TCP + TLS + WebSocket |

### MoQ and WebSocket receiver policy

MoQ leaves playback to the app, so the harness does what MoQ players typically do (`spawn_decoder` in `common/src/codec.rs`):

- Frames are decoded in order within a group, and only for the group currently playing.
- Late frames from older groups are dropped.
- Skip-ahead: when a newer group's keyframe is already waiting, playback jumps to it. A stall costs at most one group (2 s) instead of building up.

Results report `skip_events` and `dropped_frames`.

## Media settings (identical across stacks)

- Video: 1280×720, 30 fps, H.264, 1.5 Mbps, keyframe every 2 s (`--gop-ms 2000`). Software encoding with OpenH264 on every stack; LiveKit is set to `VideoEncoderBackend::Software`, simulcast off.
- Generated content: a moving gradient with texture, so the encoder does real work.
- MoQ mapping: one namespace per peer (`warpbench/<run_id>/<a|b>`) with tracks `video`, `audio` and `data`. Video uses one group per keyframe interval with one subgroup; audio and data use one group per object, so a lost packet never blocks the next.
- WebSocket wire format, one binary message per frame or packet: `[flags u8][group u32 BE][index u32 BE][payload]`. Flags: bit 0 keyframe, bit 1 audio, bit 2 data.

## The WebSocket relay

`ws-bench relay` is a minimal relay that stands in for the "just use WebSockets" architecture:

- Rooms are keyed by URL path. Each binary message is forwarded to every other peer in the room.
- It keeps each publisher's latest video keyframe group and replays it to peers who join later, the same thing a MoQ relay does. Audio and data are never replayed.
- Deployed on Fly.io in `sjc` (`relay/fly.toml`). Fly terminates TLS at its edge, like LiveKit Cloud and Cloudflare.
- **It must run on exactly one machine** (`fly scale count 1`). With two machines, peers can land on different machines and never see each other; that caused 37% of runs to time out.

## The LiveKit SDK and the WARP switch

The LiveKit client (`lk-next/`) builds against LiveKit's Rust SDK 0.12.0, the first release with [publishing tracks with the join request](https://github.com/livekit/rust-sdks/pull/1050), pinned as the git submodule `vendor/rust-sdks` at the `livekit/v0.12.0` tag. `scripts/setup.sh` checks it out with its own submodules and applies `patches/rust-sdks-warp-bench.patch`, which adds one switch, `LK_BENCH_WARP` (default on), so the "without WARP" baseline uses the exact same SDK build:

- `livekit/src/lib.rs`: `warp_bench_enabled()` reads the variable.
- `livekit/src/rtc_engine/lk_runtime.rs`: SPED is enabled through the peer connection factory (`WebRTC-IceHandshakeDtls` field trial) only when the switch is on.
- `livekit/src/rtc_engine/rtc_session.rs`: SNAP (`enable_sctp_snap` on the RTC configuration) follows the switch.
- `webrtc-sys/src/peer_connection_factory.cpp`: when WARP is off, the peer connection factory's `ssl_max_version` is set to DTLS 1.2. Upstream, nothing caps DTLS, so without this the baseline would also negotiate DTLS 1.3 now that LiveKit's servers support it.

All three pieces follow the one switch. The patch also sets `disable_ice_lite` in the JoinRequest (`livekit-signaling/src/lib.rs`) unless `LK_BENCH_ICE_LITE=1`, for every run, with or without WARP (see Fairness controls). Turning off only the factory setting leaves SNAP and DTLS 1.3 on.

Runs before November 15, 2026 (`lk-warp`, `lk-legacy`) used a separate harness on the released SDK 0.9.5 with the same three-part switch. That harness is no longer in the repo.

Other facts about the SDK as used here:

- It connects over the `/rtc/v1` signaling path in single peer connection mode, with the publisher offer sent in the join request.
- WebRTC's default maximum DTLS version is 1.3. LiveKit's servers negotiated DTLS 1.2 until November 2026, when DTLS 1.3 was deployed. The harness reads the negotiated version from WebRTC's transport stats after each connect run and records it in `info` (`FEFC` = DTLS 1.3, `FEFD` = DTLS 1.2). Expect DTLS 1.3 for `warp` and `warp-connect` and DTLS 1.2 for `baseline` (`report.py` checks this); anything else means the comparison isn't valid.
- The `livekit` dependency uses the `rustls-tls-webpki-roots` feature. With `rustls-tls-native-roots`, the WebSocket library reloaded the macOS certificate store on every connection, which added hundreds of milliseconds to `connected`.

## Fairness controls

- Same media settings and encoder family on every stack.
- Same SDK build for both LiveKit variants; only the WARP switch differs.
- LiveKit's server runs full ICE, not ICE Lite, for every LiveKit run: the SDK patch sets `disable_ice_lite` in the JoinRequest's connection settings (`livekit-signaling/src/lib.rs`). The server ignores it as a URL query parameter. With ICE Lite, WARP connections on the poor network waited about a second after the transport was up before the server marked the participant active, which held back subscriptions. To confirm the server's mode, run with `RUST_LOG=livekit=debug` and use `scripts/signal_timeline.py`, which marks whether each server answer carries `a=ice-lite`. (`ice_checks_from_server` in each run's `info` only tells the modes apart without WARP: with SPED, the server's DTLS messages travel in STUN requests either way.) `LK_BENCH_ICE_LITE=1` leaves ICE Lite on; `scripts/ice-lite-compare.sh` runs both modes side by side.
- Setup that real apps do ahead of time is excluded from t0 on every stack (see Test 1).
- Variants are interleaved run by run (baseline, warp-connect, warp, moq, then repeat; plus moq-dev and websocket with `EXTRAS=1`), so network drift over time affects all of them equally.
- Every run is a fresh process with a cold connection.
- MoQ gets its best case: protocol-native discovery, render-on-decode, skip-ahead.
- Each run records a baseline round trip to the LiveKit and WebSocket hosts (TCP connect time) in `meta.txt`, so results can be read against network conditions.

## Network profiles

Set an external network simulator, then label the run with `NET_PROFILE` (and optionally `NET_PROFILE_DESC`). The simulator must shape UDP (WebRTC and QUIC run over UDP). Published runs shape upload only: both peers run on the same machine, so every packet crosses the shaped uplink once. `./run-all.sh` runs the three profiles in sequence. Don't cap bandwidth below 1.5 Mbps, because MoQ and WebSocket have no rate adaptation.

| Profile | Added RTT | Loss |
|---|---|---|
| `clean` | none | 0% |
| `mobile` | +100 ms | 1% |
| `bad` | +200 ms | 3% |

At 50 runs the 99th percentile is just the worst run. Use 200 runs for the `bad` profile if p99 matters, or report p95.

## Results format

Each run writes `results/<timestamp>-<profile>-<mode>/`:

- `meta.txt`: date, host, endpoints, profile, run sizes, baseline round trips.
- `connect.jsonl`: one line per connection run. Fields: `test`, `profile`, `stack`, `variant`, `run_id`, `ok`, `error`, `both_connected_ms`, `both_audio_ms`, `both_data_ms`, `both_video_ms`, `both_ms` (same as video, kept for compatibility), `a_first_frame_ms`, `b_first_frame_ms`, `a_marks`, `b_marks` (lists of `[name, ms since t0]`), `info` (list of `[name, value]`, e.g. `dtls_version`), `ts_unix_ms`.
- `latency.jsonl`: one line per session: percentiles, `frames`, `unreadable_frames`, every sample in `samples_ms` (for CDFs), and for MoQ/WebSocket `skip_events` and `dropped_frames`.
- `stderr.log`: client logs. The "failed to negotiate the publisher … closed" lines at the end of LiveKit runs come from closing the room and are harmless.
- `report.md` and `results.json`: the standard results from `report.py` (three stacks, five metrics; see the README for how each number maps to a run variant).
- `details.md`: diagnostics from `analyze.py`.

If a process crashes, `run.sh` writes a failure line with the command, and `analyze.py` recovers the variant name from it.

## Decision log

| Decision | Why |
|---|---|
| Rust clients for every stack | Same language and machine for all; LiveKit's Rust SDK and Cloudflare's moq-rs are first-party |
| Run from a laptop, against production services | Matches what developers see; each provider is reached at its nearest location |
| Cloudflare's MoQ relay as the main MoQ comparison | Largest public MoQ network; moq.dev's public relay is an optional second (`MOQ_DEV_URL`) |
| A WebSocket baseline | Answers "why not just use WebSockets"; expected to connect fast on clean networks and fall behind under loss |
| First audio as the headline connection number | Voice AI is the main use case; avoids video encoder start-up and keyframe waits |
| Audio measured after LiveKit's jitter buffer, as raw arrival on MoQ/WebSocket | Keeps the comparison conservative for LiveKit |
| SUBSCRIBE_NAMESPACE discovery for MoQ | Retrying SUBSCRIBE added about 1 s from the relay's behavior, not the protocol |
| "End-to-end", not "glass-to-glass" | No camera or display in the loop |
| Timestamps read at the decoded resolution | WebRTC downscales under some conditions; without this LiveKit latency runs read zero frames |
| webpki roots instead of native roots | Native root loading on macOS added hundreds of ms per connection |
| Record the negotiated DTLS version | WARP's connect gain depends on it, and it shows whether the server accepted 1.3 |
| Cap DTLS at 1.2 when WARP is off (vendored webrtc-sys) | Once the servers accepted 1.3, the baseline would otherwise get it too and stop representing LiveKit before WARP |

## Known limitations

- MoQ and WebSocket have no rate adaptation or simulcast. That reflects MoQ's model, where adaptation is the app's job.
- Latency is measured on video only. Audio latency and echo cancellation aren't measured.
- One machine and one location per run. Results reflect the nearest points of presence to wherever it runs; note the location with the results.
- If a MoQ relay doesn't hand a late subscriber the start of the current group, MoQ's first video frame waits for the next keyframe (up to 2 s). The gap between `video_first_bytes` and `first_video` shows this.

## Experiment knobs (LiveKit)

`lk-bench-next` reads a few environment variables for investigations. Headline runs leave them unset. Every knob that's set is recorded in the result's `info`.

| Variable | Values | Effect |
|---|---|---|
| `LK_BENCH_VIDEO_ENCODER` | `software` (default), `auto` | Video encoder backend. `software` matches OpenH264 on MoQ/WebSocket; `auto` lets the platform choose (VideoToolbox on macOS) |
| `LK_BENCH_SINGLE_PC` | `1`, `0` | Single peer connection mode (default: the SDK's default, which is on) |
| `LK_BENCH_PUBLISH` | `sequential` (default), `parallel`, `video-first` | How audio and video are published |
| `LK_BENCH_VIDEO_TRACE` | `1` | Polls WebRTC stats every 20 ms during connect and records the video pipeline's stages as `v_*` marks (first frame encoded, each keyframe, each keyframe request, first frame received, first decoded) plus the encoder and decoder implementations in `info`. Adds load, so compare traced runs only with other traced runs |

`scripts/video-experiments.sh` runs these configurations interleaved, with the trace on.

Logs from all three binaries carry microsecond timestamps, so `RUST_LOG=debug` output can be used to build timelines.

## Publishing with the join request (lk-next)

`lk-next/` uses the SDK's `RoomOptions::publish_tracks` (added in 0.12.0) to publish tracks as part of joining, instead of in separate requests after connecting, when `LK_BENCH_PUBLISH=join` is set.

`lk-next` is its own Cargo workspace (excluded from the root one), because it links libwebrtc through the SDK and the rest of the workspace doesn't need to. The binary is `lk-next/target/release/lk-bench-next`. `run.sh` runs three LiveKit variants on this build: `baseline` (WARP off, tracks published after connect), `warp` (WARP on with DTLS 1.3, tracks published with the join request) and `warp-connect` (WARP on, tracks published after connect). With join-time publishing, `Room::connect` returns only after the tracks are published, so `warp`'s `connected` milestone includes publishing; `warp-connect` gives the pure time to connect with WARP, comparable with `baseline`'s `connected` and MoQ's. Both use the same SDK build, so the only differences are the speedups. The latency test also uses this build (`baseline` and `warp`, both with zero playout delay; `lk-default` with `EXTRAS=1`). `report.py` combines `warp-connect`'s time to connect with `warp`'s first audio, data and video into one "LiveKit with WARP" column.

## Extending the harness

- **New variant of an existing stack:** add a line to both loops in `run.sh` with a new `--variant` name, and add the name to `VARIANT_ORDER` in `analyze.py`.
- **New stack:** add a workspace crate that prints `ConnectResult` and `LatencyResult` JSON (from `bench-common`) and records the four headline milestones with the shared names (`bench_common::HEADLINE_MARKS`), then call `res.finish()`. Reuse `bench_common::codec` for identical media.
- **New milestone:** record it with `Milestones::mark`. `analyze.py` picks up any mark automatically in the timeline.
