use crate::capture::avcc_to_annexb;
use crate::pipeline::ring_buffer::{CvOverlayPayload, EncodedFrame};
use chrono::Local;
use image::{ImageBuffer, Rgb, RgbImage};
use mp4::{AvcConfig, MediaConfig, Mp4Config, Mp4Sample, Mp4Writer, TrackConfig, TrackType};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use serde::Serialize;
use std::fs::{self, File};
use std::io::{BufWriter, Cursor};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

const MP4_TIMESCALE: u32 = 90_000;

#[derive(Debug, Clone, Serialize)]
pub struct ClipExportInfo {
    pub filename: String,
    pub url: String,
    pub thumbnail_url: String,
    pub duration_seconds: f64,
    pub size: u64,
    pub frame_count: usize,
}

#[derive(Debug, Clone)]
pub struct SnapshotOverlayInfo {
    pub timestamp_ms: u64,
    pub fps: f32,
    pub camera_name: String,
    pub show_timestamp: bool,
    pub show_fps: bool,
    pub show_camera_name: bool,
    pub show_cv_overlays: bool,
    pub cv: Option<Arc<CvOverlayPayload>>,
}

type StopReplyTx = oneshot::Sender<Result<Option<ClipExportInfo>, String>>;

pub struct Mp4RecorderHandle {
    tx: mpsc::Sender<Arc<EncodedFrame>>,
    stop_tx: Option<oneshot::Sender<StopReplyTx>>,
    pub filename: String,
    pub path: PathBuf,
}

impl Mp4RecorderHandle {
    pub fn start(
        recordings_dir: &Path,
        thumbnails_dir: &Path,
        nominal_fps: u32,
        prefix: &str,
    ) -> Result<Self, String> {
        fs::create_dir_all(recordings_dir).map_err(|e| e.to_string())?;
        fs::create_dir_all(thumbnails_dir).map_err(|e| e.to_string())?;

        let ts = Local::now().format("%Y%m%d_%H%M%S").to_string();
        let filename = format!("{prefix}_{ts}.mp4");
        let path = recordings_dir.join(&filename);
        let thumb_name = format!("{prefix}_{ts}.jpg");
        let thumb_path = thumbnails_dir.join(&thumb_name);

        let (tx, mut rx) = mpsc::channel::<Arc<EncodedFrame>>(90);
        let (stop_tx, mut stop_rx) =
            oneshot::channel::<oneshot::Sender<Result<Option<ClipExportInfo>, String>>>();

        let out_path = path.clone();
        let out_filename = filename.clone();
        let thumb_url = format!("/thumbnails/{thumb_name}");
        let default_dur_ticks = (MP4_TIMESCALE / nominal_fps.max(1)).max(1500);

        tokio::task::spawn_blocking(move || {
            let mut writer: Option<Mp4Writer<BufWriter<File>>> = None;
            let mut pending: Option<Arc<EncodedFrame>> = None;
            let mut first_pts_us: Option<i64> = None;
            let mut elapsed_ticks: u64 = 0;
            let mut frames_written: usize = 0;
            let mut thumb_written = false;

            let finish = |mut writer: Option<Mp4Writer<BufWriter<File>>>,
                          mut pending: Option<Arc<EncodedFrame>>,
                          elapsed_ticks: &mut u64,
                          frames_written: &mut usize|
             -> Result<Option<ClipExportInfo>, String> {
                if let (Some(ref mut w), Some(last)) = (writer.as_mut(), pending.take()) {
                    let sample = Mp4Sample {
                        start_time: *elapsed_ticks,
                        duration: default_dur_ticks,
                        rendering_offset: 0,
                        is_sync: last.is_keyframe,
                        bytes: last.avcc_data.clone(),
                    };
                    w.write_sample(1, &sample).map_err(|e| e.to_string())?;
                    *elapsed_ticks += default_dur_ticks as u64;
                    *frames_written += 1;
                }

                if let Some(mut w) = writer.take() {
                    w.write_end().map_err(|e| e.to_string())?;
                }

                if *frames_written == 0 {
                    let _ = fs::remove_file(&out_path);
                    return Ok(None);
                }
                let size = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
                Ok(Some(ClipExportInfo {
                    filename: out_filename.clone(),
                    url: format!("/recordings/{out_filename}"),
                    thumbnail_url: thumb_url.clone(),
                    duration_seconds: (*elapsed_ticks as f64) / MP4_TIMESCALE as f64,
                    size,
                    frame_count: *frames_written,
                }))
            };

            let mut process_frame = |frame: Arc<EncodedFrame>| -> Result<(), String> {
                if writer.is_none() {
                    if !frame.is_keyframe {
                        return Ok(());
                    }
                    let (Some(sps), Some(pps)) = (frame.sps.as_ref(), frame.pps.as_ref()) else {
                        return Ok(());
                    };
                    let w = create_mp4_writer(&out_path, frame.width, frame.height, sps, pps)?;
                    if !thumb_written {
                        let _ = write_idr_thumbnail(&frame, &thumb_path);
                        thumb_written = true;
                    }
                    first_pts_us = Some(frame.pts_us);
                    writer = Some(w);
                    pending = Some(frame);
                    return Ok(());
                }

                let prev = pending.replace(frame);
                if let (Some(ref mut w), Some(prev_f), Some(next_f)) =
                    (writer.as_mut(), prev, pending.as_ref())
                {
                    let dur = compute_monotonic_duration_ticks(
                        prev_f.pts_us,
                        next_f.pts_us,
                        default_dur_ticks,
                    );
                    let sample = Mp4Sample {
                        start_time: elapsed_ticks,
                        duration: dur,
                        rendering_offset: 0,
                        is_sync: prev_f.is_keyframe,
                        bytes: prev_f.avcc_data.clone(),
                    };
                    w.write_sample(1, &sample).map_err(|e| e.to_string())?;
                    elapsed_ticks += dur as u64;
                    frames_written += 1;
                }
                let _ = first_pts_us;
                Ok(())
            };

            loop {
                if let Ok(reply) = stop_rx.try_recv() {
                    while let Ok(f) = rx.try_recv() {
                        let _ = process_frame(f);
                    }
                    let res = finish(writer, pending, &mut elapsed_ticks, &mut frames_written);
                    let _ = reply.send(res);
                    return;
                }

                match rx.blocking_recv() {
                    Some(frame) => {
                        if let Err(e) = process_frame(frame) {
                            tracing::error!("MP4 writer error: {e}");
                        }
                    }
                    None => {
                        let _ = finish(writer, pending, &mut elapsed_ticks, &mut frames_written);
                        return;
                    }
                }
            }
        });

        Ok(Self {
            tx,
            stop_tx: Some(stop_tx),
            filename,
            path,
        })
    }

