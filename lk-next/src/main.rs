//! LiveKit side of the benchmark, built against LiveKit's Rust SDK 0.12.0.
//! LK_BENCH_PUBLISH=join passes the mic and camera to
//! RoomOptions::publish_tracks so they're published as part of joining.
//!
//! The server's ICE Lite mode is turned off for every run (the
//! `disable_ice_lite` join parameter); LK_BENCH_ICE_LITE=1 leaves it on.
//!
//! Variants are selected per *process* because libwebrtc settings are
//! process-wide:
//!   LK_BENCH_WARP=1|0     WARP (SPED + SNAP) on/off (patched SDK, see vendor/)
//!   --low-latency         zero playout delay (WebRTC-ForcePlayoutDelay 0/0)

use std::{sync::Arc, time::Duration};

use anyhow::{anyhow, Context, Result};
use bench_common::{self as bc, ConnectResult, Milestones};
use clap::{Parser, Subcommand};
use futures::StreamExt;
use livekit::{
    options::{TrackPublishOptions, VideoCodec, VideoEncoding},
    prelude::*,
    rtc_engine::lk_runtime::LkRuntime,
    webrtc::{
        audio_source::native::NativeAudioSource,
        audio_stream::native::NativeAudioStream,
        prelude::*,
        video_source::native::NativeVideoSource,
        video_stream::native::NativeVideoStream,
    },
};
use livekit_api::access_token::{AccessToken, VideoGrants};
use tokio::sync::{oneshot, Barrier};

#[derive(Parser)]
struct Cli {
    #[arg(long, env = "LIVEKIT_URL")]
    url: String,
    #[arg(long, env = "LIVEKIT_API_KEY")]
    api_key: String,
    #[arg(long, env = "LIVEKIT_API_SECRET")]
    api_secret: String,
    /// Label written to results (e.g. "warp", "legacy", "default", "lowlat")
    #[arg(long)]
    variant: String,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Two peers connect simultaneously; time until each decodes the other's first frame.
    Connect {
        #[arg(long, default_value_t = 20)]
        timeout_s: u64,
    },
    /// One publisher, one subscriber; glass-to-glass latency of every frame.
    Latency {
        #[arg(long, default_value_t = 30)]
        duration_s: u64,
        #[arg(long, default_value_t = 5)]
        warmup_s: u64,
        #[arg(long)]
        low_latency: bool,
    },
}

fn token(cli: &Cli, room: &str, identity: &str) -> Result<String> {
    Ok(AccessToken::with_api_key(&cli.api_key, &cli.api_secret)
        .with_identity(identity)
        .with_grants(VideoGrants { room_join: true, room: room.to_string(), ..Default::default() })
        .to_jwt()?)
}

// ---------------------------------------------------------------------------
// Experiment knobs (environment variables). Defaults are what the headline
// runs use; the others exist to investigate where time goes.
//   LK_BENCH_VIDEO_ENCODER=software|auto   video encoder backend (default software,
//                                          matching OpenH264 on MoQ/WebSocket)
//   LK_BENCH_SINGLE_PC=1|0                 single peer connection mode (default: SDK default)
//   LK_BENCH_PUBLISH=sequential|parallel|video-first
//                                          how audio and video are published (default sequential, audio first)
//   LK_BENCH_ICE_LITE=1                    leave the server in ICE Lite mode (default: off,
//                                          via the disable_ice_lite join parameter)
//   LK_BENCH_VIDEO_TRACE=1                 poll WebRTC stats every 20 ms during connect and
//                                          record the video pipeline's milestones (v_* marks);
//                                          diagnostic only, adds load
// ---------------------------------------------------------------------------

