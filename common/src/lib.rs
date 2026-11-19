//! Shared pieces used by both the LiveKit and MoQ harnesses so the two stacks
//! see identical video content, identical timestamps and identical reporting.

#[cfg(feature = "codec")]
pub mod codec;

use serde::Serialize;
use std::time::{SystemTime, UNIX_EPOCH};

pub const WIDTH: u32 = 1280;
pub const HEIGHT: u32 = 720;
pub const FPS: u32 = 30;
pub const BITRATE_BPS: u32 = 1_500_000;

/// Audio: one packet (or one 20 ms frame) every AUDIO_FRAME_MS.
pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_FRAME_MS: u64 = 20;
/// Size of a synthetic audio packet on MoQ/WebSocket, about one 20 ms Opus
/// frame at 32 kbps. Only arrival time matters for "first audio".
pub const AUDIO_PACKET_BYTES: usize = 80;
/// Data messages are sent on the same 20 ms cadence until the peer gets one.
pub const DATA_INTERVAL_MS: u64 = 20;

/// Synthetic audio/data payload: [seq u64 LE][send time us u64 LE][padding].
pub fn small_packet(seq: u64, len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len.max(16));
    v.extend_from_slice(&seq.to_le_bytes());
    v.extend_from_slice(&now_us().to_le_bytes());
    v.resize(len.max(16), 0x55);
    v
}

/// 10 ms of a 440 Hz tone at 48 kHz mono, starting at sample `offset`.
/// Amplitude is about -20 dBFS: easy to detect, not loud.
pub fn tone_10ms(offset: u64) -> Vec<i16> {
    let n = (AUDIO_RATE / 100) as u64;
    (0..n)
        .map(|i| {
            let t = (offset + i) as f64 / AUDIO_RATE as f64;
            (3000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16
        })
        .collect()
}

/// Threshold for "this decoded audio frame has our tone in it".
pub const AUDIO_DETECT_PEAK: i16 = 500;

/// Wall-clock microseconds since the Unix epoch.
pub fn now_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros() as u64
}

// ---------------------------------------------------------------------------
// Burned-in timestamp
//
// 64 bits are drawn into the luma plane as a 16x4 grid of 32x32 px blocks in
// the top-left corner: 56 bits of capture time (µs since epoch) + an 8-bit
// checksum. Blocks are near-black/near-white so they survive lossy H.264
// encoding; we sample the inner 16x16 of each block when reading.
// This is stack-agnostic: the exact same pixels go through libwebrtc and
// through the MoQ client's encoder.
// ---------------------------------------------------------------------------

const BLOCK: usize = 32;
const COLS: usize = 16;
const ORIGIN_X: usize = 32;
const ORIGIN_Y: usize = 32;

fn checksum(v: u64) -> u8 {
    let b = v.to_le_bytes();
    b[..7].iter().fold(0x5Au8, |acc, x| acc.rotate_left(1) ^ x)
}

pub fn burn_timestamp(y: &mut [u8], stride: usize, ts_us: u64) {
    let v = (ts_us & ((1u64 << 56) - 1)) | ((checksum(ts_us) as u64) << 56);
    for bit in 0..64 {
        let on = (v >> bit) & 1 == 1;
        let (c, r) = (bit % COLS, bit / COLS);
        let x0 = ORIGIN_X + c * BLOCK;
        let y0 = ORIGIN_Y + r * BLOCK;
        let val = if on { 235 } else { 16 };
        for yy in y0..y0 + BLOCK {
            let row = &mut y[yy * stride + x0..yy * stride + x0 + BLOCK];
            row.fill(val);
        }
    }
}

/// Returns the capture timestamp if the code is readable and the checksum matches.
pub fn read_timestamp(y: &[u8], stride: usize) -> Option<u64> {
    read_timestamp_scaled(y, stride, WIDTH as usize)
}

/// Same as [`read_timestamp`] for a frame the sender's encoder scaled down
/// (WebRTC lowers resolution when bandwidth or quality calls for it).
/// `width` is the decoded frame's width; the code scales with it.
pub fn read_timestamp_scaled(y: &[u8], stride: usize, width: usize) -> Option<u64> {
    let scale = width as f64 / WIDTH as f64;
    let px = |v: usize| (v as f64 * scale).round() as usize;
    let half = px(BLOCK / 2).max(1);
    let mut v = 0u64;
    for bit in 0..64 {
        let (c, r) = (bit % COLS, bit / COLS);
        let x0 = px(ORIGIN_X + c * BLOCK + BLOCK / 4);
        let y0 = px(ORIGIN_Y + r * BLOCK + BLOCK / 4);
        let mut sum = 0u32;
        for yy in y0..y0 + half {
            for xx in x0..x0 + half {
                sum += *y.get(yy * stride + xx)? as u32;
            }
        }
        let avg = sum / (half * half) as u32;
        if avg > 125 {
            v |= 1 << bit;
        }
    }
    let ts = v & ((1u64 << 56) - 1);
    if (v >> 56) as u8 == checksum(ts) {
        Some(ts)
    } else {
        None
    }
}

