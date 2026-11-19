//! WebSocket baseline: media frames over a plain WebSocket (wss://) through a
//! minimal relay. This is the "just use WebSockets" architecture: TCP + TLS +
//! HTTP upgrade to connect, reliable in-order delivery, no media awareness.
//!
//! Same media as the MoQ harness (OpenH264, 720p30, 1.5 Mbps, IDR every
//! --gop-ms) and the same receiver policy (render-on-decode, skip ahead to the
//! newest keyframe group when behind).
//!
//! Wire format, one binary WebSocket message per encoded frame:
//!   [flags u8] [group u32 BE] [index u32 BE] [payload]
//! flags: bit0 = keyframe, bit1 = audio packet, bit2 = data message.
//! Audio and data are small packets sent every 20 ms (see bench_common).
//!
//! The relay forwards every frame to the other peers in the same room, and
//! replays each publisher's latest keyframe group to anyone who joins late
//! (the same thing a MoQ relay does with its latest group).

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{anyhow, Context, Result};
use bench_common::{
    self as bc,
    codec::{spawn_decoder, spawn_encoder, Obj, RxStats},
    ConnectResult, Milestones,
};
use bytes::Bytes;
use clap::{Parser, Subcommand};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot, Barrier, Mutex},
};
use tokio_tungstenite::{
    accept_hdr_async, client_async,
    tungstenite::{
        handshake::server::{ErrorResponse, Request, Response},
        Message,
    },
};
use url::Url;

