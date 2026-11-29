# Video Delay Server

A macOS live video delay server written in Rust with a native Swift capture bridge. It encodes camera video once with Apple VideoToolbox (Constrained Baseline H.264), holds 1 to 120 seconds of frames in a bounded RAM ring buffer, and serves delayed WebRTC streams, instant MP4 highlight clips, full-session MP4 recordings, snapshots, and client-side `<canvas>` overlays.

A pure-Rust SMPTE test pattern generator (`--test-pattern`) is built in for running or testing without a physical camera.

## Requirements

- macOS 13 or newer (`arm64` Apple Silicon recommended)
- Xcode Command Line Tools (`xcode-select --install`) for `swiftc` and `clang`
- Rust toolchain (`rustup`, installed automatically by `./server.sh build` if missing)

## Quick Start

```bash
# 1. Optional: create a local code-signing cert so macOS camera permissions survive rebuilds
./server.sh setup-cert

# 2. Build the release binary into ./bin/video-delay-server
./server.sh build

# 3. Start in the foreground (prints a LAN QR code) or as a background LaunchAgent
./bin/video-delay-server --api
# or:
./server.sh start
```

To run without a camera attached:

```bash
./bin/video-delay-server --api --test-pattern
```

Open `http://localhost:8001` on the Mac, or scan the QR code / open `http://<mac-lan-ip>:8001` from an iPad or laptop on the same Wi-Fi network. (Run `ipconfig getifaddr en0` on the Mac if you need its LAN IP.)

The server starts idle with the camera off. Capture begins when you press **Start Stream** in the web UI or call `POST /stream/start`.

## Web Interface

The browser UI is split into three tabs (`#server`, `#watch`, `#recordings`):

### 1. Server (`#server`, default)

Used to start checks, configure capture settings, and manage the host Mac:

- **Status & Actions**: Shows live `Capture FPS`, `WebRTC FPS`, `Server RAM`, `WebRTC RTT`, and `Bitrate`. Buttons for **Start/Stop Stream**, **Open Watch**, **Doctor** (runs the 6-point health check), and **Test Pattern**.
- **Camera & Capture**: Select camera source (and refresh connected devices), Resolution (`1280×720`, `1920×1080`, `3840×2160`), Target FPS (`15`, `30`, `60`), **Video Delay (seconds, 1–120)** with **Set Delay**, Encoder Bitrate (`1.0–20.0 Mbps`), and **Apply Capture Settings**.
- **Video Overlays**: Toggles for **Show Timestamp**, **Show FPS**, **Show Camera Name**, **Show AI Overlays**, and **Hide Overlays Locally** (hides overlays in the current browser only). Video frames themselves remain clean for recording and clipping; overlays are drawn client-side in sync with each frame.
- **Integrations & Advanced**:
  - **Apple Vision ANE**: Enable on-device pose/person detection, toggle **Auto-Clip on Motion**, and adjust motion threshold.
  - **YouTube / Twitch Live Streaming (RTMP / RTMPS)**: Choose preset (`youtube`, `youtube_tls`, `twitch`, or `custom`), set URL + stream key, toggle output, and check connection status.
  - **WHIP WebRTC Egress**: Configure a WHIP endpoint and optional bearer token.
  - **API Auth Token & Server Logs**: Store `vds_api_token` in the browser `localStorage` for protected routes and view the last 60 lines of `videoserver.log` via **Tail Logs**.
- **System & Power**: **Auto-Start on Mac Login** toggle (installs/removes the `LaunchAgent` plist) plus **Restart Mac** and **Shutdown Mac** buttons.

A floating toast bar at the bottom confirms every change made on the Server or Recordings tabs (or shows errors if a request fails).

### 2. Watch (`#watch`)

Edge-to-edge player designed for desktop and iPad (tested down to iPad Mini 5th gen):

