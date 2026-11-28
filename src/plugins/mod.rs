#[cfg(feature = "plugin-ipc")]
pub mod ipc_bridge;
#[cfg(feature = "plugin-rtmp")]
pub mod rtmp;
pub mod vision_ane;
#[cfg(feature = "plugin-whip")]
pub mod whip;

use crate::capture::RawTapFrame;
use crate::pipeline::ring_buffer::{CvOverlayPayload, PlayheadFrame};
use async_trait::async_trait;
use parking_lot::RwLock;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

#[derive(Debug, Clone)]
pub enum PluginCommand {
    AttachOverlay {
        seq: u64,
        payload: CvOverlayPayload,
    },
    SaveClip {
        seconds: u32,
        tag: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginInfo {
    pub id: String,
    pub display_name: String,
    pub enabled: bool,
    pub status: String,
    pub config: Value,
}

#[async_trait]
pub trait MediaPlugin: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn is_enabled(&self) -> bool;
    fn status_summary(&self) -> String {
        if self.is_enabled() {
            "active".to_string()
        } else {
            "disabled".to_string()
        }
    }
    fn current_config(&self) -> Value {
        serde_json::json!({})
    }
    async fn set_enabled(&self, enabled: bool, config: Value) -> Result<(), String>;

    /// High-rate tap (~30 Hz, zero-copy Arc): dispatched via bounded mpsc::try_send
    async fn on_encoded_frame(&self, _frame: Arc<PlayheadFrame>) {}

    /// Low-rate tap (5-10 Hz downscaled 640x360 RGBA8): dispatched via watch mailbox
    async fn on_raw_frame(&self, _raw: Arc<RawTapFrame>) -> Option<CvOverlayPayload> {
        None
    }

    /// Lifecycle hook when manual recording or instant highlight clip completes
    async fn on_clip_saved(&self, _mp4_path: &Path) {}
}

struct PluginWorker {
    plugin: Arc<dyn MediaPlugin>,
    encoded_tx: mpsc::Sender<Arc<PlayheadFrame>>,
    raw_tx: watch::Sender<Option<Arc<RawTapFrame>>>,
}

pub struct PluginManager {
    workers: RwLock<HashMap<String, PluginWorker>>,
    order: RwLock<Vec<String>>,
    cmd_tx: mpsc::Sender<PluginCommand>,
    #[cfg(feature = "plugin-ipc")]
    ipc_bridge: RwLock<Option<Arc<ipc_bridge::IpcBridgePlugin>>>,
    vision_ane: RwLock<Option<Arc<vision_ane::VisionAnePlugin>>>,
}

impl PluginManager {
    pub fn new(cmd_tx: mpsc::Sender<PluginCommand>) -> Arc<Self> {
        Arc::new(Self {
            workers: RwLock::new(HashMap::new()),
            order: RwLock::new(Vec::new()),
            cmd_tx,
            #[cfg(feature = "plugin-ipc")]
            ipc_bridge: RwLock::new(None),
            vision_ane: RwLock::new(None),
        })
    }

    pub fn set_vision_ane(&self, plugin: Arc<vision_ane::VisionAnePlugin>) {
        *self.vision_ane.write() = Some(plugin);
    }

    pub fn vision_ane(&self) -> Option<Arc<vision_ane::VisionAnePlugin>> {
        self.vision_ane.read().clone()
    }

    #[cfg(feature = "plugin-ipc")]
    pub fn set_ipc_bridge(&self, bridge: Arc<ipc_bridge::IpcBridgePlugin>) {
        *self.ipc_bridge.write() = Some(bridge);
    }

    #[cfg(feature = "plugin-ipc")]
    pub fn ipc_bridge(&self) -> Option<Arc<ipc_bridge::IpcBridgePlugin>> {
        self.ipc_bridge.read().clone()
    }

    pub fn command_sender(&self) -> mpsc::Sender<PluginCommand> {
        self.cmd_tx.clone()
    }

    pub fn register(&self, plugin: Arc<dyn MediaPlugin>) {
        let id = plugin.id().to_string();
        let (encoded_tx, mut encoded_rx) = mpsc::channel::<Arc<PlayheadFrame>>(64);
        let (raw_tx, mut raw_rx) = watch::channel::<Option<Arc<RawTapFrame>>>(None);

        let enc_plugin = Arc::clone(&plugin);
        tokio::spawn(async move {
            while let Some(frame) = encoded_rx.recv().await {
                if enc_plugin.is_enabled() {
                    enc_plugin.on_encoded_frame(frame).await;
                }
            }
        });

        let raw_plugin = Arc::clone(&plugin);
        let cmd_tx = self.cmd_tx.clone();
        tokio::spawn(async move {
            while raw_rx.changed().await.is_ok() {
                let maybe_raw = raw_rx.borrow_and_update().clone();
                if let Some(raw) = maybe_raw {
                    if raw_plugin.is_enabled() {
                        let seq = raw.seq;
                        if let Some(overlay) = raw_plugin.on_raw_frame(raw).await {
                            let _ = cmd_tx
                                .try_send(PluginCommand::AttachOverlay { seq, payload: overlay });
                        }
                    }
                }
            }
        });

        self.workers.write().insert(
            id.clone(),
            PluginWorker {
                plugin,
                encoded_tx,
                raw_tx,
            },
        );
        let mut ord = self.order.write();
        if !ord.contains(&id) {
            ord.push(id);
        }
    }

    pub fn dispatch_encoded(&self, frame: Arc<PlayheadFrame>) {
        let workers = self.workers.read();
        for w in workers.values() {
            if w.plugin.is_enabled() {
                let _ = w.encoded_tx.try_send(Arc::clone(&frame));
            }
        }
    }

    pub fn dispatch_raw(&self, raw: Arc<RawTapFrame>) {
        let workers = self.workers.read();
        for w in workers.values() {
            if w.plugin.is_enabled() {
                let _ = w.raw_tx.send(Some(Arc::clone(&raw)));
            }
        }
    }

    pub fn notify_clip_saved(&self, path: &Path) {
        let plugins: Vec<Arc<dyn MediaPlugin>> = self
            .workers
            .read()
            .values()
            .filter(|w| w.plugin.is_enabled())
            .map(|w| Arc::clone(&w.plugin))
            .collect();
        let path_owned = path.to_path_buf();
        tokio::spawn(async move {
            for p in plugins {
                p.on_clip_saved(&path_owned).await;
            }
        });
    }

    pub fn list_plugins(&self) -> Vec<PluginInfo> {
        let workers = self.workers.read();
        let order = self.order.read();
        order
            .iter()
            .filter_map(|id| workers.get(id))
            .map(|w| PluginInfo {
                id: w.plugin.id().to_string(),
                display_name: w.plugin.display_name().to_string(),
                enabled: w.plugin.is_enabled(),
                status: w.plugin.status_summary(),
                config: w.plugin.current_config(),
            })
            .collect()
    }

    pub async fn configure_plugin(
        &self,
        id: &str,
        enabled: bool,
        config: Value,
    ) -> Result<PluginInfo, String> {
        let plugin = {
            let workers = self.workers.read();
            workers
                .get(id)
                .map(|w| Arc::clone(&w.plugin))
                .ok_or_else(|| format!("Unknown plugin '{id}'"))?
        };
        plugin.set_enabled(enabled, config).await?;
        Ok(PluginInfo {
            id: plugin.id().to_string(),
            display_name: plugin.display_name().to_string(),
            enabled: plugin.is_enabled(),
            status: plugin.status_summary(),
            config: plugin.current_config(),
        })
    }
}
