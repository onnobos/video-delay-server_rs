# Security Policy

## Local Network Use

This server is built for trusted local networks (home/studio Wi-Fi or wired LAN). If you run it on a shared network or leave the server open to other users, harden it first:

1. **Set `api_token` in `config.toml`**:
   When `api_token` is non-empty, callers must pass `Authorization: Bearer <token>` for sensitive routes:
   - `DELETE /videos/{filename}`
   - `POST /plugins/{id}/config`
   - `POST /system/autostart`
   - `POST /system/update`
   - `POST /system/restart-mac`
   - `POST /system/shutdown-mac`

   In the web UI, save the matching token under **Server → Integrations & Advanced → API Auth Token & Server Logs** (stored in browser `localStorage` as `vds_api_token`).
2. **Stream Keys**: RTMP stream keys and WHIP bearer tokens stay in runtime plugin state and should only be entered over a trusted LAN. Note that `./server.sh` serves plain HTTP on the LAN by default (`0.0.0.0:8001`).
3. **IPC Socket Permissions**: The Unix domain socket (`~/Library/Caches/video-delay-server/plugin.sock`) is created inside a `0700` directory with `0600` socket permissions, restricting local IPC access to the user running the server.
4. **Passwordless Shutdown (`sudoers`)**: Only run `./server.sh setup-power` (which grants passwordless `sudo -n /sbin/shutdown` in `/etc/sudoers.d/video_delay_server`) if you need remote restart/shutdown from the browser and have set `api_token`.
5. **Path Validation**: `DELETE /videos/{filename}` rejects directory separators, `..`, and non-`.mp4` names before touching files in `recordings/` or `thumbnails/`.

## Reporting a Vulnerability

Please open a private security advisory on GitHub (`https://github.com/onnobos/video-delay-server_rs/security/advisories`) instead of filing a public issue for security bugs.
