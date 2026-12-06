# warp-bench

A reproducible benchmark comparing three ways to start a realtime audio and video session:

- **LiveKit without WARP:** LiveKit Cloud over classic WebRTC (DTLS 1.2, separate SCTP handshake).
- **LiveKit with WARP:** the same, with WARP's speedups (DTLS 1.3, SPED, SNAP) and tracks published with the join request.
- **MoQ:** Cloudflare's MoQ relay network (draft-16 over WebTransport).

All clients are written in Rust and send identical audio, data and 720p video. It runs from your own machine and reaches the nearest data center for each provider, on whatever network conditions you set.

For each network profile it reports five numbers per stack, as median (95th percentile):

```
| median (p95), ms   | LiveKit without WARP | LiveKit with WARP | MoQ       |
|--------------------|----------------------|-------------------|-----------|
| Time to connect    | 238 (308)            | 171 (273)         | 126 (152) |
| First audio        | 357 (443)            | 339 (412)         | 355 (507) |
| First data         | 315 (391)            | 254 (338)         | 354 (491) |
| First video        | 703 (985)            | 532 (674)         | 361 (505) |
| End-to-end latency | –                    | 32 (38)           | 38 (45)   |
```
(one home-network run from the Bay Area, November 2026; latency without WARP wasn't measured in that run)

- **Time to connect:** until the client is ready to send media. For LiveKit, joined the room with its transport up; for MoQ, QUIC, WebTransport and MoQ setup done.
- **First audio, data, video:** until each of two peers that start at the same moment gets the other's first audio, data message and decoded video frame (the slower of the two is reported).
- **End-to-end latency:** from the sender's app producing a video frame to the receiver's app decoding it, once media is flowing.

For how it works and why, see [docs/DESIGN.md](docs/DESIGN.md). Agents and new contributors should start with [AGENTS.md](AGENTS.md).

---

## Quick start

```bash
git clone --recurse-submodules <this repo> && cd warp-bench
./scripts/setup.sh          # LiveKit SDK submodule + the WARP-switch patch
cp .env.example .env        # fill in credentials (see Setup)
./run.sh smoke              # about 1 minute after the first build; checks everything works
./run-all.sh                # the full set: clean, mobile and bad networks, one after another
```

---

## Setup (one time)

**1. Toolchain**

- **macOS:** Rust (`curl https://sh.rustup.rs -sSf | sh`) and the Xcode command-line tools (`xcode-select --install`).
- **Linux:** Rust, `clang-21`, `libclang-dev`, `libglib2.0-dev` and `pkg-config`, then `export CC=clang-21 CXX=clang++-21`.

The first build downloads a prebuilt libwebrtc and takes about 5–10 minutes. Later builds are quick.

**2. LiveKit credentials.** Use a LiveKit Cloud project with WARP enabled. In `.env`:

```
LIVEKIT_URL=wss://<project>.livekit.cloud
LIVEKIT_API_KEY=...
LIVEKIT_API_SECRET=...
```

**3. Cloudflare MoQ relay.** Cloudflare's draft-16 relay needs a token in the URL. Create a relay once:

```bash
# put CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN in .env first
./scripts/cf-create-relay.sh
```

Copy the **publish+subscribe** token from the output. It's shown only once. Add it to `.env`:

```
MOQ_URL=https://draft-16.cloudflare.mediaoverquic.com/<publish_subscribe_token>
```

**4. WebSocket relay** (optional; only used with `EXTRAS=1`). Deploy the relay close to where you'll run the benchmark, e.g. on Fly.io:

```bash
fly apps create <your-app>                                             # once; any unique name
fly deploy --config relay/fly.toml --dockerfile relay/Dockerfile --app <your-app>
```

Then set `WS_URL=wss://<your-app>.fly.dev` in `.env`. Fly terminates TLS at its edge, like LiveKit Cloud and Cloudflare do. The config keeps one machine warm, so cold starts don't count as connection time. Any host works if it serves `wss://` and forwards to port 8080.

**5. Run sizes** (optional, in `.env` or on the command line): `RUNS` (connection runs per variant, default 100), `LAT_SESSIONS` (latency sessions per variant, default 5), `LAT_DURATION` (seconds measured per session, default 30).

---

## Running

### Smoke test

```bash
./run.sh smoke
```

One connection run and one 5-second latency session per variant. Use it after setup or after changing anything. Every row in the summary should show `ok 1/1`.

### The full set (what the blog post uses)

```bash
./run-all.sh            # connection + latency test on clean, mobile and bad
./run-all.sh connect    # connection test only
```

It runs the three network profiles one after another and stops before each one to tell you what to set in your network simulator. Results go to `results/<timestamp>-set/`: one folder per profile, plus `report.md` (the table above, for every profile), `results.json` (the same, machine-readable, with percentiles and per-milestone timings) and `details.md` (diagnostics). To redo one profile in an existing set: `SET=results/<timestamp>-set ./run-all.sh full mobile`. With the defaults (100 runs, 5 sessions) each profile takes about 20–30 minutes.

| profile | added delay | loss | bandwidth | shows |
|---|---|---|---|---|
| `clean` | none | 0% | unlimited | baseline; use a wired connection if you can, Wi-Fi adds noise between sessions |
| `mobile` | +100 ms | 1% | unlimited | the cost of each extra handshake round trip |
| `bad` | +200 ms | 3% | unlimited | tail behavior (p95/p99) when handshake packets are lost |

Simulator settings:

- **Shape upload only.** Both peers run on this machine, so every packet crosses the shaped uplink once. That's how all published runs were made.
- **It must shape UDP.** WebRTC and QUIC both run over UDP, so a TCP-only shaper shows nothing.
- **Don't cap bandwidth below 1.5 Mbps.** The MoQ side has no rate adaptation (see Caveats).

### One profile at a time

```bash
NET_PROFILE=mobile NET_PROFILE_DESC="+100 ms, 1% loss, upload" ./run.sh          # both tests
NET_PROFILE=mobile ./run.sh connect                                               # connection test only
```

`run.sh` pauses so you can confirm the simulator is set (`NO_PROMPT=1` skips the pause).

### How each number is measured

Every variant below runs interleaved with the others, run by run, so network drift affects them equally. The report maps them onto the three stacks:

| number | LiveKit without WARP | LiveKit with WARP | MoQ |
|---|---|---|---|
| Time to connect | `baseline` | `warp-connect` | `moq` |
| First audio, data, video | `baseline` | `warp` | `moq` |
| End-to-end latency | `baseline` (latency test) | `warp` (latency test) | `moq` (latency test) |

- `baseline`: WARP off (no SPED, no SNAP, DTLS capped at 1.2), tracks published after connecting.
- All LiveKit variants ask the server to run full ICE instead of ICE Lite (`disable_ice_lite=1` on the signal URL). The server honors it only for clients with WARP; see DESIGN.md.
- `warp-connect`: WARP on, tracks published after connecting. With join-time publishing, connecting includes publishing, so this variant gives WARP's time to connect on the same footing as the others.
- `warp`: WARP on, tracks published with the join request: first audio, data and video with every speedup on.
- `moq`: Cloudflare MoQ relay. Subscribers discover the peer's stream with SUBSCRIBE_NAMESPACE, then subscribe.
- Latency test: both LiveKit variants use zero playout delay (low-latency mode); MoQ renders on decode and skips ahead when it falls behind.

`EXTRAS=1` adds variants that aren't in the report (they appear in `details.md`): `websocket` (needs `WS_URL`), `moq-dev` (needs `MOQ_DEV_URL`) and `lk-default` (latency with LiveKit's default playout delay).

