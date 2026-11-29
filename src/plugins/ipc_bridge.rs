use super::{MediaPlugin, PluginCommand};
use crate::capture::RawTapFrame;
use crate::pipeline::ring_buffer::{CvOverlayPayload, OverlayBox, PoseSkeleton};
use async_trait::async_trait;
use axum::extract::ws::{Message, WebSocket};
use bytes::{BufMut, Bytes, BytesMut};
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};

const MSG_TYPE_RAW_FRAME: u8 = 1;
const MSG_TYPE_JSON_CMD: u8 = 2;
const MAX_IPC_MSG_LEN: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "cmd")]
enum InboundIpcCommand {
    #[serde(rename = "overlay")]
    Overlay {
        seq: u64,
        #[serde(default = "default_source")]
        source: String,
        #[serde(default)]
        boxes: Vec<OverlayBox>,
        #[serde(default)]
        skeletons: Vec<PoseSkeleton>,
    },
    #[serde(rename = "save_clip")]
    SaveClip {
        #[serde(default = "default_clip_seconds")]
        seconds: u32,
        #[serde(default)]
        tag: Option<String>,
    },
}

fn default_source() -> String {
    "external_ipc".to_string()
}

fn default_clip_seconds() -> u32 {
    20
}

pub fn default_socket_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join("Library")
        .join("Caches")
        .join("video-delay-server")
        .join("plugin.sock")
}

type DemandCallback = Arc<dyn Fn() + Send + Sync>;

struct ClientGuard {
    clients: Arc<AtomicUsize>,
    demand_cb: Arc<RwLock<Option<DemandCallback>>>,
}

impl ClientGuard {
    fn acquire(
        clients: &Arc<AtomicUsize>,
        demand_cb: &Arc<RwLock<Option<DemandCallback>>>,
    ) -> Self {
        let prev = clients.fetch_add(1, Ordering::Relaxed);
        if prev == 0 {
            if let Some(ref cb) = *demand_cb.read() {
                cb();
            }
        }
        Self {
            clients: Arc::clone(clients),
            demand_cb: Arc::clone(demand_cb),
        }
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        let prev = self.clients.fetch_sub(1, Ordering::Relaxed);
        if prev == 1 {
            if let Some(ref cb) = *self.demand_cb.read() {
                cb();
            }
        }
    }
}

pub struct IpcBridgePlugin {
    enabled: AtomicBool,
    socket_path: PathBuf,
    raw_frame_tx: broadcast::Sender<Bytes>,
    cmd_tx: mpsc::Sender<PluginCommand>,
    connected_clients: Arc<AtomicUsize>,
    demand_cb: Arc<RwLock<Option<DemandCallback>>>,
}

impl IpcBridgePlugin {
    pub fn new(cmd_tx: mpsc::Sender<PluginCommand>) -> Arc<Self> {
        Self::with_socket_path(default_socket_path(), cmd_tx)
    }

    pub fn with_socket_path(socket_path: PathBuf, cmd_tx: mpsc::Sender<PluginCommand>) -> Arc<Self> {
        let (raw_frame_tx, _) = broadcast::channel(8);
        let plugin = Arc::new(Self {
            enabled: AtomicBool::new(true),
            socket_path,
            raw_frame_tx,
            cmd_tx,
            connected_clients: Arc::new(AtomicUsize::new(0)),
            demand_cb: Arc::new(RwLock::new(None)),
        });
        plugin.spawn_unix_server();
        plugin
    }

    pub fn set_demand_callback(&self, cb: DemandCallback) {
        *self.demand_cb.write() = Some(cb);
    }

    pub fn socket_path(&self) -> &PathBuf {
        &self.socket_path
    }

