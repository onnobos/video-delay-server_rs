# Contributing

Thanks for helping out with Video Delay Server.

## Development Setup

1. Install Xcode Command Line Tools (`xcode-select --install`) for `swiftc` and `clang`, plus a stable Rust toolchain (`rustup`).
2. Run the test suite and linter:
   ```bash
   cargo test
   cargo clippy --all-targets -- -D warnings
   bash -n server.sh
   ```
3. Run locally without a physical camera:
   ```bash
   cargo run -- --api --test-pattern
   ```
   Use `--host` and `--port` (for example `--host 127.0.0.1 --port 18765`) for temporary test runs. Those flags override only the active process and will not overwrite `config.toml`.

## Repository Map

- `bridge/` — Objective-C ABI header (`macos_capture.h`) and Swift AVFoundation + VideoToolbox + Vision ANE capture bridge (`macos_capture.swift`).
- `src/capture/` — `CaptureBackend` trait, macOS FFI wrapper, smart camera selection, and SMPTE test pattern generator (`openh264`).
- `src/pipeline/` — `StreamManager`, AVCC GOP ring buffer & per-viewer DVR cursors, metrics/watchdog, and MP4 muxer/snapshot decoder.
- `src/net/` — Axum HTTP/WebSocket API, WebRTC broadcaster, and LAN QR banner.
- `src/plugins/` — `MediaPlugin` bus, external IPC bridge (Unix socket + WebSocket), Apple Vision ANE, RTMP/RTMPS, and WHIP plugins.
- `src/diagnostics/` — 6-point health checks, LaunchAgent auto-start management, and Mac power control.
- `static/` — Web UI (`index.html`, `gallery.html`, `app.css`), embedded into the binary at compile time with `rust-embed`.
- `tests/` — Integration tests for the ring buffer, MP4 muxing, and HTTP API.

## Guidelines

- Keep `bridge/macos_capture.swift` valid under `-swift-version 5`. Make sure `stop()` drains both `queue` and `rawTapQueue` and invalidates VideoToolbox sessions cleanly.
- Do not decode or re-encode video on the main ring-buffer, WebRTC fan-out, or MP4 clip/recording paths.
- Keep GPU raw-tap readbacks (`640×360` RGBA8) gated on actual consumer demand so idle IPC bridges have zero capture overhead.
- Files in `static/` are embedded at compile time. Always rebuild (`./server.sh build` or `cargo build --release`) after changing frontend HTML/CSS/JS, and test UI script syntax before shipping.
- Keep `cargo test`, `cargo clippy --all-targets -- -D warnings`, and `bash -n server.sh` green so [CI](.github/workflows/ci.yml) passes on `macos-latest`.