Other scripts: `scripts/video-experiments.sh` (why first video is slow) and `scripts/signal_timeline.py` (per-run signaling timeline from a debug-log run).

### Results

Each run writes `results/<timestamp>-<profile>-<mode>/`:

| file | contents |
|---|---|
| `connect.jsonl` | one line per connection run: total time, per-peer time, timed phase milestones |
| `latency.jsonl` | one line per session: percentiles plus every per-frame sample (for CDFs) |
| `report.md` | the standard table for that run |
| `results.json` | the same numbers, machine-readable, plus p99, sample counts and median milestone times |
| `details.md` | diagnostics from `analyze.py`: every variant and milestone, DTLS versions, failures |
| `meta.txt` | date, host, endpoints, profile, run sizes |
| `stderr.log` | client logs, for debugging failures |

To build the report from any set of runs, or dig into diagnostics:

```bash
python3 report.py results/<set>/*-full
python3 analyze.py results/<set>/*-full
```

---

## What's measured

### Test 1: Connection

Two peers start connecting at the same moment (t0). Each publishes audio, data and 720p30 H.264 video, and subscribes to the other. A run ends when **both** peers have received all three from the other. Four headline milestones are recorded per peer, and results report the slower of the two:

| milestone | LiveKit | MoQ | WebSocket |
|---|---|---|---|
| `connected` | `Room::connect` returns (signaling done, media transport connected) | MoQ SETUP done | WebSocket upgrade done |
| `first_audio` | first decoded audio frame containing the peer's tone | first object on the peer's `audio` track | first audio packet |
| `first_data` | first reliable data message from the peer | first object on the peer's `data` track | first data message |
| `first_video` | first decoded video frame | first decoded video frame | first decoded video frame |