    pub fn try_push(&self, frame: Arc<EncodedFrame>) -> bool {
        self.tx.try_send(frame).is_ok()
    }

    pub async fn stop(mut self) -> Result<Option<ClipExportInfo>, String> {
        if let Some(stop_tx) = self.stop_tx.take() {
            let (reply_tx, reply_rx) = oneshot::channel();
            let _ = stop_tx.send(reply_tx);
            reply_rx
                .await
                .map_err(|_| "MP4 writer task terminated unexpectedly".to_string())?
        } else {
            Ok(None)
        }
    }
}

/// Writes a slice of GOP-aligned AVCC `EncodedFrame`s straight to `.mp4.tmp`, flushes `moov`,
/// and atomically renames to `.mp4` in <50ms with zero re-encoding.
pub fn write_clip_instant(
    frames: &[Arc<EncodedFrame>],
    recordings_dir: &Path,
    thumbnails_dir: &Path,
    prefix: &str,
    nominal_fps: u32,
) -> Result<ClipExportInfo, String> {
    if frames.is_empty() {
        return Err("No frames available in ring buffer for clip export".into());
    }
    let start_idx = frames
        .iter()
        .position(|f| f.is_keyframe && f.sps.is_some() && f.pps.is_some())
        .ok_or_else(|| "Ring buffer slice contains no IDR keyframe with SPS/PPS".to_string())?;
    let slice = &frames[start_idx..];

    fs::create_dir_all(recordings_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(thumbnails_dir).map_err(|e| e.to_string())?;

    let ts = Local::now().format("%Y%m%d_%H%M%S_%3f").to_string();
    let filename = format!("{prefix}_{ts}.mp4");
    let final_path = recordings_dir.join(&filename);
    let tmp_path = recordings_dir.join(format!("{filename}.tmp"));
    let thumb_name = format!("{prefix}_{ts}.jpg");
    let thumb_path = thumbnails_dir.join(&thumb_name);

    let first = &slice[0];
    let sps = first.sps.as_ref().unwrap();
    let pps = first.pps.as_ref().unwrap();

    let mut writer = create_mp4_writer(&tmp_path, first.width, first.height, sps, pps)?;
    let default_dur = (MP4_TIMESCALE / nominal_fps.max(1)).max(1500);
    let mut elapsed_ticks: u64 = 0;

    for i in 0..slice.len() {
        let cur = &slice[i];
        let dur = if i + 1 < slice.len() {
            compute_monotonic_duration_ticks(cur.pts_us, slice[i + 1].pts_us, default_dur)
        } else {
            default_dur
        };
        let sample = Mp4Sample {
            start_time: elapsed_ticks,
            duration: dur,
            rendering_offset: 0,
            is_sync: cur.is_keyframe,
            bytes: cur.avcc_data.clone(),
        };
        writer.write_sample(1, &sample).map_err(|e| e.to_string())?;
        elapsed_ticks += dur as u64;
    }

    writer.write_end().map_err(|e| e.to_string())?;
    fs::rename(&tmp_path, &final_path).map_err(|e| e.to_string())?;

    let _ = write_idr_thumbnail(first, &thumb_path);
    let size = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);

    Ok(ClipExportInfo {
        filename: filename.clone(),
        url: format!("/recordings/{filename}"),
        thumbnail_url: format!("/thumbnails/{thumb_name}"),
        duration_seconds: elapsed_ticks as f64 / MP4_TIMESCALE as f64,
        size,
        frame_count: slice.len(),
    })
}

