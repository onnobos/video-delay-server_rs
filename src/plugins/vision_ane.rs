use super::{MediaPlugin, PluginCommand};
use crate::capture::CaptureBackend;
use crate::config::VisionAneConfig;
use crate::pipeline::ring_buffer::CvOverlayPayload;
use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub struct VisionAnePlugin {
    enabled: AtomicBool,
    cfg: RwLock<VisionAneConfig>,
    backend: Arc<dyn CaptureBackend>,
    cmd_tx: mpsc::Sender<PluginCommand>,
    last_centroid: Mutex<Option<(f32, f32)>>,
    last_clip_at: Mutex<Option<Instant>>,
}

impl VisionAnePlugin {
    pub fn new(
        initial_cfg: VisionAneConfig,
        backend: Arc<dyn CaptureBackend>,
        cmd_tx: mpsc::Sender<PluginCommand>,
    ) -> Arc<Self> {
        backend.set_vision_enabled(initial_cfg.enabled);
        Arc::new(Self {
            enabled: AtomicBool::new(initial_cfg.enabled),
            cfg: RwLock::new(initial_cfg),
            backend,
            cmd_tx,
            last_centroid: Mutex::new(None),
            last_clip_at: Mutex::new(None),
        })
    }

    /// Processes compact COCO JSON emitted by Apple `Vision.framework` (`VNDetectHumanBodyPoseRequest`
    /// + `VNDetectHumanRectanglesRequest`) running on the Apple Neural Engine.
    pub fn ingest_vision_json(&self, seq: u64, raw_json: &str) {
        if !self.is_enabled() {
            return;
        }
        let Ok(payload) = serde_json::from_str::<CvOverlayPayload>(raw_json) else {
            return;
        };

        // Compute normalized person centroid for motion-energy auto-clip trigger
        let centroid = compute_centroid(&payload);
        if let Some((cx, cy)) = centroid {
            let mut prev_guard = self.last_centroid.lock();
            if let Some((px, py)) = *prev_guard {
                let disp = ((cx - px).powi(2) + (cy - py).powi(2)).sqrt();
                let cfg = self.cfg.read().clone();
                if cfg.auto_clip_enabled && disp >= cfg.motion_threshold {
                    let mut clip_guard = self.last_clip_at.lock();
                    let ready = clip_guard
                        .map(|t| t.elapsed() >= Duration::from_secs(cfg.cooldown_seconds))
                        .unwrap_or(true);
                    if ready {
                        *clip_guard = Some(Instant::now());
                        let _ = self.cmd_tx.try_send(PluginCommand::SaveClip {
                            seconds: cfg.clip_seconds.clamp(5, 120),
                            tag: Some("ane_action".to_string()),
                        });
                    }
                }
            }
            *prev_guard = Some((cx, cy));
        }

        let _ = self
            .cmd_tx
            .try_send(PluginCommand::AttachOverlay { seq, payload });
    }
}

fn compute_centroid(payload: &CvOverlayPayload) -> Option<(f32, f32)> {
    if let Some(sk) = payload.skeletons.first() {
        let mut sx = 0.0f32;
        let mut sy = 0.0f32;
        let mut cnt = 0usize;
        for kp in &sk.keypoints {
            if kp[2] > 0.25 {
                sx += kp[0];
                sy += kp[1];
                cnt += 1;
            }
        }
        if cnt > 0 {
            return Some((sx / cnt as f32, sy / cnt as f32));
        }
    }
    payload
        .boxes
        .first()
        .map(|b| (b.x + b.w * 0.5, b.y + b.h * 0.5))
}