Audio on LiveKit is a real Opus track fed with a quiet 440 Hz tone; it's measured after decoding and the jitter buffer, so it's slightly conservative for LiveKit. MoQ and WebSocket send an 80-byte packet every 20 ms (about one Opus frame) and count its arrival. Data is a small message every 20 ms on every stack, because the other peer may not have joined when the first one is sent.

| variant | stack |
|---|---|
| `baseline` | LiveKit before the speedups: WARP off (no SPED, no SNAP, DTLS 1.2), tracks published after connect |
| `warp` | LiveKit with the speedups: WARP on (SPED, SNAP, DTLS 1.3), tracks published with the join request |
| `warp-connect` | WARP on, tracks published after connect. Measures LiveKit's pure time to connect with WARP, since `warp`'s `connected` includes publishing |

All LiveKit variants use the same SDK build, LiveKit's Rust SDK 0.12.0 (`lk-next/`, built from the `vendor/rust-sdks` submodule plus `patches/rust-sdks-warp-bench.patch`).
| `moq` | Cloudflare moq-rs client (moq-transport 0.16.4) → Cloudflare MoQ relay, draft-16 over WebTransport |
| `moq-dev` | Same client → moq.dev's public relay (optional, `MOQ_DEV_URL`) |
| `websocket` | Media over `wss://` through a minimal relay (`ws-bench relay`), the "just use WebSockets" architecture |

Every phase in between is also logged (signaling, publish, subscribe, first bytes), so we can chart where the time goes. MoQ subscribers wait for the relay to report that the peer's namespace exists (SUBSCRIBE_NAMESPACE) before subscribing, MoQ's equivalent of LiveKit telling a client a track was published. If a relay doesn't support it, the client falls back to retrying SUBSCRIBE, and `namespace_discovery` is 0 in the results.

### Test 2: End-to-end video latency

One publisher and one subscriber run in the same process, so they share a clock, while the media still travels through the cloud. Each frame has its capture time burned into the pixels as a block code with a checksum. The receiver reads it back and computes `now − capture`.

| variant | settings |
|---|---|
| `baseline` | LiveKit without WARP, zero playout delay (`enable_zero_playout_delay()`) |
| `warp` | LiveKit with WARP, zero playout delay |
| `moq` | MoQ with render-on-decode and no jitter buffer: its best case |
| `lk-default` (extra) | LiveKit with WARP and the default playout delay |
| `websocket` (extra) | Same receiver policy as MoQ, over TCP + TLS + WebSocket |

---

## Fairness controls

- **Same media on both stacks:** 1280×720, 30 fps, 1.5 Mbps, H.264 software encoding with OpenH264 on both sides, and identical generated content.
- **Same SDK build for both LiveKit variants.** `vendor/rust-sdks` is the released SDK 0.12.0; `patches/rust-sdks-warp-bench.patch` adds one env-var switch (`LK_BENCH_WARP=0`) that turns WARP off and caps DTLS at 1.2. The baseline is not an older release.
- **Setup excluded from t0 on both stacks.** LiveKit pre-warms its WebRTC runtime and the DNS lookup; MoQ pre-creates its QUIC endpoints and resolves DNS. Everything after t0 is counted.
- **Interleaved runs.** Variants alternate run by run (baseline, warp, moq, websocket, baseline, …), and every run is a fresh process with a cold connection.
- **MoQ subscribe retries.** A MoQ subscriber retries SUBSCRIBE every 10 ms until the peer's stream exists at the relay. The number of attempts is logged.
- **MoQ keyframe interval:** a new MoQ group with a forced keyframe every 2 s (`--gop-ms`).

### MoQ receiver policy