fn knob(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn video_encoder_backend() -> livekit::webrtc::rtp_sender::VideoEncoderBackend {
    use livekit::webrtc::rtp_sender::VideoEncoderBackend as B;
    match knob("LK_BENCH_VIDEO_ENCODER").as_deref() {
        Some("auto") => B::Auto,
        _ => B::Software,
    }
}

/// The signal URL with `disable_ice_lite=1` added, so the server runs full ICE
/// instead of ICE Lite. With ICE Lite, a WARP connection on a lossy, high-latency
/// network waited about a second after its transport was up before the server
/// marked the participant active. The SDK keeps the query and appends its own
/// path and parameters. LK_BENCH_ICE_LITE=1 skips this.
fn signal_url(url: &str) -> String {
    if knob("LK_BENCH_ICE_LITE").as_deref() == Some("1") {
        return url.to_string();
    }
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}disable_ice_lite=1")
}

fn room_options() -> RoomOptions {
    let mut o = RoomOptions::default(); // auto_subscribe defaults to true
    if let Some(v) = knob("LK_BENCH_SINGLE_PC") {
        o.single_peer_connection = v != "0";
    }
    o
}

/// The knob settings for this run, recorded in the result's `info`.
fn knob_info() -> Vec<(String, String)> {
    let mut info: Vec<(String, String)> =
        ["LK_BENCH_WARP", "LK_BENCH_VIDEO_ENCODER", "LK_BENCH_SINGLE_PC", "LK_BENCH_PUBLISH", "LK_BENCH_VIDEO_TRACE"]
            .iter()
            .filter_map(|k| knob(k).map(|v| (k.to_lowercase(), v)))
            .collect();
    let lite = if knob("LK_BENCH_ICE_LITE").as_deref() == Some("1") { "on" } else { "off" };
    info.push(("server_ice_lite".into(), lite.into()));
    info
}

/// Polls WebRTC stats every 20 ms until `stop` fires and records when the
/// video pipeline reaches each stage, as ms since t0:
///   v_tx_first_encoded, v_tx_keyframe_N (Nth keyframe encoded), v_tx_pli_N
///   (Nth keyframe request received), v_rx_first_frame (first frame assembled
///   from packets), v_rx_first_decoded, v_rx_pli_N (Nth keyframe request sent).
/// Encoder/decoder implementation changes are returned as info entries.
async fn video_trace(
    room: &Room,
    t0: u64,
    mut stop: oneshot::Receiver<()>,
) -> (Vec<(String, f64)>, Vec<(String, String)>) {
    use livekit::webrtc::stats::RtcStats;
    let (mut marks, mut info) = (vec![], vec![]);
    let (mut enc, mut key, mut pli_tx, mut rx_frames, mut dec, mut pli_rx) = (0u32, 0u32, 0u32, 0u64, 0u32, 0u32);
    let (mut enc_impl, mut dec_impl) = (String::new(), String::new());
    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        let Ok(stats) = room.get_stats().await else { continue };
        let ms = (bc::now_us().saturating_sub(t0)) as f64 / 1000.0;
        let (mut e, mut k, mut p, mut f, mut d, mut q) = (0u32, 0u32, 0u32, 0u64, 0u32, 0u32);
        let (mut ei, mut di) = (String::new(), String::new());
        for st in stats.publisher_stats.iter().chain(stats.subscriber_stats.iter()) {
            match st {
                RtcStats::OutboundRtp(o) if o.stream.kind == "video" => {
                    e = e.max(o.outbound.frames_encoded);
                    k = k.max(o.outbound.key_frames_encoded);
                    p = p.max(o.outbound.pli_count + o.outbound.fir_count);
                    if !o.outbound.encoder_implementation.is_empty() {
                        ei = o.outbound.encoder_implementation.clone();
                    }
                }
                RtcStats::InboundRtp(i) if i.stream.kind == "video" => {
                    f = f.max(i.inbound.frames_received);
                    d = d.max(i.inbound.frames_decoded);
                    q = q.max(i.inbound.pli_count + i.inbound.fir_count);
                    if !i.inbound.decoder_implementation.is_empty() {
                        di = i.inbound.decoder_implementation.clone();
                    }
                }
                _ => {}
            }
        }
        if e > 0 && enc == 0 {
            marks.push(("v_tx_first_encoded".into(), ms));
        }
        for n in key + 1..=k {
            marks.push((format!("v_tx_keyframe_{n}"), ms));
        }
        for n in pli_tx + 1..=p {
            marks.push((format!("v_tx_pli_{n}"), ms));
        }
        if f > 0 && rx_frames == 0 {
            marks.push(("v_rx_first_frame".into(), ms));
        }
        if d > 0 && dec == 0 {
            marks.push(("v_rx_first_decoded".into(), ms));
        }
        for n in pli_rx + 1..=q {
            marks.push((format!("v_rx_pli_{n}"), ms));
        }
        if !ei.is_empty() && ei != enc_impl {
            info.push(("v_encoder".into(), format!("{ei} @ {ms:.0} ms")));
            enc_impl = ei;
        }
        if !di.is_empty() && di != dec_impl {
            info.push(("v_decoder".into(), format!("{di} @ {ms:.0} ms")));
            dec_impl = di;
        }
        (enc, key, pli_tx, rx_frames, dec, pli_rx) = (e.max(enc), k.max(key), p.max(pli_tx), f.max(rx_frames), d.max(dec), q.max(pli_rx));
    }
    (marks, info)
}

