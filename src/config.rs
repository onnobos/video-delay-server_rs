use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureConfig {
    pub cam_unique_id: String,
    pub cam_name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub gop_frames: u32,
    pub raw_tap_stride: u32,
    pub downscale_oversized: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            cam_unique_id: String::new(),
            cam_name: String::new(),
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_bps: 5_000_000,
            gop_frames: 15,
            raw_tap_stride: 3,
            downscale_oversized: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DelayConfig {
    pub delay_seconds: u32,
    pub max_delay_seconds: u32,
    pub max_ring_bytes: usize,
}

impl Default for DelayConfig {
    fn default() -> Self {
        Self {
            delay_seconds: 5,
            max_delay_seconds: 120,
            max_ring_bytes: 128 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    pub show_timestamp: bool,
    pub show_fps: bool,
    pub show_camera_name: bool,
    pub show_cv_overlays: bool,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            show_timestamp: true,
            show_fps: true,
            show_camera_name: false,
            show_cv_overlays: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingConfig {
    pub record_on_stream: bool,
    pub recordings_dir: PathBuf,
    pub thumbnails_dir: PathBuf,
    pub logs_dir: PathBuf,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            record_on_stream: false,
            recordings_dir: PathBuf::from("recordings"),
            thumbnails_dir: PathBuf::from("thumbnails"),
            logs_dir: PathBuf::from("logs"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VisionAneConfig {
    pub enabled: bool,
    pub auto_clip_enabled: bool,
    pub motion_threshold: f32,
    pub cooldown_seconds: u64,
    pub clip_seconds: u32,
}

impl Default for VisionAneConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_clip_enabled: false,
            motion_threshold: 0.08,
            cooldown_seconds: 15,
            clip_seconds: 15,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub host: String,
    pub port: u16,
    pub api_token: String,
    pub ice_servers: Vec<String>,
    pub capture: CaptureConfig,
    pub delay: DelayConfig,
    pub overlays: OverlayConfig,
    pub recording: RecordingConfig,
    pub vision_ane: VisionAneConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".to_string(),
            port: 8001,
            api_token: String::new(),
            ice_servers: Vec::new(),
            capture: CaptureConfig::default(),
            delay: DelayConfig::default(),
            overlays: OverlayConfig::default(),
            recording: RecordingConfig::default(),
            vision_ane: VisionAneConfig::default(),
        }
    }
}

impl AppConfig {
    pub fn load_or_default(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(raw) => match toml::from_str::<AppConfig>(&raw) {
                Ok(mut cfg) => {
                    cfg.normalize();
                    cfg
                }
                Err(e) => {
                    tracing::warn!("Failed to parse {}: {e}; using defaults", path.display());
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let serialized = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(path, serialized).map_err(|e| e.to_string())
    }

    pub fn normalize(&mut self) {
        self.delay.max_delay_seconds = self.delay.max_delay_seconds.clamp(5, 120);
        self.delay.delay_seconds = self
            .delay
            .delay_seconds
            .clamp(1, self.delay.max_delay_seconds);
        self.capture.fps = self.capture.fps.clamp(5, 60);
        self.capture.width = (self.capture.width.clamp(320, 3840) / 2) * 2;
        self.capture.height = (self.capture.height.clamp(240, 2160) / 2) * 2;
        self.capture.gop_frames = self.capture.gop_frames.clamp(5, 60);
        if self.capture.downscale_oversized && (self.capture.width > 1280 || self.capture.height > 720) {
            self.capture.width = 1280;
            self.capture.height = 720;
        }
    }

    pub fn runtime_settings(&self) -> RuntimeSettings {
        RuntimeSettings {
            delay_seconds: self.delay.delay_seconds,
            fps: self.capture.fps,
            width: self.capture.width,
            height: self.capture.height,
            bitrate_bps: self.capture.bitrate_bps,
            show_timestamp: self.overlays.show_timestamp,
            show_fps: self.overlays.show_fps,
            show_camera_name: self.overlays.show_camera_name,
            show_cv_overlays: self.overlays.show_cv_overlays,
            record_on_stream: self.recording.record_on_stream,
            downscale_oversized: self.capture.downscale_oversized,
            cam_unique_id: self.capture.cam_unique_id.clone(),
            cam_name: self.capture.cam_name.clone(),
        }
    }

    pub fn apply_patch(&mut self, patch: &SettingsPatch) -> (bool, bool) {
        let mut restart_capture = false;
        let mut delay_changed = false;

        if let Some(d) = patch.delay_seconds {
            let clamped = d.clamp(1, self.delay.max_delay_seconds);
            if clamped != self.delay.delay_seconds {
                self.delay.delay_seconds = clamped;
                delay_changed = true;
            }
        }
        if let Some(fps) = patch.fps {
            let clamped = fps.clamp(5, 60);
            if clamped != self.capture.fps {
                self.capture.fps = clamped;
                restart_capture = true;
            }
        }
        if let Some(w) = patch.width {
            let even = (w.clamp(320, 3840) / 2) * 2;
            if even != self.capture.width {
                self.capture.width = even;
                restart_capture = true;
            }
        }
        if let Some(h) = patch.height {
            let even = (h.clamp(240, 2160) / 2) * 2;
            if even != self.capture.height {
                self.capture.height = even;
                restart_capture = true;
            }
        }
        if let Some(b) = patch.bitrate_bps {
            let clamped = b.clamp(500_000, 25_000_000);
            if clamped != self.capture.bitrate_bps {
                self.capture.bitrate_bps = clamped;
                restart_capture = true;
            }
        }
        if let Some(v) = patch.downscale_oversized {
            if v != self.capture.downscale_oversized {
                self.capture.downscale_oversized = v;
                restart_capture = true;
            }
        }
        if let Some(v) = patch.show_timestamp {
            self.overlays.show_timestamp = v;
        }
        if let Some(v) = patch.show_fps {
            self.overlays.show_fps = v;
        }
        if let Some(v) = patch.show_camera_name {
            self.overlays.show_camera_name = v;
        }
        if let Some(v) = patch.show_cv_overlays {
            self.overlays.show_cv_overlays = v;
        }
        if let Some(v) = patch.record_on_stream {
            self.recording.record_on_stream = v;
        }
        self.normalize();
        (delay_changed, restart_capture)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeSettings {
    pub delay_seconds: u32,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub bitrate_bps: u32,
    pub show_timestamp: bool,
    pub show_fps: bool,
    pub show_camera_name: bool,
    pub show_cv_overlays: bool,
    pub record_on_stream: bool,
    pub downscale_oversized: bool,
    pub cam_unique_id: String,
    pub cam_name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SettingsPatch {
    pub delay_seconds: Option<u32>,
    pub fps: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bitrate_bps: Option<u32>,
    pub show_timestamp: Option<bool>,
    pub show_fps: Option<bool>,
    pub show_camera_name: Option<bool>,
    pub show_cv_overlays: Option<bool>,
    pub record_on_stream: Option<bool>,
    pub downscale_oversized: Option<bool>,
}