/// Fills an I420 frame with moving content (so the encoder does real work,
/// similar to a camera) and burns the timestamp in. Planes are passed
/// separately so this works with both libwebrtc's I420Buffer and a flat Vec.
#[allow(clippy::too_many_arguments)]
pub fn fill_frame(
    y: &mut [u8],
    stride_y: usize,
    u: &mut [u8],
    stride_u: usize,
    v: &mut [u8],
    stride_v: usize,
    frame_no: u64,
    ts_us: u64,
) {
    let (w, h) = (WIDTH as usize, HEIGHT as usize);
    let shift = (frame_no * 4) as usize;
    for row in 0..h {
        let line = &mut y[row * stride_y..row * stride_y + w];
        for (col, px) in line.iter_mut().enumerate() {
            // diagonal moving gradient + some texture
            let g = ((col + row + shift) & 0xff) as u8;
            let t = (((col ^ row) >> 3) as u8 & 0x0f) << 1;
            *px = 40u8.saturating_add(g / 2).saturating_add(t);
        }
    }
    let (cw, ch) = (w / 2, h / 2);
    for row in 0..ch {
        for col in 0..cw {
            u[row * stride_u + col] = (128 + ((col + shift) & 0x1f)) as u8;
            v[row * stride_v + col] = (128 + ((row + shift) & 0x1f)) as u8;
        }
    }
    burn_timestamp(y, stride_y, ts_us);
}

// ---------------------------------------------------------------------------
// Reporting: one JSON object per line on stdout.
// ---------------------------------------------------------------------------

#[derive(Serialize, Default, Clone, Debug)]
pub struct Milestones {
    /// (name, µs since t0)
    pub marks: Vec<(String, f64)>,
}

impl Milestones {
    pub fn mark(&mut self, name: &str, t0_us: u64) {
        self.marks.push((name.to_string(), (now_us() - t0_us) as f64 / 1000.0));
    }
}

/// Milestone names shared by every stack, so analyze.py can compare them:
///   connected     media transport ready (LiveKit: room connected; MoQ: setup
///                 done; WebSocket: upgrade done)
///   first_audio   first audio from the other peer
///   first_data    first data message from the other peer
///   first_video   first video frame from the other peer, decoded
pub const HEADLINE_MARKS: [&str; 4] = ["connected", "first_audio", "first_data", "first_video"];

fn mark_of(marks: &[(String, f64)], name: &str) -> Option<f64> {
    marks.iter().find(|(n, _)| n == name).map(|(_, v)| *v)
}

#[derive(Serialize, Default)]
pub struct ConnectResult {
    pub test: &'static str, // "connect"
    /// network profile label (NET_PROFILE env), e.g. clean / mobile / bad
    pub profile: String,
    pub stack: &'static str,
    pub variant: String,
    pub run_id: String,
    pub ok: bool,
    pub error: Option<String>,
    /// ms from t0 until A decoded B's first frame
    pub a_first_frame_ms: Option<f64>,
    pub b_first_frame_ms: Option<f64>,
    /// max(a, b): both sides see each other's video
    pub both_ms: Option<f64>,
    /// Slower of the two peers for each headline milestone.
    pub both_connected_ms: Option<f64>,
    pub both_audio_ms: Option<f64>,
    pub both_data_ms: Option<f64>,
    pub both_video_ms: Option<f64>,
    pub a_marks: Vec<(String, f64)>,
    pub b_marks: Vec<(String, f64)>,
    pub ts_unix_ms: u64,
    /// Non-timing facts about the run, e.g. the negotiated DTLS version.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub info: Vec<(String, String)>,
}

impl ConnectResult {
    pub fn new(stack: &'static str, variant: String, run_id: String) -> Self {
        Self {
            test: "connect",
            profile: profile(),
            stack,
            variant,
            run_id,
            ts_unix_ms: now_us() / 1000,
            ..Default::default()
        }
    }

