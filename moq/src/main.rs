//! MoQ side of the benchmark, using Cloudflare's moq-rs client against
//! Cloudflare's MoQ relay network.
//!
//! Media model (the conventional MoQ mapping): one track per publisher,
//! one MoQ group per GOP (starts with an IDR), one object per encoded frame
//! (H.264 Annex-B). Encoder/decoder is OpenH264 at the same resolution,
//! frame rate and bitrate as the LiveKit harness.
//!
//! Receiver policy: render-on-decode, no jitter buffer. This is MoQ's
//! best case for latency and is stated explicitly in the post.

use std::{
    net::SocketAddr,
    sync::{mpsc as stdmpsc, Arc},
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use bench_common::{self as bc, ConnectResult, Milestones};
use clap::{Parser, Subcommand};
use moq_native_ietf::{quic, tls};
use moq_transport::{
    coding::{KeyValuePairs, TrackNamespace, TrackNamespacePrefix},
    message::SubscribeOptions,
    serve::{self, Subgroup, TrackReaderMode},
    session::{NamespaceEvent, Publisher, Session, Subscriber},
};
use bench_common::codec::{spawn_decoder, spawn_encoder, Obj, RxStats};
use tokio::sync::{oneshot, Barrier};
use url::Url;

#[derive(Parser)]
struct Cli {
    /// Full relay URL including any path token, e.g.
    /// https://draft-16.cloudflare.mediaoverquic.com/<publish_subscribe_token>
    #[arg(long, env = "MOQ_URL")]
    url: Url,
    #[arg(long, default_value = "moq")]
    variant: String,
    /// GOP / MoQ group length in ms (keyframe interval). Keep equal across stacks.
    #[arg(long, default_value_t = 2000)]
    gop_ms: u64,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Connect {
        #[arg(long, default_value_t = 20)]
        timeout_s: u64,
    },
    Latency {
        #[arg(long, default_value_t = 30)]
        duration_s: u64,
        #[arg(long, default_value_t = 5)]
        warmup_s: u64,
    },
}

// ---------------------------------------------------------------------------
// MoQ plumbing
// ---------------------------------------------------------------------------

fn new_endpoint(remote: SocketAddr) -> Result<quic::Endpoint> {
    // MOQ_INSECURE=1 only for testing against a local relay with a self-signed cert.
    let disable_verify = std::env::var("MOQ_INSECURE").map(|v| v == "1").unwrap_or(false);
    let tls = tls::Args { cert: vec![], key: vec![], root: vec![], disable_verify }.load()?;
    let bind: SocketAddr = if remote.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse()?;
    quic::Endpoint::new(quic::Config::new(bind, None, tls)?)
}

async fn resolve(url: &Url) -> Result<SocketAddr> {
    let host = url.host_str().ok_or_else(|| anyhow!("no host"))?;
    let port = url.port_or_known_default().unwrap_or(443);
    tokio::net::lookup_host((host, port))
        .await?
        .next()
        .ok_or_else(|| anyhow!("dns: no address for {host}"))
}

struct MoqConn {
    publisher: Publisher,
    subscriber: Subscriber,
}

/// QUIC (+ WebTransport CONNECT for https://) + CLIENT_SETUP/SERVER_SETUP.
async fn moq_connect(
    ep: &quic::Endpoint,
    url: &Url,
    addr: SocketAddr,
    marks: &mut Milestones,
    t0: u64,
) -> Result<MoqConn> {
    let (wt, _cid, transport) = ep.client.connect(url, Some(addr)).await.context("quic connect")?;
    marks.mark("transport_connected", t0);
    let (session, publisher, subscriber) =
        Session::connect(wt, None, transport).await.context("moq setup")?;
    marks.mark("moq_setup_done", t0);
    tokio::spawn(async move {
        if let Err(e) = session.run().await {
            log::debug!("session ended: {e}");
        }
    });
    Ok(MoqConn { publisher, subscriber })
}

/// Announces `ns` with one "video" track and streams encoded frames into it.
fn start_publishing(mut publisher: Publisher, ns: &str, gop_ms: u64) -> Result<()> {
    let (mut tracks_w, _req, tracks_r) =
        serve::Tracks { namespace: TrackNamespace::from_utf8_path(ns) }.produce();
    let track_w = tracks_w.create("video").ok_or_else(|| anyhow!("create track"))?;
    let mut subgroups = track_w.subgroups()?;
    // Audio and data: one small object every 20 ms, each in its own group
    // (the usual MoQ mapping for audio, so a lost packet never blocks the next).
    for (name, interval) in [("audio", bc::AUDIO_FRAME_MS), ("data", bc::DATA_INTERVAL_MS)] {
        let tw = tracks_w.create(name).ok_or_else(|| anyhow!("create {name} track"))?;
        let mut sgs = tw.subgroups()?;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(interval));
            let mut seq = 0u64;
            loop {
                tick.tick().await;
                let Ok(mut w) = sgs.create(Subgroup { group_id: seq, subgroup_id: 0, priority: 0 }) else { return };
                if w.write(bc::small_packet(seq, bc::AUDIO_PACKET_BYTES).into()).is_err() {
                    return;
                }
                seq += 1;
            }
        });
    }
    tokio::spawn(async move {
        if let Err(e) = publisher.publish_namespace(tracks_r).await {
            log::debug!("publish_namespace ended: {e}");
        }
        drop(tracks_w);
    });
    let mut frames = spawn_encoder(gop_ms);
    tokio::spawn(async move {
        let mut group_id = 0u64;
        let mut cur: Option<serve::SubgroupWriter> = None;
        while let Some(f) = frames.recv().await {
            if f.idr || cur.is_none() {
                match subgroups.create(Subgroup { group_id, subgroup_id: 0, priority: 0 }) {
                    Ok(w) => cur = Some(w),
                    Err(e) => {
                        log::debug!("create group: {e}");
                        return;
                    }
                }
                group_id += 1;
            }
            if let Some(w) = cur.as_mut() {
                if let Err(e) = w.write(f.data) {
                    log::debug!("write object: {e}");
                    return;
                }
            }
        }
    });
    Ok(())
}