fn publish_opts() -> TrackPublishOptions {
    TrackPublishOptions {
        source: TrackSource::Camera,
        simulcast: false,
        video_codec: VideoCodec::H264,
        // Same software encoder family (OpenH264) as the MoQ harness.
        video_encoder: video_encoder_backend(),
        video_encoding: Some(VideoEncoding {
            max_bitrate: bc::BITRATE_BPS as u64,
            max_framerate: bc::FPS as f64,
        }),
        ..Default::default()
    }
}

/// Pushes frames with burned-in capture timestamps at FPS until dropped.
fn spawn_frame_pump(source: NativeVideoSource) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_micros(1_000_000 / bc::FPS as u64));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut n = 0u64;
        loop {
            tick.tick().await;
            let mut buf = I420Buffer::new(bc::WIDTH, bc::HEIGHT);
            let (sy, su, sv) = buf.strides();
            let ts = bc::now_us();
            {
                let (y, u, v) = buf.data_mut();
                bc::fill_frame(y, sy as usize, u, su as usize, v, sv as usize, n, ts);
            }
            source.capture_frame(&VideoFrame {
                rotation: VideoRotation::VideoRotation0,
                timestamp_us: ts as i64,
                frame_metadata: None,
                buffer: buf,
            });
            n += 1;
        }
    })
}

/// Creates the camera track and starts feeding it frames.
fn make_video_track() -> (LocalVideoTrack, NativeVideoSource, tokio::task::JoinHandle<()>) {
    let source = NativeVideoSource::new(
        VideoResolution { width: bc::WIDTH, height: bc::HEIGHT },
        false,
    );
    let track = LocalVideoTrack::create_video_track("cam", RtcVideoSource::Native(source.clone()));
    // Start producing before publish so the encoder has a frame the instant the track is live.
    let pump = spawn_frame_pump(source.clone());
    (track, source, pump)
}

async fn publish_video(room: &Room) -> Result<(NativeVideoSource, tokio::task::JoinHandle<()>)> {
    let (track, source, pump) = make_video_track();
    room.local_participant()
        .publish_track(LocalTrack::Video(track), publish_opts())
        .await
        .context("publish_track")?;
    Ok((source, pump))
}

/// Waits for the first remote video track and returns its decoded-frame stream.
async fn wait_remote_video(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<RoomEvent>,
) -> Result<NativeVideoStream> {
    while let Some(ev) = rx.recv().await {
        if let RoomEvent::TrackSubscribed { track: RemoteTrack::Video(t), .. } = ev {
            return Ok(NativeVideoStream::new(t.rtc_track()));
        }
    }
    Err(anyhow!("room closed before a video track was subscribed"))
}

/// Publishes a mic-like audio track fed with a quiet 440 Hz tone, 10 ms at a time.
fn audio_publish_opts() -> TrackPublishOptions {
    TrackPublishOptions { source: TrackSource::Microphone, ..Default::default() }
}

