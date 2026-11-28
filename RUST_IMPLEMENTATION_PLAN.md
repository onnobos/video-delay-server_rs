# Video Delay Server (Rust + Native Swift/VideoToolbox Edition) — Architecture & Implementation Plan

> **Target Architecture**: Standalone Greenfield Repository (`video-delay-server-rs/`)  
> **Target Platform**: Headless macOS (Apple Silicon `arm64` primary, extensible via `CaptureBackend` trait to Linux V4L2/GStreamer)  
> **Primary Goal**: Ultra-low CPU (`<10%`), flat bounded RAM (`~70–95 MB` at 120s delay), zero re-encoding multi-viewer WebRTC + MP4 recording, instant highlight clip export, clean pixels + synchronized client `<canvas>` overlay pipeline, extensible dual-layer plugin bus (WHIP streaming + External IPC Bridge in v3.0), and atomic zero-downtime headless updates.

---

## 1. Executive Summary & Architectural Decisions Matrix

All architectural trade-offs were evaluated against the existing Python 2.0 server (`aiortc` + OpenCV + FastAPI) and finalized into the following five core decisions:

| Design Axis | Finalized Decision | Why This Wins on Headless Apple Silicon |
| :--- | :--- | :--- |
| **1. Capture & Hardware Encoding** | **Native Swift Bridge** (`AVFoundation` + `VideoToolbox`, **Constrained Baseline H.264 `42e01f`**) compiled via `build.rs` (`swiftc`) behind a cross-platform Rust `CaptureBackend` trait, with embedded `Info.plist` (`NSCameraUsageDescription`) & persistent local `codesign` | Zero Homebrew/FFmpeg runtime dependencies; zero-copy `CVPixelBuffer -> VTCompressionSession` on Apple Media Engine; universal WebRTC + `mp4` `0.14` `avcC` compatibility; LaunchAgent Camera TCC stability across updates |
| **2. Delay Ring Buffer & Replay** | **Shared 1–120s GOP-Aligned AVCC H.264 Ring Buffer + Instant "Save Last N Seconds" Highlight Clip Export** (`POST /record/clip`) + Pause/Freeze + Delayed-Playhead MP4 Recording | Encodes **once** at ingest (stores AVCC only, ~75 MB RAM for 120s @ 5 Mbps); `pts_us`-indexed keyframe-snapped delay changes; `<50ms` highlight dumps straight from RAM to `.mp4` |
| **3. Video Pixels & Overlays** | **100% Clean Video Pixels + Synchronized HTML5 `<canvas>` Overlay Pipeline** via WebRTC DataChannel (`telemetry`) / WebSocket fallback | H.264 stream & `.mp4` clips/recordings stay clean and distortion-free; timestamp, FPS, camera name, and CV skeletons/boxes toggle live at 0% CPU re-encode cost (optional server burn-in on `GET /snapshot` only) |
| **4. Future Plugin Extensibility** | **Dual-Layer Plugin System**: In-process Rust `MediaPlugin` trait (Dual-Tap Raw + Encoded bus) **+** External Unix Socket (`~/Library/Caches/video-delay-server/plugin.sock`) / binary WebSocket (`/ws/plugin`) IPC Bridge **+** WHIP Streaming (v3.0); RTMP, CoreML/ANE Vision & S3/R2 SigV4 in Phase 5b | Non-blocking per-plugin bounded channels prevent pipeline stalls; Python/Swift CV scripts attach via binary IPC without recompiling Rust; WHIP provides zero-re-encode WebRTC egress in v3.0 |
| **5. Deployment & Headless Ops** | **Standalone Greenfield Git Repository** (`video-delay-server-rs/`), single embedded binary (`rust-embed`), `./server.sh` + LaunchAgent + detached atomic rollback updater | Clean break from Python/venv fragility; single self-contained Mach-O binary with zero runtime interpreter dependencies and 10-second health-check auto-rollback |

### Projected Resource Comparison (720p @ 30 FPS, 120s Buffer, 2 WebRTC Viewers + MP4 Recording)

| Metric | Current Python Server (`aiortc` + OpenCV + `libx264`) | Planned Rust + Swift/VideoToolbox Server |
| :--- | :--- | :--- |
| **CPU Usage** | ~120%–395% CPU (2+ viewers re-encoding `libx264`) | **~6%–12% CPU** (Media Engine HW encode once; zero re-encode fan-out) |
| **Resident Memory (5s delay)** | ~700–940 MB RSS | **~35–45 MB RSS** |
| **Resident Memory (120s delay)** | ~3.5+ GB raw numpy frames (unbounded risk) | **~75–95 MB RSS** (AVCC-only compressed H.264 GOPs @ 5 Mbps, hard byte cap) |
| **Threads** | 31–71 threads (OpenCV + PyAV pools) | **~6–10 threads** (Tokio async runtime + Swift capture & offloaded raw-tap queues) |
| **Viewer Scaling Cost** | +1 software H.264 encoder per viewer | **~0.2% CPU per viewer** (RTP packetizer fan-out from shared `Arc<PlayheadFrame>`) |
| **Runtime Dependencies** | Python 3.11, `myenv/`, OpenCV, PyAV, `aiortc` | **Zero** (single self-contained Mach-O `arm64` binary linking OS frameworks) |

---

## 2. End-to-End System Architecture & Dataflow

### 2.1 Zero-Copy Core Media Pipeline

```mermaid
flowchart LR
    CAM["USB / HDMI Capture Card\n(Elgato HD60 S+, Continuity Cam, UVC)"] -->|Zero-Copy CVPixelBuffer| SWIFT["bridge/macos_capture.swift\nAVCaptureVideoDataOutput"]
    SWIFT -->|NV12 Clean Pixels| VT["VideoToolbox HW Encoder\nConstrained Baseline, 0.5s GOP, 0 B-frames"]
    SWIFT -.->|"Downscaled Raw Tap (640x360 RGBA8 @ 5-10 Hz, offloaded queue)"| BUS["Dual-Tap Plugin Bus\n(v3.0 IPC Bridge + WHIP)"]
    VT -->|"FFI Callback (AVCC + SPS/PPS)"| RING["GopRingBuffer\n(1-120s AVCC H.264, pts_us-indexed)"]
    BUS -->|"CV Overlay JSON / Clip Triggers"| RING

    RING -->|"Delayed Playhead -> 1x AVCC to Annex-B"| PLAY["PlayheadFrame Fan-Out\n(broadcast::Sender)"]
    PLAY -->|"Per-Peer TrackLocalStaticSample"| RTC["WebRTC Broadcaster\n(webrtc-rs)"]
    PLAY -->|"Delayed Metadata Sync"| DC["WebRTC DataChannel 'telemetry'\n(+ /ws/telemetry fallback)"]
    RING -->|"Zero-Re-Encode AVCC Direct Write"| MP4["Mp4Muxer\n(Delayed /record/start + Instant /record/clip)"]
    PLAY -->|"Encoded Tap"| BUS

    RTC -->|"H.264 Clean Video Track"| UI["Browser <video> Player"]
    DC -->|"Frame seq + Telemetry + CV JSON"| CANVAS["HTML5 <canvas> Overlay Layer\n(requestVideoFrameCallback synced)"]
```

### 2.2 Dual-Layer Plugin Bus Architecture

```mermaid
flowchart TD
    INGEST["Frame Ingest & Playhead Coordinator"] -->|"Raw Tap (watch mailbox: 640x360 RGBA8 @ 5-10Hz)"| PM["PluginManager"]
    INGEST -->|"Encoded Tap (try_send bounded channel)"| PM
    PM -->|"on_encoded_frame() [v3.0]"| P1["WHIP Streaming Plugin\n(Zero-Re-Encode WebRTC Egress)"]
    PM <-->|"Unix Socket ~/Library/Caches/video-delay-server/plugin.sock\nor Binary WebSocket /ws/plugin [v3.0]"| EXT["External Python / Swift Scripts\n(YOLO, MediaPipe, Custom Scoring)"]
    PM -.->|"Phase 5b Roadmap"| P2["RTMP / CoreML Vision / S3-R2 Uploader"]
    EXT -->|"Push Overlay JSON / Trigger Clip"| INGEST
```

---

## 3. Standalone Greenfield Repository Layout

Create a new standalone Git repository (`video-delay-server-rs/`) completely separate from the Python codebase:

