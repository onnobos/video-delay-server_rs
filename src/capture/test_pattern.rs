use super::{annexb_to_avcc, EncodedPacket, RawTapFrame};
use bytes::Bytes;
use openh264::encoder::{Encoder, EncoderConfig};
use openh264::formats::YUVSource;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct BorrowedYuv420<'a> {
    data: &'a [u8],
    width: usize,
    height: usize,
}

impl YUVSource for BorrowedYuv420<'_> {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }

    fn y(&self) -> &[u8] {
        &self.data[..self.width * self.height]
    }

    fn u(&self) -> &[u8] {
        let y_len = self.width * self.height;
        let uv_len = y_len / 4;
        &self.data[y_len..y_len + uv_len]
    }

    fn v(&self) -> &[u8] {
        let y_len = self.width * self.height;
        let uv_len = y_len / 4;
        &self.data[y_len + uv_len..y_len + uv_len * 2]
    }
}

pub struct TestPatternRunner {
    stop_flag: Arc<AtomicBool>,
    force_idr_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TestPatternRunner {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        gop_frames: u32,
        raw_tap_stride: u32,
        raw_tap_enabled: Arc<AtomicBool>,
        on_encoded: Arc<dyn Fn(EncodedPacket) + Send + Sync>,
        on_raw_tap: Arc<dyn Fn(RawTapFrame) + Send + Sync>,
    ) -> Result<Self, String> {
        let w = ((width.max(320)) / 2) * 2;
        let h = ((height.max(240)) / 2) * 2;
        let fps = fps.clamp(5, 60);
        let gop = gop_frames.max(5);

        let config = EncoderConfig::new()
            .max_frame_rate(fps as f32)
            .set_bitrate_bps(bitrate_bps);
        let mut encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
            .map_err(|e| format!("Failed to initialize OpenH264 test-pattern encoder: {e:?}"))?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let force_idr_flag = Arc::new(AtomicBool::new(true));
        let stop_clone = Arc::clone(&stop_flag);
        let idr_clone = Arc::clone(&force_idr_flag);

        let handle = thread::Builder::new()
            .name("vds-test-pattern".into())
            .spawn(move || {
                let frame_interval = Duration::from_secs_f64(1.0 / fps as f64);
                let start_instant = Instant::now();
                let mut next_deadline = start_instant + frame_interval;
                let mut seq: u64 = 0;
                let mut yuv_bytes = vec![0u8; (w * h * 3 / 2) as usize];
                init_static_smpte_yuv420(&mut yuv_bytes, w as usize, h as usize);
                let mut cached_sps: Option<Bytes> = None;
                let mut cached_pps: Option<Bytes> = None;

                while !stop_clone.load(Ordering::Relaxed) {
                    seq += 1;

                    let (luma_mean, frame_hash) =
                        update_ticker_and_hash(&mut yuv_bytes, w as usize, h as usize, seq);

                    if idr_clone.swap(false, Ordering::Relaxed) || (seq % gop as u64 == 1) {
                        encoder.force_intra_frame();
                    }

                    let yuv_buf = BorrowedYuv420 {
                        data: &yuv_bytes,
                        width: w as usize,
                        height: h as usize,
                    };
                    match encoder.encode(&yuv_buf) {
                        Ok(bitstream) => {
                            let annexb = bitstream.to_vec();
                            let (avcc, sps, pps, mut is_key) = annexb_to_avcc(&annexb);
                            if sps.is_some() {
                                cached_sps = sps;
                            }
                            if pps.is_some() {
                                cached_pps = pps;
                            }
                            if seq == 1 {
                                is_key = true;
                            }
                            let pts_us = start_instant.elapsed().as_micros() as i64;
                            let unix_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);

                            if !avcc.is_empty() {
                                on_encoded(EncodedPacket {
                                    seq,
                                    pts_us,
                                    capture_unix_ms: unix_ms,
                                    is_keyframe: is_key,
                                    width: w,
                                    height: h,
                                    nalu_len_size: 4,
                                    sps: if is_key { cached_sps.clone() } else { None },
                                    pps: if is_key { cached_pps.clone() } else { None },
                                    avcc_data: avcc,
                                    luma_mean,
                                    frame_hash,
                                });
                            }

                            if raw_tap_stride > 0
                                && raw_tap_enabled.load(Ordering::Relaxed)
                                && seq.is_multiple_of(raw_tap_stride as u64)
                            {
                                let rgba = render_downscaled_smpte_rgba(640, 360, seq);
                                on_raw_tap(RawTapFrame {
                                    seq,
                                    width: 640,
                                    height: 360,
                                    timestamp_us: pts_us,
                                    luma_mean,
                                    rgba_data: rgba,
                                });
                            }
                        }
                        Err(e) => {
                            tracing::warn!("Test pattern encode error: {e:?}");
                        }
                    }

                    let now = Instant::now();
                    if let Some(rem) = next_deadline.checked_duration_since(now) {
                        thread::sleep(rem);
                        next_deadline += frame_interval;
                    } else if now.duration_since(next_deadline) > frame_interval * 3 {
                        next_deadline = now + frame_interval;
                    } else {
                        next_deadline += frame_interval;
                    }
                }
            })
            .map_err(|e| format!("Failed to spawn test pattern thread: {e}"))?;