async fn publish_audio(room: &Room) -> Result<tokio::task::JoinHandle<()>> {
    let (track, pump) = make_audio_track();
    room.local_participant()
        .publish_track(LocalTrack::Audio(track), audio_publish_opts())
        .await
        .context("publish audio")?;
    Ok(pump)
}

/// Creates the mic track (a quiet 440 Hz tone) and starts feeding it 10 ms frames.
fn make_audio_track() -> (LocalAudioTrack, tokio::task::JoinHandle<()>) {
    let source = NativeAudioSource::new(
        AudioSourceOptions { echo_cancellation: false, noise_suppression: false, auto_gain_control: false },
        bc::AUDIO_RATE,
        1,
        100,
    );
    let track = LocalAudioTrack::create_audio_track("mic", RtcAudioSource::Native(source.clone()));
    // Start producing before publish so audio is ready the instant the track is live.
    let pump = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut offset = 0u64;
        loop {
            tick.tick().await;
            let samples = bc::tone_10ms(offset);
            offset += samples.len() as u64;
            let frame = AudioFrame {
                samples_per_channel: samples.len() as u32,
                data: samples.into(),
                sample_rate: bc::AUDIO_RATE,
                num_channels: 1,
            };
            if source.capture_frame(&frame).await.is_err() {
                return;
            }
        }
    });
    (track, pump)
}

/// Sends a small reliable data message every DATA_INTERVAL_MS. The other peer
/// may not have joined yet, so one message isn't enough.
fn spawn_data_pump(lp: LocalParticipant) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut seq = 0u64;
        loop {
            let packet = DataPacket {
                payload: bc::small_packet(seq, bc::AUDIO_PACKET_BYTES),
                topic: Some("warpbench".into()),
                reliable: true,
                ..Default::default()
            };
            let _ = lp.publish_data(packet).await;
            seq += 1;
            tokio::time::sleep(Duration::from_millis(bc::DATA_INTERVAL_MS)).await;
        }
    })
}

type Once = Arc<std::sync::Mutex<Option<oneshot::Sender<u64>>>>;

fn fire(slot: &Once) {
    if let Some(tx) = slot.lock().unwrap().take() {
        let _ = tx.send(bc::now_us());
    }
}

/// Handles room events: watches the other peer's audio (first frame with the
/// tone in it), video (first decoded frame) and data (first message).
fn spawn_event_watch(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<RoomEvent>,
    subscribed: Once,
    video_subscribed: Once,
    audio: Once,
    video: Once,
    data: Once,
) {
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev {
                RoomEvent::TrackSubscribed { track: RemoteTrack::Audio(t), .. } => {
                    fire(&subscribed);
                    let audio = audio.clone();
                    tokio::spawn(async move {
                        let mut stream = NativeAudioStream::new(t.rtc_track(), bc::AUDIO_RATE as i32, 1);
                        while let Some(frame) = stream.next().await {
                            let peak = frame.data.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
                            if peak >= bc::AUDIO_DETECT_PEAK as u16 {
                                fire(&audio);
                                return;
                            }
                        }
                    });
                }
                RoomEvent::TrackSubscribed { track: RemoteTrack::Video(t), .. } => {
                    fire(&video_subscribed);
                    let video = video.clone();
                    tokio::spawn(async move {
                        let mut stream = NativeVideoStream::new(t.rtc_track());
                        if stream.next().await.is_some() {
                            fire(&video);
                        }
                    });
                }
                RoomEvent::DataReceived { participant: Some(_), .. } => fire(&data),
                _ => {}
            }
        }
    });
}