```text
video-delay-server-rs/
├── Cargo.toml                         # Rust workspace & dependencies
├── build.rs                           # Compiles Swift bridge via swiftc, embeds Info.plist & links Apple frameworks
├── Info.plist                         # Embedded into Mach-O __TEXT,__info_plist (NSCameraUsageDescription for LaunchAgent)
├── config.toml                        # Default runtime configuration (port, bitrate, optional api_token)
├── server.sh                          # Unified CLI: build (with codesign), start, stop, doctor, setup-power, update, rollback
├── .gitignore                         # Ignore target/, recordings/, thumbnails/, logs/, bin/*.prev, bin/*.new
│
├── bridge/
│   ├── macos_capture.h                # C-ABI contract between Rust and Swift
│   └── macos_capture.swift            # AVFoundation + VideoToolbox + TCC + offloaded raw-tap bridge
│
├── src/
│   ├── main.rs                        # CLI parser (--api, --host, --port, --list-cameras, --doctor), bootstrap, QR banner
│   ├── config.rs                      # Settings model, TOML persistence, runtime atomic state
│   ├── logger.rs                      # Tracing subscriber, daily-rotating videoserver.log & videoserver_error.log (tracing-appender)
│   │
│   ├── capture/
│   │   ├── mod.rs                     # Cross-platform CaptureBackend trait, CameraDeviceInfo & EncodedPacket types
│   │   ├── macos.rs                   # Safe Rust FFI wrapper around libmacos_capture.a
│   │   ├── discovery.rs               # Smart camera priority (Elgato HD60 S+, Continuity name-pinning, UVC)
│   │   └── test_pattern.rs            # Pure-Rust synthetic SMPTE bars encoded to H.264 via openh264 (Annex-B -> AVCC + SPS/PPS)
│   │
│   ├── pipeline/
│   │   ├── mod.rs                     # StreamManager coordinator (start/stop/restart/recover/switch_camera)
│   │   ├── ring_buffer.rs             # Bounded GOP-aligned AVCC ring buffer, pts_us delay snap, pause, clip slicing, CV map
│   │   ├── metrics.rs                 # Measured cap/tx/rtc FPS, stage latency, black/frozen frame watchdog
│   │   └── mp4_muxer.rs               # Zero-re-encode AVCC MP4 recorder, instant highlight clip writer, snapshot/thumbnailer
│   │
│   ├── net/
│   │   ├── mod.rs                     # LAN IP detection & QR terminal printer
│   │   ├── webrtc.rs                  # webrtc-rs peer manager, per-peer TrackLocalStaticSample, RTCP PLI drain, DataChannel
│   │   └── api.rs                     # Axum 0.8 router, REST parity + v3 endpoints, bearer/PIN guard, rust-embed assets
│   │
│   ├── diagnostics/
│   │   ├── mod.rs                     # 6-point headless checks (TCC, arm64/Rosetta, cached USB speed, health, disk, sudo)
│   │   └── power.rs                   # Graceful Mac restart/shutdown (flush MP4/peers -> sudo /sbin/shutdown -> osascript)
│   │
│   ├── plugins/
│   │   ├── mod.rs                     # MediaPlugin trait, non-blocking Dual-Tap dispatcher, OverlayAnnotation schema
│   │   ├── ipc_bridge.rs              # [v3.0] Unix Domain Socket (Caches/plugin.sock) & Binary WebSocket (/ws/plugin)
│   │   ├── whip.rs                    # [v3.0] Zero-re-encode WHIP live streaming plugin
│   │   ├── rtmp.rs                    # [Phase 5b] RTMP/FLV streaming + silent AAC track
│   │   ├── vision_coreml.rs           # [Phase 5b] CoreML / ONNX Apple Neural Engine vision + auto-clip
│   │   └── s3_upload.rs               # [Phase 5b] Background S3 / R2 clip uploader (AWS SigV4)
│   │
│   └── updater.rs                     # Self-update trigger: spawns detached `./server.sh update` + version reporting
│
├── static/                            # Embedded at compile time via rust-embed
│   ├── index.html                     # Control panel + clean <video> + requestVideoFrameCallback HiDPI <canvas> overlay engine
│   ├── gallery.html                   # Recordings & Highlight Clips gallery with delete & download
│   └── app.css                        # Responsive mobile-first UI styles
│
├── plugins/
│   └── examples/
│       └── python_cv_overlay.py       # Minimal Python script demonstrating binary IPC boxes/skeletons & clip triggers
│
└── tests/
    ├── ring_buffer_tests.rs           # GOP snap, whole-GOP eviction, byte cap, warm-up, instant clip slicing tests
    ├── mp4_muxer_tests.rs             # Valid moov/avcC generation, pts_us rebasing & empty-file cleanup tests
    └── api_parity_tests.rs            # Axum 0.8 tower::ServiceExt tests for every REST endpoint & path-traversal checks
```

---

## 4. `Cargo.toml`, `Info.plist` & `build.rs` Specification

### 4.1 `Cargo.toml`

```toml
[package]
name = "video-delay-server"
version = "3.0.0"
edition = "2021"
build = "build.rs"
description = "Ultra-low-CPU Rust + VideoToolbox live video delay server with highlight clipping and plugin bus"

[features]
default = ["plugin-ipc", "plugin-whip"]
plugin-ipc = []
plugin-whip = ["dep:reqwest"]
# Phase 5b roadmap features (post-v3.0):
# plugin-rtmp = ["dep:rml_rtmp"]
# plugin-coreml = []
# plugin-s3 = ["dep:reqwest"]

[dependencies]
# Async runtime & Web server (Axum 0.8 path syntax)
tokio = { version = "1.40", features = ["full"] }
axum = { version = "0.8", features = ["ws", "macros"] }
tower-http = { version = "0.6", features = ["cors", "fs", "trace"] }
rust-embed = "8.5"
mime_guess = "2.0"
async-trait = "0.1"

# WebRTC (pure Rust async-Tokio API)
webrtc = "0.17"

# Zero-re-encode MP4 muxing & high-speed buffers
mp4 = "0.14"
bytes = "1.7"
arc-swap = "1.7"
parking_lot = "0.12"

# Serialization & Config
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"
toml = "0.8"

# Logging, Diagnostics & System Calls
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter", "fmt"] }
tracing-appender = "0.2"
sysinfo = "0.31"
libc = "0.2"
clap = { version = "4.5", features = ["derive"] }

# Networking, QR banner, Snapshots & Test Pattern H.264
local-ip-address = "0.6"
qrcode = "0.14"
image = { version = "0.25", default-features = false, features = ["jpeg", "png"] }
imageproc = "0.25"
ab_glyph = "0.2"
openh264 = "0.6"          # Used for on-demand IDR decode (/snapshot & clip thumbnail) + test_pattern.rs H.264 encode
chrono = { version = "0.4", features = ["serde"] }
uuid = { version = "1.10", features = ["v4"] }

# Optional v3.0 Plugin Dependencies
reqwest = { version = "0.12", optional = true, default-features = false, features = ["rustls-tls", "json", "stream"] }

[dev-dependencies]
tower = { version = "0.5", features = ["util"] }
http-body-util = "0.1"

[profile.release]
opt-level = 3
lto = "thin"
codegen-units = 1
strip = "symbols"
```

> **Note on `openh264` Usage**: `VTCompressionSession` handles 100% of continuous 30–60 FPS camera encoding in hardware on Apple Silicon. `openh264` serves two narrow roles:
> 1. **On-demand IDR/GOP decode** (feeding Annex-B NALUs) for `GET /snapshot` and clip JPEG thumbnails—with `imageproc` + `ab_glyph` handling optional text/box burn-in on `/snapshot?burn_overlays=true`. *(Optional future optimization: replace snapshot decode on macOS with a ~40-line `VTDecompressionSession` in the Swift bridge.)*
> 2. **Headless synthetic test-pattern encoding** in `src/capture/test_pattern.rs` when zero cameras are connected.

### 4.2 `Info.plist` (Embedded in Binary for LaunchAgent Camera TCC)

macOS aborts (`SIGABRT`) any `launchd`-spawned binary that accesses `AVCaptureDevice` without an `Info.plist` declaring `NSCameraUsageDescription`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>com.local.video-delay-server</string>
    <key>CFBundleName</key>
    <string>VideoDelayServer</string>
    <key>CFBundleVersion</key>
    <string>3.0.0</string>
    <key>NSCameraUsageDescription</key>
    <string>Video Delay Server captures camera input for delayed WebRTC playback and MP4 recording.</string>
</dict>
</plist>
```

### 4.3 `build.rs`

```rust
use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=bridge/macos_capture.swift");
    println!("cargo:rerun-if-changed=bridge/macos_capture.h");
    println!("cargo:rerun-if-changed=Info.plist");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
        let obj_path = out_dir.join("macos_capture.o");
        let lib_path = out_dir.join("libmacos_capture.a");

        let swift_arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
            Ok("aarch64") => "arm64",
            Ok("x86_64") => "x86_64",
            other => panic!("Unsupported macOS target arch: {other:?}"),
        };
        let deploy_target = env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| "13.0".into());
        let target_triple = format!("{swift_arch}-apple-macosx{deploy_target}");

        let sdk_out = Command::new("xcrun")
            .args(["--show-sdk-path"])
            .output()
            .expect("Failed to locate macOS SDK via xcrun");
        assert!(sdk_out.status.success(), "xcrun --show-sdk-path failed");
        let sdk_path = String::from_utf8(sdk_out.stdout).unwrap().trim().to_string();

        // Compile Swift bridge in Swift 5 language mode for deterministic concurrency across Swift 6.x toolchains
        let status = Command::new("swiftc")
            .args([
                "-O",
                "-swift-version", "5",
                "-parse-as-library",
                "-emit-object",
                "-target", &target_triple,
                "-sdk", &sdk_path,
                "-import-objc-header", "bridge/macos_capture.h",
                "-o", obj_path.to_str().unwrap(),
                "bridge/macos_capture.swift",
            ])
            .status()
            .expect("Failed to invoke swiftc — install CommandLineTools via `xcode-select --install`");
        assert!(status.success(), "swiftc compilation of macos_capture.swift failed");

        let ar_status = Command::new("ar")
            .args(["rcs", lib_path.to_str().unwrap(), obj_path.to_str().unwrap()])
            .status()
            .expect("Failed to run ar");
        assert!(ar_status.success(), "ar static archive creation failed");

        // Query Swift runtime library paths so ld resolves -lswiftCore & overlay libs cleanly
        let info_out = Command::new("swiftc")
            .args(["-target", &target_triple, "-print-target-info"])
            .output()
            .expect("Failed to run swiftc -print-target-info");
        if info_out.status.success() {
            let info_str = String::from_utf8_lossy(&info_out.stdout);
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&info_str) {
                if let Some(paths) = json.pointer("/paths/runtimeLibraryPaths").and_then(|v| v.as_array()) {
                    for p in paths.iter().filter_map(|v| v.as_str()) {
                        println!("cargo:rustc-link-search=native={p}");
                        println!("cargo:rustc-link-arg=-Wl,-rpath,{p}");
                    }
                }
            }
        }

        println!("cargo:rustc-link-search=native={}", out_dir.display());
        println!("cargo:rustc-link-lib=static=macos_capture");
        println!("cargo:rustc-link-lib=dylib=swiftCore");

        // Link Apple system frameworks (including CoreImage for CIContext downscaling)
        for fw in [
            "AVFoundation",
            "CoreMedia",
            "CoreVideo",
            "VideoToolbox",
            "Foundation",
            "CoreGraphics",
            "CoreImage",
        ] {
            println!("cargo:rustc-link-lib=framework={fw}");
        }

        // Embed Info.plist directly into Mach-O __TEXT,__info_plist for LaunchAgent TCC safety
        println!("cargo:rustc-link-arg=-Wl,-sectcreate,__TEXT,__info_plist,Info.plist");
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    }
}
```

> **Note**: Using `serde_json` inside `build.rs` requires adding `serde_json = "1.0"` under `[build-dependencies]` in `Cargo.toml` (or parsing the `runtimeLibraryPaths` lines cleanly in std Rust without a build-dep). Standard string parsing or adding `serde_json` to `[build-dependencies]` works cleanly—prefer std string scanning of `runtimeLibraryPaths` in `build.rs` to keep build-time dependencies at zero.

---

## 5. Phase 1: `CaptureBackend` Trait & Swift/VideoToolbox Bridge

### 5.1 Rust `CaptureBackend` Trait (`src/capture/mod.rs`)

Abstracting macOS behind `CaptureBackend` makes adding Linux (`v4l2` + `openh264`/VAAPI) a drop-in module while keeping zero overhead on macOS. Note that `EncodedPacket` stores **only AVCC** (`avcc_data` + `sps`/`pps`), and `start()` takes `device_unique_id: &str` rather than a mutable array index:

```rust
use bytes::Bytes;

