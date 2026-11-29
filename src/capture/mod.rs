pub mod discovery;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod test_pattern;

use bytes::{BufMut, Bytes, BytesMut};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CameraDeviceInfo {
    pub index: i32,
    pub unique_id: String,
    pub name: String,
    pub device_type: String, // "builtin" | "external" | "continuity"
    pub is_capture_card: bool,
    pub is_continuity: bool,
    pub is_default: bool,
}

#[derive(Debug, Clone)]
pub struct RawTapFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub timestamp_us: i64,
    pub luma_mean: f32,
    pub rgba_data: Bytes, // Standardized 640x360 RGBA8
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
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
    pub luma_mean: f32,
    pub frame_hash: u64,
}

pub trait CaptureBackend: Send + Sync {
    fn list_devices(&self) -> Vec<CameraDeviceInfo>;
    fn check_tcc_permission(&self) -> i32; // 0=not_determined, 1=restricted, 2=denied, 3=authorized
    #[allow(clippy::too_many_arguments)]
    fn start(
        &self,
        device_unique_id: &str,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        gop_frames: u32,
        raw_tap_stride: u32,
        on_encoded: Box<dyn Fn(EncodedPacket) + Send + Sync>,
        on_raw_tap: Box<dyn Fn(RawTapFrame) + Send + Sync>,
        on_vision: Box<dyn Fn(u64, String) + Send + Sync>,
    ) -> Result<String, String>;
    fn stop(&self);
    fn force_idr(&self);
    fn set_vision_enabled(&self, _enabled: bool) {}
    fn set_raw_tap_enabled(&self, _enabled: bool) {}
    fn set_hotplug_callback(&self, _cb: Box<dyn Fn(bool) + Send + Sync>) {}
}

/// Converts length-prefixed AVCC NALUs into Annex-B (`00 00 00 01` start codes).
/// Prepends SPS and PPS NALUs when `is_keyframe` is true and they are provided.
pub fn avcc_to_annexb(
    avcc: &[u8],
    nalu_len_size: u8,
    is_keyframe: bool,
    sps: Option<&[u8]>,
    pps: Option<&[u8]>,
) -> Bytes {
    let len_bytes = match nalu_len_size {
        1 | 2 | 4 => nalu_len_size as usize,
        _ => 4,
    };
    let extra = if is_keyframe {
        sps.map(|s| 4 + s.len()).unwrap_or(0) + pps.map(|p| 4 + p.len()).unwrap_or(0)
    } else {
        0
    };
    let mut out = BytesMut::with_capacity(avcc.len() + extra + 16);

    if is_keyframe {
        if let Some(s) = sps {
            if !s.is_empty() {
                out.put_slice(&[0, 0, 0, 1]);
                out.put_slice(s);
            }
        }
        if let Some(p) = pps {
            if !p.is_empty() {
                out.put_slice(&[0, 0, 0, 1]);
                out.put_slice(p);
            }
        }
    }

    let mut pos = 0usize;
    while pos + len_bytes <= avcc.len() {
        let nalu_len = match len_bytes {
            4 => u32::from_be_bytes([avcc[pos], avcc[pos + 1], avcc[pos + 2], avcc[pos + 3]]) as usize,
            2 => u16::from_be_bytes([avcc[pos], avcc[pos + 1]]) as usize,
            1 => avcc[pos] as usize,
            _ => unreachable!(),
        };
        pos += len_bytes;
        if nalu_len == 0 || pos + nalu_len > avcc.len() {
            break;
        }
        let nalu = &avcc[pos..pos + nalu_len];
        let nalu_type = nalu[0] & 0x1F;
        // Avoid duplicating SPS/PPS if already embedded inside AVCC payload
        if !(is_keyframe && (nalu_type == 7 || nalu_type == 8) && (sps.is_some() || pps.is_some())) {
            out.put_slice(&[0, 0, 0, 1]);
            out.put_slice(nalu);
        }
        pos += nalu_len;
    }

    out.freeze()
}

/// Splits an Annex-B H.264 byte stream into 4-byte length-prefixed AVCC VCL NALUs
/// plus extracted SPS (type 7) and PPS (type 8) NALUs.
pub fn annexb_to_avcc(annexb: &[u8]) -> (Bytes, Option<Bytes>, Option<Bytes>, bool) {
    let mut sps: Option<Bytes> = None;
    let mut pps: Option<Bytes> = None;
    let mut is_keyframe = false;
    let mut avcc = BytesMut::with_capacity(annexb.len());

    let mut nalus: Vec<&[u8]> = Vec::new();
    let mut i = 0usize;
    let mut current_start: Option<usize> = None;
    while i < annexb.len() {
        let sc_len = if i + 4 <= annexb.len() && annexb[i..i + 4] == [0, 0, 0, 1] {
            4
        } else if i + 3 <= annexb.len() && annexb[i..i + 3] == [0, 0, 1] {
            3
        } else {
            0
        };
        if sc_len > 0 {
            if let Some(start) = current_start {
                if i > start {
                    nalus.push(&annexb[start..i]);
                }
            }
            i += sc_len;
            current_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(start) = current_start {
        if start < annexb.len() {
            nalus.push(&annexb[start..]);
        }
    }

    for nalu in nalus {
        if nalu.is_empty() {
            continue;
        }
        let nalu_type = nalu[0] & 0x1F;
        match nalu_type {
            7 => sps = Some(Bytes::copy_from_slice(nalu)),
            8 => pps = Some(Bytes::copy_from_slice(nalu)),
            _ => {
                if nalu_type == 5 {
                    is_keyframe = true;
                }
                avcc.put_u32(nalu.len() as u32);
                avcc.put_slice(nalu);
            }
        }
    }

    (avcc.freeze(), sps, pps, is_keyframe)
}