/// Negotiated DTLS version and cipher, from WebRTC's transport stats.
/// tlsVersion is the wire version in hex: FEFC = DTLS 1.3, FEFD = DTLS 1.2.
async fn dtls_info(room: &Room) -> Vec<(String, String)> {
    let mut out = vec![];
    if let Ok(stats) = room.get_stats().await {
        for s in stats.publisher_stats.iter().chain(stats.subscriber_stats.iter()) {
            if let livekit::webrtc::stats::RtcStats::Transport(t) = s {
                let v = &t.transport.tls_version;
                if v.is_empty() {
                    continue;
                }
                let name = match v.to_ascii_uppercase().as_str() {
                    "FEFC" => "DTLS 1.3".to_string(),
                    "FEFD" => "DTLS 1.2".to_string(),
                    other => other.to_string(),
                };
                out.push(("dtls_version".into(), name));
                out.push(("dtls_cipher".into(), t.transport.dtls_cipher.clone()));
                break;
            }
        }
        // ICE checks the server sent us, on any candidate pair. Diagnostic only:
        // without WARP, 0 means the server was in ICE Lite; with WARP (SPED) the
        // server's DTLS messages ride in STUN requests, so it's nonzero either
        // way. To check ICE Lite, look for a=ice-lite in the server's answer
        // (scripts/signal_timeline.py on a RUST_LOG=livekit=debug run).
        let pairs: Vec<_> = stats
            .publisher_stats
            .iter()
            .chain(stats.subscriber_stats.iter())
            .filter_map(|s| match s {
                livekit::webrtc::stats::RtcStats::CandidatePair(c) => Some(&c.candidate_pair),
                _ => None,
            })
            .collect();
        let checks: u64 = pairs.iter().map(|p| p.requests_received).sum();
        let nominated = pairs.iter().filter(|p| p.nominated).count();
        out.push(("ice_checks_from_server".into(), checks.to_string()));
        out.push(("ice_pairs".into(), format!("{} ({} nominated)", pairs.len(), nominated)));
    }
    out
}

struct PeerOutcome {
    marks: Milestones,
    info: Vec<(String, String)>,
    room: Room,
    _pumps: Vec<tokio::task::JoinHandle<()>>,
}