#[derive(Debug, Clone, serde::Serialize)]
pub struct CameraDeviceInfo {
    pub index: i32,
    pub unique_id: String,
    pub name: String,
    pub device_type: String,     // "builtin" | "external" | "continuity"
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
    pub luma_mean: f32,          // Computed in ~0.03ms in Swift/Rust for black-frame detection
    pub rgba_data: Bytes,        // Standardized downscaled 640x360 RGBA8 frame (5-10 Hz)
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub seq: u64,
    pub pts_us: i64,             // Exact integer microseconds from CMTimeConvertScale
    pub capture_unix_ms: u64,
    pub is_keyframe: bool,
    pub width: u32,
    pub height: u32,
    pub nalu_len_size: u8,       // Typically 4 bytes from VideoToolbox AVCC
    pub sps: Option<Bytes>,      // Populated on IDR keyframes
    pub pps: Option<Bytes>,      // Populated on IDR keyframes
    pub avcc_data: Bytes,        // Length-prefixed NALUs (Annex-B generated once on playhead emit)
    pub luma_mean: f32,          // Clean pixel brightness metric
    pub frame_hash: u64,         // Fast 64-byte center-row hash for frozen-frame detection
}

pub trait CaptureBackend: Send + Sync {
    fn list_devices(&self) -> Vec<CameraDeviceInfo>;
    fn check_tcc_permission(&self) -> i32; // 0=not_determined, 1=restricted, 2=denied, 3=authorized
    fn start(
        &self,
        device_unique_id: &str,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        gop_frames: u32,
        raw_tap_stride: u32,     // Emit raw tap every Nth frame (3 = 10Hz @ 30fps, 0 = disabled)
        on_encoded: Box<dyn Fn(EncodedPacket) + Send + Sync>,
        on_raw_tap: Box<dyn Fn(RawTapFrame) + Send + Sync>,
    ) -> Result<String, String>; // Returns resolved device localizedName
    fn stop(&self);
    fn force_idr(&self);
}
```

### 5.2 Smart Camera Discovery & Continuity Camera Name-Pinning (`src/capture/discovery.rs`)

Matches the selection hierarchy built in the Python server, upgraded with `AVCaptureDevice` hardware metadata and `unique_id`-based binding:

1. **Explicit Selection (`cam_unique_id` / `cam_name`)**: If `cam_unique_id` matches a currently attached device, bind directly to it. If iOS Continuity Camera rotated its `unique_id` or shifted device indices on reconnect, scan for matching `cam_name` (e.g., `"iPhone Camera"`) and re-bind cleanly.
2. **Primary Capture Card Priority**: Case-insensitive match against `["hd60 s+", "hd60", "game capture", "elgato", "cam link", "capture", "hdmi"]`.
3. **External UVC Webcam**: First device with `device_type == "external"`.
4. **Built-in Fallback**: First available `"builtin"` device (FaceTime HD), or **Synthetic Test Pattern** (`test_pattern.rs`) if zero cameras exist so the server boots cleanly headless.

### 5.3 C-ABI Header (`bridge/macos_capture.h`)

```c
#ifndef MACOS_CAPTURE_H
#define MACOS_CAPTURE_H

#include <stdint.h>
#include <stdbool.h>

typedef void (*VdsEncodedCallback)(
    void* ctx,
    uint64_t seq,
    int64_t pts_us,
    bool is_keyframe,
    uint32_t width,
    uint32_t height,
    uint8_t nalu_len_size,
    const uint8_t* avcc_ptr, uint32_t avcc_len,
    const uint8_t* sps_ptr,  uint32_t sps_len,
    const uint8_t* pps_ptr,  uint32_t pps_len,
    float luma_mean,
    uint64_t frame_hash
);

typedef void (*VdsRawTapCallback)(
    void* ctx,
    uint64_t seq,
    int64_t pts_us,
    uint32_t width,
    uint32_t height,
    const uint8_t* rgba_ptr,
    uint32_t rgba_len,
    float luma_mean
);

// Device enumeration: returns JSON string (caller must free via vds_free_string)
char* vds_list_cameras_json(void);
void  vds_free_string(char* ptr);
int32_t vds_tcc_status(void);

// Lifecycle (binds by stable unique_id rather than array index)
bool vds_capture_start(
    const char* device_unique_id,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate_bps,
    uint32_t gop_frames,
    uint32_t raw_tap_stride,
    void* ctx,
    VdsEncodedCallback on_encoded,
    VdsRawTapCallback on_raw_tap,
    char* out_name_buf,
    int32_t out_name_cap
);
void vds_capture_stop(void);
void vds_capture_force_idr(void);

#endif
```

### 5.4 Hardened Swift Bridge (`bridge/macos_capture.swift`)

Key correctness fixes applied over the initial draft:
- **Zero-crash `AVCaptureDevice` format & FPS selection**: Selects the best `device.formats` entry for `width x height` and `fps`, clamps `activeVideoMinFrameDuration`/`activeVideoMaxFrameDuration` strictly inside `videoSupportedFrameRateRanges` (preventing uncaught Obj-C `NSInvalidArgumentException`), and uses software frame-skipping when requested `fps` is below the camera's minimum hardware rate.
- **Constrained Baseline + DataRateLimits**: Uses `kVTProfileLevel_H264_Baseline_AutoLevel` with `AllowFrameReordering = false` (Constrained Baseline `42e01f`), sets `kVTCompressionPropertyKey_DataRateLimits` to `1.5x` average bitrate per second to prevent 2x–3x bitrate overshoot, and passes real `CMTime(value: 1, timescale: Int32(max(1, targetFps)))` frame durations.
- **Thread-safe `stop()` & zero-leak error paths**: Stops capture, drains both `queue.sync {}` and `rawTapQueue.sync {}`, flushes/invalidates `VTCompressionSession`, and nils out `ctx`/callbacks before returning to Rust. Cleans up `vtSession` if `AVCaptureDeviceInput` fails.
- **Safe `CMBlockBuffer`, `isKeyframe`, and `meta` handling**: Checks `VTCompressionSessionEncodeFrame` `OSStatus` and deallocates `meta` on failure; defaults `isKeyframe = true` unless `kCMSampleAttachmentKey_NotSync` is explicitly `true`; copies `CMBlockBuffer` via `CMBlockBufferCopyDataBytes` to handle non-contiguous buffers safely; uses exact integer `CMTimeConvertScale(..., timescale: 1_000_000, ...)`.
- **Offloaded Raw Tap**: Renders `RGBA8` (`640x360`) on a separate `rawTapQueue` with a reusable `[UInt8]` buffer and a drop-if-busy atomic guard so GPU downscaling never stalls camera ingest.

```swift
import Foundation
import AVFoundation
import VideoToolbox
import CoreVideo
import CoreMedia
import CoreImage

private final class CaptureController: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate {
    static let shared = CaptureController()

    private let queue = DispatchQueue(label: "vds.capture.queue", qos: .userInteractive)
    private let rawTapQueue = DispatchQueue(label: "vds.rawtap.queue", qos: .utility)
    private let ciContext = CIContext(options: [.useSoftwareRenderer: false])
    private let rawTapStateLock = NSLock()
    private var rawTapBusy = false
    private var rawTapBuffer = [UInt8](repeating: 0, count: 640 * 360 * 4)

    private var session: AVCaptureSession?
    private var vtSession: VTCompressionSession?

    private var seq: UInt64 = 0
    private var rawCapCount: UInt64 = 0
    private var gopFrames: UInt32 = 15
    private var rawTapStride: UInt32 = 3
    private var targetWidth: UInt32 = 1280
    private var targetHeight: UInt32 = 720
    private var targetFps: UInt32 = 30
    private var lastSubmittedPtsUs: Int64 = -1
    private var forceNextIdr = true

    private var ctx: UnsafeMutableRawPointer?
    private var onEncoded: VdsEncodedCallback?
    private var onRawTap: VdsRawTapCallback?

