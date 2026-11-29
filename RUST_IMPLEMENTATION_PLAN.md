# Video Delay Server — Architecture & Implementation Reference

This document describes how the current Rust + native Swift/VideoToolbox codebase works. For day-to-day setup and API usage, see [README.md](README.md).

## 1. Design Goals

- **Encode once**: Camera frames are hardware-encoded once in VideoToolbox (Constrained Baseline H.264) at ingest and stored as length-prefixed AVCC bytes. WebRTC viewers, MP4 recordings, highlight clips, RTMP, and WHIP all read those shared `Bytes` slices without re-encoding.
- **Bounded memory**: `GopRingBuffer` (`src/pipeline/ring_buffer.rs`) enforces both a time window (`max_delay_seconds`, up to 120s) and a hard byte ceiling (`max_ring_bytes`, 128 MiB default), evicting whole GOPs cleanly at IDR boundaries.
- **Clean video pixels**: Timestamps, FPS, camera labels, and AI skeletons/boxes are never burned into the delay buffer. They travel on the WebRTC `"telemetry"` DataChannel (`/ws/telemetry` fallback) and render on an aligned `<canvas>` in the browser (`requestVideoFrameCallback`). Only `GET /snapshot?burn_overlays=true` renders overlays server-side onto JPEG frames.
- **Zero-dependency runtime**: Swift frameworks link directly into one self-contained Mach-O binary via `build.rs`, with `Info.plist` embedded in `__TEXT,__info_plist` for macOS LaunchAgent camera permissions (`NSCameraUsageDescription`) and `static/` web assets embedded with `rust-embed`.

## 2. Media Dataflow

```mermaid
flowchart LR
    CAM["Camera (AVFoundation)"] -->|CVPixelBuffer NV12| SWIFT["bridge/macos_capture.swift"]
    SWIFT -->|HW H.264 AVCC| VT["VideoToolbox (Baseline 42e01f)"]
    SWIFT -.->|"Demand-gated 640x360 RGBA8"| BUS["PluginManager (ipc_bridge)"]
    SWIFT -.->|"Vision ANE Pose/Boxes"| VANE["VisionAnePlugin"]
    VT -->|"EncodedPacket (AVCC + interned SPS/PPS)"| RING["GopRingBuffer (1-120s, pts_us indexed)"]
    VANE -->|"CvOverlayPayload + SaveClip"| RING
    BUS -->|"Overlay JSON + SaveClip"| RING

    RING -->|"SelectedPlayhead -> Annex-B on demand"| PLAY["broadcast<Arc<PlayheadFrame>>"]
    PLAY -->|"FollowShared fast path"| RTC["WebRtcHub (webrtc-rs)"]
    RING -->|"Per-peer ViewerCursor (slow-mo / step / seek)"| RTC
    PLAY -->|"AVCC -> Annex-B / FLV"| OUT["WHIP & RTMP/RTMPS Plugins"]
    RING -->|"Direct AVCC packets"| MP4["Mp4Muxer (/record/* & /record/clip)"]
```

## 3. Codebase Layout

