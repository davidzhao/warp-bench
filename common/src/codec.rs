//! Shared H.264 capture/encode and decode pipeline (OpenH264), used by the
//! MoQ and WebSocket harnesses so both send identical media and play it back
//! with the same receiver policy. (LiveKit uses libwebrtc's own pipeline.)

use std::{sync::mpsc as stdmpsc, time::Duration};

use bytes::Bytes;
use openh264::{
    decoder::Decoder,
    encoder::{BitRate, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType},
    formats::{YUVBuffer, YUVSource},
    OpenH264API,
};
use tokio::sync::mpsc;

use crate as bc;

pub struct EncodedFrame {
    pub idr: bool,
    pub data: Bytes,
}

/// Captures + encodes frames at FPS on a dedicated thread.
pub fn spawn_encoder(gop_ms: u64) -> mpsc::UnboundedReceiver<EncodedFrame> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let cfg = EncoderConfig::new()
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(bc::BITRATE_BPS))
            .max_frame_rate(FrameRate::from_hz(bc::FPS as f32))
            // libwebrtc enables frame dropping for OpenH264 too (rate control needs it).
            .skip_frames(true);
        let mut enc = Encoder::with_api_config(OpenH264API::from_source(), cfg).expect("encoder");
        let (w, h) = (bc::WIDTH as usize, bc::HEIGHT as usize);
        let frame_dur = Duration::from_micros(1_000_000 / bc::FPS as u64);
        let gop_frames = ((gop_ms * bc::FPS as u64) / 1000).max(1);
        let start = std::time::Instant::now();
        let mut n = 0u64;
        loop {
            let mut yuv = vec![0u8; w * h * 3 / 2];
            let (y, uv) = yuv.split_at_mut(w * h);
            let (u, v) = uv.split_at_mut(w * h / 4);
            let ts = bc::now_us();
            bc::fill_frame(y, w, u, w / 2, v, w / 2, n, ts);
            let idr = n % gop_frames == 0;
            if idr {
                enc.force_intra_frame();
            }
            let buf = YUVBuffer::from_vec(yuv, w, h);
            let bs = match enc.encode(&buf) {
                Ok(b) => b.to_vec(),
                Err(e) => {
                    log::warn!("encode error: {e}");
                    vec![]
                }
            };
            if !bs.is_empty() && tx.send(EncodedFrame { idr, data: Bytes::from(bs) }).is_err() {
                return; // receiver gone
            }
            n += 1;
            let next = start + frame_dur * n as u32;
            if let Some(d) = next.checked_duration_since(std::time::Instant::now()) {
                std::thread::sleep(d);
            }
        }
    });
    rx
}

/// One received MoQ object, tagged with its position in the track.
pub struct Obj {
    pub group: u64,
    pub index: u64,
    pub data: Bytes,
}

/// Counters for the receiver's skip-ahead policy (reported in results).
#[derive(Default, Clone, Copy)]
pub struct RxStats {
    /// times playback jumped ahead to a newer group, dropping queued frames
    pub skip_events: u64,
    /// frames received but never decoded/shown (stale)
    pub dropped_objects: u64,
}

/// Decodes objects on a dedicated thread. Calls `on_frame(decode_done_us, y, stride, stats)`.
///
/// Receiver policy, matching what MoQ players do to bound latency:
///   * Objects are decoded strictly in order within a group (P-frames depend
///     on earlier frames), and only for the group currently being played.
///   * Objects from older groups that arrive late are dropped (stale).
///   * Skip ahead: whenever a newer group's first object (its IDR) is already
///     waiting, everything queued before it is dropped and playback jumps to
///     it. A stall (e.g. QUIC retransmit head-of-line blocking) therefore
///     costs at most one GOP instead of accumulating.
pub fn spawn_decoder<F>(mut on_frame: F) -> stdmpsc::Sender<Obj>
where
    F: FnMut(u64, &[u8], usize, RxStats) -> bool + Send + 'static,
{
    let (tx, rx) = stdmpsc::channel::<Obj>();
    std::thread::spawn(move || {
        let mut dec = Decoder::new().expect("decoder");
        let mut current: Option<u64> = None;
        let mut stats = RxStats::default();
        let mut queue: std::collections::VecDeque<Obj> = std::collections::VecDeque::new();
        loop {
            if queue.is_empty() {
                match rx.recv() {
                    Ok(o) => queue.push_back(o),
                    Err(_) => return,
                }
            }
            while let Ok(o) = rx.try_recv() {
                queue.push_back(o);
            }
            // Jump to the newest group start that's already queued, if any.
            let newest_start = queue
                .iter()
                .enumerate()
                .filter(|(_, o)| o.index == 0 && current.map_or(true, |c| o.group > c))
                .max_by_key(|(_, o)| o.group)
                .map(|(i, o)| (i, o.group));
            if let Some((i, g)) = newest_start {
                if i > 0 {
                    // Frames queued ahead of the newer IDR are stale: never shown.
                    stats.dropped_objects += queue.drain(..i).count() as u64;
                    stats.skip_events += 1;
                }
                current = Some(g);
            }
            let Some(o) = queue.pop_front() else { continue };
            match current {
                None => current = Some(o.group), // joined mid-stream; decode errors until an IDR
                Some(c) if o.group != c => {
                    stats.dropped_objects += 1; // stale (older) or newer-but-not-at-start
                    continue;
                }
                _ => {}
            }
            match dec.decode(&o.data) {
                Ok(Some(yuv)) => {
                    let now = bc::now_us();
                    let (sy, _, _) = yuv.strides();
                    if !on_frame(now, yuv.y(), sy, stats) {
                        return;
                    }
                }
                Ok(None) => {}
                Err(e) => log::debug!("decode error (waiting for IDR?): {e}"),
            }
        }
    });
    tx
}