    static func discoverDevices() -> [(device: AVCaptureDevice, type: String)] {
        var out: [(AVCaptureDevice, String)] = []
        let builtIn = AVCaptureDevice.DiscoverySession(
            deviceTypes: [.builtInWideAngleCamera], mediaType: .video, position: .unspecified
        ).devices
        for d in builtIn { out.append((d, "builtin")) }

        if #available(macOS 14.0, *) {
            let ext = AVCaptureDevice.DiscoverySession(
                deviceTypes: [.external], mediaType: .video, position: .unspecified
            ).devices
            for d in ext { out.append((d, "external")) }

            let cont = AVCaptureDevice.DiscoverySession(
                deviceTypes: [.continuityCamera], mediaType: .video, position: .unspecified
            ).devices
            for d in cont { out.append((d, "continuity")) }
        } else {
            let ext = AVCaptureDevice.DiscoverySession(
                deviceTypes: [.externalUnknown], mediaType: .video, position: .unspecified
            ).devices
            for d in ext {
                let isCont = d.localizedName.lowercased().contains("iphone")
                    || d.localizedName.lowercased().contains("continuity")
                out.append((d, isCont ? "continuity" : "external"))
            }
        }
        return out.sorted { $0.0.uniqueID < $1.0.uniqueID }
    }

    func start(
        uniqueID: String, width: UInt32, height: UInt32, fps: UInt32,
        bitrate: UInt32, gop: UInt32, rawStride: UInt32,
        ctx: UnsafeMutableRawPointer?, encCb: VdsEncodedCallback?, rawCb: VdsRawTapCallback?
    ) -> String? {
        stop()
        let devices = Self.discoverDevices()
        guard let device = devices.first(where: { $0.device.uniqueID == uniqueID })?.device else {
            return nil
        }

        self.targetWidth = width
        self.targetHeight = height
        self.targetFps = max(1, fps)
        self.gopFrames = max(5, gop)
        self.rawTapStride = rawStride
        self.ctx = ctx
        self.onEncoded = encCb
        self.onRawTap = rawCb
        self.seq = 0
        self.rawCapCount = 0
        self.lastSubmittedPtsUs = -1
        self.forceNextIdr = true

        guard configureVideoToolbox(width: width, height: height, fps: self.targetFps, bitrate: bitrate, gop: self.gopFrames) else {
            stop()
            return nil
        }

        let capSession = AVCaptureSession()
        capSession.beginConfiguration()
        guard let input = try? AVCaptureDeviceInput(device: device), capSession.canAddInput(input) else {
            capSession.commitConfiguration()
            stop()
            return nil
        }
        capSession.addInput(input)

        configureDeviceFormatAndFps(device: device, width: width, height: height, fps: self.targetFps)

        let output = AVCaptureVideoDataOutput()
        output.videoSettings = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        ]
        output.alwaysDiscardsLateVideoFrames = true
        output.setSampleBufferDelegate(self, queue: queue)
        guard capSession.canAddOutput(output) else {
            capSession.commitConfiguration()
            stop()
            return nil
        }
        capSession.addOutput(output)
        capSession.commitConfiguration()

        self.session = capSession
        capSession.startRunning()
        return device.localizedName
    }

    private func configureDeviceFormatAndFps(device: AVCaptureDevice, width: UInt32, height: UInt32, fps: UInt32) {
        let reqFps = Double(fps)
        var bestFormat: AVCaptureDevice.Format?
        var bestScore = Int.max

        for fmt in device.formats {
            let desc = CMVideoFormatDescriptionGetDimensions(fmt.formatDescription)
            let supportsFps = fmt.videoSupportedFrameRateRanges.contains {
                reqFps >= $0.minFrameRate - 0.1 && reqFps <= $0.maxFrameRate + 0.1
            }
            let dimDiff = abs(Int(desc.width) - Int(width)) + abs(Int(desc.height) - Int(height))
            let penalty = (Int(desc.width) < Int(width) || Int(desc.height) < Int(height)) ? 10_000 : 0
            let fpsPenalty = supportsFps ? 0 : 5_000
            let score = dimDiff + penalty + fpsPenalty
            if score < bestScore {
                bestScore = score
                bestFormat = fmt
            }
        }

        guard (try? device.lockForConfiguration()) != nil else { return }
        defer { device.unlockForConfiguration() }

        if let fmt = bestFormat {
            device.activeFormat = fmt
        }
        let ranges = device.activeFormat.videoSupportedFrameRateRanges
        if let bestRange = ranges.min(by: {
            let d0 = max(0.0, $0.minFrameRate - reqFps) + max(0.0, reqFps - $0.maxFrameRate)
            let d1 = max(0.0, $1.minFrameRate - reqFps) + max(0.0, reqFps - $1.maxFrameRate)
            return d0 < d1
        }) {
            let clampedFps = min(max(reqFps, bestRange.minFrameRate), bestRange.maxFrameRate)
            let dur = CMTime(value: 1, timescale: CMTimeScale(max(1, Int32(clampedFps.rounded()))))
            // Clamp strictly inside bestRange bounds to avoid NSInvalidArgumentException
            let minDur = CMTimeMaximum(bestRange.minFrameDuration, CMTimeMinimum(dur, bestRange.maxFrameDuration))
            device.activeVideoMinFrameDuration = minDur
            device.activeVideoMaxFrameDuration = minDur
        }
    }

    func stop() {
        session?.stopRunning()
        session = nil
        // Drain capture and raw-tap queues before invalidating VTCompressionSession or clearing ctx
        queue.sync {}
        rawTapQueue.sync {}
        if let vt = vtSession {
            VTCompressionSessionCompleteFrames(vt, untilPresentationTimeStamp: .invalid)
            VTCompressionSessionInvalidate(vt)
            vtSession = nil
        }
        ctx = nil
        onEncoded = nil
        onRawTap = nil
    }

    func requestIDR() { queue.async { self.forceNextIdr = true } }

    private func configureVideoToolbox(width: UInt32, height: UInt32, fps: UInt32, bitrate: UInt32, gop: UInt32) -> Bool {
        var vt: VTCompressionSession?
        let encoderSpec: [String: Any] = [
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder as String: true
        ]
        let status = VTCompressionSessionCreate(
            allocator: nil,
            width: Int32(width),
            height: Int32(height),
            codecType: kCMVideoCodecType_H264,
            encoderSpecification: encoderSpec as CFDictionary,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: vtOutputCallback,
            refcon: Unmanaged.passUnretained(self).toOpaque(),
            compressionSessionOut: &vt
        )
        guard status == noErr, let vt else { return false }
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        // Constrained Baseline (Baseline + AllowFrameReordering=false) for universal WebRTC & mp4 0.14 avcC compliance
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_ProfileLevel, value: kVTProfileLevel_H264_Baseline_AutoLevel)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_AllowFrameReordering, value: kCFBooleanFalse)
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_MaxKeyFrameInterval, value: NSNumber(value: gop))
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_ExpectedFrameRate, value: NSNumber(value: fps))
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_AverageBitRate, value: NSNumber(value: bitrate))
        // Enforce hard 1.5x peak bitrate ceiling so 120s RAM stays strictly bounded
        let bytesPerSecCap = Int(Double(bitrate) / 8.0 * 1.5)
        let limits: [NSNumber] = [NSNumber(value: bytesPerSecCap), NSNumber(value: 1)]
        VTSessionSetProperty(vt, key: kVTCompressionPropertyKey_DataRateLimits, value: limits as CFArray)
        VTCompressionSessionPrepareToEncodeFrames(vt)
        self.vtSession = vt
        return true
    }

    func captureOutput(_ output: AVCaptureOutput, didOutput sampleBuffer: CMSampleBuffer, from connection: AVCaptureConnection) {
        guard let vt = vtSession, let pb = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        let ptsUs = CMTimeConvertScale(pts, timescale: 1_000_000, method: .default).value

        // Software FPS throttle when requested fps < camera minimum supported rate
        rawCapCount += 1
        let minStepUs = Int64(1_000_000 / UInt64(max(1, targetFps)))
        if lastSubmittedPtsUs >= 0 && (ptsUs - lastSubmittedPtsUs) < (minStepUs * 85 / 100) {
            return
        }
        lastSubmittedPtsUs = ptsUs
        seq += 1

        let (luma, hash) = sampleLumaAndHash(pb)

        var frameProps: [String: Any] = [:]
        if forceNextIdr || (seq % UInt64(gopFrames) == 1) {
            frameProps[kVTEncodeFrameOptionKey_ForceKeyFrame as String] = true
            forceNextIdr = false
        }

        let meta = UnsafeMutablePointer<(UInt64, Int64, Float, UInt64)>.allocate(capacity: 1)
        meta.initialize(to: (seq, ptsUs, luma, hash))

        let encStatus = VTCompressionSessionEncodeFrame(
            vt, imageBuffer: pb, presentationTimeStamp: pts,
            duration: CMTime(value: 1, timescale: Int32(max(1, targetFps))),
            frameProperties: frameProps.isEmpty ? nil : frameProps as CFDictionary,
            sourceFrameRefcon: meta, infoFlagsOut: nil
        )
        if encStatus != noErr {
            meta.deinitialize(count: 1)
            meta.deallocate()
            return
        }

        // Non-blocking offloaded raw tap (RGBA8 640x360) for IPC / CV plugins
        if rawTapStride > 0, let rawCb = onRawTap, (seq % UInt64(rawTapStride) == 0) {
            scheduleDownscaledRawTap(pb: pb, seq: seq, ptsUs: ptsUs, luma: luma, cb: rawCb)
        }
    }

    private func sampleLumaAndHash(_ pb: CVPixelBuffer) -> (Float, UInt64) {
        CVPixelBufferLockBaseAddress(pb, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pb, .readOnly) }
        guard let yPtr = CVPixelBufferGetBaseAddressOfPlane(pb, 0) else { return (128.0, 0) }
        let stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0)
        let h = CVPixelBufferGetHeightOfPlane(pb, 0)
        let w = CVPixelBufferGetWidthOfPlane(pb, 0)
        let buf = yPtr.assumingMemoryBound(to: UInt8.self)
        var sum: UInt64 = 0
        var hash: UInt64 = 14695981039346656037
        let samples = 64
        let midRow = (h / 2) * stride
        for i in 0..<samples {
            let yVal = buf[(i * h / samples) * stride + (i * w / samples)]
            sum += UInt64(yVal)
            hash = (hash ^ UInt64(buf[midRow + (i * w / samples)])) &* 1099511628211
        }
        return (Float(sum) / Float(samples), hash)
    }

    private func scheduleDownscaledRawTap(pb: CVPixelBuffer, seq: UInt64, ptsUs: Int64, luma: Float, cb: VdsRawTapCallback) {
        rawTapStateLock.lock()
        if rawTapBusy {
            rawTapStateLock.unlock()
            return
        }
        rawTapBusy = true
        rawTapStateLock.unlock()

        rawTapQueue.async { [weak self] in
            guard let self else { return }
            defer {
                self.rawTapStateLock.lock()
                self.rawTapBusy = false
                self.rawTapStateLock.unlock()
            }
            guard let currentCtx = self.ctx else { return }
            let tw = 640, th = 360
            let img = CIImage(cvPixelBuffer: pb)
            let sx = CGFloat(tw) / img.extent.width
            let sy = CGFloat(th) / img.extent.height
            let scaled = img.transformed(by: CGAffineTransform(scaleX: sx, y: sy))
            self.ciContext.render(
                scaled, toBitmap: &self.rawTapBuffer, rowBytes: tw * 4,
                bounds: CGRect(x: 0, y: 0, width: tw, height: th),
                format: .RGBA8, colorSpace: CGColorSpaceCreateDeviceRGB()
            )
            self.rawTapBuffer.withUnsafeBufferPointer { ptr in
                cb(currentCtx, seq, ptsUs, UInt32(tw), UInt32(th), ptr.baseAddress, UInt32(self.rawTapBuffer.count), luma)
            }
        }
    }

    fileprivate func handleEncoded(status: OSStatus, refcon: UnsafeMutableRawPointer?, sampleBuffer: CMSampleBuffer?) {
        guard let refcon else { return }
        let meta = refcon.assumingMemoryBound(to: (UInt64, Int64, Float, UInt64).self)
        let (fSeq, fPtsUs, fLuma, fHash) = meta.move()
        meta.deallocate()

        guard status == noErr, let sb = sampleBuffer,
              let block = CMSampleBufferGetDataBuffer(sb),
              let encCb = onEncoded else { return }

        // Per CoreMedia spec, a sample is sync unless kCMSampleAttachmentKey_NotSync is explicitly true
        var isKeyframe = true
        if let arr = CMSampleBufferGetSampleAttachmentsArray(sb, createIfNecessary: false) as? [[CFString: Any]],
           let first = arr.first,
           let notSync = first[kCMSampleAttachmentKey_NotSync] as? Bool {
            isKeyframe = !notSync
        }

        var naluLenSize: Int32 = 4
        var spsData = Data(), ppsData = Data()
        if let fmt = CMSampleBufferGetFormatDescription(sb) {
            var spsPtr: UnsafePointer<UInt8>?, spsLen = 0
            var ppsPtr: UnsafePointer<UInt8>?, ppsLen = 0
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt, parameterSetIndex: 0, parameterSetPointerOut: &spsPtr,
                parameterSetSizeOut: &spsLen, parameterSetCountOut: nil, nalUnitHeaderLengthOut: &naluLenSize
            )
            if isKeyframe {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fmt, parameterSetIndex: 1, parameterSetPointerOut: &ppsPtr,
                    parameterSetSizeOut: &ppsLen, parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil
                )
                if let s = spsPtr, spsLen > 0 { spsData = Data(bytes: s, count: spsLen) }
                if let p = ppsPtr, ppsLen > 0 { ppsData = Data(bytes: p, count: ppsLen) }
            }
        }

        let totalLen = CMBlockBufferGetDataLength(block)
        guard totalLen > 0 else { return }
        var avcc = Data(count: totalLen)
        let copyErr = avcc.withUnsafeMutableBytes { dst in
            CMBlockBufferCopyDataBytes(block, atOffsetToData: 0, dataLength: totalLen, destination: dst.baseAddress!)
        }
        guard copyErr == kCMBlockBufferNoErr else { return }

        avcc.withUnsafeBytes { avccBuf in
            spsData.withUnsafeBytes { spsBuf in
                ppsData.withUnsafeBytes { ppsBuf in
                    encCb(
                        self.ctx, fSeq, fPtsUs, isKeyframe, targetWidth, targetHeight, UInt8(clamping: naluLenSize),
                        avccBuf.baseAddress?.assumingMemoryBound(to: UInt8.self), UInt32(avcc.count),
                        spsBuf.baseAddress?.assumingMemoryBound(to: UInt8.self), UInt32(spsData.count),
                        ppsBuf.baseAddress?.assumingMemoryBound(to: UInt8.self), UInt32(ppsData.count),
                        fLuma, fHash
                    )
                }
            }
        }
    }
}

