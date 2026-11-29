pub mod metrics;
pub mod mp4_muxer;
pub mod ring_buffer;

use crate::capture::discovery::{annotate_default_device, select_preferred_device};
#[cfg(target_os = "macos")]
use crate::capture::macos::MacOsCaptureBackend;
use crate::capture::test_pattern::TestPatternRunner;
use crate::capture::{CameraDeviceInfo, CaptureBackend, EncodedPacket, RawTapFrame};
use crate::config::{AppConfig, RuntimeSettings, SettingsPatch};
use crate::pipeline::metrics::{FrameHealthSummary, MetricsTracker};
use crate::pipeline::mp4_muxer::{
    render_snapshot_jpeg, write_clip_instant, ClipExportInfo, Mp4RecorderHandle,
    SnapshotOverlayInfo,
};
use crate::pipeline::ring_buffer::{CvOverlayPayload, EncodedFrame, GopRingBuffer, PlayheadFrame};
use crate::plugins::{PluginCommand, PluginManager};
use arc_swap::ArcSwap;
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc, Mutex as AsyncMutex};

#[derive(Debug, Serialize)]
struct TelemetryView<'a> {
    seq: u64,
    capture_unix_ms: u64,
    fps: f32,
    camera_name: &'a str,
    delay_seconds: u32,
    buffering: bool,
    buffered_seconds: f32,
    paused: bool,
    show_timestamp: bool,
    show_fps: bool,
    show_camera_name: bool,
    show_cv_overlays: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cv: Option<&'a CvOverlayPayload>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TelemetryMessage {
    pub seq: u64,
    pub capture_unix_ms: u64,
    pub fps: f32,
    pub camera_name: String,
    pub delay_seconds: u32,
    pub buffering: bool,
    pub buffered_seconds: f32,
    pub paused: bool,
    pub show_timestamp: bool,
    pub show_fps: bool,
    pub show_camera_name: bool,
    pub show_cv_overlays: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cv: Option<CvOverlayPayload>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub running: bool,
    pub streaming: bool,
    pub recording: bool,
    pub paused: bool,
    pub test_pattern_active: bool,
    pub active_camera_name: String,
    pub active_camera_unique_id: String,
    pub delay_seconds: u32,
    pub buffered_seconds: f32,
    pub ring_frames: usize,
    pub ring_bytes: usize,
    pub active_recording_file: Option<String>,
    pub settings: RuntimeSettings,
    pub health: FrameHealthSummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct VideoEntry {
    pub filename: String,
    pub url: String,
    pub thumbnail_url: Option<String>,
    pub size: u64,
    pub modified_unix: u64,
}

pub struct StreamManager {
    config_path: PathBuf,
    config: ArcSwap<AppConfig>,
    config_write_lock: Mutex<()>,
    backend: Arc<dyn CaptureBackend>,
    test_pattern: RwLock<Option<TestPatternRunner>>,
    ring_buffer: Arc<RwLock<GopRingBuffer>>,
    metrics: Arc<MetricsTracker>,
    playhead_tx: broadcast::Sender<Arc<PlayheadFrame>>,
    telemetry_tx: broadcast::Sender<Arc<String>>,
    recorder: AsyncMutex<Option<Mp4RecorderHandle>>,
    plugin_manager: Arc<PluginManager>,
    running: AtomicBool,
    streaming: AtomicBool,
    test_pattern_active: AtomicBool,
    raw_tap_enabled: Arc<AtomicBool>,
    active_cam_name: RwLock<String>,
    active_cam_uid: RwLock<String>,
    active_cam_arc: RwLock<Arc<str>>,
    cached_cameras: RwLock<Option<Vec<CameraDeviceInfo>>>,
    peer_count_fn: RwLock<Option<Arc<dyn Fn() -> usize + Send + Sync>>>,
    ticker_started: AtomicBool,
    last_capture_at: Arc<RwLock<Instant>>,
    hotplug_dirty: AtomicBool,
}

#[cfg(not(target_os = "macos"))]
struct DummyCaptureBackend;
#[cfg(not(target_os = "macos"))]
impl CaptureBackend for DummyCaptureBackend {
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
        Err("Native capture backend unavailable on non-macOS host".into())
    }
    fn stop(&self) {}
    fn force_idr(&self) {}
}