    fn spawn_unix_server(self: &Arc<Self>) {
        let sock_path = self.socket_path.clone();
        let raw_tx = self.raw_frame_tx.clone();
        let cmd_tx = self.cmd_tx.clone();
        let clients = Arc::clone(&self.connected_clients);
        let demand_cb = Arc::clone(&self.demand_cb);

        tokio::spawn(async move {
            if let Some(parent) = sock_path.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    tracing::warn!("Failed to create IPC socket dir {}: {e}", parent.display());
                    return;
                }
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }

            if sock_path.exists() {
                let _ = fs::remove_file(&sock_path);
            }

            let listener = match UnixListener::bind(&sock_path) {
                Ok(l) => {
                    let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
                    tracing::info!("IPC Unix socket listening at {}", sock_path.display());
                    l
                }
                Err(e) => {
                    tracing::warn!("Failed to bind IPC Unix socket {}: {e}", sock_path.display());
                    return;
                }
            };

            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let rx = raw_tx.subscribe();
                        let c_tx = cmd_tx.clone();
                        let cnt = Arc::clone(&clients);
                        let d_cb = Arc::clone(&demand_cb);
                        tokio::spawn(async move {
                            let _guard = ClientGuard::acquire(&cnt, &d_cb);
                            handle_unix_client(stream, rx, c_tx).await;
                        });
                    }
                    Err(e) => {
                        tracing::warn!("IPC Unix accept error: {e}");
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                }
            }
        });
    }

    /// Handles a WebSocket `/ws/plugin` connection using binary frames for outbound RGBA8 pixels
    /// and JSON text frames for inbound `overlay` / `save_clip` commands.
    pub async fn handle_websocket(self: Arc<Self>, mut socket: WebSocket) {
        let _guard = ClientGuard::acquire(&self.connected_clients, &self.demand_cb);
        let mut rx = self.raw_frame_tx.subscribe();
        let cmd_tx = self.cmd_tx.clone();

        loop {
            tokio::select! {
                pkt = rx.recv() => {
                    match pkt {
                        Ok(binary_payload) => {
                            if socket.send(Message::Binary(binary_payload)).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                ws_msg = socket.recv() => {
                    match ws_msg {
                        Some(Ok(Message::Text(txt))) => {
                            process_json_command(txt.as_str(), &cmd_tx);
                        }
                        Some(Ok(Message::Binary(bin))) => {
                            if let Ok(txt) = std::str::from_utf8(&bin) {
                                process_json_command(txt, &cmd_tx);
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            let _ = socket.send(Message::Pong(p)).await;
                        }
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                        _ => {}
                    }
                }
            }
        }
    }
}

#[async_trait]
impl MediaPlugin for IpcBridgePlugin {
    fn id(&self) -> &'static str {
        "ipc_bridge"
    }

    fn display_name(&self) -> &'static str {
        "External IPC Bridge (Unix Socket + WebSocket)"
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn supports_raw_frames(&self) -> bool {
        true
    }

    fn wants_raw_frames(&self) -> bool {
        self.is_enabled() && self.connected_clients.load(Ordering::Relaxed) > 0
    }

    fn status_summary(&self) -> String {
        let n = self.connected_clients.load(Ordering::Relaxed);
        if !self.is_enabled() {
            "disabled".to_string()
        } else {
            format!("listening ({n} client(s))")
        }
    }

    fn current_config(&self) -> Value {
        serde_json::json!({
            "socket_path": self.socket_path.to_string_lossy(),
            "ws_path": "/ws/plugin",
            "connected_clients": self.connected_clients.load(Ordering::Relaxed),
        })
    }

    async fn set_enabled(&self, enabled: bool, _config: Value) -> Result<(), String> {
        self.enabled.store(enabled, Ordering::Relaxed);
        Ok(())
    }

    async fn on_raw_frame(&self, raw: Arc<RawTapFrame>) -> Option<CvOverlayPayload> {
        if self.raw_frame_tx.receiver_count() == 0 {
            return None;
        }
        // Compact 16-byte binary header: [seq: u64 LE][width: u32 LE][height: u32 LE][RGBA8 pixels]
        let mut buf = BytesMut::with_capacity(16 + raw.rgba_data.len());
        buf.put_u64_le(raw.seq);
        buf.put_u32_le(raw.width);
        buf.put_u32_le(raw.height);
        buf.put_slice(&raw.rgba_data);
        let _ = self.raw_frame_tx.send(buf.freeze());
        None
    }
}

async fn handle_unix_client(
    stream: UnixStream,
    mut raw_rx: broadcast::Receiver<Bytes>,
    cmd_tx: mpsc::Sender<PluginCommand>,
) {
    let (mut reader, mut writer) = stream.into_split();

    let read_task = tokio::spawn(async move {
        let mut hdr = [0u8; 5];
        loop {
            if reader.read_exact(&mut hdr).await.is_err() {
                break;
            }
            let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
            let msg_type = hdr[4];
            if len == 0 || len > MAX_IPC_MSG_LEN {
                break;
            }
            let mut payload = vec![0u8; len];
            if reader.read_exact(&mut payload).await.is_err() {
                break;
            }
            if msg_type == MSG_TYPE_JSON_CMD {
                if let Ok(txt) = std::str::from_utf8(&payload) {
                    process_json_command(txt, &cmd_tx);
                }
            }
        }
    });

    loop {
        match raw_rx.recv().await {
            Ok(frame_payload) => {
                let mut frame_hdr = [0u8; 5];
                frame_hdr[0..4].copy_from_slice(&(frame_payload.len() as u32).to_le_bytes());
                frame_hdr[4] = MSG_TYPE_RAW_FRAME;
                if writer.write_all(&frame_hdr).await.is_err()
                    || writer.write_all(&frame_payload).await.is_err()
                {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }

    read_task.abort();
}

fn process_json_command(raw_json: &str, cmd_tx: &mpsc::Sender<PluginCommand>) {
    match serde_json::from_str::<InboundIpcCommand>(raw_json) {
        Ok(InboundIpcCommand::Overlay {
            seq,
            source,
            boxes,
            skeletons,
        }) => {
            let _ = cmd_tx.try_send(PluginCommand::AttachOverlay {
                seq,
                payload: CvOverlayPayload {
                    source_plugin: source,
                    boxes,
                    skeletons,
                },
            });
        }
        Ok(InboundIpcCommand::SaveClip { seconds, tag }) => {
            let _ = cmd_tx.try_send(PluginCommand::SaveClip {
                seconds: seconds.clamp(5, 120),
                tag,
            });
        }
        Err(e) => {
            tracing::debug!("Ignored malformed IPC plugin JSON: {e}");
        }
    }
}