private let vtOutputCallback: VTCompressionOutputCallback = { outputCtx, sourceFrameRefcon, status, _, sampleBuffer in
    guard let outputCtx else { return }
    Unmanaged<CaptureController>.fromOpaque(outputCtx).takeUnretainedValue()
        .handleEncoded(status: status, refcon: sourceFrameRefcon, sampleBuffer: sampleBuffer)
}

@_cdecl("vds_tcc_status")
public func vds_tcc_status() -> Int32 {
    Int32(AVCaptureDevice.authorizationStatus(for: .video).rawValue)
}

@_cdecl("vds_list_cameras_json")
public func vds_list_cameras_json() -> UnsafeMutablePointer<CChar>? {
    let list = CaptureController.discoverDevices().enumerated().map { idx, entry -> [String: Any] in
        [
            "index": idx,
            "unique_id": entry.device.uniqueID,
            "name": entry.device.localizedName,
            "device_type": entry.type,
            "is_continuity": entry.type == "continuity",
        ]
    }
    guard let json = try? JSONSerialization.data(withJSONObject: list),
          let str = String(data: json, encoding: .utf8) else { return nil }
    return strdup(str)
}

@_cdecl("vds_free_string")
public func vds_free_string(ptr: UnsafeMutablePointer<CChar>?) { free(ptr) }

@_cdecl("vds_capture_start")
public func vds_capture_start(
    device_unique_id: UnsafePointer<CChar>?, width: UInt32, height: UInt32, fps: UInt32,
    bitrate_bps: UInt32, gop_frames: UInt32, raw_tap_stride: UInt32,
    ctx: UnsafeMutableRawPointer?, on_encoded: VdsEncodedCallback?, on_raw_tap: VdsRawTapCallback?,
    out_name_buf: UnsafeMutablePointer<CChar>?, out_name_cap: Int32
) -> Bool {
    guard let device_unique_id, let uid = String(validatingUTF8: device_unique_id) else { return false }
    guard let name = CaptureController.shared.start(
        uniqueID: uid, width: width, height: height, fps: fps,
        bitrate: bitrate_bps, gop: gop_frames, rawStride: raw_tap_stride,
        ctx: ctx, encCb: on_encoded, rawCb: on_raw_tap
    ) else { return false }
    if let buf = out_name_buf, out_name_cap > 0 {
        _ = name.withCString { strncpy(buf, $0, Int(out_name_cap) - 1) }
        buf[Int(out_name_cap) - 1] = 0
    }
    return true
}

@_cdecl("vds_capture_stop")
public func vds_capture_stop() { CaptureController.shared.stop() }

@_cdecl("vds_capture_force_idr")
public func vds_capture_force_idr() { CaptureController.shared.requestIDR() }
```

### 5.5 Rust FFI Safety (`src/capture/macos.rs`) & Synthetic Test Pattern (`src/capture/test_pattern.rs`)

- **FFI Null/Empty-Slice Safety (`src/capture/macos.rs`)**: In both `VdsEncodedCallback` and `VdsRawTapCallback`, guard every pointer with `if len == 0 || ptr.is_null() { None } else { Some(Bytes::copy_from_slice(unsafe { std::slice::from_raw_parts(ptr, len as usize) })) }` (never call `slice::from_raw_parts` on null or dangling empty `Data` pointers). On the first IDR keyframe, log `sps[1..4]` as hex (`profile-level-id`) to verify Constrained Baseline (`42e0xx` / `42c0xx`) at runtime.
- **Synthetic Test Pattern (`src/capture/test_pattern.rs`)**: Generates SMPTE color bars + a live wall-clock overlay in YUV420p (`1280x720` @ configured FPS), encodes it to H.264 Constrained Baseline via `openh264::encoder::Encoder`, splits Annex-B NALUs (`00 00 00 01`), extracts SPS/PPS, and converts VCL NALUs to 4-byte length-prefixed AVCC `EncodedPacket`s so headless no-camera mode exercises the exact same ring buffer, WebRTC, and MP4 pipeline.

---

## 6. Phase 2: Bounded GOP-Aligned Ring Buffer, Dynamic Delay & Instant Highlight Clip Export

### 6.1 Core Data Structures (`src/pipeline/ring_buffer.rs`)

Storing **only AVCC** H.264 frames (`avcc_data` + `sps`/`pps`) instead of both AVCC and Annex-B (or uncompressed BGRA) keeps RAM at **~75 MB for 120s @ 5 Mbps**. `GopRingBuffer` is protected by `parking_lot::RwLock` and separates immutable `Arc<EncodedFrame>` packets from asynchronous CV annotations (`cv_overlays: BTreeMap<u64, Arc<CvOverlayPayload>>`):

```rust
use bytes::{BufMut, Bytes, BytesMut};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OverlayBox {
    pub label: String,
    pub confidence: f32,
    pub x: f32,      // Normalized [0.0..1.0]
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
    pub avcc_data: Bytes,          // Stored once; ready directly for MP4 mdat
    pub camera_name: Arc<str>,
    pub measured_fps: f32,
}