/// Waits until the relay reports that `ns` has been published, using
/// SUBSCRIBE_NAMESPACE. This is MoQ's equivalent of LiveKit telling a client
/// that a track was published, so the first SUBSCRIBE goes out only once the
/// peer's stream exists. Without it, an early SUBSCRIBE can sit at the relay
/// for about a second before failing, which would unfairly inflate MoQ's time.
/// Falls back to plain SUBSCRIBE retries if the relay doesn't support it.
async fn wait_for_namespace(subscriber: &Subscriber, ns: &str, marks: &mut Milestones, t0: u64, wait: Duration) {
    let mut sub = subscriber.clone();
    let res = tokio::time::timeout(wait, async {
        let sn = sub
            .subscribe_namespace(TrackNamespacePrefix::from_utf8_path(ns), SubscribeOptions::Namespace, KeyValuePairs::new())
            .await
            .map_err(|e| anyhow!("subscribe_namespace: {e}"))?;
        loop {
            match sn.next().await {
                Ok(Some(NamespaceEvent::Added(_))) => return Ok::<_, anyhow::Error>(sn),
                Ok(Some(_)) => continue,
                Ok(None) => bail!("namespace stream ended"),
                Err(e) => bail!("namespace stream: {e}"),
            }
        }
    })
    .await;
    match res {
        Ok(Ok(sn)) => {
            marks.mark("peer_published", t0);
            marks.marks.push(("namespace_discovery".into(), 1.0));
            // Keep the namespace subscription open for the rest of the run.
            tokio::spawn(async move {
                let _ = sn.closed().await;
            });
        }
        Ok(Err(e)) => {
            log::warn!("namespace discovery unavailable, falling back to SUBSCRIBE retries: {e:#}");
            marks.marks.push(("namespace_discovery".into(), 0.0));
        }
        Err(_) => {
            log::warn!("namespace discovery timed out, falling back to SUBSCRIBE retries");
            marks.marks.push(("namespace_discovery".into(), 0.0));
        }
    }
}

/// SUBSCRIBE to `ns/video`, retrying until the publisher's namespace exists at
/// the relay, then forwards every object to `sink` in arrival order.
async fn subscribe_video(
    subscriber: Subscriber,
    ns: String,
    sink: stdmpsc::Sender<Obj>,
    marks: &mut Milestones,
    t0: u64,
    deadline_us: u64,
) -> Result<()> {
    subscribe_track(subscriber, ns, "video", sink, marks, t0, deadline_us).await
}