fn create_mp4_writer(
    path: &Path,
    width: u32,
    height: u32,
    sps: &[u8],
    pps: &[u8],
) -> Result<Mp4Writer<BufWriter<File>>, String> {
    let file = File::create(path).map_err(|e| format!("Failed creating {}: {e}", path.display()))?;
    let buf = BufWriter::new(file);
    let mp4_cfg = Mp4Config {
        major_brand: str::parse("isom").unwrap(),
        minor_version: 512,
        compatible_brands: vec![
            str::parse("isom").unwrap(),
            str::parse("iso2").unwrap(),
            str::parse("avc1").unwrap(),
            str::parse("mp41").unwrap(),
        ],
        timescale: MP4_TIMESCALE,
    };
    let mut writer = Mp4Writer::write_start(buf, &mp4_cfg).map_err(|e| e.to_string())?;
    writer
        .add_track(&TrackConfig {
            track_type: TrackType::Video,
            timescale: MP4_TIMESCALE,
            language: "und".to_string(),
            media_conf: MediaConfig::AvcConfig(AvcConfig {
                width: width as u16,
                height: height as u16,
                seq_param_set: sps.to_vec(),
                pic_param_set: pps.to_vec(),
            }),
        })
        .map_err(|e| e.to_string())?;
    Ok(writer)
}

fn compute_monotonic_duration_ticks(cur_pts_us: i64, next_pts_us: i64, default_ticks: u32) -> u32 {
    let delta_us = next_pts_us.saturating_sub(cur_pts_us);
    // Clamp abnormal pause / delay-jump gaps to nominal frame cadence
    if delta_us <= 0 || delta_us > 250_000 {
        return default_ticks;
    }
    let ticks = ((delta_us as u128 * MP4_TIMESCALE as u128) / 1_000_000) as u32;
    ticks.max(1)
}