/// Emitted once per delayed playhead tick and fanned out zero-copy to WebRTC + WHIP + DataChannel.
#[derive(Debug, Clone)]
pub struct PlayheadFrame {
    pub frame: Arc<EncodedFrame>,
    pub annexb_data: Bytes,        // Converted once per playhead tick from avcc_data (+ SPS/PPS on IDR)
    pub cv_overlay: Option<Arc<CvOverlayPayload>>,
    pub buffering: bool,
    pub buffered_seconds: f32,
}

pub struct GopRingBuffer {
    frames: VecDeque<Arc<EncodedFrame>>,
    cv_overlays: BTreeMap<u64, Arc<CvOverlayPayload>>,
    total_bytes: usize,
    max_capacity_frames: usize,    // e.g. 120s * 60fps = 7200 frames
    max_bytes: usize,              // Hard RAM ceiling (default 128 MB)
    delay_seconds: u32,            // 1..=120
    paused: bool,
    paused_seq: Option<u64>,
    last_emitted_seq: u64,
}
```

### 6.2 Timestamp-Indexed Delay, Whole-GOP Eviction & CV Carry-Forward

1. **Ingestion (`push(frame)`) & Whole-GOP Eviction**:
   - Push `Arc<EncodedFrame>` to back of `frames` and add `frame.avcc_data.len()` to `total_bytes`.
   - While `frames.len() > max_capacity_frames || total_bytes > max_bytes`, evict **one whole GOP at a time** from the front (pop the leading IDR + all P-frames up to, but not including, the next `is_keyframe == true` frame). Never leave orphaned P-frames at the head of the buffer.
   - Prune `cv_overlays` for any `seq < frames.front().seq` so the map stays bounded.
2. **Delayed Playhead Selection (`step_playhead(now_pts_us)`)**:
   - **Timestamp-based lookup (no FPS-count drift)**: Compute `target_pts_us = newest_pts_us - (delay_seconds as i64 * 1_000_000)`.
   - **Initial Warm-Up Behavior**: While `(newest_pts_us - oldest_pts_us) < target_delay_us`, hold at the oldest available IDR frame and emit `buffering: true` with `buffered_seconds` in telemetry so clients show a `"Buffering delay (3.2s / 5.0s)..."` indicator rather than jumping straight to 0s live.
   - **Dynamic Delay Jump Snapping (`set_delay(new_sec)`)**: Use `partition_point(|f| f.pts_us <= target_pts_us)` on `frames` and snap to the **nearest IDR keyframe (`is_keyframe == true`)** within `<= 0.5s`. Zero green artifacts or macroblocking when dragging the delay slider from 5s -> 45s.
   - **Pause / Resume (`pause()` / `resume()`)**:
     - Freeze `paused_seq` on initial pause and emit hold-frame telemetry (`paused: true`) at 2 Hz without advancing video playhead.
     - Ingest continues filling `GopRingBuffer` behind the scenes. If paused longer than 120s and `paused_seq` is evicted, `resume()` automatically clamps to the oldest surviving IDR frame.
   - **Single AVCC -> Annex-B Conversion & CV Carry-Forward**:
     - Convert `frame.avcc_data` -> `annexb_data` (`00 00 00 01` start codes, prepending `sps` + `pps` on `is_keyframe == true`) **once** per emitted `PlayheadFrame` (30 Hz, ~5 µs).
     - Attach the latest `cv_overlays.range(..=frame.seq).next_back()` whose capture timestamp is within `250ms` of `frame.capture_unix_ms`. Carrying forward the latest CV result eliminates 10 Hz box/skeleton flicker on 30–60 FPS video.
3. **Instant "Save Last N Seconds" Highlight Clip Export (`export_last_seconds(n_sec: u32) -> Vec<Arc<EncodedFrame>>`)**:
   - Computes `cutoff_pts_us = newest_pts_us - (n_sec as i64 * 1_000_000)` and locates the index via `partition_point`.
   - Scans backward by at most 1 GOP (`<= 0.5s`) so the slice **always begins on an IDR keyframe** with valid `sps` & `pps`.
   - Hands `Vec<Arc<EncodedFrame>>` off-thread to `Mp4Muxer::write_clip_instant()` which writes to `recordings/clip_YYYYMMDD_HHMMSS.mp4.tmp` and atomically renames to `.mp4` in **< 50 milliseconds**, generates its JPEG thumbnail, and returns the URL immediately.

---

## 7. Phase 3: Multi-Viewer WebRTC Broadcaster & Clean-Video + Synchronized `<canvas>` Pipeline

### 7.1 Zero-Re-Encode WebRTC Fan-Out (`src/net/webrtc.rs`)

- **MediaEngine & Codec Registration**:
  - Register H.264 Constrained Baseline (`profile-level-id=42e01f;level-asymmetry-allowed=1;packetization-mode=1`) and Baseline (`profile-level-id=42001f;level-asymmetry-allowed=1;packetization-mode=1`) on the `MediaEngine` (instead of `register_default_codecs()` alone) so `H264Fmtp::match_fmtp` matches iOS Safari, Chrome, and Firefox offers cleanly.
- **Per-Peer `TrackLocalStaticSample` + Shared `broadcast` Fan-Out**:
  - The playhead ticker publishes `Arc<PlayheadFrame>` to a `tokio::sync::broadcast::Sender<Arc<PlayheadFrame>>` (capacity ~64).
  - Each connected peer creates its **own** `TrackLocalStaticSample` (`"video"`, `"vds-stream"`) and spawns a lightweight task reading from `broadcast::Receiver`:
    - Waits until `playhead.frame.is_keyframe == true` on initial connect (or after an RTCP `PLI`/`FIR` event) before writing its first sample—so late-joining viewers never affect existing viewers.
    - Calls `video_track.write_sample(&Sample { data: playhead.annexb_data.clone(), duration, ..Default::default() })`. Because `Bytes` is reference-counted, **zero payload copies** occur across 1 or 50 viewers.
- **Mandatory RTCP Reader & Delayed PLI Handling**:
  - Each peer spawns a task draining `rtp_sender.read_rtcp().await` (required by `webrtc-rs` to prevent internal RTCP buffer saturation). On receiving `PictureLossIndication` / `FullIntraRequest`, set the peer's local `awaiting_keyframe` flag so it cleanly re-syncs on the next ring-buffer IDR (`<= 0.5s` away)—never call `capture.force_idr()` for a delayed viewer, which would only inject an IDR at the live edge.
- **Non-Trickle ICE & Interface Filtering**:
  - Configure `SettingEngine` to ignore virtual/VPN interfaces (`utun*`, `awdl0`, `llw0`) for fast LAN candidate convergence.
  - `POST /offer` sets remote offer, creates answer, sets local description, awaits `pc.gathering_complete_promise().await`, and returns the complete SDP Answer.
- **Peer Watchdog & Auto-Cleanup**:
  - Registers `on_peer_connection_state_change` + 15-second dead-peer reaper (`Failed | Closed | Disconnected > 5s`), dropping the broadcast receiver and closing the peer connection so memory and viewer counts return strictly to `0`.

### 7.2 Synchronized Clean-Video Telemetry + `<canvas>` Overlay Protocol

1. **Transport (Browser-Initiated DataChannel)**:
   - Because the browser is the SDP **Offerer** (`POST /offer`), the browser (`static/index.html`) calls `pc.createDataChannel("telemetry", { ordered: false, maxRetransmits: 0 })` **before** `pc.createOffer()` so SCTP `m=application` is negotiated in the SDP.
   - The Rust answerer accepts the channel via `pc.on_data_channel(...)` and forwards JSON telemetry messages (falling back to `GET /ws/telemetry` if a client blocks DataChannels).
2. **Per-Frame JSON Message** (~200 bytes when CV boxes are empty):

```json
{
  "seq": 14820,
  "capture_unix_ms": 1764328200123,
  "fps": 29.9,
  "camera_name": "Elgato HD60 S+",
  "delay_seconds": 5,
  "buffering": false,
  "buffered_seconds": 5.0,
  "paused": false,
  "show_timestamp": true,
  "show_fps": true,
  "show_camera_name": false,
  "cv": {
    "source_plugin": "yolo_python",
    "boxes": [
      { "label": "athlete", "confidence": 0.94, "x": 0.41, "y": 0.18, "w": 0.19, "h": 0.62, "color": "#22c55e" }
    ],
    "skeletons": [
      { "id": 1, "keypoints": [[0.50, 0.22, 0.98], [0.48, 0.30, 0.95]] }
    ]
  }
}
```

3. **Frontend `<canvas>` Renderer (`static/index.html`)**:
   - Uses `ResizeObserver` on `<video id="videoPlayer">` to match `canvas.width / height` to the exact rendered video letterbox rectangle and `window.devicePixelRatio`.
   - **Decode-Latency Sync**: Because WebRTC `<video>` has ~40–150ms of jitter-buffer + decode delay while DataChannel JSON arrives in ~2–5ms, buffer incoming telemetry payloads in a short timestamped ring and render inside `video.requestVideoFrameCallback((now, metadata) => ...)` matching `metadata.mediaTime` / estimated render delay (with `requestAnimationFrame` fallback on older browsers).
   - Draws optional **Timestamp** (formatted from `capture_unix_ms` so the clock matches the *delayed capture instant*), **Measured FPS**, **Camera Name** pill, buffering progress indicator, and toggleable **CV Layer** (`"Show AI Overlays"`: bounding boxes, labels, 17-joint COCO pose limbs).

---

## 8. Phase 4: Zero-Re-Encode MP4 Muxer, Snapshots & Gallery (`src/pipeline/mp4_muxer.rs`)

### 8.1 Direct AVCC Delayed-Playhead MP4 Recording

Unlike OpenCV `VideoWriter` (which decodes and re-encodes every frame), the Rust `Mp4Muxer` writes the **exact AVCC H.264 bytes produced by VideoToolbox** directly into the MP4 container. Both `POST /record/start` and `GET /snapshot` target the **delayed playhead** (what viewers currently see):

1. Wait for first `is_keyframe == true` frame containing `sps` and `pps`.
2. Initialize `mp4::Mp4Writer` (`mp4 = "0.14"`) with `AvcConfig` (`avc1` + `avcC` populated from `sps` and `pps`, `width`, `height`, `timescale = 90000`). Because VideoToolbox emits Constrained Baseline (`profile_idc = 66`), `mp4` `0.14`'s `AvcCBox` produces 100% ISO 14496-15 compliant files playable natively in Safari and QuickTime.
3. **Overflow-Safe Timestamp Rebasing & Pause/Jump Continuity**:
   - Record `first_pts_us` on the initial keyframe and compute elapsed ticks using `u128` math (`((pts_us - first_pts_us) as u128 * 90_000 / 1_000_000) as u64`) to prevent `i64` overflow.
   - Use 1-frame lookahead (or clamped delta on flush) for `Mp4Sample.duration`, and synthesize smooth monotonic durations across pause/resume or delay-slider jumps so recorded MP4 timelines never stall or jump backward.
4. **Recording Safety & Queue Isolation**:
   - Bounded async `mpsc::channel(90)` decouples disk I/O from WebRTC playback.
   - On `stop()` or graceful `SIGTERM` shutdown, flush `write_end()` so the `moov` atom is written cleanly. If `0` frames were written, delete the empty `.mp4` file immediately. *(Note: hard power loss mid-recording loses an unfinalized `moov`; fragmented MP4 can be added later if power-loss resilience during active continuous recording is needed.)*
   - **Auto-Thumbnail**: Decode the very first IDR keyframe once (converted to Annex-B) via `openh264` -> resize to `320x180` JPEG -> save to `thumbnails/<basename>.jpg`.

### 8.2 Instant Highlight Clip & On-Demand Snapshot Export

- **`POST /record/clip`** (strictly zero-re-encode):
  - Accepts JSON body `{ "seconds": 30 }` (with optional `?seconds=30` query fallback, clamped `5..=120`).
  - Slices `[now - seconds .. now]` from `GopRingBuffer` starting cleanly on an IDR frame.
  - Feeds `Vec<Arc<EncodedFrame>>` synchronously through `Mp4Muxer` in `tokio::task::spawn_blocking` (`< 50ms` for 900 frames), writing to `recordings/clip_YYYYMMDD_HHMMSS.mp4.tmp` and atomically renaming to `.mp4` before generating its JPEG thumbnail.
  - Returns `{ "filename": "clip_...", "url": "/recordings/clip_...", "duration_seconds": 30.2, "size": ... }`.
- **`GET /snapshot?burn_overlays=true|false&source=playhead|live`**:
  - Defaults to the **delayed playhead** (`source=playhead`, optional `?source=live` override).
  - Grabs the target `EncodedFrame` plus preceding frames back to its IDR keyframe in the GOP (up to 30 frames at 60 FPS for a 0.5s GOP), converts AVCC -> Annex-B, decodes to RGB via `openh264`, optionally draws telemetry text and CV boxes via `imageproc` + `ab_glyph` when `burn_overlays=true`, and returns `image/jpeg`.

---

## 9. Phase 5: Dual-Layer Plugin System (v3.0 IPC Bridge + WHIP)

### 9.1 Native `MediaPlugin` Trait & Non-Blocking Dispatch (`src/plugins/mod.rs`)

```rust
use async_trait::async_trait;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;