        Ok(Self {
            stop_flag,
            force_idr_flag,
            handle: Some(handle),
        })
    }

    pub fn force_idr(&self) {
        self.force_idr_flag.store(true, Ordering::Relaxed);
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for TestPatternRunner {
    fn drop(&mut self) {
        self.stop();
    }
}

// 7 SMPTE bars in (Y, U, V)
const SMPTE_YUV: [(u8, u8, u8); 7] = [
    (191, 128, 128), // White/Gray
    (168, 44, 136),  // Yellow
    (131, 156, 44),  // Cyan
    (112, 72, 58),   // Green
    (84, 184, 198),  // Magenta
    (65, 100, 212),  // Red
    (35, 212, 114),  // Blue
];

fn init_static_smpte_yuv420(buf: &mut [u8], w: usize, h: usize) {
    let y_len = w * h;
    let uv_w = w / 2;
    let uv_h = h / 2;
    let u_offset = y_len;
    let v_offset = y_len + uv_w * uv_h;

    for row in 0..h {
        let row_base = row * w;
        for col in 0..w {
            let bar_idx = (col * 7 / w).min(6);
            buf[row_base + col] = SMPTE_YUV[bar_idx].0;
        }
    }

    for row in 0..uv_h {
        let uv_base = row * uv_w;
        let in_ticker = row * 2 >= h * 3 / 4 && row * 2 < h * 7 / 8;
        for col in 0..uv_w {
            let bar_idx = ((col * 2) * 7 / w).min(6);
            let (_, u, v) = if in_ticker { (24, 128, 128) } else { SMPTE_YUV[bar_idx] };
            buf[u_offset + uv_base + col] = u;
            buf[v_offset + uv_base + col] = v;
        }
    }
}

fn update_ticker_and_hash(buf: &mut [u8], w: usize, h: usize, seq: u64) -> (f32, u64) {
    let marker_x = ((seq * 12) as usize) % w.max(1);
    let marker_w = (w / 24).max(16);

    for row in (h * 3 / 4)..(h * 7 / 8) {
        let row_base = row * w;
        for col in 0..w {
            let dist = col.abs_diff(marker_x);
            buf[row_base + col] = if dist < marker_w { 235 } else { 24 };
        }
    }

    // Compute lightweight 64-sample luma + FNV-1a center-row hash
    let mut sum: u64 = 0;
    let mut hash: u64 = 14695981039346656037;
    let mid_row = (h / 2) * w;
    for i in 0..64 {
        let sample_y = buf[(i * h / 64) * w + (i * w / 64)];
        sum += sample_y as u64;
        hash = (hash ^ buf[mid_row + (i * w / 64)] as u64).wrapping_mul(1099511628211);
    }
    (sum as f32 / 64.0, hash)
}

fn render_downscaled_smpte_rgba(w: usize, h: usize, seq: u64) -> Bytes {
    const RGB_BARS: [[u8; 4]; 7] = [
        [191, 191, 191, 255],
        [191, 191, 0, 255],
        [0, 191, 191, 255],
        [0, 191, 0, 255],
        [191, 0, 191, 255],
        [191, 0, 0, 255],
        [0, 0, 191, 255],
    ];
    let mut out = vec![0u8; w * h * 4];
    let marker_x = ((seq * 6) as usize) % w.max(1);
    let marker_w = (w / 24).max(12);
    for row in 0..h {
        let in_ticker = row >= h * 3 / 4 && row < h * 7 / 8;
        for col in 0..w {
            let px = if in_ticker {
                if col.abs_diff(marker_x) < marker_w {
                    [240, 240, 240, 255]
                } else {
                    [20, 20, 20, 255]
                }
            } else {
                RGB_BARS[(col * 7 / w).min(6)]
            };
            let idx = (row * w + col) * 4;
            out[idx..idx + 4].copy_from_slice(&px);
        }
    }
    Bytes::from(out)
}
