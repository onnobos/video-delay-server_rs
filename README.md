# Video Delay Server (Rust + VideoToolbox)

An ultra-low-CPU, bounded-memory live video delay server for headless Apple Silicon macOS (with a cross-platform `CaptureBackend` trait and pure-Rust synthetic test pattern fallback).

Captures camera input once via native `AVFoundation` + hardware `VideoToolbox` (Constrained Baseline H.264), buffers 1–120 seconds of compressed GOPs in RAM, and fans out zero-re-encode WebRTC streams, instant MP4 highlight clips, and synchronized browser `<canvas>` overlays.

## Key Features

- **Hardware H.264 Ingest (`AVFoundation` + `VideoToolbox`)**: Native ~350-line Swift bridge compiled directly by `build.rs` via `swiftc` with embedded `Info.plist` for macOS LaunchAgent Camera TCC compatibility.
- **Bounded 1–120s GOP Ring Buffer**: Stores compressed AVCC frames once (~75 MB at 120s / 5 Mbps), snaps delay changes cleanly to the nearest IDR keyframe, and supports non-destructive Pause/Resume.
- **Zero-Re-Encode Multi-Viewer WebRTC**: `webrtc-rs` fans out shared `Bytes` slices to multiple browsers with per-peer IDR gating, RTCP PLI/FIR handling, and a `"telemetry"` DataChannel (with `/ws/telemetry` WebSocket fallback).
- **Clean Pixels + Retina `<canvas>` Overlays**: Video remains clean for recording; timestamps, FPS, camera name, and external AI/CV boxes & skeletons render client-side synced via `requestVideoFrameCallback`.
- **Direct MP4 Recording & Instant Highlight Clips**: `POST /record/clip` dumps the last 5–120 seconds straight from RAM to `.mp4` in <50 ms with auto-generated JPEG thumbnails.
- **Dual-Layer Plugin Bus**:
  - **External IPC Bridge**: Binary Unix socket (`~/Library/Caches/video-delay-server/plugin.sock`) and binary WebSocket (`/ws/plugin`) streaming `640×360 RGBA8` frames and accepting live overlay JSON or clip triggers (see [`plugins/examples/python_cv_overlay.py`](plugins/examples/python_cv_overlay.py)).
  - **WHIP Live Streaming**: Zero-re-encode WebRTC-HTTP Ingestion Protocol plugin (`POST /plugins/whip/config`).
  - **YouTube / Twitch Live Streaming (RTMP / RTMPS)**: Zero-re-encode FLV AVC video + synchronized silent AAC-LC audio stream directly to YouTube Live (`rtmp://a.rtmp.youtube.com/live2` or `rtmps://a.rtmps.youtube.com/live2`), Twitch (`rtmp://live.twitch.tv/app`), or custom RTMP servers (`POST /plugins/rtmp/config` or the Web UI drawer).
- **Headless Operations**: `./server.sh` manages persistent local code-signing (`setup-cert`), LaunchAgent auto-start (`autostart on|off`), 6-point diagnostics (`doctor`), and atomic updates with 10-second health-check auto-rollback (`update`).
- **Idle-Until-Streamed Camera**: Server boots idle with the camera off and activates capture on **Start Streaming** (`POST /stream/start`).

## Prerequisites (macOS Apple Silicon)

- macOS 13+ (`arm64` recommended)
- Xcode Command Line Tools (`xcode-select --install` for `swiftc` and `clang`)
- Rust toolchain (`rustup`; automatically installed by `./server.sh build` if missing)

## Quick Start

```bash
# 1. Optional: create a persistent local code-signing cert so Camera TCC
#    permission survives binary updates
./server.sh setup-cert

# 2. Build release binary & codesign into ./bin/video-delay-server
./server.sh build

# 3. Run interactively (prints a LAN QR code for phones/tablets)
./bin/video-delay-server --api

# Or run with the built-in SMPTE test pattern (no camera required)
./bin/video-delay-server --api --test-pattern
```

Open `http://<mac-lan-ip>:8001` in Safari/Chrome. Click **Start Streaming** to start the camera and delayed playback, or double-click / press **`F`** for Full Screen with floating **Snapshot** and **Save Last 30s** controls.

## `./server.sh` Commands

| Command | Description |
| :--- | :--- |
| `./server.sh setup-cert` | Create & trust a persistent `"VDS Local"` self-signed code-signing cert |
| `./server.sh build` | Compile `--release`, codesign, and install `./bin/video-delay-server` |
| `./server.sh start` / `stop` / `restart` | Manage the `~/Library/LaunchAgents` service |
| `./server.sh autostart on\|off\|status` | Enable/disable automatic launch on macOS user login |
| `./server.sh doctor` | Run 6-point diagnostics (TCC, arm64/Rosetta, USB speed, health, disk, sudo) |
| `./server.sh setup-power` | Configure passwordless `sudo -n /sbin/shutdown` for headless reboot/shutdown |
| `./server.sh update` / `rollback` | Atomic binary update with 10s `/diagnostics` health check & auto-rollback |

## Configuration (`config.toml`)

Edit [`config.toml`](config.toml) to change defaults (`port = 8001`, resolution, FPS, bitrate, delay cap, and optional `api_token`).

> **Security Tip**: Set `api_token = "your-random-secret"` in `config.toml` before exposing the server on a shared LAN. Privileged routes (`POST /system/*`, `DELETE /videos/{filename}`, `POST /plugins/{id}/config`) require `Authorization: Bearer <token>` when `api_token` is non-empty.

## Development & Tests

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```

## License

Licensed under the [MIT License](LICENSE).