async fn connect_peer(
    url: String,
    tok: String,
    barrier: Arc<Barrier>,
    t0_tx: Option<oneshot::Sender<u64>>,
    t0_rx: Option<oneshot::Receiver<u64>>,
) -> Result<PeerOutcome> {
    barrier.wait().await;
    let t0 = match (t0_tx, t0_rx) {
        (Some(tx), _) => {
            let t = bc::now_us();
            let _ = tx.send(t);
            t
        }
        (_, Some(rx)) => rx.await?,
        _ => unreachable!(),
    };
    let mut marks = Milestones::default();
    let publish_mode = knob("LK_BENCH_PUBLISH");
    let join_mode = publish_mode.as_deref() == Some("join");
    let mut opts = room_options();
    let mut join_pumps = vec![];
    if join_mode {
        // Publish with the join request (PR #1050). The tracks are published
        // when Room::connect returns.
        let (mic, apump) = make_audio_track();
        let (cam, _vsrc, vpump) = make_video_track();
        join_pumps = vec![apump, vpump];
        opts.publish_tracks = vec![
            (LocalTrack::Audio(mic), audio_publish_opts()),
            (LocalTrack::Video(cam), publish_opts()),
        ];
    }
    let (room, rx) = Room::connect(&url, &tok, opts).await.context("Room::connect")?;
    marks.mark("connected", t0);

    let slot = || {
        let (tx, rx) = oneshot::channel::<u64>();
        (Arc::new(std::sync::Mutex::new(Some(tx))), rx)
    };
    let (sub_s, sub_r) = slot();
    let (vsub_s, vsub_r) = slot();
    let (aud_s, aud_r) = slot();
    let (vid_s, vid_r) = slot();
    let (dat_s, dat_r) = slot();
    spawn_event_watch(rx, sub_s, vsub_s, aud_s, vid_s, dat_s);

    let data_pump = spawn_data_pump(room.local_participant());
    // Default: audio first (a voice app publishes the mic first), then video.
    let (audio_pump, video_pump) = match publish_mode.as_deref() {
        Some("join") => {
            marks.mark("audio_published", t0);
            marks.mark("video_published", t0);
            let mut p = join_pumps.into_iter();
            (p.next().unwrap(), p.next().unwrap())
        }
        Some("parallel") => {
            let (a, v) = tokio::join!(publish_audio(&room), publish_video(&room));
            marks.mark("audio_published", t0);
            marks.mark("video_published", t0);
            (a?, v?.1)
        }
        Some("video-first") => {
            let (_src, v) = publish_video(&room).await?;
            marks.mark("video_published", t0);
            let a = publish_audio(&room).await?;
            marks.mark("audio_published", t0);
            (a, v)
        }
        _ => {
            let a = publish_audio(&room).await?;
            marks.mark("audio_published", t0);
            let (_src, v) = publish_video(&room).await?;
            marks.mark("video_published", t0);
            (a, v)
        }
    };

    let ms = |t: u64| (t.saturating_sub(t0)) as f64 / 1000.0;
    let trace_on = knob("LK_BENCH_VIDEO_TRACE").as_deref() == Some("1");
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let wait = async {
        let r = tokio::join!(sub_r, vsub_r, aud_r, dat_r, vid_r);
        let _ = stop_tx.send(());
        r
    };
    let trace = async {
        if trace_on {
            video_trace(&room, t0, stop_rx).await
        } else {
            (vec![], vec![])
        }
    };
    let ((sub, vsub, aud, dat, vid), (vmarks, vinfo)) = tokio::join!(wait, trace);
    marks.marks.extend(vmarks);
    if let Ok(t) = vsub {
        marks.marks.push(("video_subscribed".into(), ms(t)));
    }
    let aud = aud.map_err(|_| anyhow!("no audio from peer"))?;
    let dat = dat.map_err(|_| anyhow!("no data from peer"))?;
    let vid = vid.map_err(|_| anyhow!("no video from peer"))?;
    if let Ok(t) = sub {
        marks.marks.push(("audio_subscribed".into(), ms(t)));
    }
    marks.marks.push(("first_audio".into(), ms(aud)));
    marks.marks.push(("first_data".into(), ms(dat)));
    marks.marks.push(("first_video".into(), ms(vid)));
    marks.marks.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
    data_pump.abort();
    Ok(PeerOutcome { marks, info: vinfo, room, _pumps: vec![audio_pump, video_pump] })
}

async fn run_connect(cli: &Cli, timeout_s: u64) -> ConnectResult {
    let run_id = bc::run_id();
    let room_name = format!("warpbench-c-{run_id}");
    let mut res = ConnectResult::new("livekit", cli.variant.clone(), run_id.clone());
    let (ta, tb) = match (token(cli, &room_name, "a"), token(cli, &room_name, "b")) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => {
            res.error = Some(format!("token: {e:#}"));
            return res;
        }
    };
    let barrier = Arc::new(Barrier::new(2));
    let (tx, rx) = oneshot::channel();
    let a = tokio::spawn(connect_peer(cli.url.clone(), ta, barrier.clone(), Some(tx), None));
    let b = tokio::spawn(connect_peer(cli.url.clone(), tb, barrier, None, Some(rx)));
    let joined = tokio::time::timeout(Duration::from_secs(timeout_s), async { (a.await, b.await) }).await;
    match joined {
        Ok((Ok(Ok(a)), Ok(Ok(b)))) => {
            res.ok = true;
            res.a_marks = a.marks.marks;
            res.b_marks = b.marks.marks;
            res.finish();
            res.info = dtls_info(&a.room).await;
            res.info.extend(knob_info());
            res.info.extend(a.info.into_iter().map(|(k, v)| (format!("a_{k}"), v)));
            res.info.extend(b.info.into_iter().map(|(k, v)| (format!("b_{k}"), v)));
            let _ = a.room.close().await;
            let _ = b.room.close().await;
        }
        Ok((ra, rb)) => {
            let e = |r: Result<Result<PeerOutcome>, tokio::task::JoinError>| match r {
                Ok(Ok(_)) => None,
                Ok(Err(e)) => Some(format!("{e:#}")),
                Err(e) => Some(format!("{e}")),
            };
            res.error = Some(format!("a: {:?} / b: {:?}", e(ra), e(rb)));
        }
        Err(_) => res.error = Some(format!("timeout after {timeout_s}s")),
    }
    res
}