/// SUBSCRIBE to `ns/<track>` (retrying as above) and forward every object to `sink`.
async fn subscribe_track(
    mut subscriber: Subscriber,
    ns: String,
    track: &str,
    sink: stdmpsc::Sender<Obj>,
    marks: &mut Milestones,
    t0: u64,
    deadline_us: u64,
) -> Result<()> {
    let mut attempts = 0u32;
    let reader = loop {
        attempts += 1;
        let (w, r) = serve::Track::new(TrackNamespace::from_utf8_path(&ns), track.to_string()).produce();
        match subscriber.subscribe_open(w).await {
            Ok(sub) => {
                marks.mark(&format!("{track}_subscribe_ok"), t0);
                tokio::spawn(async move {
                    let _ = sub.closed().await;
                });
                break r;
            }
            Err(e) => {
                if bc::now_us() > deadline_us {
                    bail!("subscribe never succeeded after {attempts} attempts: {e}");
                }
                log::debug!("subscribe attempt {attempts} failed: {e}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };
    marks.marks.push((format!("{track}_subscribe_attempts"), attempts as f64));
    let mode = reader.mode().await.context("track mode")?;
    marks.mark(&format!("{track}_first_bytes"), t0);
    match mode {
        TrackReaderMode::Subgroups(mut sgs) => {
            tokio::spawn(async move {
                while let Ok(Some(mut sg)) = sgs.next().await {
                    let sink = sink.clone();
                    let group = sg.group_id;
                    tokio::spawn(async move {
                        let mut index = 0u64;
                        while let Ok(Some(data)) = sg.read_next().await {
                            if sink.send(Obj { group, index, data }).is_err() {
                                return;
                            }
                            index += 1;
                        }
                    });
                }
            });
        }
        TrackReaderMode::Stream(mut st) => {
            tokio::spawn(async move {
                while let Ok(Some(mut g)) = st.next().await {
                    let group = g.info.group_id;
                    let mut index = 0u64;
                    while let Ok(Some(data)) = g.read_next().await {
                        if sink.send(Obj { group, index, data }).is_err() {
                            return;
                        }
                        index += 1;
                    }
                }
            });
        }
        TrackReaderMode::Datagrams(_) => bail!("unexpected datagram mode"),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

struct PeerOutcome {
    first_frame_ms: f64,
    marks: Milestones,
}

#[allow(clippy::too_many_arguments)]
async fn connect_peer(
    ep: quic::Endpoint,
    url: Url,
    addr: SocketAddr,
    my_ns: String,
    their_ns: String,
    gop_ms: u64,
    barrier: Arc<Barrier>,
    t0_cell: Arc<std::sync::OnceLock<u64>>,
    timeout_s: u64,
) -> Result<PeerOutcome> {
    barrier.wait().await;
    let t0 = *t0_cell.get_or_init(bc::now_us);
    let mut marks = Milestones::default();
    let conn = moq_connect(&ep, &url, addr, &mut marks, t0).await?;
    marks.mark("connected", t0);
    start_publishing(conn.publisher, &my_ns, gop_ms)?;
    marks.mark("publishing", t0);

    let (first_tx, first_rx) = oneshot::channel::<u64>();
    let mut first_tx = Some(first_tx);
    let sink = spawn_decoder(move |now, _y, _s, _st| {
        if let Some(tx) = first_tx.take() {
            let _ = tx.send(now);
        }
        false // one frame is all we need
    });
    wait_for_namespace(&conn.subscriber, &their_ns, &mut marks, t0, Duration::from_secs(5)).await;
    let deadline = t0 + timeout_s * 1_000_000;
    // Audio, data and video are subscribed in parallel, as a real client would.
    let first_object = |track: &'static str| {
        let sub = conn.subscriber.clone();
        let ns = their_ns.clone();
        async move {
            let mut m = Milestones::default();
            let (tx, rx) = stdmpsc::channel::<Obj>();
            subscribe_track(sub, ns, track, tx, &mut m, t0, deadline).await?;
            let t = tokio::task::spawn_blocking(move || rx.recv().map(|_| bc::now_us()))
                .await?
                .map_err(|_| anyhow!("{track} track ended before any object"))?;
            Ok::<_, anyhow::Error>((m, t))
        }
    };
    let mut vmarks = Milestones::default();
    let (audio, data, video) = tokio::join!(
        first_object("audio"),
        first_object("data"),
        subscribe_video(conn.subscriber.clone(), their_ns.clone(), sink, &mut vmarks, t0, deadline),
    );
    let ms = |t: u64| t.saturating_sub(t0) as f64 / 1000.0;
    let (am, at) = audio?;
    let (dm, dt) = data?;
    video?;
    let done = first_rx.await.map_err(|_| anyhow!("decoder exited without a frame"))?;
    marks.marks.extend(am.marks);
    marks.marks.extend(dm.marks);
    marks.marks.extend(vmarks.marks);
    marks.marks.push(("first_audio".into(), ms(at)));
    marks.marks.push(("first_data".into(), ms(dt)));
    marks.marks.push(("first_video".into(), ms(done)));
    marks.marks.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
    Ok(PeerOutcome { first_frame_ms: ms(done), marks })
}

async fn run_connect(cli: &Cli, timeout_s: u64) -> ConnectResult {
    let run_id = bc::run_id();
    let mut res = ConnectResult::new("moq", cli.variant.clone(), run_id.clone());
    // Setup excluded from t0 (mirrors LiveKit pre-warming its runtime and tokens):
    // endpoints created and DNS resolved up front.
    let prep = async {
        let addr = resolve(&cli.url).await?;
        Ok::<_, anyhow::Error>((new_endpoint(addr)?, new_endpoint(addr)?, addr))
    };
    let (ep_a, ep_b, addr) = match prep.await {
        Ok(x) => x,
        Err(e) => {
            res.error = Some(format!("prep: {e:#}"));
            return res;
        }
    };
    let ns_a = format!("warpbench/{run_id}/a");
    let ns_b = format!("warpbench/{run_id}/b");
    let barrier = Arc::new(Barrier::new(2));
    let t0 = Arc::new(std::sync::OnceLock::new());
    let a = connect_peer(
        ep_a, cli.url.clone(), addr, ns_a.clone(), ns_b.clone(), cli.gop_ms, barrier.clone(), t0.clone(), timeout_s,
    );
    let b = connect_peer(
        ep_b, cli.url.clone(), addr, ns_b, ns_a, cli.gop_ms, barrier, t0, timeout_s,
    );
    // Both peers run concurrently on this task (encode/decode are on their own threads).
    match tokio::time::timeout(Duration::from_secs(timeout_s), async { tokio::join!(a, b) }).await {
        Ok((Ok(a), Ok(b))) => {
            res.ok = true;
            let _ = (a.first_frame_ms, b.first_frame_ms);
            res.a_marks = a.marks.marks;
            res.b_marks = b.marks.marks;
            res.finish();
        }
        Ok((ra, rb)) => {
            res.error = Some(format!(
                "a: {:?} / b: {:?}",
                ra.err().map(|e| format!("{e:#}")),
                rb.err().map(|e| format!("{e:#}"))
            ))
        }
        Err(_) => res.error = Some(format!("timeout after {timeout_s}s")),
    }
    res
}

async fn run_latency(cli: &Cli, duration_s: u64, warmup_s: u64) -> Result<bc::LatencyResult> {
    let run_id = bc::run_id();
    let ns = format!("warpbench/{run_id}/pub");
    let addr = resolve(&cli.url).await?;
    let (ep_p, ep_s) = (new_endpoint(addr)?, new_endpoint(addr)?);
    let mut m = Milestones::default();
    let t0 = bc::now_us();
    let pubc = moq_connect(&ep_p, &cli.url, addr, &mut m, t0).await?;
    start_publishing(pubc.publisher, &ns, cli.gop_ms)?;
    let subc = moq_connect(&ep_s, &cli.url, addr, &mut m, t0).await?;

    let warm_end = bc::now_us() + warmup_s * 1_000_000;
    let end = warm_end + duration_s * 1_000_000;
    let (done_tx, done_rx) = oneshot::channel::<(Vec<f64>, usize, RxStats)>();
    let mut done_tx = Some(done_tx);
    let (mut samples, mut unreadable) = (Vec::new(), 0usize);
    let sink = spawn_decoder(move |now, y, stride, stats| {
        if now >= end {
            if let Some(tx) = done_tx.take() {
                let _ = tx.send((std::mem::take(&mut samples), unreadable, stats));
            }
            return false;
        }
        if now >= warm_end {
            match bc::read_timestamp(y, stride) {
                Some(ts) if ts <= now => samples.push((now - ts) as f64 / 1000.0),
                _ => unreadable += 1,
            }
        }
        true
    });
    wait_for_namespace(&subc.subscriber, &ns, &mut m, t0, Duration::from_secs(5)).await;
    subscribe_video(subc.subscriber, ns, sink, &mut m, t0, t0 + 20_000_000).await?;
    let (samples, unreadable, stats) = tokio::time::timeout(
        Duration::from_secs(warmup_s + duration_s + 20),
        done_rx,
    )
    .await
    .map_err(|_| anyhow!("latency run timed out"))?
    .map_err(|_| anyhow!("decoder exited early"))?;
    let mut r = bc::latency_result("moq", cli.variant.clone(), run_id, samples, unreadable);
    r.skip_events = Some(stats.skip_events);
    r.dropped_frames = Some(stats.dropped_objects);
    Ok(r)
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).format_timestamp_micros().init();
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Connect { timeout_s } => bc::emit(&run_connect(&cli, timeout_s).await),
        Cmd::Latency { duration_s, warmup_s } => match run_latency(&cli, duration_s, warmup_s).await {
            Ok(r) => bc::emit(&r),
            Err(e) => {
                let mut r = bc::latency_result("moq", cli.variant.clone(), bc::run_id(), vec![], 0);
                r.error = Some(format!("{e:#}"));
                bc::emit(&r);
            }
        },
    }
    // Encoder/decoder threads don't need a graceful shutdown.
    std::process::exit(0);
}