fn decode_gop_to_rgb(gop_frames: &[Arc<EncodedFrame>]) -> Result<RgbImage, String> {
    if gop_frames.is_empty() {
        return Err("Empty GOP slice".into());
    }
    let mut decoder = Decoder::new().map_err(|e| format!("OpenH264 decoder init failed: {e:?}"))?;
    let last_idx = gop_frames.len() - 1;
    let mut last_rgb: Option<RgbImage> = None;

    for (idx, frame) in gop_frames.iter().enumerate() {
        let annexb = avcc_to_annexb(
            &frame.avcc_data,
            frame.nalu_len_size,
            frame.is_keyframe,
            frame.sps.as_deref(),
            frame.pps.as_deref(),
        );
        if let Ok(Some(yuv)) = decoder.decode(&annexb) {
            if idx == last_idx {
                let (w, h) = yuv.dimensions();
                let mut rgb = vec![0u8; w * h * 3];
                yuv.write_rgb8(&mut rgb);
                if let Some(img) = ImageBuffer::<Rgb<u8>, _>::from_raw(w as u32, h as u32, rgb) {
                    last_rgb = Some(img);
                }
            }
        }
    }

    if let Some(img) = last_rgb {
        return Ok(img);
    }
    if gop_frames.len() > 1 {
        return decode_gop_to_rgb(&gop_frames[..last_idx]);
    }
    Err("OpenH264 produced no decoded picture for GOP".into())
}

fn write_idr_thumbnail(idr: &EncodedFrame, thumb_path: &Path) -> Result<(), String> {
    let img = decode_gop_to_rgb(&[Arc::new(idr.clone())])?;
    let resized = image::imageops::resize(
        &img,
        320,
        180,
        image::imageops::FilterType::Triangle,
    );
    let mut out = File::create(thumb_path).map_err(|e| e.to_string())?;
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80);
    encoder
        .encode_image(&resized)
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Decodes the GOP slice on demand and optionally burns HUD text & CV overlays onto a JPEG snapshot.
pub fn render_snapshot_jpeg(
    gop_frames: &[Arc<EncodedFrame>],
    overlay: Option<&SnapshotOverlayInfo>,
    burn_overlays: bool,
) -> Result<Vec<u8>, String> {
    let mut img = decode_gop_to_rgb(gop_frames)?;

    if burn_overlays {
        if let Some(ov) = overlay {
            draw_snapshot_overlays(&mut img, ov);
        }
    }

    let mut jpeg_buf = Cursor::new(Vec::with_capacity(64 * 1024));
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_buf, 88);
    encoder
        .encode_image(&img)
        .map_err(|e| format!("JPEG encode failed: {e}"))?;
    Ok(jpeg_buf.into_inner())
}

fn draw_snapshot_overlays(img: &mut RgbImage, ov: &SnapshotOverlayInfo) {
    let (w, h) = img.dimensions();
    let mut lines: Vec<String> = Vec::new();
    if ov.show_timestamp {
        let secs = (ov.timestamp_ms / 1000) as i64;
        let ms = (ov.timestamp_ms % 1000) as u32;
        if let Some(dt) = chrono::DateTime::from_timestamp(secs, ms * 1_000_000) {
            let local_dt = dt.with_timezone(&Local);
            lines.push(local_dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string());
        }
    }
    if ov.show_fps {
        lines.push(format!("FPS: {:.1}", ov.fps));
    }
    if ov.show_camera_name && !ov.camera_name.is_empty() {
        lines.push(ov.camera_name.clone());
    }

    if !lines.is_empty() {
        let scale = if w >= 1200 { 2 } else { 1 };
        let line_h = 9 * scale;
        let max_chars = lines.iter().map(|l| l.len()).max().unwrap_or(0);
        let box_w = ((max_chars * 6 * scale as usize) + 16) as u32;
        let box_h = (lines.len() as u32 * line_h) + 12;
        fill_rect_blend(img, 12, 12, box_w, box_h, Rgb([10, 12, 18]), 0.72);
        for (idx, line) in lines.iter().enumerate() {
            draw_text(
                img,
                20,
                18 + idx as i32 * line_h as i32,
                line,
                scale as i32,
                Rgb([245, 248, 255]),
            );
        }
    }

    if ov.show_cv_overlays {
        if let Some(ref cv) = ov.cv {
            for b in &cv.boxes {
                let x = (b.x.clamp(0.0, 1.0) * w as f32) as i32;
                let y = (b.y.clamp(0.0, 1.0) * h as f32) as i32;
                let bw = (b.w.clamp(0.0, 1.0) * w as f32) as i32;
                let bh = (b.h.clamp(0.0, 1.0) * h as f32) as i32;
                let col = parse_hex_rgb(&b.color).unwrap_or(Rgb([34, 197, 94]));
                draw_rect_outline(img, x, y, bw, bh, 2, col);
                let label = format!("{} {:.0}%", b.label, b.confidence * 100.0);
                draw_text(img, x + 2, (y - 16).max(2), &label, 2, col);
            }
            for sk in &cv.skeletons {
                for kp in &sk.keypoints {
                    if kp[2] > 0.2 {
                        let cx = (kp[0].clamp(0.0, 1.0) * w as f32) as i32;
                        let cy = (kp[1].clamp(0.0, 1.0) * h as f32) as i32;
                        fill_rect_blend(
                            img,
                            cx.saturating_sub(3) as u32,
                            cy.saturating_sub(3) as u32,
                            6,
                            6,
                            Rgb([56, 189, 248]),
                            0.95,
                        );
                    }
                }
            }
        }
    }
}