- **Top Floating HUD**:
  - Status pill (`LIVE DELAY`, `BUFFER Xs`, or `DVR <speed> · -Xs`) — tap/click to jump back to live delay.
  - Zoom pill (`Nx · Reset`) — visible when zoomed in fullscreen; tap/click to reset to `1.0x`.
  - **Snapshot** — downloads a JPEG frame with active overlays burned in (`GET /snapshot?burn_overlays=true`).
  - **Save Clip** — exports an MP4 highlight clip using the selected Quick Clip Length (`15s`, `30s`, or `60s`), anchored at your current DVR frame if paused or rewound.
  - **Drawing Tools** — opens a compact floating bar with freehand pen, straight line, 3-point angle protractor (displays angle in degrees), color picker, undo, clear, and close.
  - **Full Screen / Exit Full Screen** — double-click the video, press `F`, or tap the corner button (`Esc` exits). On iPad Safari where the Fullscreen API is restricted, it falls back to a full-viewport layout automatically.
- **Bottom Transport Dock**:
  - Touch-friendly **Delay** slider (`1–120s`) alongside the current buffer length.
  - `-1f` and `+1f` buttons to step frame by frame.
  - **Pause / Play** button (also `Space` key): starts the stream if idle, pauses/resumes live delayed playback, or pauses/resumes your personal DVR timeline after using slow-motion or frame-stepping.
  - `0.25x`, `0.5x`, `1x` speed buttons for per-viewer DVR playback, plus **Return to Live Delay**.
- **Touch & Fullscreen Gestures**:
  - Two-finger pinch to zoom (`1.0x` to `8.0x`, with soft bounce-back if pinched below `1.0x`).
  - One-finger drag to pan while zoomed (video, AI overlays, and drawings zoom and pan together).
  - Single tap on an empty area of the video hides or shows the floating HUD. Dropping a second finger to pinch automatically cancels any accidental pen stroke.

### 3. Recordings (`#recordings` and `/gallery`)

- **Quick Clip Length** selector (`15s`, `30s`, `60s`, persisted per browser).
- **Auto-Record on Stream** toggle, **Start/Stop Recording**, and **Save Clip**.
- Filter bar (`All`, `Clips`, `Recordings`), responsive thumbnail grid, lightbox video modal preview, MP4 download, and delete.

## Command-Line Options

```text
video-delay-server [OPTIONS]
```

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--api` | `false` | Run the HTTP + WebRTC server (printed for explicit invocation compatibility) |
| `--host <HOST>` | from `config.toml` (`0.0.0.0`) | Bind address for this run only (does not overwrite `config.toml`) |
| `--port <PORT>` | from `config.toml` (`8001`) | Listen port for this run only (does not overwrite `config.toml`) |
| `--config <PATH>` | `config.toml` | Path to TOML config file |
| `--list-cameras` | `false` | Print discovered AVFoundation cameras and exit |
| `--doctor` | `false` | Run 6-point diagnostics as JSON and exit |
| `--test-pattern` | `false` | Start immediately using the synthetic SMPTE test pattern |

## `./server.sh` Commands

| Command | Purpose |
| :--- | :--- |
| `./server.sh setup-cert` | Create and trust a self-signed `"VDS Local"` code-signing cert in login keychain |
| `./server.sh build` | Build `--release`, codesign, and install `./bin/video-delay-server` |
| `./server.sh start` | Write LaunchAgent plist and start background service |
| `./server.sh stop` | Stop LaunchAgent service |
| `./server.sh restart` | Restart LaunchAgent service (starts it if not yet loaded) |
| `./server.sh status` | Show LaunchAgent state and query `/status` |
| `./server.sh logs` | Tail `logs/videoserver.log*` and `logs/launchd_stderr.log` |
| `./server.sh autostart on\|off\|status` | Enable, disable, or inspect login auto-start (`~/Library/LaunchAgents`) |
| `./server.sh doctor` | Run `--doctor` checks against `config.toml` |
| `./server.sh setup-power` | Add passwordless `sudo -n /sbin/shutdown` rule in `/etc/sudoers.d/video_delay_server` |
| `./server.sh update` | `git pull --ff-only`, build release binary, swap binary with backup, restart, and roll back if `/diagnostics` fails within 10s |
| `./server.sh rollback` | Restore `bin/video-delay-server.prev` and restart |

## Configuration (`config.toml`)

Runtime changes made in the UI (`PATCH /settings`, camera selection, Vision ANE settings) are saved back to `config.toml` while preserving `host` and `port`.

```toml
host = "0.0.0.0"
port = 8001
api_token = ""         # Optional Bearer token for destructive/privileged endpoints
ice_servers = []       # Empty by default for fast local-LAN ICE (<100 ms); add STUN/TURN URLs if needed