#[async_trait]
pub trait MediaPlugin: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn is_enabled(&self) -> bool;
    async fn set_enabled(&self, enabled: bool, config: Value) -> Result<(), String>;

    /// High-rate tap (~30 Hz, zero-copy Arc): dispatched via bounded mpsc::try_send (drop on backpressure)
    async fn on_encoded_frame(&self, _frame: Arc<PlayheadFrame>) {}

    /// Low-rate tap (5–10 Hz downscaled 640x360 RGBA8): dispatched via latest-frame watch mailbox
    async fn on_raw_frame(&self, _raw: Arc<RawTapFrame>) -> Option<CvOverlayPayload> { None }

    /// Lifecycle hook when manual recording or instant highlight clip completes
    async fn on_clip_saved(&self, _mp4_path: &Path) {}
}
```

**Backpressure Isolation**: `PluginManager` never `.await`s plugins inline on the ingest or playhead loop. Each enabled plugin runs its own background worker fed by a bounded `mpsc::try_send` channel (for encoded frames) or a single-slot `tokio::sync::watch` mailbox (for raw CV frames), so slow network/AI consumers drop frames cleanly without impacting WebRTC latency.

### 9.2 Built-In WHIP Live Streaming Plugin (`src/plugins/whip.rs`) — v3.0

- **Zero re-encoding**: Subscribes to `Arc<PlayheadFrame>` (`annexb_data`) off the Encoded Tap (configurable between `"delayed"` playhead and `"live"` edge).
- **WHIP (WebRTC-HTTP Ingestion Protocol)**: Creates an outbound `webrtc-rs` `RTCPeerConnection` with a `TrackLocalStaticSample` (H.264 Constrained Baseline), performs an HTTPS `POST` SDP offer/answer exchange via `reqwest` (with Bearer token auth), and streams straight to Cloudflare Stream, LiveKit, OBS, or Mux at ~0.5% CPU.
- Configurable via `POST /plugins/whip/config` (`{ "enabled": true, "endpoint": "https://...", "bearer_token": "...", "source": "delayed" }`).

### 9.3 External IPC Plugin Bridge (`src/plugins/ipc_bridge.rs`) — v3.0

Allows Python scripts (PyTorch, Ultralytics YOLO, MediaPipe) or Swift CLI helpers (Apple Vision / CoreML) to plug in **without compiling Rust**:

- **Transports**:
  - **Unix Domain Socket**: `~/Library/Caches/video-delay-server/plugin.sock` (created with `0700` dir / `0600` socket permissions; unlinks any stale socket file on startup). Uses binary length-prefixed framing (`[u32 len][u8 msg_type][payload]`) for `<0.5ms` zero-base64 IPC.
  - **WebSocket**: `ws://<host>:<port>/ws/plugin` (remote GPU workstation support). Sends **binary WebSocket frames** with a compact 16-byte header (`seq: u64`, `width: u32`, `height: u32` in little-endian) followed by raw `RGBA8` pixels (or optional JPEG mode) instead of base64 JSON.
- **Inbound Commands (Plugin -> Server, JSON text frames)**:
  1. **Inject Canvas Overlays**:
     ```json
     { "cmd": "overlay", "seq": 14820, "source": "yolo_python", "boxes": [...], "skeletons": [...] }
     ```
  2. **Trigger Instant Highlight Clip**:
     ```json
     { "cmd": "save_clip", "seconds": 20, "tag": "goal_detected" }
     ```
- Includes working example `plugins/examples/python_cv_overlay.py` in the new repository.

### 9.4 Phase 5b (Post-v3.0 Plugin Roadmap)

Deferred out of v3.0 core to keep the initial Rust release lean and verifiable:
- **RTMP Egress (`src/plugins/rtmp.rs`)**: `rml_rtmp` client + FLV AVC sequence header muxing + synthesized silent AAC audio track (required by YouTube Live / Twitch).
- **Native CoreML / ANE Vision (`src/plugins/vision_coreml.rs`)**: In-process `ort` / Swift Vision pose estimation + auto-highlight rule engine.
- **Cloud Storage Auto-Uploader (`src/plugins/s3_upload.rs`)**: Asynchronous S3 / Cloudflare R2 `.mp4` + `.jpg` uploader using AWS SigV4 request signing (`aws-sigv4` / `object_store`) for dynamically named clip keys.

---

## 10. Phase 6: REST API Parity, Headless Diagnostics, Power Control & Atomic Self-Updater

### 10.1 Full API Endpoint Specification (`src/net/api.rs`)

Built on **Axum 0.8** (`/{param}` and `/{*wildcard}` syntax) maintaining **100% backward compatibility** with existing Python API routes, plus the new v3 endpoints:

| Method & Path | Parity / New | Purpose |
| :--- | :--- | :--- |
| `GET /`, `GET /static/{*path}`, `GET /favicon.ico` | Parity | Embedded Web UI served via `rust-embed` (zero external `static/` folder drift) |
| `GET /recordings/{*path}`, `GET /thumbnails/{*path}` | Parity | `ServeDir` with HTTP Range support for MP4 seeking & clip JPEG thumbnails |
| `POST /offer` | Parity | Non-trickle WebRTC SDP offer -> answer handshake (Video track + browser-created `"telemetry"` DataChannel) |
| `GET /cameras`, `POST /cameras/select` | Parity | List AVFoundation devices (`Elgato` priority, `unique_id`) & dynamically switch camera |
| `GET /status` | Parity | Server running/streaming/recording/paused/buffering state + live telemetry (`cap_fps`, `tx_fps`, `rtc_fps`, `ram_mb`, `dropped_frames`, `frame_health`) |
| `POST /server/start`, `POST /server/stop`, `POST /server/restart` | Parity | Lifecycle control of capture & ring buffer engine |
| `POST /stream/start`, `POST /stream/stop`, `POST /stream/pause`, `POST /stream/resume` | Parity | Streaming, delayed recording, and non-destructive pause/resume frame-hold |
| `GET /settings`, `PATCH /settings` | Parity | Live update of `delay_seconds` (1–120), `fps` (5–60), `width`, `height`, `show_timestamp`, `show_fps`, `show_camera_name`, `record_on_stream`, `downscale_oversized`, plus `show_cv_overlays` |
| `GET /snapshot` | Parity | On-demand JPEG snapshot from delayed playhead (`?burn_overlays=true\|false&source=playhead\|live`) |
| `POST /record/start`, `POST /record/stop` | **New** | Independent manual delayed-playhead MP4 recording start/stop |
| `POST /record/clip` | **New** | Instant "Save Last N Seconds" zero-re-encode highlight export (`{ "seconds": 30 }`) from RAM ring buffer |
| `GET /videos`, `DELETE /videos/{filename}` | Parity | Gallery listing & validated single-segment deletion (removes both `.mp4` and `.jpg`) |
| `GET /ws/telemetry` | **New** | WebSocket mirror of frame metadata + CV overlay JSON for browsers/monitors |
| `GET /diagnostics`, `GET /logs` | Parity | 6-point headless health checks & last `N` lines of daily-rotated app/error logs |
| `POST /diagnostics/recover`, `POST /diagnostics/test-pattern` | Parity | Camera hardware reset & synthetic moving SMPTE bar test pattern (`openh264`) |
| `POST /system/restart-mac`, `POST /system/shutdown-mac` | Parity | Flush MP4s, close WebRTC peers, run `sudo -n /sbin/shutdown` (or AppleScript fallback) |
| `GET /plugins`, `POST /plugins/{id}/config`, `GET /ws/plugin` | **New** | Inspect, enable/disable, configure plugins and connect external CV clients via binary WebSocket |
| `GET /system/version`, `POST /system/update` | **New** | Report git commit/semver and spawn detached `./server.sh update` with 10s rollback |

