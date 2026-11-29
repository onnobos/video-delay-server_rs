use super::{CameraDeviceInfo, CaptureBackend, EncodedPacket, RawTapFrame};
use bytes::Bytes;
use parking_lot::Mutex;
use serde::Deserialize;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

type VdsEncodedCallback = unsafe extern "C" fn(
    ctx: *mut c_void,
    seq: u64,
    pts_us: i64,
    is_keyframe: bool,
    width: u32,
    height: u32,
    nalu_len_size: u8,
    avcc_ptr: *const u8,
    avcc_len: u32,
    sps_ptr: *const u8,
    sps_len: u32,
    pps_ptr: *const u8,
    pps_len: u32,
    luma_mean: f32,
    frame_hash: u64,
);

type VdsRawTapCallback = unsafe extern "C" fn(
    ctx: *mut c_void,
    seq: u64,
    pts_us: i64,
    width: u32,
    height: u32,
    rgba_ptr: *const u8,
    rgba_len: u32,
    luma_mean: f32,
);

type VdsVisionCallback = unsafe extern "C" fn(
    ctx: *mut c_void,
    seq: u64,
    json_ptr: *const u8,
    json_len: u32,
);

type VdsHotplugCallback = unsafe extern "C" fn(ctx: *mut c_void, connected: bool);

extern "C" {
    fn vds_list_cameras_json() -> *mut c_char;
    fn vds_free_string(ptr: *mut c_char);
    fn vds_tcc_status() -> i32;
    fn vds_capture_start(
        device_unique_id: *const c_char,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        gop_frames: u32,
        raw_tap_stride: u32,
        ctx: *mut c_void,
        on_encoded: Option<VdsEncodedCallback>,
        on_raw_tap: Option<VdsRawTapCallback>,
        on_vision: Option<VdsVisionCallback>,
        out_name_buf: *mut c_char,
        out_name_cap: i32,
    ) -> bool;
    fn vds_capture_stop();
    fn vds_capture_force_idr();
    fn vds_set_vision_enabled(enabled: bool);
    fn vds_set_raw_tap_enabled(enabled: bool);
    fn vds_set_hotplug_callback(ctx: *mut c_void, cb: Option<VdsHotplugCallback>);
}

#[derive(Deserialize)]
struct RawSwiftDevice {
    index: i32,
    unique_id: String,
    name: String,
    #[serde(default)]
    device_type: String,
    #[serde(default)]
    is_continuity: bool,
}

struct CallbackState {
    on_encoded: Box<dyn Fn(EncodedPacket) + Send + Sync>,
    on_raw_tap: Box<dyn Fn(RawTapFrame) + Send + Sync>,
    on_vision: Box<dyn Fn(u64, String) + Send + Sync>,
    logged_profile: AtomicBool,
    cached_sps_pps: Mutex<(Option<Bytes>, Option<Bytes>)>,
}

