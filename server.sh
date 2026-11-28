#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="$ROOT_DIR/bin"
BIN_PATH="$BIN_DIR/video-delay-server"
PREV_PATH="$BIN_DIR/video-delay-server.prev"
NEW_PATH="$BIN_DIR/video-delay-server.new"
CONFIG_PATH="$ROOT_DIR/config.toml"
LOGS_DIR="$ROOT_DIR/logs"
PLIST_LABEL="com.$(whoami).video_delay_server_rs"
PLIST_PATH="$HOME/Library/LaunchAgents/${PLIST_LABEL}.plist"
SIGN_IDENTITY="${VDS_CODESIGN_IDENTITY:-VDS Local}"

read_port() {
  if [[ -f "$CONFIG_PATH" ]]; then
    local p
    p="$(grep -E '^\s*port\s*=' "$CONFIG_PATH" | head -n1 | sed -E 's/.*=\s*([0-9]+).*/\1/' || true)"
    if [[ -n "$p" ]]; then
      echo "$p"
      return
    fi
  fi
  echo "8001"
}

ensure_rust() {
  if [[ -x "$HOME/.cargo/bin/cargo" ]]; then
    export PATH="$HOME/.cargo/bin:$PATH"
  fi
  if ! command -v cargo >/dev/null 2>&1; then
    echo "Installing Rust toolchain via rustup..."
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
    export PATH="$HOME/.cargo/bin:$PATH"
  fi
  if ! command -v swiftc >/dev/null 2>&1; then
    echo "ERROR: swiftc not found. Run: xcode-select --install" >&2
    exit 1
  fi
}

codesign_binary() {
  local target_bin="$1"
  local cert_hash
  cert_hash="$(security find-identity -v -p codesigning 2>/dev/null | grep "\"${SIGN_IDENTITY}\"" | head -n1 | awk '{print $2}' || true)"
  if [[ -n "$cert_hash" ]]; then
    codesign --force --sign "$cert_hash" --identifier "com.local.video-delay-server" "$target_bin"
    echo "Signed $target_bin with persistent certificate '$SIGN_IDENTITY' ($cert_hash)"
  else
    codesign --force --sign - --identifier "com.local.video-delay-server" "$target_bin"
    echo "WARN: '$SIGN_IDENTITY' cert not found; signed ad-hoc (Camera TCC may re-prompt after updates)"
  fi
}

write_plist() {
  mkdir -p "$HOME/Library/LaunchAgents" "$LOGS_DIR"
  cat > "$PLIST_PATH" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>${PLIST_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>${BIN_PATH}</string>
        <string>--api</string>
        <string>--config</string>
        <string>${CONFIG_PATH}</string>
    </array>
    <key>WorkingDirectory</key>
    <string>${ROOT_DIR}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>LowPriorityIO</key>
    <false/>
    <key>StandardOutPath</key>
    <string>${LOGS_DIR}/launchd_stdout.log</string>
    <key>StandardErrorPath</key>
    <string>${LOGS_DIR}/launchd_stderr.log</string>
</dict>
</plist>
EOF
}

cmd_setup_cert() {
  if security find-identity -v -p codesigning 2>/dev/null | grep -q "\"${SIGN_IDENTITY}\""; then
    echo "Code-signing certificate '${SIGN_IDENTITY}' is already installed in login keychain."
    return 0
  fi

  local tmp_dir
  tmp_dir="$(mktemp -d)"
  trap 'rm -rf "$tmp_dir"' RETURN

  local cnf="$tmp_dir/openssl.cnf"
  local key="$tmp_dir/vds.key"
  local crt="$tmp_dir/vds.crt"
  local p12="$tmp_dir/vds.p12"
  local p12_pass="vds-local-cert"
  local keychain="$HOME/Library/Keychains/login.keychain-db"

  cat > "$cnf" <<EOF
[req]
distinguished_name = req_distinguished_name
x509_extensions = v3_codesign
prompt = no

[req_distinguished_name]
CN = ${SIGN_IDENTITY}

[v3_codesign]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
EOF

  /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "$key" -out "$crt" -days 3650 \
    -config "$cnf" -extensions v3_codesign

  /usr/bin/openssl pkcs12 -export \
    -inkey "$key" -in "$crt" -out "$p12" \
    -passout "pass:${p12_pass}"

  security import "$p12" -k "$keychain" -P "$p12_pass" -T /usr/bin/codesign
  security add-trusted-cert -p codeSign -k "$keychain" "$crt"

  echo "Installed code-signing identities:"
  security find-identity -v -p codesigning
  echo "Done! Next run: ./server.sh build"
}

cmd_autostart() {
  local sub="${1:-status}"
  case "$sub" in
    on)
      if [[ ! -x "$BIN_PATH" ]]; then
        cmd_build
      fi
      write_plist
      if ! launchctl print "gui/$(id -u)/${PLIST_LABEL}" >/dev/null 2>&1; then
        launchctl bootstrap "gui/$(id -u)" "$PLIST_PATH"
      fi
      echo "autostart: enabled (${PLIST_PATH})"
      ;;
    off)
      launchctl bootout "gui/$(id -u)/${PLIST_LABEL}" >/dev/null 2>&1 || true
      rm -f "$PLIST_PATH"
      echo "autostart: disabled"
      ;;
    status)
      if [[ -f "$PLIST_PATH" ]] && awk '/<key>RunAtLoad<\/key>/{getline; if ($0 ~ /<true\/>/) found=1} END{exit !found}' "$PLIST_PATH"; then
        echo "autostart: enabled (${PLIST_PATH})"
      else
        echo "autostart: disabled"
      fi
      ;;
    *)
      echo "Usage: $0 autostart {on|off|status}" >&2
      exit 1
      ;;
  esac
}