#### Security & Input Validation Hardening
- **Path-Traversal Guard (`DELETE /videos/{filename}`)**: Reject any `{filename}` containing `/`, `\`, `..`, or null bytes; require `.mp4` suffix and verify canonicalized target resides inside `recordings/`.
- **Optional LAN Auth (`api_token` in `config.toml`)**: When configured, require `Authorization: Bearer <token>` on privileged routes (`POST /system/*`, `DELETE /videos/{filename}`, `POST /plugins/{id}/config`) so LAN browsers cannot accidentally power off or wipe the Mac.

### 10.2 6-Point Headless Diagnostics (`src/diagnostics/mod.rs`)

Exact parity with `src/diagnostics.py`, compiled natively:
1. **`tcc_permission`**: Queries `vds_tcc_status()` (`AVCaptureDevice.authorizationStatus(for: .video)`) + active UVC accessibility.
2. **`native_arch`**: Checks `uname().machine == "arm64"` and `libc::sysctlbyname("sysctl.proc_translated", ...)` `== 0` (catches Rosetta 2 slowdown).
3. **`usb_hardware`**: Executes `system_profiler SPUSBDataType -json` asynchronously via `tokio::process::Command` with a **30-second cache TTL** (avoiding 1–3s blocking stalls on every `/diagnostics` poll) and recursively checks capture cards (`elgato`, `hd60`, `cam link`, `capture`, `uvc`) for USB 2.0 (`480 Mb/sec`) vs USB 3.0 SuperSpeed.
4. **`frame_health`**: Tracks live `cap_fps`, `tx_fps`, `rtc_fps`, `luma_mean < 6.0` (black/lens-cap signal), and 180-frame invariant `frame_hash` (frozen frame).
5. **`storage_network`**: Checks free disk space via `sysinfo::Disks`, LAN IP, and active WebRTC viewer count.
6. **`power_control`**: Checks `/etc/sudoers.d/video_delay_server` and `sudo -n -l /sbin/shutdown`.

### 10.3 Headless Deployment, Persistent Codesign & Atomic Self-Updater (`server.sh` + `src/updater.rs`)

Managing a headless Mac (accessed only via mobile browser or SSH) requires TCC-preserving, zero-brick updates:

1. **Single Binary + `./server.sh` Commands**:
   - `./server.sh build` — Ensures Rust toolchain (`rustup` if missing) + Xcode CLT (`swiftc`), compiles `cargo build --release`, installs binary to `./bin/video-delay-server`, and signs with a persistent local certificate (`codesign -s "VDS Local" -i com.local.video-delay-server -f ./bin/video-delay-server`, falling back to ad-hoc `-s -` with a warning if no local cert exists) so Camera TCC grants survive binary swaps.
   - `./server.sh start | stop | restart | status | logs | doctor | setup-power` — Generates/manages `~/Library/LaunchAgents/com.<user>.video_delay_server_rs.plist` with `ProcessType=Interactive`, `KeepAlive=true`, `LowPriorityIO=false`, and prints the terminal LAN QR code.
   - `./server.sh update` — Pulls latest release/git commit, compiles/downloads & signs new binary at `./bin/video-delay-server.new`, backs up active binary to `./bin/video-delay-server.prev`, performs an atomic `mv`, restarts the LaunchAgent, and **polls `http://127.0.0.1:${VDS_PORT}/diagnostics` (port read from `config.toml`, default `8000`) for 10 seconds**, verifying both HTTP `200` and valid JSON `"status"` payload:
     - If healthy -> update committed (`video-delay-server.prev` kept for manual `./server.sh rollback`).
     - **If startup crashes or `/diagnostics` fails within 10 seconds** -> automatically restores `video-delay-server.prev`, restarts the LaunchAgent, and logs the failure so the headless Mac never goes offline.
   - `POST /system/update` spawns `./server.sh update` as a **detached background process** (`setsid` / `nohup`) rather than running in-process, ensuring the LaunchAgent restart does not kill the rollback watchdog mid-flight.
   - `./server.sh rollback` — Instantly restores `.prev` binary and restarts service.

---

## 11. Step-by-Step Implementation & Verification Checklist

Follow these phases strictly when creating the new `video-delay-server-rs` repository:

- [ ] **Phase 0 — Toolchain Bootstrap & Persistent Signing Setup**:
  - Check `swiftc --version` and `clang --version` (present via macOS Command Line Tools).
  - Install Rust natively on Apple Silicon (`curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y`).
  - Initialize repo (`mkdir -p ~/video-delay-server-rs && cd ~/video-delay-server-rs && git init`) and optionally create a `"VDS Local"` self-signed code-signing cert in Keychain so Camera TCC grants persist across updates.
- [ ] **Phase 1 — Swift Bridge, Embedded `Info.plist` & Discovery**:
  - Implement `Info.plist`, `Cargo.toml`, `build.rs`, `bridge/macos_capture.h`, `bridge/macos_capture.swift`, `src/capture/mod.rs`, `src/capture/macos.rs`, `src/capture/discovery.rs`, and `src/capture/test_pattern.rs`.
  - **Verify**: `cargo run -- --list-cameras` enumerates devices with `device_type` + `unique_id`, first IDR logs Constrained Baseline SPS `profile-level-id` (`42e0xx`/`42c0xx`), and test-pattern mode produces valid H.264 `EncodedPacket`s when no camera is attached.
- [ ] **Phase 2 — Bounded GOP Ring Buffer & Highlight Clipping**:
  - Implement `src/pipeline/ring_buffer.rs` and `tests/ring_buffer_tests.rs`.
  - **Verify**: `cargo test ring_buffer` validates 120s frame + byte-budget cap, whole-GOP front eviction, `pts_us` warm-up & nearest-IDR dynamic delay snap, CV overlay carry-forward, and `export_last_seconds(30)` keyframe alignment.
- [ ] **Phase 3 — WebRTC Broadcaster & `<canvas>` Overlay Frontend**:
  - Implement `src/net/webrtc.rs` (Constrained Baseline SDP negotiation, per-peer `TrackLocalStaticSample`, RTCP PLI drain, non-trickle ICE, server-accepted `"telemetry"` DataChannel) and `static/index.html` (`createDataChannel` before `createOffer`, `requestVideoFrameCallback`-synced Retina `<canvas>`).
  - **Verify**: Open UI on iPhone Safari + desktop browser simultaneously; verify clean playback, delay slider `5s -> 30s`, Pause/Resume, Timestamp/FPS/Camera overlays, `< 10%` total CPU, and `0` leaked peers on tab close.
- [ ] **Phase 4 — Direct Delayed-Playhead MP4 Muxer, Snapshots & Gallery**:
  - Implement `src/pipeline/mp4_muxer.rs` and `tests/mp4_muxer_tests.rs`.
  - **Verify**: Record delayed playhead (`/record/start` -> `/record/stop`), trigger `POST /record/clip` (`{ "seconds": 30 }`), test `GET /snapshot?burn_overlays=true`; verify QuickTime + Safari playback of resulting `.mp4`s and thumbnails in `/gallery`.
- [ ] **Phase 5 — Dual-Tap Plugin Bus, Binary IPC Bridge & WHIP (v3.0)**:
  - Implement `src/plugins/mod.rs`, `src/plugins/ipc_bridge.rs`, `src/plugins/whip.rs`, and `plugins/examples/python_cv_overlay.py`.
  - **Verify**: Run `python_cv_overlay.py` against `~/Library/Caches/video-delay-server/plugin.sock` (and `/ws/plugin`); confirm live bounding boxes appear synchronized on the delayed `<canvas>` without 10 Hz flicker, auto-clip saves an MP4, and WHIP streams zero-re-encode to a test endpoint.
- [ ] **Phase 6 — Axum 0.8 API, Diagnostics, Power, `./server.sh` & Atomic Rollback**:
  - Implement `src/net/api.rs`, `src/diagnostics/`, `src/updater.rs`, `server.sh`, and `tests/api_parity_tests.rs`.
  - **Verify**: Run `cargo test api_parity` (including path-traversal & bearer-token checks), run `./server.sh doctor`, confirm LaunchAgent runs cleanly with embedded `Info.plist` TCC grant, test detached `./server.sh update` rollback with an intentionally bad binary stub (verifying automatic restoration within 10s), and migrate LaunchAgent from Python to Rust.