impl StreamManager {
    pub fn new(
        config_path: PathBuf,
        mut config: AppConfig,
        plugin_manager: Arc<PluginManager>,
        cmd_rx: mpsc::Receiver<PluginCommand>,
    ) -> Arc<Self> {
        config.normalize();
        let max_frames = (config.delay.max_delay_seconds as usize) * 60;
        let ring_buffer = Arc::new(RwLock::new(GopRingBuffer::new(
            config.delay.delay_seconds,
            max_frames,
            config.delay.max_ring_bytes,
        )));
        let (playhead_tx, _) = broadcast::channel(64);
        let (telemetry_tx, _) = broadcast::channel(64);

        #[cfg(target_os = "macos")]
        let backend: Arc<dyn CaptureBackend> = Arc::new(MacOsCaptureBackend::new());
        #[cfg(not(target_os = "macos"))]
        let backend: Arc<dyn CaptureBackend> = Arc::new(DummyCaptureBackend);

        let raw_tap_enabled = Arc::new(AtomicBool::new(false));
        let backend_raw = Arc::clone(&backend);
        let raw_flag_cb = Arc::clone(&raw_tap_enabled);
        plugin_manager.set_raw_tap_callback(Arc::new(move |active| {
            raw_flag_cb.store(active, Ordering::Relaxed);
            backend_raw.set_raw_tap_enabled(active);
        }));

        let mgr = Arc::new(Self {
            config_path,
            config: ArcSwap::from_pointee(config),
            config_write_lock: Mutex::new(()),
            backend,
            test_pattern: RwLock::new(None),
            ring_buffer,
            metrics: Arc::new(MetricsTracker::new()),
            playhead_tx,
            telemetry_tx,
            recorder: AsyncMutex::new(None),
            plugin_manager,
            running: AtomicBool::new(false),
            streaming: AtomicBool::new(false),
            test_pattern_active: AtomicBool::new(false),
            raw_tap_enabled,
            active_cam_name: RwLock::new("None".to_string()),
            active_cam_uid: RwLock::new(String::new()),
            active_cam_arc: RwLock::new(Arc::from("None")),
            cached_cameras: RwLock::new(None),
            peer_count_fn: RwLock::new(None),
            ticker_started: AtomicBool::new(false),
            last_capture_at: Arc::new(RwLock::new(Instant::now())),
            hotplug_dirty: AtomicBool::new(false),
        });

        mgr.spawn_plugin_command_loop(cmd_rx);
        mgr
    }

    pub fn backend(&self) -> Arc<dyn CaptureBackend> {
        Arc::clone(&self.backend)
    }

    pub fn ring_buffer(&self) -> Arc<RwLock<GopRingBuffer>> {
        Arc::clone(&self.ring_buffer)
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming.load(Ordering::Relaxed)
    }

    pub fn notify_hotplug(&self, connected: bool) {
        *self.cached_cameras.write() = None;
        if connected && self.running.load(Ordering::Relaxed) && self.streaming.load(Ordering::Relaxed) {
            self.hotplug_dirty.store(true, Ordering::Relaxed);
        }
    }

    pub fn set_peer_count_provider(&self, f: Arc<dyn Fn() -> usize + Send + Sync>) {
        *self.peer_count_fn.write() = Some(f);
    }

    pub fn peer_count(&self) -> usize {
        self.peer_count_fn
            .read()
            .as_ref()
            .map(|f| f())
            .unwrap_or(0)
    }

    pub fn config_arc(&self) -> Arc<AppConfig> {
        self.config.load_full()
    }

    pub fn config_snapshot(&self) -> AppConfig {
        (**self.config.load()).clone()
    }

    pub fn config_path(&self) -> &PathBuf {
        &self.config_path
    }

    pub fn metrics(&self) -> Arc<MetricsTracker> {
        Arc::clone(&self.metrics)
    }

    pub fn tcc_status(&self) -> i32 {
        self.backend.check_tcc_permission()
    }

    pub fn subscribe_playhead(&self) -> broadcast::Receiver<Arc<PlayheadFrame>> {
        self.playhead_tx.subscribe()
    }

    pub fn subscribe_telemetry(&self) -> broadcast::Receiver<Arc<String>> {
        self.telemetry_tx.subscribe()
    }

    pub fn telemetry_sender(&self) -> broadcast::Sender<Arc<String>> {
        self.telemetry_tx.clone()
    }

