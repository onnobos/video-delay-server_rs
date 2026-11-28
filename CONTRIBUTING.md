# Contributing to Video Delay Server

Thank you for your interest in contributing!

## Development Setup

1. Ensure Xcode Command Line Tools (`swiftc`, `clang`) and Rust (`stable`) are installed.
2. Clone the repository and run the test suite:
   ```bash
   cargo test
   cargo clippy --all-targets -- -D warnings
   ```
3. To test without a physical camera attached, run:
   ```bash
   cargo run -- --api --test-pattern
   ```

## Guidelines

- Keep `bridge/macos_capture.swift` compatible with `-swift-version 5` and ensure any `AVFoundation` / `VideoToolbox` callbacks are properly drained in `stop()`.
- Preserve zero-re-encode guarantees on the main ring buffer, WebRTC fan-out, and MP4 recording/clipping paths.
- Add or update integration tests in `tests/` for pipeline, muxer, or HTTP API changes.
- Verify `bash -n server.sh` if modifying shell scripts.