#[derive(Parser)]
struct Cli {
    /// Relay URL, e.g. wss://warp-bench-relay.fly.dev (ws:// for local tests)
    #[arg(long, env = "WS_URL")]
    url: Option<Url>,
    #[arg(long, default_value = "websocket")]
    variant: String,
    /// Keyframe interval in ms (keep equal to the MoQ harness).
    #[arg(long, default_value_t = 2000)]
    gop_ms: u64,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the relay server.
    Relay {
        #[arg(long, env = "LISTEN", default_value = "0.0.0.0:8080")]
        listen: SocketAddr,
    },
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

const HDR: usize = 9;
const F_KEY: u8 = 1;
const F_AUDIO: u8 = 2;
const F_DATA: u8 = 4;

fn small_msg(flag: u8, seq: u64) -> Message {
    let mut v = Vec::with_capacity(HDR + bc::AUDIO_PACKET_BYTES);
    v.push(flag);
    v.extend_from_slice(&(seq as u32).to_be_bytes());
    v.extend_from_slice(&0u32.to_be_bytes());
    v.extend_from_slice(&bc::small_packet(seq, bc::AUDIO_PACKET_BYTES));
    Message::Binary(v)
}

fn encode_msg(idr: bool, group: u32, index: u32, data: &[u8]) -> Message {
    let mut v = Vec::with_capacity(HDR + data.len());
    v.push(idr as u8);
    v.extend_from_slice(&group.to_be_bytes());
    v.extend_from_slice(&index.to_be_bytes());
    v.extend_from_slice(data);
    Message::Binary(v)
}

fn decode_msg(v: Vec<u8>) -> Option<Obj> {
    if v.len() < HDR {
        return None;
    }
    let group = u32::from_be_bytes(v[1..5].try_into().unwrap()) as u64;
    let index = u32::from_be_bytes(v[5..9].try_into().unwrap()) as u64;
    Some(Obj { group, index, data: Bytes::from(v[HDR..].to_vec()) })
}

// ---------------------------------------------------------------------------
// Relay
// ---------------------------------------------------------------------------

struct Peer {
    tx: mpsc::UnboundedSender<Message>,
    /// this peer's latest keyframe group, replayed to late joiners
    gop: Vec<Message>,
}

type Rooms = Arc<Mutex<HashMap<String, HashMap<u64, Peer>>>>;

async fn relay(listen: SocketAddr) -> Result<()> {
    let listener = TcpListener::bind(listen).await?;
    log::warn!("relay listening on {listen}");
    let rooms: Rooms = Default::default();
    let ids = Arc::new(AtomicU64::new(1));
    loop {
        let (sock, _) = listener.accept().await?;
        let _ = sock.set_nodelay(true);
        let rooms = rooms.clone();
        let id = ids.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(async move {
            if let Err(e) = relay_conn(sock, rooms, id).await {
                log::debug!("conn {id}: {e:#}");
            }
        });
    }
}

async fn relay_conn(sock: TcpStream, rooms: Rooms, id: u64) -> Result<()> {
    let path = Arc::new(std::sync::Mutex::new(String::new()));
    let p2 = path.clone();
    let ws = accept_hdr_async(sock, move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        *p2.lock().unwrap() = req.uri().path().to_string();
        Ok(resp)
    })
    .await?;
    let room = path.lock().unwrap().clone();
    if room.len() <= 1 {
        // health check or bad path
        return Ok(());
    }
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    {
        let mut r = rooms.lock().await;
        let peers = r.entry(room.clone()).or_default();
        for p in peers.values() {
            for m in &p.gop {
                let _ = tx.send(m.clone());
            }
        }
        peers.insert(id, Peer { tx: tx.clone(), gop: vec![] });
    }
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if sink.send(m).await.is_err() {
                break;
            }
        }
    });
    while let Some(msg) = stream.next().await {
        match msg? {
            Message::Binary(v) => {
                let flags = v.first().copied().unwrap_or(0);
                let idr = flags & F_KEY != 0;
                let is_video = flags & (F_AUDIO | F_DATA) == 0;
                let m = Message::Binary(v);
                let mut r = rooms.lock().await;
                if let Some(peers) = r.get_mut(&room) {
                    if let Some(me) = peers.get_mut(&id).filter(|_| is_video) {
                        if idr {
                            me.gop.clear();
                        }
                        if me.gop.len() < 600 {
                            me.gop.push(m.clone());
                        }
                    }
                    for (pid, p) in peers.iter() {
                        if *pid != id {
                            let _ = p.tx.send(m.clone());
                        }
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    {
        let mut r = rooms.lock().await;
        if let Some(peers) = r.get_mut(&room) {
            peers.remove(&id);
            if peers.is_empty() {
                r.remove(&room);
            }
        }
    }
    writer.abort();
    Ok(())
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

fn tls_connector() -> tokio_rustls::TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    tokio_rustls::TlsConnector::from(Arc::new(cfg))
}

async fn resolve(url: &Url) -> Result<SocketAddr> {
    let host = url.host_str().ok_or_else(|| anyhow!("no host"))?;
    let port = url.port_or_known_default().unwrap_or(443);
    tokio::net::lookup_host((host, port)).await?.next().ok_or_else(|| anyhow!("dns: no address for {host}"))
}

type Ws = tokio_tungstenite::WebSocketStream<Box<dyn Io>>;

/// TCP, then TLS (wss), then the HTTP upgrade. Each phase is a milestone.
async fn ws_connect(base: &Url, addr: SocketAddr, room: &str, marks: &mut Milestones, t0: u64) -> Result<Ws> {
    let tcp = TcpStream::connect(addr).await.context("tcp connect")?;
    tcp.set_nodelay(true)?;
    marks.mark("tcp_connected", t0);
    let io: Box<dyn Io> = if base.scheme() == "wss" || base.scheme() == "https" {
        let host = base.host_str().ok_or_else(|| anyhow!("no host"))?.to_string();
        let name = rustls::pki_types::ServerName::try_from(host)?;
        let tls = tls_connector().connect(name, tcp).await.context("tls")?;
        marks.mark("tls_connected", t0);
        Box::new(tls)
    } else {
        Box::new(tcp)
    };
    let mut url = base.clone();
    url.set_path(room);
    // The WebSocket client only accepts ws:// and wss://.
    let scheme = match base.scheme() {
        "https" | "wss" => "wss",
        _ => "ws",
    };
    url.set_scheme(scheme).map_err(|_| anyhow!("bad url scheme"))?;
    let (ws, _) = client_async(url.as_str(), io).await.context("websocket upgrade")?;
    marks.mark("ws_connected", t0);
    Ok(ws)
}

/// Sends video (encoded frames), audio and data on the socket until it closes.
fn start_publishing(mut sink: futures_util::stream::SplitSink<Ws, Message>, gop_ms: u64) {
    let (out, mut out_rx) = mpsc::unbounded_channel::<Message>();
    tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if sink.send(m).await.is_err() {
                return;
            }
        }
    });
    for (flag, interval) in [(F_AUDIO, bc::AUDIO_FRAME_MS), (F_DATA, bc::DATA_INTERVAL_MS)] {
        let out = out.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(interval));
            let mut seq = 0u64;
            loop {
                tick.tick().await;
                if out.send(small_msg(flag, seq)).is_err() {
                    return;
                }
                seq += 1;
            }
        });
    }
    let mut frames = spawn_encoder(gop_ms);
    tokio::spawn(async move {
        let (mut group, mut index) = (0u32, 0u32);
        let mut first = true;
        while let Some(f) = frames.recv().await {
            if f.idr && !first {
                group += 1;
                index = 0;
            }
            first = false;
            if out.send(encode_msg(f.idr, group, index, &f.data)).is_err() {
                return;
            }
            index += 1;
        }
    });
}