async fn run_latency(cli: &Cli, duration_s: u64, warmup_s: u64) -> Result<bc::LatencyResult> {
    let run_id = bc::run_id();
    let room_name = format!("warpbench-l-{run_id}");
    let (pub_room, mut _pub_rx) =
        Room::connect(&cli.url, &token(cli, &room_name, "pub")?, room_options()).await?;
    let (sub_room, mut sub_rx) =
        Room::connect(&cli.url, &token(cli, &room_name, "sub")?, room_options()).await?;
    let (_src, _pump) = publish_video(&pub_room).await?;
    let mut stream = wait_remote_video(&mut sub_rx).await?;
    tokio::spawn(async move { while sub_rx.recv().await.is_some() {} });

    let warm_end = bc::now_us() + warmup_s * 1_000_000;
    let end = warm_end + duration_s * 1_000_000;
    let (mut samples, mut unreadable) = (Vec::new(), 0usize);
    let mut last_dims = (0u32, 0u32);
    while let Ok(Some(frame)) =
        tokio::time::timeout(Duration::from_secs(5), stream.next()).await
    {
        // "render" time = the moment the decoded frame is handed to the app
        let now = bc::now_us();
        if now > end {
            break;
        }
        let i420 = frame.buffer.to_i420();
        let (sy, _, _) = i420.strides();
        let (y, _, _) = i420.data();
        last_dims = (i420.width(), i420.height());
        if now < warm_end {
            continue;
        }
        match bc::read_timestamp_scaled(y, sy as usize, i420.width() as usize) {
            Some(ts) if ts <= now => samples.push((now - ts) as f64 / 1000.0),
            _ => unreadable += 1,
        }
    }
    let _ = pub_room.close().await;
    let _ = sub_room.close().await;
    let mut r = bc::latency_result("livekit", cli.variant.clone(), run_id, samples, unreadable);
    if !r.ok {
        r.error = Some(format!("no readable frames (last frame {}x{})", last_dims.0, last_dims.1));
    }
    Ok(r)
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).format_timestamp_micros().init();
    // Both ring and aws-lc-rs end up enabled across the workspace, so rustls
    // can't pick a crypto provider on its own. Pick one explicitly.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut cli = Cli::parse();

    if let Cmd::Latency { low_latency: true, .. } = cli.cmd {
        livekit::webrtc::enable_zero_playout_delay()
            .map_err(|e| anyhow!("enable_zero_playout_delay: {e:?}"))?;
    }
    // Pre-warm the WebRTC runtime (threads, factory) *before* t0 so process
    // startup isn't counted as connection time. The MoQ harness likewise
    // creates its QUIC endpoint before t0.
    let _rt = LkRuntime::instance();
    // Warm the OS DNS cache for the signal host (MoQ side pre-resolves too).
    if let Some(host) = cli.url.split("://").nth(1).and_then(|r| r.split(['/', ':', '?']).next()) {
        let _ = tokio::net::lookup_host((host, 443)).await;
    }
    cli.url = signal_url(&cli.url);
    log::info!("WARP enabled: {}", livekit::warp_bench_enabled());

    match cli.cmd {
        Cmd::Connect { timeout_s } => bc::emit(&run_connect(&cli, timeout_s).await),
        Cmd::Latency { duration_s, warmup_s, .. } => match run_latency(&cli, duration_s, warmup_s).await {
            Ok(r) => bc::emit(&r),
            Err(e) => {
                let mut r = bc::latency_result("livekit", cli.variant.clone(), bc::run_id(), vec![], 0);
                r.error = Some(format!("{e:#}"));
                bc::emit(&r);
            }
        },
    }
    std::process::exit(0);
}