struct HotplugState {
    cb: Box<dyn Fn(bool) + Send + Sync>,
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

unsafe fn copy_optional_bytes(ptr: *const u8, len: u32) -> Option<Bytes> {
    if len == 0 || ptr.is_null() {
        None
    } else {
        Some(Bytes::copy_from_slice(std::slice::from_raw_parts(ptr, len as usize)))
    }
}

unsafe fn intern_optional_bytes(
    slot: &mut Option<Bytes>,
    ptr: *const u8,
    len: u32,
) -> Option<Bytes> {
    if len == 0 || ptr.is_null() {
        return None;
    }
    let slice = std::slice::from_raw_parts(ptr, len as usize);
    if let Some(existing) = slot.as_ref() {
        if existing.as_ref() == slice {
            return Some(existing.clone());
        }
    }
    let fresh = Bytes::copy_from_slice(slice);
    *slot = Some(fresh.clone());
    Some(fresh)
}

unsafe extern "C" fn encoded_trampoline(
    ctx: *mut c_void,
    seq: u64,
    pts_us: i64,
    is_keyframe: bool,
    width: u32,
    height: u32,
    nalu_len_size: u8,
    avcc_ptr: *const u8,
    avcc_len: u32,
    sps_ptr: *const u8,
    sps_len: u32,
    pps_ptr: *const u8,
    pps_len: u32,
    luma_mean: f32,
    frame_hash: u64,
) {
    if ctx.is_null() {
        return;
    }
    let state = &*(ctx as *const CallbackState);
    let Some(avcc_data) = copy_optional_bytes(avcc_ptr, avcc_len) else {
        return;
    };
    let (sps, pps) = if !sps_ptr.is_null() && sps_len > 0 || !pps_ptr.is_null() && pps_len > 0 {
        let mut guard = state.cached_sps_pps.lock();
        let sps = intern_optional_bytes(&mut guard.0, sps_ptr, sps_len);
        let pps = intern_optional_bytes(&mut guard.1, pps_ptr, pps_len);
        (sps, pps)
    } else {
        (None, None)
    };

    if is_keyframe && !state.logged_profile.swap(true, Ordering::Relaxed) {
        if let Some(ref s) = sps {
            if s.len() >= 4 {
                tracing::info!(
                    profile_level_id = format!("{:02x}{:02x}{:02x}", s[1], s[2], s[3]),
                    sps_len = s.len(),
                    "VideoToolbox H.264 first IDR SPS profile-level-id verified"
                );
            }
        }
    }

    (state.on_encoded)(EncodedPacket {
        seq,
        pts_us,
        capture_unix_ms: unix_ms_now(),
        is_keyframe,
        width,
        height,
        nalu_len_size,
        sps,
        pps,
        avcc_data,
        luma_mean,
        frame_hash,
    });
}

unsafe extern "C" fn raw_tap_trampoline(
    ctx: *mut c_void,
    seq: u64,
    pts_us: i64,
    width: u32,
    height: u32,
    rgba_ptr: *const u8,
    rgba_len: u32,
    luma_mean: f32,
) {
    if ctx.is_null() {
        return;
    }
    let state = &*(ctx as *const CallbackState);
    let Some(rgba_data) = copy_optional_bytes(rgba_ptr, rgba_len) else {
        return;
    };
    (state.on_raw_tap)(RawTapFrame {
        seq,
        width,
        height,
        timestamp_us: pts_us,
        luma_mean,
        rgba_data,
    });
}

unsafe extern "C" fn vision_trampoline(
    ctx: *mut c_void,
    seq: u64,
    json_ptr: *const u8,
    json_len: u32,
) {
    if ctx.is_null() || json_ptr.is_null() || json_len == 0 {
        return;
    }
    let state = &*(ctx as *const CallbackState);
    let slice = std::slice::from_raw_parts(json_ptr, json_len as usize);
    if let Ok(s) = std::str::from_utf8(slice) {
        (state.on_vision)(seq, s.to_owned());
    }
}

unsafe extern "C" fn hotplug_trampoline(ctx: *mut c_void, connected: bool) {
    if ctx.is_null() {
        return;
    }
    let state = &*(ctx as *const HotplugState);
    (state.cb)(connected);
}

pub struct MacOsCaptureBackend {
    active_state: Mutex<Option<*mut CallbackState>>,
    hotplug_state: Mutex<Option<*mut HotplugState>>,
}

unsafe impl Send for MacOsCaptureBackend {}
unsafe impl Sync for MacOsCaptureBackend {}

impl Default for MacOsCaptureBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsCaptureBackend {
    pub fn new() -> Self {
        Self {
            active_state: Mutex::new(None),
            hotplug_state: Mutex::new(None),
        }
    }
}

impl Drop for MacOsCaptureBackend {
    fn drop(&mut self) {
        self.stop();
        let prev_hp = self.hotplug_state.lock().take();
        unsafe {
            vds_set_hotplug_callback(std::ptr::null_mut(), None);
        }
        if let Some(ptr) = prev_hp {
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
    }
}

impl CaptureBackend for MacOsCaptureBackend {
    fn list_devices(&self) -> Vec<CameraDeviceInfo> {
        unsafe {
            let ptr = vds_list_cameras_json();
            if ptr.is_null() {
                return Vec::new();
            }
            let cstr = CStr::from_ptr(ptr);
            let json_str = cstr.to_string_lossy().into_owned();
            vds_free_string(ptr);

            let parsed: Vec<RawSwiftDevice> = serde_json::from_str(&json_str).unwrap_or_default();
            parsed
                .into_iter()
                .map(|d| {
                    let lower = d.name.to_lowercase();
                    let is_capture_card = super::discovery::CAPTURE_CARD_KEYWORDS
                        .iter()
                        .any(|kw| lower.contains(kw));
                    let device_type = if d.device_type.is_empty() {
                        if d.is_continuity {
                            "continuity".to_string()
                        } else {
                            "external".to_string()
                        }
                    } else {
                        d.device_type
                    };
                    CameraDeviceInfo {
                        index: d.index,
                        unique_id: d.unique_id,
                        name: d.name,
                        device_type,
                        is_capture_card,
                        is_continuity: d.is_continuity,
                        is_default: false,
                    }
                })
                .collect()
        }
    }

