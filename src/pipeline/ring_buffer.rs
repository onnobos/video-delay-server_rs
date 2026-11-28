use crate::capture::avcc_to_annexb;
use bytes::Bytes;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

const CV_CARRY_TTL_MS: u64 = 250;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OverlayBox {
    pub label: String,
    pub confidence: f32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub color: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PoseSkeleton {
    pub id: u32,
    pub keypoints: Vec<[f32; 3]>, // [norm_x, norm_y, conf]
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CvOverlayPayload {
    pub source_plugin: String,
    pub boxes: Vec<OverlayBox>,
    pub skeletons: Vec<PoseSkeleton>,
}

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub seq: u64,
    pub pts_us: i64,
    pub capture_unix_ms: u64,
    pub is_keyframe: bool,
    pub width: u32,
    pub height: u32,
    pub nalu_len_size: u8,
    pub sps: Option<Bytes>,
    pub pps: Option<Bytes>,
    pub avcc_data: Bytes,
    pub camera_name: Arc<str>,
    pub measured_fps: f32,
}

#[derive(Debug, Clone)]
pub struct PlayheadFrame {
    pub frame: Arc<EncodedFrame>,
    pub annexb_data: Bytes,
    pub cv_overlay: Option<Arc<CvOverlayPayload>>,
    pub buffering: bool,
    pub buffered_seconds: f32,
}

struct StoredCvOverlay {
    payload: Arc<CvOverlayPayload>,
    recorded_unix_ms: u64,
}

pub struct GopRingBuffer {
    frames: VecDeque<Arc<EncodedFrame>>,
    cv_overlays: BTreeMap<u64, StoredCvOverlay>,
    total_bytes: usize,
    max_capacity_frames: usize,
    max_bytes: usize,
    delay_seconds: u32,
    paused: bool,
    paused_seq: Option<u64>,
    last_emitted_seq: u64,
    pending_snap_target_us: Option<i64>,
}

impl GopRingBuffer {
    pub fn new(delay_seconds: u32, max_capacity_frames: usize, max_bytes: usize) -> Self {
        Self {
            frames: VecDeque::with_capacity(max_capacity_frames.min(8192)),
            cv_overlays: BTreeMap::new(),
            total_bytes: 0,
            max_capacity_frames: max_capacity_frames.max(30),
            max_bytes: max_bytes.max(4 * 1024 * 1024),
            delay_seconds: delay_seconds.clamp(1, 120),
            paused: false,
            paused_seq: None,
            last_emitted_seq: 0,
            pending_snap_target_us: None,
        }
    }

    pub fn push(&mut self, frame: Arc<EncodedFrame>) {
        self.total_bytes = self.total_bytes.saturating_add(frame.avcc_data.len());
        self.frames.push_back(frame);
        self.evict_if_needed();
    }

    fn evict_if_needed(&mut self) {
        while (self.frames.len() > self.max_capacity_frames || self.total_bytes > self.max_bytes)
            && self.frames.len() > 1
        {
            // Pop the leading frame (usually an IDR), then pop all trailing non-keyframes
            // up to the next IDR so the front of the buffer always begins on a keyframe.
            if let Some(first) = self.frames.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(first.avcc_data.len());
            }
            while let Some(front) = self.frames.front() {
                if front.is_keyframe || self.frames.len() <= 1 {
                    break;
                }
                if let Some(dropped) = self.frames.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(dropped.avcc_data.len());
                }
            }
        }

        if let Some(front) = self.frames.front() {
            let min_seq = front.seq;
            while let Some((&k, _)) = self.cv_overlays.first_key_value() {
                if k < min_seq {
                    self.cv_overlays.pop_first();
                } else {
                    break;
                }
            }
        }
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.cv_overlays.clear();
        self.total_bytes = 0;
        self.paused_seq = None;
        self.last_emitted_seq = 0;
        self.pending_snap_target_us = None;
    }

    pub fn attach_cv_overlay(&mut self, seq: u64, capture_unix_ms: u64, payload: Arc<CvOverlayPayload>) {
        if let Some(front) = self.frames.front() {
            if seq < front.seq {
                return;
            }
        }
        self.cv_overlays.insert(
            seq,
            StoredCvOverlay {
                payload,
                recorded_unix_ms: capture_unix_ms,
            },
        );
    }

    pub fn delay_seconds(&self) -> u32 {
        self.delay_seconds
    }

    pub fn set_delay(&mut self, new_delay_seconds: u32) {
        let clamped = new_delay_seconds.clamp(1, 120);
        if clamped != self.delay_seconds {
            self.delay_seconds = clamped;
            if let Some(newest) = self.frames.back() {
                let target_pts = newest.pts_us - (clamped as i64 * 1_000_000);
                self.pending_snap_target_us = Some(target_pts);
            }
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn pause(&mut self) {
        if !self.paused {
            self.paused = true;
            if self.last_emitted_seq > 0 {
                self.paused_seq = Some(self.last_emitted_seq);
            } else {
                self.paused_seq = self.frames.front().map(|f| f.seq);
            }
        }
    }

    pub fn resume(&mut self) {
        if self.paused {
            self.paused = false;
            if let Some(p_seq) = self.paused_seq.take() {
                // If paused longer than 120s and paused_seq was evicted, clamp to oldest surviving IDR
                let clamped_idx = match self.frames.binary_search_by_key(&p_seq, |f| f.seq) {
                    Ok(i) => self.nearest_idr_idx(i),
                    Err(i) => self.nearest_idr_idx(i.min(self.frames.len().saturating_sub(1))),
                };
                if let Some(f) = self.frames.get(clamped_idx) {
                    self.last_emitted_seq = f.seq.saturating_sub(1);
                    self.pending_snap_target_us = Some(f.pts_us);
                }
            }
        }
    }

    pub fn buffered_seconds(&self) -> f32 {
        match (self.frames.front(), self.frames.back()) {
            (Some(first), Some(last)) => ((last.pts_us - first.pts_us).max(0) as f32) / 1_000_000.0,
            _ => 0.0,
        }
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    fn nearest_idr_idx(&self, target_idx: usize) -> usize {
        if self.frames.is_empty() {
            return 0;
        }
        let clamped = target_idx.min(self.frames.len() - 1);
        // Prefer nearest IDR <= 0.5s backward, else forward
        let mut back = clamped;
        loop {
            if self.frames[back].is_keyframe {
                if (self.frames[clamped].pts_us - self.frames[back].pts_us) <= 600_000 {
                    return back;
                }
                break;
            }
            if back == 0 {
                break;
            }
            back -= 1;
        }
        for (fwd, frame) in self.frames.iter().enumerate().skip(clamped) {
            if frame.is_keyframe {
                return fwd;
            }
        }
        // Fallback: any earliest IDR in buffer
        self.frames.iter().position(|f| f.is_keyframe).unwrap_or(0)
    }

    fn resolve_cv_for(&self, frame: &EncodedFrame) -> Option<Arc<CvOverlayPayload>> {
        let (_seq, entry) = self.cv_overlays.range(..=frame.seq).next_back()?;
        if frame.capture_unix_ms.abs_diff(entry.recorded_unix_ms) <= CV_CARRY_TTL_MS {
            Some(Arc::clone(&entry.payload))
        } else {
            None
        }
    }

    fn build_playhead_frame(&self, frame: Arc<EncodedFrame>, buffering: bool, buffered_seconds: f32) -> PlayheadFrame {
        let annexb_data = avcc_to_annexb(
            &frame.avcc_data,
            frame.nalu_len_size,
            frame.is_keyframe,
            frame.sps.as_deref(),
            frame.pps.as_deref(),
        );
        let cv_overlay = self.resolve_cv_for(&frame);
        PlayheadFrame {
            frame,
            annexb_data,
            cv_overlay,
            buffering,
            buffered_seconds,
        }
    }

    /// Advances or holds the delayed playhead and returns the `PlayheadFrame` to fan out.
    pub fn step_playhead(&mut self) -> Option<PlayheadFrame> {
        if self.frames.is_empty() {
            return None;
        }
        let buffered_sec = self.buffered_seconds();
        let target_delay_us = self.delay_seconds as i64 * 1_000_000;
        let newest_pts = self.frames.back()?.pts_us;
        let oldest_pts = self.frames.front()?.pts_us;
        let span_us = newest_pts - oldest_pts;

        // If paused, hold on the frozen frame (clamping to oldest IDR if evicted)
        if self.paused {
            let idx = if let Some(p_seq) = self.paused_seq {
                match self.frames.binary_search_by_key(&p_seq, |f| f.seq) {
                    Ok(i) => i,
                    Err(i) => {
                        let idr = self.nearest_idr_idx(i.min(self.frames.len() - 1));
                        self.paused_seq = Some(self.frames[idr].seq);
                        idr
                    }
                }
            } else {
                let idr = self.nearest_idr_idx(0);
                self.paused_seq = Some(self.frames[idr].seq);
                idr
            };
            let frame = Arc::clone(&self.frames[idx]);
            return Some(self.build_playhead_frame(frame, false, buffered_sec));
        }

        // Warm-up phase while buffered duration < delay_seconds: hold on oldest IDR
        if span_us < target_delay_us {
            let idr_idx = self.frames.iter().position(|f| f.is_keyframe).unwrap_or(0);
            let frame = Arc::clone(&self.frames[idr_idx]);
            self.last_emitted_seq = frame.seq;
            return Some(self.build_playhead_frame(frame, true, buffered_sec));
        }

        // If a delay slider jump or resume requested snapping, jump straight to nearest IDR
        if let Some(snap_pts) = self.pending_snap_target_us.take() {
            let pos = self.frames.partition_point(|f| f.pts_us <= snap_pts);
            let idr_idx = self.nearest_idr_idx(pos.saturating_sub(1));
            let frame = Arc::clone(&self.frames[idr_idx]);
            self.last_emitted_seq = frame.seq;
            return Some(self.build_playhead_frame(frame, false, buffered_sec));
        }

        // Normal sequential advance toward `newest_pts - target_delay_us`
        let target_pts = newest_pts - target_delay_us;
        let target_idx = self
            .frames
            .partition_point(|f| f.pts_us <= target_pts)
            .saturating_sub(1);

        let next_idx = if self.last_emitted_seq == 0 {
            self.nearest_idr_idx(target_idx)
        } else {
            let next_pos = self
                .frames
                .partition_point(|f| f.seq <= self.last_emitted_seq);
            if next_pos < self.frames.len() {
                // If drift behind target_pts exceeds 1.0s (e.g. burst or delay reduced), snap to IDR
                if (target_pts - self.frames[next_pos].pts_us) > 1_000_000 {
                    self.nearest_idr_idx(target_idx)
                } else if self.frames[next_pos].pts_us <= target_pts + 35_000 {
                    next_pos
                } else {
                    // Wait until target timestamp catches up
                    return None;
                }
            } else {
                return None;
            }
        };

        let frame = Arc::clone(&self.frames[next_idx]);
        self.last_emitted_seq = frame.seq;
        Some(self.build_playhead_frame(frame, false, buffered_sec))
    }

    /// Slices the last `n_sec` of frames from the ring buffer, always starting on an IDR keyframe.
    pub fn export_last_seconds(&self, n_sec: u32) -> Vec<Arc<EncodedFrame>> {
        if self.frames.is_empty() {
            return Vec::new();
        }
        let newest_pts = self.frames.back().unwrap().pts_us;
        let cutoff = newest_pts - (n_sec.clamp(1, 120) as i64 * 1_000_000);
        let pos = self.frames.partition_point(|f| f.pts_us < cutoff);
        let mut start_idx = pos.min(self.frames.len() - 1);
        while start_idx > 0 && !self.frames[start_idx].is_keyframe {
            start_idx -= 1;
        }
        if !self.frames[start_idx].is_keyframe {
            if let Some(idr) = self.frames.iter().skip(start_idx).position(|f| f.is_keyframe) {
                start_idx += idr;
            } else {
                return Vec::new();
            }
        }
        self.frames.iter().skip(start_idx).cloned().collect()
    }

    /// Returns the GOP slice leading up to and including the target playhead (or live edge) frame,
    /// starting at an IDR keyframe so `openh264` can decode the target frame cleanly.
    pub fn gop_slice_for_snapshot(&self, live: bool) -> (Vec<Arc<EncodedFrame>>, Option<Arc<CvOverlayPayload>>) {
        if self.frames.is_empty() {
            return (Vec::new(), None);
        }
        let target_idx = if live || self.last_emitted_seq == 0 {
            self.frames.len() - 1
        } else {
            match self
                .frames
                .binary_search_by_key(&self.last_emitted_seq, |f| f.seq)
            {
                Ok(i) => i,
                Err(i) => i.saturating_sub(1).min(self.frames.len() - 1),
            }
        };

        let mut start_idx = target_idx;
        while start_idx > 0 && !self.frames[start_idx].is_keyframe {
            start_idx -= 1;
        }
        if !self.frames[start_idx].is_keyframe {
            return (Vec::new(), None);
        }

        let target_frame = &self.frames[target_idx];
        let overlay = self.resolve_cv_for(target_frame);
        let slice = self
            .frames
            .iter()
            .skip(start_idx)
            .take(target_idx - start_idx + 1)
            .cloned()
            .collect();
        (slice, overlay)
    }
}