#[async_trait]
impl MediaPlugin for VisionAnePlugin {
    fn id(&self) -> &'static str {
        "vision_ane"
    }

    fn display_name(&self) -> &'static str {
        "Apple Neural Engine Vision (Pose & Auto-Clip)"
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn status_summary(&self) -> String {
        if !self.is_enabled() {
            "disabled".to_string()
        } else if self.cfg.read().auto_clip_enabled {
            "active (pose + auto-clip)".to_string()
        } else {
            "active (pose overlay)".to_string()
        }
    }

    fn current_config(&self) -> Value {
        let cfg = self.cfg.read();
        serde_json::json!({
            "enabled": cfg.enabled,
            "auto_clip_enabled": cfg.auto_clip_enabled,
            "motion_threshold": cfg.motion_threshold,
            "cooldown_seconds": cfg.cooldown_seconds,
            "clip_seconds": cfg.clip_seconds,
        })
    }

    async fn set_enabled(&self, enabled: bool, config: Value) -> Result<(), String> {
        {
            let mut cfg = self.cfg.write();
            cfg.enabled = enabled;
            if let Some(v) = config.get("auto_clip_enabled").and_then(|v| v.as_bool()) {
                cfg.auto_clip_enabled = v;
            }
            if let Some(v) = config.get("motion_threshold").and_then(|v| v.as_f64()) {
                cfg.motion_threshold = (v as f32).clamp(0.01, 0.9);
            }
            if let Some(v) = config.get("cooldown_seconds").and_then(|v| v.as_u64()) {
                cfg.cooldown_seconds = v.clamp(3, 300);
            }
            if let Some(v) = config.get("clip_seconds").and_then(|v| v.as_u64()) {
                cfg.clip_seconds = (v as u32).clamp(5, 120);
            }
        }
        self.enabled.store(enabled, Ordering::Relaxed);
        self.backend.set_vision_enabled(enabled);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CameraDeviceInfo, EncodedPacket, RawTapFrame};

    struct MockBackend;
    impl CaptureBackend for MockBackend {
        fn list_devices(&self) -> Vec<CameraDeviceInfo> {
            Vec::new()
        }
        fn check_tcc_permission(&self) -> i32 {
            3
        }
        fn start(
            &self,
            _device_unique_id: &str,
            _width: u32,
            _height: u32,
            _fps: u32,
            _bitrate_bps: u32,
            _gop_frames: u32,
            _raw_tap_stride: u32,
            _on_encoded: Box<dyn Fn(EncodedPacket) + Send + Sync>,
            _on_raw_tap: Box<dyn Fn(RawTapFrame) + Send + Sync>,
            _on_vision: Box<dyn Fn(u64, String) + Send + Sync>,
        ) -> Result<String, String> {
            Ok("mock".into())
        }
        fn stop(&self) {}
        fn force_idr(&self) {}
    }

    #[test]
    fn vision_ane_parses_overlay_and_triggers_motion_clip() {
        let (tx, mut rx) = mpsc::channel(16);
        let cfg = VisionAneConfig {
            enabled: true,
            auto_clip_enabled: true,
            motion_threshold: 0.1,
            cooldown_seconds: 30,
            clip_seconds: 15,
        };
        let plugin = VisionAnePlugin::new(cfg, Arc::new(MockBackend), tx);

        plugin.ingest_vision_json(
            10,
            r##"{"source_plugin":"vision_ane","boxes":[{"label":"person","confidence":0.9,"x":0.1,"y":0.1,"w":0.2,"h":0.4,"color":"#22c55e"}],"skeletons":[]}"##,
        );
        plugin.ingest_vision_json(
            13,
            r##"{"source_plugin":"vision_ane","boxes":[{"label":"person","confidence":0.9,"x":0.45,"y":0.1,"w":0.2,"h":0.4,"color":"#22c55e"}],"skeletons":[]}"##,
        );

        let mut saw_overlay = 0;
        let mut saw_clip = 0;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                PluginCommand::AttachOverlay { .. } => saw_overlay += 1,
                PluginCommand::SaveClip { seconds, .. } => {
                    assert_eq!(seconds, 15);
                    saw_clip += 1;
                }
            }
        }
        assert_eq!(saw_overlay, 2);
        assert_eq!(saw_clip, 1);
    }
}
