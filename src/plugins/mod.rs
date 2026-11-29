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
use std::sync::atomic::{AtomicBool, Ordering};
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

    /// Static capability: whether this plugin ever consumes encoded playhead frames
    fn wants_encoded_frames(&self) -> bool {
        false
    }

    /// Whether encoded frames delivered to `on_encoded_frame` need Annex-B bytes populated
    fn needs_annexb(&self) -> bool {
        false
    }

    /// Static capability: whether this plugin ever consumes downscaled 640x360 RGBA8 frames
    fn supports_raw_frames(&self) -> bool {
        false
    }

    /// Dynamic demand: whether this plugin currently wants raw RGBA8 frames generated
    fn wants_raw_frames(&self) -> bool {
        false
    }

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
    encoded_tx: Option<mpsc::Sender<Arc<PlayheadFrame>>>,
    raw_tx: Option<watch::Sender<Option<Arc<RawTapFrame>>>>,
}

type RawTapDemandCallback = Arc<dyn Fn(bool) + Send + Sync>;

pub struct PluginManager {
    workers: RwLock<HashMap<String, PluginWorker>>,
    order: RwLock<Vec<String>>,
    cmd_tx: mpsc::Sender<PluginCommand>,
    #[cfg(feature = "plugin-ipc")]
    ipc_bridge: RwLock<Option<Arc<ipc_bridge::IpcBridgePlugin>>>,
    vision_ane: RwLock<Option<Arc<vision_ane::VisionAnePlugin>>>,
    raw_tap_cb: RwLock<Option<RawTapDemandCallback>>,
    raw_tap_active: AtomicBool,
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
            raw_tap_cb: RwLock::new(None),
            raw_tap_active: AtomicBool::new(false),
        })
    }

    pub fn set_raw_tap_callback(&self, cb: RawTapDemandCallback) {
        *self.raw_tap_cb.write() = Some(cb);
        let active = self.has_raw_consumers();
        self.raw_tap_active.store(active, Ordering::Relaxed);
        if let Some(ref f) = *self.raw_tap_cb.read() {
            f(active);
        }
    }

    pub fn has_raw_consumers(&self) -> bool {
        self.workers
            .read()
            .values()
            .any(|w| w.plugin.wants_raw_frames())
    }

    pub fn has_annexb_consumers(&self) -> bool {
        self.workers
            .read()
            .values()
            .any(|w| w.plugin.is_enabled() && w.plugin.wants_encoded_frames() && w.plugin.needs_annexb())
    }

    pub fn sync_raw_tap_demand(&self) {
        let want = self.has_raw_consumers();
        let prev = self.raw_tap_active.swap(want, Ordering::Relaxed);
        if prev != want {
            if let Some(ref cb) = *self.raw_tap_cb.read() {
                cb(want);
            }
        }
    }

    pub fn set_vision_ane(&self, plugin: Arc<vision_ane::VisionAnePlugin>) {
        *self.vision_ane.write() = Some(plugin);
    }

    pub fn vision_ane(&self) -> Option<Arc<vision_ane::VisionAnePlugin>> {
        self.vision_ane.read().clone()
    }

    #[cfg(feature = "plugin-ipc")]
    pub fn set_ipc_bridge(self: &Arc<Self>, bridge: Arc<ipc_bridge::IpcBridgePlugin>) {
        let pm = Arc::clone(self);
        bridge.set_demand_callback(Arc::new(move || {
            pm.sync_raw_tap_demand();
        }));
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

        let encoded_tx = if plugin.wants_encoded_frames() {
            let (tx, mut encoded_rx) = mpsc::channel::<Arc<PlayheadFrame>>(64);
            let enc_plugin = Arc::clone(&plugin);
            tokio::spawn(async move {
                while let Some(frame) = encoded_rx.recv().await {
                    if enc_plugin.is_enabled() {
                        enc_plugin.on_encoded_frame(frame).await;
                    }
                }
            });
            Some(tx)
        } else {
            None
        };

        let raw_tx = if plugin.supports_raw_frames() {
            let (tx, mut raw_rx) = watch::channel::<Option<Arc<RawTapFrame>>>(None);
            let raw_plugin = Arc::clone(&plugin);
            let cmd_tx = self.cmd_tx.clone();
            tokio::spawn(async move {
                while raw_rx.changed().await.is_ok() {
                    let maybe_raw = raw_rx.borrow_and_update().clone();
                    if let Some(raw) = maybe_raw {
                        if raw_plugin.is_enabled() {
                            let seq = raw.seq;
                            if let Some(overlay) = raw_plugin.on_raw_frame(raw).await {
                                let _ = cmd_tx.try_send(PluginCommand::AttachOverlay {
                                    seq,
                                    payload: overlay,
                                });
                            }
                        }
                    }
                }
            });
            Some(tx)
        } else {
            None
        };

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
        drop(ord);
        self.sync_raw_tap_demand();
    }

    pub fn dispatch_encoded(&self, frame: Arc<PlayheadFrame>) {
        let workers = self.workers.read();
        for w in workers.values() {
            if w.plugin.is_enabled() {
                if let Some(ref tx) = w.encoded_tx {
                    let _ = tx.try_send(Arc::clone(&frame));
                }
            }
        }
    }

    pub fn dispatch_raw(&self, raw: Arc<RawTapFrame>) {
        let workers = self.workers.read();
        for w in workers.values() {
            if w.plugin.wants_raw_frames() {
                if let Some(ref tx) = w.raw_tx {
                    let _ = tx.send(Some(Arc::clone(&raw)));
                }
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
        self.sync_raw_tap_demand();
        Ok(PluginInfo {
            id: plugin.id().to_string(),
            display_name: plugin.display_name().to_string(),
            enabled: plugin.is_enabled(),
            status: plugin.status_summary(),
            config: plugin.current_config(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    struct MockPlugin {
        id: &'static str,
        enabled: AtomicBool,
        wants_enc: bool,
        needs_annexb: bool,
        supports_raw: bool,
        wants_raw: AtomicBool,
    }

    #[async_trait]
    impl MediaPlugin for MockPlugin {
        fn id(&self) -> &'static str {
            self.id
        }
        fn display_name(&self) -> &'static str {
            self.id
        }
        fn is_enabled(&self) -> bool {
            self.enabled.load(Ordering::Relaxed)
        }
        async fn set_enabled(&self, enabled: bool, _config: Value) -> Result<(), String> {
            self.enabled.store(enabled, Ordering::Relaxed);
            Ok(())
        }
        fn wants_encoded_frames(&self) -> bool {
            self.wants_enc
        }
        fn needs_annexb(&self) -> bool {
            self.needs_annexb
        }
        fn supports_raw_frames(&self) -> bool {
            self.supports_raw
        }
        fn wants_raw_frames(&self) -> bool {
            self.is_enabled() && self.wants_raw.load(Ordering::Relaxed)
        }
    }

    #[tokio::test]
    async fn plugin_manager_tracks_annexb_and_raw_demand() {
        let (tx, _rx) = mpsc::channel(8);
        let pm = PluginManager::new(tx);
        let raw_events = Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
        let ev_clone = Arc::clone(&raw_events);
        pm.set_raw_tap_callback(Arc::new(move |active| {
            ev_clone.lock().unwrap().push(active);
        }));

        let rtmp = Arc::new(MockPlugin {
            id: "mock_rtmp",
            enabled: AtomicBool::new(true),
            wants_enc: true,
            needs_annexb: false,
            supports_raw: false,
            wants_raw: AtomicBool::new(false),
        });
        let whip = Arc::new(MockPlugin {
            id: "mock_whip",
            enabled: AtomicBool::new(false),
            wants_enc: true,
            needs_annexb: true,
            supports_raw: false,
            wants_raw: AtomicBool::new(false),
        });
        let ipc = Arc::new(MockPlugin {
            id: "mock_ipc",
            enabled: AtomicBool::new(true),
            wants_enc: false,
            needs_annexb: false,
            supports_raw: true,
            wants_raw: AtomicBool::new(false),
        });

        pm.register(rtmp);
        pm.register(whip);
        pm.register(Arc::clone(&ipc) as Arc<dyn MediaPlugin>);

        assert!(!pm.has_annexb_consumers());
        assert!(!pm.has_raw_consumers());

        pm.configure_plugin("mock_whip", true, Value::Null).await.unwrap();
        assert!(pm.has_annexb_consumers());

        ipc.wants_raw.store(true, Ordering::Relaxed);
        pm.sync_raw_tap_demand();
        assert!(pm.has_raw_consumers());

        ipc.wants_raw.store(false, Ordering::Relaxed);
        pm.sync_raw_tap_demand();
        assert!(!pm.has_raw_consumers());

        let history = raw_events.lock().unwrap().clone();
        assert_eq!(history, vec![false, true, false]);
    }
}