cmd_build() {
  ensure_rust
  mkdir -p "$BIN_DIR"
  (cd "$ROOT_DIR" && cargo build --release)
  cp "$ROOT_DIR/target/release/video-delay-server" "$NEW_PATH"
  codesign_binary "$NEW_PATH"
  mv -f "$NEW_PATH" "$BIN_PATH"
  echo "Built and installed: $BIN_PATH"
}

cmd_start() {
  if [[ ! -x "$BIN_PATH" ]]; then
    cmd_build
  fi
  write_plist
  launchctl bootout "gui/$(id -u)/${PLIST_LABEL}" >/dev/null 2>&1 || true
  launchctl bootstrap "gui/$(id -u)" "$PLIST_PATH"
  launchctl kickstart -k "gui/$(id -u)/${PLIST_LABEL}"
  local port
  port="$(read_port)"
  echo "LaunchAgent started (${PLIST_LABEL}) on port ${port}"
}

cmd_stop() {
  launchctl bootout "gui/$(id -u)/${PLIST_LABEL}" >/dev/null 2>&1 || true
  echo "LaunchAgent stopped (${PLIST_LABEL})"
}

cmd_restart() {
  if [[ -f "$PLIST_PATH" ]]; then
    launchctl kickstart -k "gui/$(id -u)/${PLIST_LABEL}" >/dev/null 2>&1 || cmd_start
  else
    cmd_start
  fi
}

cmd_status() {
  local port
  port="$(read_port)"
  launchctl print "gui/$(id -u)/${PLIST_LABEL}" 2>/dev/null | head -n 20 || echo "LaunchAgent not loaded"
  curl -sf "http://127.0.0.1:${port}/status" || echo "HTTP server not responding on port ${port}"
}

cmd_logs() {
  tail -n 100 -f "$LOGS_DIR"/videoserver.log* "$LOGS_DIR"/launchd_stderr.log 2>/dev/null || true
}

cmd_doctor() {
  if [[ -x "$BIN_PATH" ]]; then
    "$BIN_PATH" --config "$CONFIG_PATH" --doctor
  else
    ensure_rust
    (cd "$ROOT_DIR" && cargo run -- --config "$CONFIG_PATH" --doctor)
  fi
}

cmd_setup_power() {
  local user_name
  user_name="$(whoami)"
  echo "Configuring passwordless /sbin/shutdown for user '$user_name' (requires sudo)..."
  echo "${user_name} ALL=(ALL) NOPASSWD: /sbin/shutdown" | sudo tee /etc/sudoers.d/video_delay_server >/dev/null
  sudo chmod 0440 /etc/sudoers.d/video_delay_server
  sudo -n -l /sbin/shutdown
}

health_check_loop() {
  local port
  port="$(read_port)"
  for _ in $(seq 1 20); do
    local body
    if body="$(curl -sf --max-time 1 "http://127.0.0.1:${port}/diagnostics" 2>/dev/null)"; then
      if echo "$body" | grep -q '"status"'; then
        return 0
      fi
    fi
    sleep 0.5
  done
  return 1
}

cmd_rollback() {
  if [[ ! -x "$PREV_PATH" ]]; then
    echo "ERROR: No previous binary found at $PREV_PATH" >&2
    exit 1
  fi
  cp -f "$PREV_PATH" "$NEW_PATH"
  mv -f "$NEW_PATH" "$BIN_PATH"
  cmd_restart
  echo "Rolled back to $PREV_PATH"
}

cmd_update() {
  ensure_rust
  mkdir -p "$BIN_DIR" "$LOGS_DIR"
  if git -C "$ROOT_DIR" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    git -C "$ROOT_DIR" pull --ff-only || true
  fi
  (cd "$ROOT_DIR" && cargo build --release)
  cp "$ROOT_DIR/target/release/video-delay-server" "$NEW_PATH"
  codesign_binary "$NEW_PATH"

  if [[ -x "$BIN_PATH" ]]; then
    cp -f "$BIN_PATH" "$PREV_PATH"
  fi
  mv -f "$NEW_PATH" "$BIN_PATH"
  cmd_restart

  if health_check_loop; then
    echo "Update committed successfully; /diagnostics healthy."
  else
    echo "ERROR: New binary failed 10s /diagnostics check — rolling back!" | tee -a "$LOGS_DIR/update_rollback.log"
    if [[ -x "$PREV_PATH" ]]; then
      cmd_rollback
    fi
    exit 1
  fi
}

case "${1:-}" in
  build)       cmd_build ;;
  start)       cmd_start ;;
  stop)        cmd_stop ;;
  restart)     cmd_restart ;;
  status)      cmd_status ;;
  logs)        cmd_logs ;;
  doctor)      cmd_doctor ;;
  setup-power) cmd_setup_power ;;
  setup-cert)  cmd_setup_cert ;;
  autostart)   cmd_autostart "${2:-status}" ;;
  update)      cmd_update ;;
  rollback)    cmd_rollback ;;
  *)
    echo "Usage: $0 {build|start|stop|restart|status|logs|doctor|setup-power|setup-cert|autostart <on|off|status>|update|rollback}"
    exit 1
    ;;
esac