/// Arrival times of the first audio packet, data message and video bytes.
#[derive(Default)]
struct FirstArrivals {
    audio: Option<oneshot::Sender<u64>>,
    data: Option<oneshot::Sender<u64>>,
    video: Option<oneshot::Sender<u64>>,
}

/// Forwards every received video frame to the decoder, in arrival order, and
/// reports when the first audio, data and video messages arrive.
fn start_receiving(mut stream: futures_util::stream::SplitStream<Ws>, sink: std::sync::mpsc::Sender<Obj>, mut first: FirstArrivals) {
    tokio::spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            if let Message::Binary(v) = msg {
                let flags = v.first().copied().unwrap_or(0);
                let slot = if flags & F_AUDIO != 0 {
                    &mut first.audio
                } else if flags & F_DATA != 0 {
                    &mut first.data
                } else {
                    &mut first.video
                };
                if let Some(tx) = slot.take() {
                    let _ = tx.send(bc::now_us());
                }
                if flags & (F_AUDIO | F_DATA) != 0 {
                    continue;
                }
                if let Some(o) = decode_msg(v) {
                    if sink.send(o).is_err() {
                        return;
                    }
                }
            }
        }
    });
}

struct PeerOutcome {
    first_frame_ms: f64,
    marks: Milestones,
}

async fn connect_peer(
    url: Url,
    addr: SocketAddr,
    room: String,
    gop_ms: u64,
    barrier: Arc<Barrier>,
    t0_cell: Arc<std::sync::OnceLock<u64>>,
) -> Result<PeerOutcome> {
    barrier.wait().await;
    let t0 = *t0_cell.get_or_init(bc::now_us);
    let mut marks = Milestones::default();
    let ws = ws_connect(&url, addr, &room, &mut marks, t0).await?;
    marks.mark("connected", t0);
    let (sink, stream) = ws.split();
    start_publishing(sink, gop_ms);
    let (first_tx, first_rx) = oneshot::channel::<u64>();
    let mut first_tx = Some(first_tx);
    let dec = spawn_decoder(move |now, _y, _s, _st| {
        if let Some(tx) = first_tx.take() {
            let _ = tx.send(now);
        }
        false
    });
    let (a_tx, a_rx) = oneshot::channel::<u64>();
    let (d_tx, d_rx) = oneshot::channel::<u64>();
    let (v_tx, v_rx) = oneshot::channel::<u64>();
    start_receiving(stream, dec, FirstArrivals { audio: Some(a_tx), data: Some(d_tx), video: Some(v_tx) });
    let ms = |t: u64| t.saturating_sub(t0) as f64 / 1000.0;
    let (a, d, v, done) = tokio::join!(a_rx, d_rx, v_rx, first_rx);
    marks.marks.push(("first_audio".into(), ms(a.map_err(|_| anyhow!("no audio from peer"))?)));
    marks.marks.push(("first_data".into(), ms(d.map_err(|_| anyhow!("no data from peer"))?)));
    if let Ok(t) = v {
        marks.marks.push(("video_first_bytes".into(), ms(t)));
    }
    let done = done.map_err(|_| anyhow!("decoder exited without a frame"))?;
    marks.marks.push(("first_video".into(), ms(done)));
    marks.marks.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
    Ok(PeerOutcome { first_frame_ms: ms(done), marks })
}