    fn check_tcc_permission(&self) -> i32 {
        unsafe { vds_tcc_status() }
    }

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
    ) -> Result<String, String> {
        self.stop();

        let uid_c = CString::new(device_unique_id)
            .map_err(|_| "Device unique_id contains interior null byte".to_string())?;

        let state_ptr = Box::into_raw(Box::new(CallbackState {
            on_encoded,
            on_raw_tap,
            on_vision,
            logged_profile: AtomicBool::new(false),
            cached_sps_pps: Mutex::new((None, None)),
        }));

        let mut name_buf = [0u8; 256];
        let ok = unsafe {
            vds_capture_start(
                uid_c.as_ptr(),
                width,
                height,
                fps,
                bitrate_bps,
                gop_frames,
                raw_tap_stride,
                state_ptr as *mut c_void,
                Some(encoded_trampoline),
                Some(raw_tap_trampoline),
                Some(vision_trampoline),
                name_buf.as_mut_ptr() as *mut c_char,
                name_buf.len() as i32,
            )
        };

        if !ok {
            unsafe {
                vds_capture_stop();
                drop(Box::from_raw(state_ptr));
            }
            return Err(format!(
                "Failed to start AVFoundation/VideoToolbox capture for unique_id={device_unique_id}"
            ));
        }

        *self.active_state.lock() = Some(state_ptr);
        let name = unsafe { CStr::from_ptr(name_buf.as_ptr() as *const c_char) }
            .to_string_lossy()
            .into_owned();
        Ok(name)
    }

    fn stop(&self) {
        let prev = self.active_state.lock().take();
        unsafe {
            vds_capture_stop();
        }
        if let Some(ptr) = prev {
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
    }

    fn force_idr(&self) {
        unsafe {
            vds_capture_force_idr();
        }
    }

    fn set_vision_enabled(&self, enabled: bool) {
        unsafe {
            vds_set_vision_enabled(enabled);
        }
    }

    fn set_raw_tap_enabled(&self, enabled: bool) {
        unsafe {
            vds_set_raw_tap_enabled(enabled);
        }
    }

    fn set_hotplug_callback(&self, cb: Box<dyn Fn(bool) + Send + Sync>) {
        let new_ptr = Box::into_raw(Box::new(HotplugState { cb }));
        let old = self.hotplug_state.lock().replace(new_ptr);
        unsafe {
            vds_set_hotplug_callback(new_ptr as *mut c_void, Some(hotplug_trampoline));
        }
        if let Some(old_ptr) = old {
            unsafe {
                drop(Box::from_raw(old_ptr));
            }
        }
    }
}