```text
video-delay-server-rs/
├── Cargo.toml                         # Default features: plugin-ipc, plugin-whip, plugin-rtmp
├── build.rs                           # Compiles Swift 5 bridge, embeds Info.plist, links Apple frameworks
├── Info.plist                         # LaunchAgent TCC NSCameraUsageDescription metadata
├── config.toml                        # Saved server, capture, delay, overlay, recording & Vision ANE settings
├── server.sh                          # CLI for setup-cert, build, start/stop/restart, autostart, doctor, update/rollback
│
├── bridge/
│   ├── macos_capture.h                # C ABI between Rust and Swift
│   └── macos_capture.swift            # AVFoundation + VideoToolbox + CIContext raw tap + Vision ANE requests
│
├── src/
│   ├── main.rs                        # CLI flags, logging, plugin registration, graceful shutdown
│   ├── config.rs                      # AppConfig TOML load/save, ArcSwap runtime updates, SettingsPatch
│   ├── logger.rs                      # Tracing subscriber + daily log rotation (videoserver.log & error log)
│   ├── updater.rs                     # Version/git info & detached `./server.sh update` runner
│   ├── capture/
│   │   ├── mod.rs                     # CaptureBackend trait, EncodedPacket, RawTapFrame
│   │   ├── macos.rs                   # Safe Rust wrapper around libmacos_capture.a
│   │   ├── discovery.rs               # Camera priority (saved UID -> name fallback -> capture card -> UVC -> built-in)
│   │   └── test_pattern.rs            # SMPTE color bar generator encoded to H.264 via openh264
│   ├── pipeline/
│   │   ├── mod.rs                     # StreamManager, playhead ticker, idle/recover watchdog, snapshots/clips
│   │   ├── ring_buffer.rs             # GopRingBuffer, ViewerCursor (DVR slow-mo/step/seek), AVCC->Annex-B, CV map
│   │   ├── metrics.rs                 # Measured capture/tx/rtc FPS, drops, process RSS, black/frozen watchdog
│   │   └── mp4_muxer.rs               # Zero-re-encode MP4 writer, clip exporter, on-demand openh264 snapshot/thumbnailer
│   ├── net/
│   │   ├── mod.rs                     # LAN IP detection and terminal QR banner
│   │   ├── webrtc.rs                  # Per-peer RTCPeerConnection, PLI handling, DataChannel telemetry & DVR commands
│   │   └── api.rs                     # Axum 0.8 router, Bearer token guard, embedded static/ server
│   ├── plugins/
│   │   ├── mod.rs                     # MediaPlugin trait & non-blocking dual-tap PluginManager dispatcher
│   │   ├── ipc_bridge.rs              # Unix socket (~/.caches/.../plugin.sock) & WebSocket /ws/plugin binary IPC
│   │   ├── vision_ane.rs              # Apple Neural Engine pose/rect plugin + motion auto-clip trigger
│   │   ├── rtmp.rs                    # RTMP/RTMPS (TLS) FLV AVC + silent AAC-LC streamer
│   │   └── whip.rs                    # WebRTC-HTTP Ingestion Protocol (WHIP) egress streamer
│   └── diagnostics/
│       ├── mod.rs                     # 6-point health check (TCC, arm64/Rosetta, USB speed, FPS health, disk/net, sudo)
│       ├── autostart.rs               # ~/Library/LaunchAgents plist install/remove and status
│       └── power.rs                   # Orderly flush + sudo /sbin/shutdown (or osascript fallback)
│
├── static/
│   ├── index.html                     # 3-workspace UI (Server, Watch, Recordings), pinch-zoom engine, telestration
│   ├── gallery.html                   # Standalone /gallery view
│   └── app.css                        # Dark monochrome styles, touch HUD & app toast
│
├── plugins/examples/
│   └── python_cv_overlay.py           # Example IPC client drawing boxes and triggering save_clip
│
└── tests/
    ├── api_parity_tests.rs            # HTTP router, settings persistence, path traversal, Bearer auth, autostart tests
    ├── mp4_muxer_tests.rs             # MP4 clip output, zero-frame cleanup, GOP decode to RGB snapshot tests
    └── ring_buffer_tests.rs           # Warm-up, IDR snap, whole-GOP eviction, pause clamp, per-viewer DVR, export tests
```

## 4. Key Implementation Details