fn parse_hex_rgb(hex: &str) -> Option<Rgb<u8>> {
    let s = hex.strip_prefix('#').unwrap_or(hex);
    if s.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some(Rgb([r, g, b]))
}

fn fill_rect_blend(img: &mut RgbImage, x: u32, y: u32, rw: u32, rh: u32, col: Rgb<u8>, alpha: f32) {
    let (iw, ih) = img.dimensions();
    for py in y..(y + rh).min(ih) {
        for px in x..(x + rw).min(iw) {
            let p = img.get_pixel_mut(px, py);
            p[0] = ((p[0] as f32 * (1.0 - alpha)) + (col[0] as f32 * alpha)) as u8;
            p[1] = ((p[1] as f32 * (1.0 - alpha)) + (col[1] as f32 * alpha)) as u8;
            p[2] = ((p[2] as f32 * (1.0 - alpha)) + (col[2] as f32 * alpha)) as u8;
        }
    }
}

fn draw_rect_outline(img: &mut RgbImage, x: i32, y: i32, rw: i32, rh: i32, thick: i32, col: Rgb<u8>) {
    let (iw, ih) = img.dimensions();
    for t in 0..thick {
        for px in x.max(0)..(x + rw).min(iw as i32) {
            if y + t >= 0 && y + t < ih as i32 {
                img.put_pixel(px as u32, (y + t) as u32, col);
            }
            if y + rh - 1 - t >= 0 && y + rh - 1 - t < ih as i32 {
                img.put_pixel(px as u32, (y + rh - 1 - t) as u32, col);
            }
        }
        for py in y.max(0)..(y + rh).min(ih as i32) {
            if x + t >= 0 && x + t < iw as i32 {
                img.put_pixel((x + t) as u32, py as u32, col);
            }
            if x + rw - 1 - t >= 0 && x + rw - 1 - t < iw as i32 {
                img.put_pixel((x + rw - 1 - t) as u32, py as u32, col);
            }
        }
    }
}

fn draw_text(img: &mut RgbImage, x: i32, y: i32, text: &str, scale: i32, col: Rgb<u8>) {
    let (iw, ih) = img.dimensions();
    let mut cx = x;
    for ch in text.bytes() {
        let glyph = glyph_5x7(ch);
        for (row_idx, &bits) in glyph.iter().enumerate() {
            for col_idx in 0..5 {
                if (bits >> (4 - col_idx)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = cx + (col_idx * scale) + sx;
                            let py = y + (row_idx as i32 * scale) + sy;
                            if px >= 0 && py >= 0 && (px as u32) < iw && (py as u32) < ih {
                                img.put_pixel(px as u32, py as u32, col);
                            }
                        }
                    }
                }
            }
        }
        cx += 6 * scale;
    }
}

// Minimal 5x7 ASCII bitmap font for crisp zero-dep snapshot HUD overlays
fn glyph_5x7(ch: u8) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        b'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        b'3' => [0x1F, 0x02, 0x04, 0x06, 0x01, 0x11, 0x0E],
        b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        b'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        b'6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        b'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        b'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        b'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        b'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        b'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        b':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        b'+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        b'/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        b'%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        b' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        _ => [0x0E, 0x11, 0x02, 0x04, 0x04, 0x00, 0x04],
    }
}