[capture]
cam_unique_id = ""
cam_name = ""
width = 1280
height = 720
fps = 30
bitrate_bps = 5000000
gop_frames = 15        # Keyframe every 15 frames (0.5s at 30 FPS)
raw_tap_stride = 3     # Downscale every Nth frame to 640x360 RGBA8 when raw consumers are attached
downscale_oversized = true

[delay]
delay_seconds = 5
max_delay_seconds = 120
max_ring_bytes = 134217728   # 128 MiB hard RAM ceiling on the GOP ring buffer

[overlays]
show_timestamp = true
show_fps = true
show_camera_name = false
show_cv_overlays = true

[recording]
record_on_stream = false
recordings_dir = "recordings"
thumbnails_dir = "thumbnails"
logs_dir = "logs"

[vision_ane]
enabled = false
auto_clip_enabled = false
motion_threshold = 0.08
cooldown_seconds = 15
clip_seconds = 15
```

- **Camera Discovery Order**: Matches saved `cam_unique_id` (with automatic `cam_name` fallback for iOS Continuity Camera reconnections), then capture cards (`hd60`, `elgato`, `cam link`, `hdmi`, etc.), then external UVC cameras, then built-in cameras.
- **Note on `downscale_oversized`**: When `true`, dimensions larger than `1280×720` are capped to `1280×720` on load. Selecting `1920×1080` or `3840×2160` in **Camera & Capture** automatically sets `downscale_oversized = false`.

## Plugins

All plugins are built into the default binary (`default = ["plugin-ipc", "plugin-whip", "plugin-rtmp"]`):

- **Apple Vision ANE (`vision_ane`)**: Uses `VNDetectHumanBodyPoseRequest` and `VNDetectHumanRectanglesRequest` on Apple's Neural Engine to emit 17-joint COCO skeletons and person boxes, with optional cooldown-gated automatic clip saving on motion.
- **YouTube / Twitch RTMP (`rtmp`)**: Muxes H.264 AVCC frames directly into FLV with a generated silent AAC-LC audio track (supporting both `rtmp://` and `rtmps://` TLS) without re-encoding video.
- **WHIP (`whip`)**: Sends delayed Annex-B H.264 over WebRTC to any WHIP ingestion endpoint.
- **External IPC Bridge (`ipc_bridge`)**: Exposes a binary stream at `~/Library/Caches/video-delay-server/plugin.sock` (Unix domain socket) and `/ws/plugin` (WebSocket). Frames (`640×360` RGBA8) are only rendered on the GPU when at least one external client is connected, keeping GPU/CPU usage at zero otherwise. Clients can push back `{"cmd": "overlay", ...}` boxes/skeletons or `{"cmd": "save_clip", "seconds": 15}`. See [`plugins/examples/python_cv_overlay.py`](plugins/examples/python_cv_overlay.py) for a working example.

## HTTP, WebSocket & WebRTC API

Routes marked **[auth]** require `Authorization: Bearer <api_token>` when `api_token` is set in `config.toml`.