    /// Fills the both_* fields from the two peers' milestones.
    pub fn finish(&mut self) {
        let both = |n: &str| match (mark_of(&self.a_marks, n), mark_of(&self.b_marks, n)) {
            (Some(a), Some(b)) => Some(a.max(b)),
            _ => None,
        };
        self.both_connected_ms = both("connected");
        self.both_audio_ms = both("first_audio");
        self.both_data_ms = both("first_data");
        self.both_video_ms = both("first_video");
        self.a_first_frame_ms = mark_of(&self.a_marks, "first_video");
        self.b_first_frame_ms = mark_of(&self.b_marks, "first_video");
        self.both_ms = self.both_video_ms;
    }
}

#[derive(Serialize)]
pub struct LatencyResult {
    pub test: &'static str, // "latency"
    pub stack: &'static str,
    pub variant: String,
    pub run_id: String,
    pub ok: bool,
    pub error: Option<String>,
    pub frames: usize,
    pub unreadable_frames: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub mean_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
    /// raw per-frame glass-to-glass samples in ms (for CDFs)
    pub samples_ms: Vec<f64>,
    pub ts_unix_ms: u64,
    /// MoQ receiver only: times playback skipped ahead to a newer group
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_events: Option<u64>,
    /// MoQ receiver only: frames received but dropped as stale
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_frames: Option<u64>,
    /// network profile label (NET_PROFILE), filled by the harness
    pub profile: String,
}

pub fn emit<T: Serialize>(r: &T) {
    println!("{}", serde_json::to_string(r).unwrap());
}

pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

pub fn latency_result(
    stack: &'static str,
    variant: String,
    run_id: String,
    mut samples: Vec<f64>,
    unreadable: usize,
) -> LatencyResult {
    let raw = samples.clone();
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = samples.len();
    LatencyResult {
        test: "latency",
        stack,
        variant,
        run_id,
        ok: n > 0,
        error: if n == 0 { Some("no readable frames".into()) } else { None },
        frames: n,
        unreadable_frames: unreadable,
        p50_ms: percentile(&samples, 50.0),
        p95_ms: percentile(&samples, 95.0),
        p99_ms: percentile(&samples, 99.0),
        mean_ms: if n > 0 { samples.iter().sum::<f64>() / n as f64 } else { f64::NAN },
        min_ms: samples.first().copied().unwrap_or(f64::NAN),
        max_ms: samples.last().copied().unwrap_or(f64::NAN),
        samples_ms: raw,
        ts_unix_ms: now_us() / 1000,
        skip_events: None,
        dropped_frames: None,
        profile: profile(),
    }
}

/// Network profile label for this run, from NET_PROFILE (default "clean").
pub fn profile() -> String {
    std::env::var("NET_PROFILE").unwrap_or_else(|_| "clean".into())
}

pub fn run_id() -> String {
    format!("{:x}", now_us())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_clean() {
        let (w, h) = (WIDTH as usize, HEIGHT as usize);
        let mut y = vec![0u8; w * h];
        let mut u = vec![0u8; w * h / 4];
        let mut v = vec![0u8; w * h / 4];
        let ts = now_us();
        fill_frame(&mut y, w, &mut u, w / 2, &mut v, w / 2, 7, ts);
        assert_eq!(read_timestamp(&y, w), Some(ts));
    }

    #[test]
    fn roundtrip_downscaled() {
        let (w, h) = (WIDTH as usize, HEIGHT as usize);
        let mut y = vec![0u8; w * h];
        let mut u = vec![0u8; w * h / 4];
        let mut v = vec![0u8; w * h / 4];
        let ts = now_us();
        fill_frame(&mut y, w, &mut u, w / 2, &mut v, w / 2, 3, ts);
        for f in [2usize, 4] {
            let (sw, sh) = (w / f, h / f);
            let mut small = vec![0u8; sw * sh];
            for yy in 0..sh {
                for xx in 0..sw {
                    let mut sum = 0u32;
                    for dy in 0..f {
                        for dx in 0..f {
                            sum += y[(yy * f + dy) * w + xx * f + dx] as u32;
                        }
                    }
                    small[yy * sw + xx] = (sum / (f * f) as u32) as u8;
                }
            }
            assert_eq!(read_timestamp_scaled(&small, sw, sw), Some(ts), "scale 1/{f}");
        }
    }

    #[test]
    fn rejects_garbage() {
        let (w, h) = (WIDTH as usize, HEIGHT as usize);
        let y = vec![128u8; w * h];
        // all-ones/zeros patterns should essentially never pass the checksum
        let _ = read_timestamp(&y, w);
        let y0 = vec![0u8; w * h];
        assert_eq!(read_timestamp(&y0, w), None);
    }
}
