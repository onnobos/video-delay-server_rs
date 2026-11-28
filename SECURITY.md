# Security Policy

## Deployment Hardening

This server is designed for trusted local networks (LAN). Before deploying on an untrusted or shared network:

1. **Set `api_token` in `config.toml`**: Protects `POST /system/restart-mac`, `POST /system/shutdown-mac`, `POST /system/update`, `POST /system/autostart`, `DELETE /videos/{filename}`, and `POST /plugins/{id}/config` with Bearer token authentication.
2. **IPC Socket Permissions**: The Unix domain socket at `~/Library/Caches/video-delay-server/plugin.sock` is created with `0700` directory and `0600` socket permissions for the running user only.
3. **Privileged Endpoints**: Only run `./server.sh setup-power` (passwordless `sudo -n /sbin/shutdown`) if you require remote power control and have configured `api_token`.

## Reporting a Vulnerability

Please open a private security advisory on GitHub (`https://github.com/onnobos/video-delay-server_rs/security/advisories`) rather than filing a public issue for sensitive security bugs.