async fn run_connect(cli: &Cli, url: &Url, timeout_s: u64) -> ConnectResult {
    let run_id = bc::run_id();
    let mut res = ConnectResult::new("websocket", cli.variant.clone(), run_id.clone());
    // DNS resolved before t0 (same as the other stacks).
    let addr = match resolve(url).await {
        Ok(a) => a,
        Err(e) => {
            res.error = Some(format!("prep: {e:#}"));
            return res;
        }
    };
    let room = format!("/warpbench-{run_id}");
    let barrier = Arc::new(Barrier::new(2));
    let t0 = Arc::new(std::sync::OnceLock::new());
    let a = connect_peer(url.clone(), addr, room.clone(), cli.gop_ms, barrier.clone(), t0.clone());
    let b = connect_peer(url.clone(), addr, room, cli.gop_ms, barrier, t0);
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

async fn run_latency(cli: &Cli, url: &Url, duration_s: u64, warmup_s: u64) -> Result<bc::LatencyResult> {
    let run_id = bc::run_id();
    let room = format!("/warpbench-l-{run_id}");
    let addr = resolve(url).await?;
    let mut m = Milestones::default();
    let t0 = bc::now_us();
    let pubws = ws_connect(url, addr, &room, &mut m, t0).await?;
    let (pub_sink, _pub_stream) = pubws.split();
    start_publishing(pub_sink, cli.gop_ms);
    let subws = ws_connect(url, addr, &room, &mut m, t0).await?;
    let (_sub_sink, sub_stream) = subws.split();

    let warm_end = bc::now_us() + warmup_s * 1_000_000;
    let end = warm_end + duration_s * 1_000_000;
    let (done_tx, done_rx) = oneshot::channel::<(Vec<f64>, usize, RxStats)>();
    let mut done_tx = Some(done_tx);
    let (mut samples, mut unreadable) = (Vec::new(), 0usize);
    let dec = spawn_decoder(move |now, y, stride, stats| {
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
    start_receiving(sub_stream, dec, FirstArrivals::default());
    let (samples, unreadable, stats) = tokio::time::timeout(Duration::from_secs(warmup_s + duration_s + 20), done_rx)
        .await
        .map_err(|_| anyhow!("latency run timed out"))?
        .map_err(|_| anyhow!("decoder exited early"))?;
    let mut r = bc::latency_result("websocket", cli.variant.clone(), run_id, samples, unreadable);
    r.skip_events = Some(stats.skip_events);
    r.dropped_frames = Some(stats.dropped_objects);
    Ok(r)
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).format_timestamp_micros().init();
    // Both ring and aws-lc-rs end up enabled across the workspace, so rustls
    // can't pick a crypto provider on its own. Pick one explicitly.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    match &cli.cmd {
        Cmd::Relay { listen } => return relay(*listen).await,
        Cmd::Connect { timeout_s } => {
            let url = cli.url.clone().ok_or_else(|| anyhow!("--url / WS_URL required"))?;
            bc::emit(&run_connect(&cli, &url, *timeout_s).await)
        }
        Cmd::Latency { duration_s, warmup_s } => {
            let url = cli.url.clone().ok_or_else(|| anyhow!("--url / WS_URL required"))?;
            match run_latency(&cli, &url, *duration_s, *warmup_s).await {
                Ok(r) => bc::emit(&r),
                Err(e) => {
                    let mut r = bc::latency_result("websocket", cli.variant.clone(), bc::run_id(), vec![], 0);
                    r.error = Some(format!("{e:#}"));
                    bc::emit(&r);
                }
            }
        }
    }
    std::process::exit(0);
}