    pub fn plugin_manager(&self) -> Arc<PluginManager> {
        Arc::clone(&self.plugin_manager)
    }

    pub fn list_cameras(&self) -> Vec<CameraDeviceInfo> {
        let cfg = self.config.load();
        if let Some(ref cached) = *self.cached_cameras.read() {
            return annotate_default_device(
                cached.clone(),
                &cfg.capture.cam_unique_id,
                &cfg.capture.cam_name,
            );
        }
        let devices = self.backend.list_devices();
        *self.cached_cameras.write() = Some(devices.clone());
        annotate_default_device(devices, &cfg.capture.cam_unique_id, &cfg.capture.cam_name)
    }

    pub fn start_playhead_ticker(self: &Arc<Self>) {
        if self.ticker_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let mut hold_tick_counter: u32 = 0;
            let mut next_deadline = tokio::time::Instant::now();
            let mut last_recover_attempt = Instant::now() - Duration::from_secs(10);

            loop {
                tokio::time::sleep_until(next_deadline).await;

                if !mgr.running.load(Ordering::Relaxed) || !mgr.streaming.load(Ordering::Relaxed) {
                    let idle_fps = mgr.config.load().capture.fps.max(5);
                    next_deadline = tokio::time::Instant::now()
                        + Duration::from_secs_f64(1.0 / idle_fps as f64);
                    continue;
                }

                // Hot-plug / zero-FPS watchdog recovery (5s cooldown)
                let stalled = mgr.last_capture_at.read().elapsed() > Duration::from_secs(3);
                let hotplug = mgr.hotplug_dirty.swap(false, Ordering::Relaxed);
                if (stalled || hotplug) && last_recover_attempt.elapsed() >= Duration::from_secs(5) {
                    last_recover_attempt = Instant::now();
                    if !mgr.test_pattern_active.load(Ordering::Relaxed) || hotplug {
                        tracing::warn!("Capture watchdog triggered recovery (stalled={stalled}, hotplug={hotplug})");
                        let _ = mgr.start_server_capture(false).await;
                        next_deadline = tokio::time::Instant::now() + Duration::from_millis(20);
                        continue;
                    }
                }

                let selected_opt = mgr.ring_buffer.write().select_playhead();
                let Some(selected) = selected_opt else {
                    next_deadline = tokio::time::Instant::now() + Duration::from_millis(4);
                    continue;
                };

                let base_us = selected.duration_us.clamp(5_000, 200_000);
                let paced_us = if !selected.paused
                    && !selected.buffering
                    && selected.drift_us.abs() > 40_000
                {
                    let max_adj = (base_us as f64) * 0.04;
                    let adj = ((selected.drift_us as f64) * 0.05).clamp(-max_adj, max_adj);
                    ((base_us as f64) - adj).round().clamp(5_000.0, 220_000.0) as u64
                } else {
                    base_us
                };
                let step = Duration::from_micros(paced_us);
                let now_tok = tokio::time::Instant::now();
                if now_tok > next_deadline + step * 3 {
                    next_deadline = now_tok + step;
                } else {
                    next_deadline += step;
                }

                let paused = selected.paused;
                hold_tick_counter = hold_tick_counter.wrapping_add(1);
                let should_tick = if paused {
                    let active_fps = mgr.config.load().capture.fps.max(5);
                    // When paused, emit frame-hold telemetry at ~2 Hz without advancing timeline
                    hold_tick_counter.is_multiple_of((active_fps / 2).max(1))
                } else {
                    true
                };

                if should_tick {
                    let need_annexb = !paused
                        && (mgr.playhead_tx.receiver_count() > 0
                            || mgr.plugin_manager.has_annexb_consumers());
                    let playhead_arc = Arc::new(selected.into_playhead_frame(need_annexb));

                    if !paused {
                        if !playhead_arc.buffering {
                            mgr.metrics.record_tx();
                            if let Ok(rec) = mgr.recorder.try_lock() {
                                if let Some(ref handle) = *rec {
                                    if !handle.try_push(Arc::clone(&playhead_arc.frame)) {
                                        mgr.metrics.record_drop();
                                    }
                                }
                            }
                        }

                        if mgr.playhead_tx.receiver_count() > 0 {
                            let _ = mgr.playhead_tx.send(Arc::clone(&playhead_arc));
                        }
                        mgr.plugin_manager.dispatch_encoded(Arc::clone(&playhead_arc));
                    }

                    if mgr.telemetry_tx.receiver_count() > 0 {
                        let cfg = mgr.config.load();
                        let telemetry = TelemetryView {
                            seq: playhead_arc.frame.seq,
                            capture_unix_ms: playhead_arc.frame.capture_unix_ms,
                            fps: playhead_arc.frame.measured_fps,
                            camera_name: &playhead_arc.frame.camera_name,
                            delay_seconds: cfg.delay.delay_seconds,
                            paused,
                            buffering: playhead_arc.buffering,
                            buffered_seconds: (playhead_arc.buffered_seconds * 10.0).round() / 10.0,
                            show_timestamp: cfg.overlays.show_timestamp,
                            show_fps: cfg.overlays.show_fps,
                            show_camera_name: cfg.overlays.show_camera_name,
                            show_cv_overlays: cfg.overlays.show_cv_overlays,
                            cv: if cfg.overlays.show_cv_overlays {
                                playhead_arc.cv_overlay.as_deref()
                            } else {
                                None
                            },
                        };
                        if let Ok(json) = serde_json::to_string(&telemetry) {
                            let _ = mgr.telemetry_tx.send(Arc::new(json));
                        }
                    }
                }
            }
        });
    }

    fn spawn_plugin_command_loop(self: &Arc<Self>, mut cmd_rx: mpsc::Receiver<PluginCommand>) {
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    PluginCommand::AttachOverlay { seq, payload } => {
                        let now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        mgr.ring_buffer.write().attach_cv_overlay(seq, now_ms, Arc::new(payload));
                    }
                    PluginCommand::SaveClip { seconds, tag } => {
                        tracing::info!("Plugin triggered instant clip save ({seconds}s, tag={tag:?})");
                        if let Err(e) = mgr.export_clip(seconds).await {
                            tracing::warn!("Plugin-triggered clip export failed: {e}");
                        }
                    }
                }
            }
        });
    }

    pub async fn start_server_capture(&self, force_test_pattern: bool) -> Result<String, String> {
        self.stop_capture_only();
        self.ring_buffer.write().clear();
        *self.cached_cameras.write() = None;

        let cfg = self.config.load_full();
        let devices = self.backend.list_devices();

        if force_test_pattern || devices.is_empty() {
            return self.start_test_pattern_internal(&cfg);
        }

        let selected = select_preferred_device(&devices, &cfg.capture.cam_unique_id, &cfg.capture.cam_name)
            .ok_or_else(|| "No camera device found".to_string())?;

        let cam_arc: Arc<str> = Arc::from(selected.name.as_str());
        *self.active_cam_name.write() = selected.name.clone();
        *self.active_cam_uid.write() = selected.unique_id.clone();
        *self.active_cam_arc.write() = Arc::clone(&cam_arc);

        let rb = Arc::clone(&self.ring_buffer);
        let metrics = Arc::clone(&self.metrics);
        let cam_for_cb = Arc::clone(&cam_arc);
        *self.last_capture_at.write() = Instant::now();
        let last_cap_cb = Arc::clone(&self.last_capture_at);

        let on_encoded: Box<dyn Fn(EncodedPacket) + Send + Sync> = Box::new(move |pkt| {
            *last_cap_cb.write() = Instant::now();
            let measured_fps = metrics.record_capture(pkt.luma_mean, pkt.frame_hash);
            let frame = Arc::new(EncodedFrame {
                seq: pkt.seq,
                pts_us: pkt.pts_us,
                capture_unix_ms: pkt.capture_unix_ms,
                is_keyframe: pkt.is_keyframe,
                width: pkt.width,
                height: pkt.height,
                nalu_len_size: pkt.nalu_len_size,
                sps: pkt.sps,
                pps: pkt.pps,
                avcc_data: pkt.avcc_data,
                camera_name: Arc::clone(&cam_for_cb),
                measured_fps,
            });
            rb.write().push(frame);
        });

        let pm = Arc::clone(&self.plugin_manager);
        let on_raw_tap: Box<dyn Fn(RawTapFrame) + Send + Sync> = Box::new(move |raw| {
            pm.dispatch_raw(Arc::new(raw));
        });

        let pm_vis = Arc::clone(&self.plugin_manager);
        let on_vision: Box<dyn Fn(u64, String) + Send + Sync> = Box::new(move |seq, json| {
            if let Some(vis) = pm_vis.vision_ane() {
                vis.ingest_vision_json(seq, &json);
            }
        });

        match self.backend.start(
            &selected.unique_id,
            cfg.capture.width,
            cfg.capture.height,
            cfg.capture.fps,
            cfg.capture.bitrate_bps,
            cfg.capture.gop_frames,
            cfg.capture.raw_tap_stride,
            on_encoded,
            on_raw_tap,
            on_vision,
        ) {
            Ok(resolved_name) => {
                *self.active_cam_name.write() = resolved_name.clone();
                *self.active_cam_arc.write() = Arc::from(resolved_name.as_str());
                self.test_pattern_active.store(false, Ordering::Relaxed);
                self.running.store(true, Ordering::Relaxed);
                self.streaming.store(true, Ordering::Relaxed);
                Ok(resolved_name)
            }
            Err(e) => {
                tracing::warn!("Camera start failed ({e}); falling back to synthetic test pattern");
                self.start_test_pattern_internal(&cfg)
            }
        }
    }

    fn start_test_pattern_internal(&self, cfg: &AppConfig) -> Result<String, String> {
        let name = "Synthetic SMPTE Test Pattern".to_string();
        let cam_arc: Arc<str> = Arc::from(name.as_str());
        *self.active_cam_name.write() = name.clone();
        *self.active_cam_uid.write() = "synthetic:test-pattern".to_string();
        *self.active_cam_arc.write() = Arc::clone(&cam_arc);

        let rb = Arc::clone(&self.ring_buffer);
        let metrics = Arc::clone(&self.metrics);
        *self.last_capture_at.write() = Instant::now();
        let last_cap_tp = Arc::clone(&self.last_capture_at);
        let on_encoded: Arc<dyn Fn(EncodedPacket) + Send + Sync> = Arc::new(move |pkt| {
            *last_cap_tp.write() = Instant::now();
            let measured_fps = metrics.record_capture(pkt.luma_mean, pkt.frame_hash);
            let frame = Arc::new(EncodedFrame {
                seq: pkt.seq,
                pts_us: pkt.pts_us,
                capture_unix_ms: pkt.capture_unix_ms,
                is_keyframe: pkt.is_keyframe,
                width: pkt.width,
                height: pkt.height,
                nalu_len_size: pkt.nalu_len_size,
                sps: pkt.sps,
                pps: pkt.pps,
                avcc_data: pkt.avcc_data,
                camera_name: Arc::clone(&cam_arc),
                measured_fps,
            });
            rb.write().push(frame);
        });

        let pm = Arc::clone(&self.plugin_manager);
        let on_raw_tap: Arc<dyn Fn(RawTapFrame) + Send + Sync> = Arc::new(move |raw| {
            pm.dispatch_raw(Arc::new(raw));
        });

        let runner = TestPatternRunner::start(
            cfg.capture.width,
            cfg.capture.height,
            cfg.capture.fps,
            cfg.capture.bitrate_bps,
            cfg.capture.gop_frames,
            cfg.capture.raw_tap_stride,
            Arc::clone(&self.raw_tap_enabled),
            on_encoded,
            on_raw_tap,
        )?;
        *self.test_pattern.write() = Some(runner);
        self.test_pattern_active.store(true, Ordering::Relaxed);
        self.running.store(true, Ordering::Relaxed);
        self.streaming.store(true, Ordering::Relaxed);
        Ok(name)
    }

    fn stop_capture_only(&self) {
        self.backend.stop();
        if let Some(mut tp) = self.test_pattern.write().take() {
            tp.stop();
        }
        self.test_pattern_active.store(false, Ordering::Relaxed);
    }

    pub async fn stop_server(&self) {
        self.streaming.store(false, Ordering::Relaxed);
        self.running.store(false, Ordering::Relaxed);
        let _ = self.stop_recording().await;
        self.stop_capture_only();
        self.ring_buffer.write().clear();
    }

    pub async fn start_stream(&self) -> Result<(), String> {
        if !self.running.load(Ordering::Relaxed) {
            self.start_server_capture(false).await?;
        }
        self.streaming.store(true, Ordering::Relaxed);
        if self.config.load().recording.record_on_stream {
            let _ = self.start_recording().await;
        }
        Ok(())
    }

    pub async fn stop_stream(&self) {
        self.stop_server().await;
    }

    pub fn pause_stream(&self) {
        self.ring_buffer.write().pause();
    }

    pub fn resume_stream(&self) {
        self.ring_buffer.write().resume();
    }

    pub async fn select_camera(&self, unique_id_or_index: &str) -> Result<String, String> {
        *self.cached_cameras.write() = None;
        let devices = self.backend.list_devices();
        let chosen = if let Ok(idx) = unique_id_or_index.parse::<i32>() {
            devices.into_iter().find(|d| d.index == idx)
        } else {
            devices
                .into_iter()
                .find(|d| d.unique_id == unique_id_or_index || d.name == unique_id_or_index)
        }
        .ok_or_else(|| format!("Camera '{unique_id_or_index}' not found"))?;

        {
            let _g = self.config_write_lock.lock();
            let mut cfg = (**self.config.load()).clone();
            cfg.capture.cam_unique_id = chosen.unique_id.clone();
            cfg.capture.cam_name = chosen.name.clone();
            let _ = cfg.save(&self.config_path);
            self.config.store(Arc::new(cfg));
        }

        if self.running.load(Ordering::Relaxed) {
            self.start_server_capture(false).await
        } else {
            *self.active_cam_name.write() = chosen.name.clone();
            *self.active_cam_uid.write() = chosen.unique_id.clone();
            *self.active_cam_arc.write() = Arc::from(chosen.name.as_str());
            Ok(chosen.name)
        }
    }

    pub async fn update_settings(&self, patch: SettingsPatch) -> RuntimeSettings {
        let (delay_changed, restart_capture, new_delay, runtime) = {
            let _g = self.config_write_lock.lock();
            let mut cfg = (**self.config.load()).clone();
            let (d_chg, r_cap) = cfg.apply_patch(&patch);
            let _ = cfg.save(&self.config_path);
            let res = (d_chg, r_cap, cfg.delay.delay_seconds, cfg.runtime_settings());
            self.config.store(Arc::new(cfg));
            res
        };

        if delay_changed {
            self.ring_buffer.write().set_delay(new_delay);
        }
        if restart_capture && self.running.load(Ordering::Relaxed) {
            let use_tp = self.test_pattern_active.load(Ordering::Relaxed);
            let _ = self.start_server_capture(use_tp).await;
        }
        runtime
    }

    pub async fn start_recording(&self) -> Result<String, String> {
        let mut guard = self.recorder.lock().await;
        if let Some(ref handle) = *guard {
            return Ok(handle.filename.clone());
        }
        let cfg = self.config.load();
        let handle = Mp4RecorderHandle::start(
            &cfg.recording.recordings_dir,
            &cfg.recording.thumbnails_dir,
            cfg.capture.fps,
            "recording",
        )?;
        let fname = handle.filename.clone();
        *guard = Some(handle);
        Ok(fname)
    }

    pub async fn stop_recording(&self) -> Result<Option<ClipExportInfo>, String> {
        let maybe_handle = self.recorder.lock().await.take();
        let Some(handle) = maybe_handle else {
            return Ok(None);
        };
        let res = handle.stop().await?;
        if let Some(ref info) = res {
            let full_path = self.config.load().recording.recordings_dir.join(&info.filename);
            self.plugin_manager.notify_clip_saved(&full_path);
        }
        Ok(res)
    }

    pub async fn export_clip(&self, seconds: u32) -> Result<ClipExportInfo, String> {
        self.export_clip_at(None, seconds).await
    }

    pub async fn export_clip_at(
        &self,
        end_seq: Option<u64>,
        seconds: u32,
    ) -> Result<ClipExportInfo, String> {
        let frames = self.ring_buffer.read().export_window(end_seq, seconds);
        let cfg = self.config.load_full();
        let rec_dir = cfg.recording.recordings_dir.clone();
        let thumb_dir = cfg.recording.thumbnails_dir.clone();
        let fps = cfg.capture.fps;

        let info = tokio::task::spawn_blocking(move || {
            write_clip_instant(&frames, &rec_dir, &thumb_dir, "clip", fps)
        })
        .await
        .map_err(|e| format!("Clip export task panicked: {e}"))??;

        let full_path = cfg.recording.recordings_dir.join(&info.filename);
        self.plugin_manager.notify_clip_saved(&full_path);
        Ok(info)
    }

    pub async fn take_snapshot(&self, burn_overlays: bool, live_source: bool) -> Result<Vec<u8>, String> {
        let (gop_frames, cv_overlay) = self.ring_buffer.read().gop_slice_for_snapshot(live_source);
        if gop_frames.is_empty() {
            return Err("No frames buffered yet for snapshot".into());
        }
        let last = gop_frames.last().unwrap();
        let cfg = self.config.load();
        let ov_info = SnapshotOverlayInfo {
            timestamp_ms: last.capture_unix_ms,
            fps: last.measured_fps,
            camera_name: last.camera_name.to_string(),
            show_timestamp: cfg.overlays.show_timestamp,
            show_fps: cfg.overlays.show_fps,
            show_camera_name: cfg.overlays.show_camera_name,
            show_cv_overlays: cfg.overlays.show_cv_overlays,
            cv: cv_overlay,
        };

        tokio::task::spawn_blocking(move || render_snapshot_jpeg(&gop_frames, Some(&ov_info), burn_overlays))
            .await
            .map_err(|e| format!("Snapshot task panicked: {e}"))?
    }

    pub fn list_videos(&self) -> Vec<VideoEntry> {
        let cfg = self.config.load();
        let Ok(entries) = std::fs::read_dir(&cfg.recording.recordings_dir) else {
            return Vec::new();
        };
        let mut videos: Vec<VideoEntry> = entries
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.ends_with(".mp4") {
                    return None;
                }
                let meta = e.metadata().ok()?;
                let modified_unix = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let stem = name.trim_end_matches(".mp4");
                let thumb_file = format!("{stem}.jpg");
                let thumb_url = if cfg.recording.thumbnails_dir.join(&thumb_file).exists() {
                    Some(format!("/thumbnails/{thumb_file}"))
                } else {
                    None
                };
                Some(VideoEntry {
                    url: format!("/recordings/{name}"),
                    filename: name,
                    thumbnail_url: thumb_url,
                    size: meta.len(),
                    modified_unix,
                })
            })
            .collect();
        videos.sort_by_key(|a| std::cmp::Reverse(a.modified_unix));
        videos
    }

    pub fn delete_video(&self, filename: &str) -> Result<(), String> {
        if filename.is_empty()
            || filename.contains('/')
            || filename.contains('\\')
            || filename.contains("..")
            || filename.contains('\0')
            || !filename.ends_with(".mp4")
        {
            return Err("Invalid filename".into());
        }
        let cfg = self.config.load();
        let rec_dir = cfg.recording.recordings_dir.canonicalize().map_err(|e| e.to_string())?;
        let target = rec_dir.join(filename);
        if !target.exists() {
            return Err("Recording not found".into());
        }
        let canon_target = target.canonicalize().map_err(|e| e.to_string())?;
        if !canon_target.starts_with(&rec_dir) {
            return Err("Path traversal denied".into());
        }
        std::fs::remove_file(&canon_target).map_err(|e| e.to_string())?;
        let thumb_name = format!("{}.jpg", filename.trim_end_matches(".mp4"));
        let thumb_path = cfg.recording.thumbnails_dir.join(thumb_name);
        if thumb_path.exists() {
            let _ = std::fs::remove_file(thumb_path);
        }
        Ok(())
    }

    pub async fn status(&self) -> ServerStatus {
        let cfg = self.config.load();
        let (paused, buffered_sec, ring_frames, ring_bytes) = {
            let rb = self.ring_buffer.read();
            (
                rb.is_paused(),
                (rb.buffered_seconds() * 10.0).round() / 10.0,
                rb.len(),
                rb.total_bytes(),
            )
        };
        let rec_file = self
            .recorder
            .lock()
            .await
            .as_ref()
            .map(|r| r.filename.clone());

        ServerStatus {
            running: self.running.load(Ordering::Relaxed),
            streaming: self.streaming.load(Ordering::Relaxed),
            recording: rec_file.is_some(),
            paused,
            test_pattern_active: self.test_pattern_active.load(Ordering::Relaxed),
            active_camera_name: self.active_cam_name.read().clone(),
            active_camera_unique_id: self.active_cam_uid.read().clone(),
            delay_seconds: cfg.delay.delay_seconds,
            buffered_seconds: buffered_sec,
            ring_frames,
            ring_bytes,
            active_recording_file: rec_file,
            settings: cfg.runtime_settings(),
            health: self.metrics.summary(),
        }
    }
}