### Capture & Swift/FFI Bridge (`bridge/macos_capture.swift`, `src/capture/macos.rs`)
- **Format & Rate Safety**: Selects the closest `AVCaptureDevice.Format` for `width x height` and `fps`, clamps `activeVideoMinFrameDuration` / `activeVideoMaxFrameDuration` inside `videoSupportedFrameRateRanges`, and uses a jitter-tolerant leaky-bucket gate when target FPS is below hardware minimum.
- **Zero-Copy Buffer Handoff**: Uses `CMBlockBufferGetDataPointer` directly when contiguous (falling back to a reusable `scratchAvcc` buffer when fragmented), interns unchanging SPS/PPS `Bytes` in `CallbackState`, reuses a 64-slot metadata ring + static `forceKeyFrameProps`, and drains capture, raw-tap, and Vision queues cleanly in `stop()`.
- **Lazy GPU Raw Tap & Vision ANE**: `vds_set_raw_tap_enabled(bool)` keeps `CIContext` allocation and `640×360` RGBA8 GPU readbacks disabled unless an IPC client is connected. When `VisionAnePlugin` is enabled, `VNDetectHumanBodyPoseRequest` and `VNDetectHumanRectanglesRequest` run asynchronously on a dedicated Vision queue with reused request instances.

### Delay Ring Buffer, Pause Hold & Per-Viewer DVR (`src/pipeline/`)
- **Deferred Annex-B Conversion**: `RingBuffer::select_playhead()` returns a `SelectedPlayhead` handle outside the write lock; `avcc_to_annexb()` runs only after dropping `ring_buffer.write()` and only when active WebRTC/plugin consumers need Annex-B bytes.
- **Lock-Free Config & Paced Playhead**: `AppConfig` lives behind `ArcSwap` (`config_arc()`). `start_playhead_ticker()` sleeps to `Duration::from_micros(duration_us)` deadlines with proportional `drift_us` trim instead of fixed 15 ms polling.
- **Global Pause Hold**: When globally paused, the playhead emits telemetry at ~2 Hz without pushing duplicate non-keyframe P-frames into `playhead_tx`. Resuming snaps to the nearest IDR keyframe (`pending_snap_target_us`).
- **Per-Viewer DVR**: Each WebRTC peer tracks a `ViewerCursor` (`FollowShared`, `Playback { speed }`, `Paused`). `FollowShared` receives frames directly from the shared `broadcast` channel with no extra timer overhead. Slow-motion, frame stepping (`-1f`/`+1f` emits the enclosing GOP up to the target frame), and per-viewer pause/resume read independently from `ring_buffer` and send immediate `DvrTelemetryView` updates over `"telemetry"`.

### Frontend UI, Gestures & Diagnostics (`static/`)
- **Minimalist HUD & Workspaces**: Organized into **Server**, **Watch**, and **Recordings** with `42–46px` touch targets, `localStorage` persistence for `vds_clip_seconds` and `vds_api_token`, and global `#appToast` notifications on **Server** and **Recordings** (routing to `#stageToast` inside Watch/fullscreen).
- **Fullscreen Pinch-to-Zoom & Telestration**: `#videoPlayer`, `#overlayCanvas`, and `#telestrationCanvas` share `#stageViewport` (`transform: translate3d(...) scale(...)`) while HUD controls stay fixed. Two-finger pinch supports `1.0x–8.0x` zoom with bounds clamping, single-tap empty-area HUD toggling, Safari `gesture*`/`touch*` suppression, and automatic `.pseudo-fullscreen` fallback.

## 5. Verification Suite

Running `cargo test` executes 17 unit and integration tests across:
- `src/lib.rs` (5 unit tests): RTMP URL parser, FLV AVC header/tag builder, Vision ANE overlay & auto-clip trigger, plugin demand tracking, and `MetricsTracker::record_capture()`.
- `tests/api_parity_tests.rs` (3 tests): Core REST endpoints, `PATCH /settings`, `/healthz`, `/metrics`, Bearer auth + path-traversal rejection on `DELETE /videos/{filename}`, and LaunchAgent autostart plist roundtrip.
- `tests/mp4_muxer_tests.rs` (3 tests): Valid MP4 clip + JPEG thumbnail output, zero-frame cleanup on stop, and final-frame RGB snapshot decode across a 15-frame GOP.
- `tests/ring_buffer_tests.rs` (6 tests): Warm-up buffering, IDR delay snaps, whole-GOP + byte-cap eviction, pause eviction clamping, lazy Annex-B selection, and per-viewer DVR seek/slow-mo/window export.
