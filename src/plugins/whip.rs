use super::MediaPlugin;
use crate::pipeline::ring_buffer::PlayheadFrame;
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264};
use webrtc::api::APIBuilder;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::TrackLocal;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WhipConfig {
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub bearer_token: String,
    #[serde(default = "default_source")]
    pub source: String, // "delayed" | "live"
}

fn default_source() -> String {
    "delayed".to_string()
}

struct ActiveWhipSession {
    pc: Arc<RTCPeerConnection>,
    track: Arc<TrackLocalStaticSample>,
    awaiting_keyframe: AtomicBool,
}

pub struct WhipPlugin {
    enabled: AtomicBool,
    cfg: RwLock<WhipConfig>,
    status: RwLock<String>,
    active_session: ArcSwapOption<ActiveWhipSession>,
    session_lock: Mutex<()>,
    http: reqwest::Client,
}

impl Default for WhipPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl WhipPlugin {
    pub fn new() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            cfg: RwLock::new(WhipConfig::default()),
            status: RwLock::new("disabled".to_string()),
            active_session: ArcSwapOption::empty(),
            session_lock: Mutex::new(()),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_default(),
        }
    }

    async fn disconnect(&self) {
        let _guard = self.session_lock.lock().await;
        if let Some(sess) = self.active_session.swap(None) {
            let _ = sess.pc.close().await;
        }
    }

    async fn connect(&self, cfg: &WhipConfig) -> Result<(), String> {
        if cfg.endpoint.trim().is_empty() {
            return Err("WHIP endpoint URL cannot be empty".into());
        }

        let mut media_engine = MediaEngine::default();
        media_engine
            .register_codec(
                RTCRtpCodecParameters {
                    capability: RTCRtpCodecCapability {
                        mime_type: MIME_TYPE_H264.to_owned(),
                        clock_rate: 90000,
                        channels: 0,
                        sdp_fmtp_line:
                            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                                .to_owned(),
                        rtcp_feedback: vec![],
                    },
                    payload_type: 102,
                    ..Default::default()
                },
                RTPCodecType::Video,
            )
            .map_err(|e| e.to_string())?;

        let mut registry = Registry::new();
        registry = register_default_interceptors(registry, &mut media_engine)
            .map_err(|e| e.to_string())?;

        let api = APIBuilder::new()
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build();

        let pc = Arc::new(
            api.new_peer_connection(RTCConfiguration::default())
                .await
                .map_err(|e| e.to_string())?,
        );

        let track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_H264.to_owned(),
                clock_rate: 90000,
                channels: 0,
                sdp_fmtp_line:
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                        .to_owned(),
                rtcp_feedback: vec![],
            },
            "video".to_owned(),
            "vds-whip".to_owned(),
        ));

        let sender = pc
            .add_track(Arc::clone(&track) as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .map_err(|e| e.to_string())?;

        tokio::spawn(async move {
            let mut rtcp_buf = vec![0u8; 1500];
            while sender.read(&mut rtcp_buf).await.is_ok() {}
        });

        let offer = pc.create_offer(None).await.map_err(|e| e.to_string())?;
        let mut gather_done = pc.gathering_complete_promise().await;
        pc.set_local_description(offer)
            .await
            .map_err(|e| e.to_string())?;
        let _ = tokio::time::timeout(Duration::from_secs(4), gather_done.recv()).await;

        let local_sdp = pc
            .local_description()
            .await
            .ok_or_else(|| "Missing local SDP after WHIP gather".to_string())?
            .sdp;

        let mut req = self
            .http
            .post(cfg.endpoint.trim())
            .header("Content-Type", "application/sdp")
            .body(local_sdp);
        if !cfg.bearer_token.trim().is_empty() {
            req = req.bearer_auth(cfg.bearer_token.trim());
        }

        let resp = req
            .send()
            .await
            .map_err(|e| format!("WHIP HTTP POST failed: {e}"))?;
        if !resp.status().is_success() {
            let code = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let _ = pc.close().await;
            return Err(format!("WHIP server rejected SDP ({code}): {body}"));
        }

        let answer_sdp = resp
            .text()
            .await
            .map_err(|e| format!("Failed reading WHIP SDP answer: {e}"))?;
        let answer = RTCSessionDescription::answer(answer_sdp).map_err(|e| e.to_string())?;
        pc.set_remote_description(answer)
            .await
            .map_err(|e| e.to_string())?;

        let active = Arc::new(ActiveWhipSession {
            pc,
            track,
            awaiting_keyframe: AtomicBool::new(true),
        });
        let _guard = self.session_lock.lock().await;
        self.active_session.store(Some(active));
        Ok(())
    }
}

#[async_trait]
impl MediaPlugin for WhipPlugin {
    fn id(&self) -> &'static str {
        "whip"
    }

    fn display_name(&self) -> &'static str {
        "WHIP Live Streaming (Zero-Re-Encode WebRTC Ingest)"
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn wants_encoded_frames(&self) -> bool {
        true
    }

    fn needs_annexb(&self) -> bool {
        true
    }

    fn status_summary(&self) -> String {
        self.status.read().clone()
    }

    fn current_config(&self) -> Value {
        let cfg = self.cfg.read().clone();
        serde_json::json!({
            "endpoint": cfg.endpoint,
            "has_bearer_token": !cfg.bearer_token.is_empty(),
            "source": cfg.source,
        })
    }

    async fn set_enabled(&self, enabled: bool, config: Value) -> Result<(), String> {
        self.disconnect().await;

        if !config.is_null() {
            let mut cur = self.cfg.read().clone();
            if let Some(ep) = config.get("endpoint").and_then(|v| v.as_str()) {
                cur.endpoint = ep.to_string();
            }
            if let Some(tok) = config.get("bearer_token").and_then(|v| v.as_str()) {
                cur.bearer_token = tok.to_string();
            }
            if let Some(src) = config.get("source").and_then(|v| v.as_str()) {
                cur.source = src.to_string();
            }
            *self.cfg.write() = cur;
        }

        if !enabled {
            self.enabled.store(false, Ordering::Relaxed);
            *self.status.write() = "disabled".to_string();
            return Ok(());
        }

        let cfg = self.cfg.read().clone();
        match self.connect(&cfg).await {
            Ok(()) => {
                self.enabled.store(true, Ordering::Relaxed);
                *self.status.write() = format!("streaming to {}", cfg.endpoint);
                Ok(())
            }
            Err(e) => {
                self.enabled.store(false, Ordering::Relaxed);
                *self.status.write() = format!("error: {e}");
                Err(e)
            }
        }
    }

    async fn on_encoded_frame(&self, playhead: Arc<PlayheadFrame>) {
        let Some(sess) = self.active_session.load_full() else {
            return;
        };
        if sess.awaiting_keyframe.load(Ordering::Relaxed) {
            if !playhead.frame.is_keyframe {
                return;
            }
            sess.awaiting_keyframe.store(false, Ordering::Relaxed);
        }
        let dur = Duration::from_micros(playhead.duration_us.max(5_000));
        let sample = Sample {
            data: playhead.annexb_data.clone(),
            duration: dur,
            ..Default::default()
        };
        if let Err(e) = sess.track.write_sample(&sample).await {
            tracing::warn!("WHIP write_sample error: {e}");
        }
    }
}