### UI & Health
- `GET /` — Main web app (`Server`, `Watch`, `Recordings`)
- `GET /gallery` — Standalone Recordings gallery page
- `GET /healthz` — Returns `{"ok": true}`
- `GET /metrics` — Prometheus metrics (`vds_cap_fps`, `vds_tx_fps`, `vds_rtc_fps`, `vds_ram_bytes`, `vds_ring_frames`, `vds_ring_bytes`, `vds_active_peers`, `vds_dropped_frames`, `vds_total_captured`)

### Stream, Camera & Settings
- `GET /status` — Current stream/recording/delay/FPS/RAM status
- `GET /cameras` — List available cameras
- `POST /cameras/select` — Select camera by `unique_id`, `index`, or `name`
- `POST /stream/start` / `POST /stream/stop` — Start or stop live stream + delay buffer
- `POST /stream/pause` / `POST /stream/resume` — Freeze or resume shared playhead (resume snaps cleanly to the nearest keyframe)
- `POST /server/start` / `POST /server/stop` / `POST /server/restart` — Low-level capture lifecycle
- `GET /settings` / `PATCH /settings` — Read or update delay, resolution, FPS, bitrate, overlays, and `record_on_stream`
- `POST /offer` — WebRTC SDP offer/answer exchange (opens video track + `"telemetry"` DataChannel)
- `GET /ws/telemetry` — WebSocket telemetry fallback

The `"telemetry"` DataChannel also accepts per-viewer JSON DVR commands:
`{"cmd": "set_speed", "speed": 0.5}`, `{"cmd": "seek", "delta_seconds": -5}`, `{"cmd": "step", "frames": -1}`, `{"cmd": "pause"}`, `{"cmd": "resume"}`, and `{"cmd": "follow_live"}`.

### Recording, Clips & Snapshots
- `POST /record/start` / `POST /record/stop` — Start or finalize delayed-playhead MP4 recording
- `POST /record/clip` — Export last `seconds` (`5–120`, optional `end_seq` in JSON body or `?seconds=`) directly from RAM to `.mp4` + thumbnail
- `GET /snapshot` — Decode delayed frame (or live with `?source=live`) to JPEG (`?burn_overlays=true|false`)
- `GET /videos` — List saved MP4 clips/recordings and thumbnails
- `DELETE /videos/{filename}` **[auth]** — Delete an MP4 recording and its thumbnail

### Diagnostics, Plugins & System
- `GET /diagnostics` — 6-point health report (`tcc_permission`, `native_arch`, USB hardware speed, frame health, storage/network, power control)
- `POST /diagnostics/recover` / `POST /diagnostics/test-pattern` — Re-acquire camera or switch to synthetic SMPTE test pattern
- `GET /logs` — Tail log lines (`?lines=100&kind=main|error`)
- `GET /plugins` — List registered plugins (`ipc_bridge`, `whip`, `rtmp`, `vision_ane`)
- `POST /plugins/{id}/config` **[auth]** — Enable/disable or configure a plugin
- `GET /ws/plugin` — Binary WebSocket endpoint for external IPC plugins
- `GET /system/autostart` / `POST /system/autostart` **[auth]** — Inspect or toggle macOS LaunchAgent auto-start
- `GET /system/version` / `POST /system/update` **[auth]** — Version/commit info and detached `./server.sh update`
- `POST /system/restart-mac` **[auth]** / `POST /system/shutdown-mac` **[auth]** — Flush recordings/peers and restart or shut down the host Mac

## Development & Tests

```bash
cargo test
cargo clippy --all-targets -- -D warnings
bash -n server.sh
```

CI runs these checks automatically on `macos-latest` via [`.github/workflows/ci.yml`](.github/workflows/ci.yml).

See also: [Architecture & Implementation Notes](RUST_IMPLEMENTATION_PLAN.md), [Contributing](CONTRIBUTING.md), and [Security Policy](SECURITY.md).

## License

Licensed under the [MIT License](LICENSE).