MoQ leaves playback to the application, so the harness does what MoQ players typically do (`spawn_decoder` in `moq/src/main.rs`):

- Frames within a group are decoded in order, and only for the group currently playing.
- Late frames from older groups are dropped.
- **Skip-ahead:** when a newer group's keyframe is already waiting, playback jumps to it. A stall therefore costs at most one GOP instead of building up.

The latency results report `skip_events` and `dropped_frames` for MoQ.

---

## Caveats (state these in the post)

- **What `warp` covers:** SPED, SNAP and DTLS 1.3 (confirmed per run in `info.dtls_version`), plus publishing tracks with the join request (Rust SDK 0.12.0 and later).
- **No MoQ rate adaptation or simulcast.** The encoder sends a fixed 1.5 Mbps, and QUIC's congestion control paces only the transport. That's MoQ's model: adaptation belongs to the app.
- **Latency is video only.** LiveKit's low-latency mode affects video playout only; audio latency and echo cancellation aren't measured.
- **End-to-end, not glass-to-glass.** Camera capture and screen rendering aren't included; they add the same delay on every stack.
- **First audio on LiveKit is the first audible decoded frame;** on MoQ and WebSocket it's the first packet's arrival. This leans slightly against LiveKit.
- **One machine, one location per run.** Results reflect the PoPs nearest to wherever you run it. Note the location with the results.
- **MoQ late joins:** if Cloudflare's relay doesn't give a new subscriber the latest group from its start, MoQ's first frame waits for the next keyframe (up to 2 s). The gap between `video_first_bytes` and `first_video` shows when this happens.

---

## Troubleshooting

- **macOS microphone prompt on the first LiveKit run.** libwebrtc initializes the audio device. Either answer works; no audio is captured.
- **A quiet tone from your speakers during LiveKit runs.** That's the test audio being played out. Mute if it bothers you; it doesn't affect results.
- **`moq` rows fail with auth or 4xx errors:** the token in `MOQ_URL` is wrong or expired. Create a new relay token.
- **`baseline` / `warp` rows fail:** check `LIVEKIT_URL`, key and secret, and see `stderr.log`. For more detail, run a single test with `RUST_LOG=info`:
  ```bash
  set -a; . ./.env; set +a
  LK_BENCH_WARP=1 LK_BENCH_PUBLISH=join RUST_LOG=info lk-next/target/release/lk-bench-next --variant warp connect
  RUST_LOG=info target/release/moq-bench connect
  ```
- **Lossy profiles look identical to clean:** your simulator probably isn't shaping UDP.

### Testing the WebSocket side locally

```bash
target/release/ws-bench relay --listen 127.0.0.1:8090 &
WS_URL=ws://127.0.0.1:8090 target/release/ws-bench connect
```

### Testing the MoQ side locally (no Cloudflare)

```bash
# in a clone of github.com/cloudflare/moq-rs:
cargo run --release -p moq-relay-ietf -- --bind 127.0.0.1:4443 --tls-cert localhost.crt --tls-key localhost.key
# optional impairment proxy (adds delay and loss in both directions):
python3 scripts/udp-impair.py 5443 127.0.0.1:4443 --delay-ms 25 --loss 0.03
MOQ_INSECURE=1 MOQ_URL=https://localhost:5443/ target/release/moq-bench connect
```

---

## Repo layout

```
run-all.sh              runs all three network profiles and writes the combined report
run.sh                  one profile: builds, interleaved runs, report
report.py               the standard results table and results.json (stdlib only)
analyze.py              diagnostics: every variant and milestone (stdlib only)
common/                 shared: frame generator, burned-in timestamp codec, result format, OpenH264 pipeline (MoQ + WS)
lk-next/                LiveKit harness (lk-bench-next), Rust SDK 0.12.0; its own Cargo workspace
moq/                    MoQ harness (moq-bench)
ws/                     WebSocket baseline: client + relay (ws-bench)
relay/                  Dockerfile + fly.toml for the WebSocket relay
vendor/rust-sdks/       git submodule: LiveKit Rust SDK, release livekit/v0.12.0
patches/                rust-sdks-warp-bench.patch: the LK_BENCH_WARP switch (applied by scripts/setup.sh)
scripts/setup.sh        one-time setup: submodules + patch
scripts/cf-create-relay.sh   create a Cloudflare MoQ relay + tokens
scripts/udp-impair.py        local UDP delay/loss proxy for testing
```
