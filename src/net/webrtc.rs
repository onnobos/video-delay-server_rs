use crate::pipeline::metrics::MetricsTracker;
use crate::pipeline::ring_buffer::PlayheadFrame;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use uuid::Uuid;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::RTCPFeedback;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::TrackLocal;

#[derive(Debug, Deserialize)]
pub struct SdpOfferRequest {
    pub sdp: String,
    #[serde(rename = "type")]
    pub sdp_type: String,
}

#[derive(Debug, Serialize)]
pub struct SdpAnswerResponse {
    pub sdp: String,
    #[serde(rename = "type")]
    pub sdp_type: String,
}

struct PeerEntry {
    pc: Arc<RTCPeerConnection>,
    disconnected_since: Option<Instant>,
    closed: Arc<AtomicBool>,
}

pub struct WebRtcHub {
    api: webrtc::api::API,
    peers: Arc<RwLock<HashMap<Uuid, PeerEntry>>>,
}

impl WebRtcHub {
    pub fn new() -> Arc<Self> {
        let mut media_engine = MediaEngine::default();
        let video_rtcp_feedback = vec![
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: "".to_owned(),
            },
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: "pli".to_owned(),
            },
            RTCPFeedback {
                typ: "ccm".to_owned(),
                parameter: "fir".to_owned(),
            },
        ];

        // Register Constrained Baseline (42e01f) and Baseline (42001f) for universal browser matching
        for (idx, fmtp) in [
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f",
        ]
        .iter()
        .enumerate()
        {
            let _ = media_engine.register_codec(
                RTCRtpCodecParameters {
                    capability: RTCRtpCodecCapability {
                        mime_type: MIME_TYPE_H264.to_owned(),
                        clock_rate: 90000,
                        channels: 0,
                        sdp_fmtp_line: (*fmtp).to_owned(),
                        rtcp_feedback: video_rtcp_feedback.clone(),
                    },
                    payload_type: if idx == 0 { 102 } else { 104 },
                    ..Default::default()
                },
                RTPCodecType::Video,
            );
        }

        let mut setting_engine = SettingEngine::default();
        setting_engine.set_interface_filter(Box::new(|iface_name: &str| -> bool {
            let lower = iface_name.to_lowercase();
            !(lower.starts_with("utun")
                || lower.starts_with("awdl")
                || lower.starts_with("llw")
                || lower.starts_with("bridge")
                || lower.starts_with("lo"))
        }));

        let mut registry = Registry::new();
        registry = register_default_interceptors(registry, &mut media_engine)
            .unwrap_or_else(|_| Registry::new());

        let api = APIBuilder::new()
            .with_media_engine(media_engine)
            .with_setting_engine(setting_engine)
            .with_interceptor_registry(registry)
            .build();

        let hub = Arc::new(Self {
            api,
            peers: Arc::new(RwLock::new(HashMap::new())),
        });
        hub.spawn_dead_peer_reaper();
        hub
    }

    pub fn peer_count(&self) -> usize {
        self.peers.read().len()
    }

    pub async fn close_all_peers(&self) {
        let all: Vec<PeerEntry> = {
            let mut map = self.peers.write();
            map.drain().map(|(_, v)| v).collect()
        };
        for entry in all {
            entry.closed.store(true, Ordering::Relaxed);
            let _ = entry.pc.close().await;
        }
    }

    fn spawn_dead_peer_reaper(self: &Arc<Self>) {
        let peers = Arc::clone(&self.peers);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(15));
            loop {
                interval.tick().await;
                let now = Instant::now();
                let mut to_close = Vec::new();
                {
                    let mut map = peers.write();
                    let ids: Vec<Uuid> = map.keys().copied().collect();
                    for id in ids {
                        let remove = if let Some(entry) = map.get_mut(&id) {
                            match entry.pc.connection_state() {
                                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => true,
                                RTCPeerConnectionState::Disconnected => {
                                    let since = entry.disconnected_since.get_or_insert(now);
                                    now.duration_since(*since) > Duration::from_secs(5)
                                }
                                _ => {
                                    entry.disconnected_since = None;
                                    false
                                }
                            }
                        } else {
                            false
                        };
                        if remove {
                            if let Some(removed) = map.remove(&id) {
                                to_close.push(removed);
                            }
                        }
                    }
                }
                for entry in to_close {
                    entry.closed.store(true, Ordering::Relaxed);
                    let _ = entry.pc.close().await;
                }
            }
        });
    }

    pub async fn handle_offer(
        self: &Arc<Self>,
        offer_req: SdpOfferRequest,
        playhead_rx: broadcast::Receiver<Arc<PlayheadFrame>>,
        telemetry_tx: broadcast::Sender<Arc<String>>,
        metrics: Arc<MetricsTracker>,
    ) -> Result<SdpAnswerResponse, String> {
        let rtc_config = RTCConfiguration {
            ice_servers: vec![RTCIceServer {
                urls: vec!["stun:stun.l.google.com:19302".to_owned()],
                ..Default::default()
            }],
            ..Default::default()
        };

        let pc = Arc::new(
            self.api
                .new_peer_connection(rtc_config)
                .await
                .map_err(|e| format!("Failed creating RTCPeerConnection: {e}"))?,
        );

        let peer_id = Uuid::new_v4();
        let closed_flag = Arc::new(AtomicBool::new(false));
        let awaiting_keyframe = Arc::new(AtomicBool::new(true));

        let video_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_H264.to_owned(),
                clock_rate: 90000,
                channels: 0,
                sdp_fmtp_line:
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                        .to_owned(),
                rtcp_feedback: vec![],
            },
            format!("video-{peer_id}"),
            "vds-stream".to_owned(),
        ));

        let rtp_sender = pc
            .add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .map_err(|e| format!("Failed adding H264 track: {e}"))?;

        // Drain inbound RTCP and trigger IDR re-sync on PLI/FIR without disturbing live capture
        let kf_for_rtcp = Arc::clone(&awaiting_keyframe);
        let closed_for_rtcp = Arc::clone(&closed_flag);
        tokio::spawn(async move {
            while !closed_for_rtcp.load(Ordering::Relaxed) {
                match rtp_sender.read_rtcp().await {
                    Ok((packets, _)) => {
                        for pkt in packets {
                            if pkt.as_any().downcast_ref::<PictureLossIndication>().is_some()
                                || pkt.as_any().downcast_ref::<FullIntraRequest>().is_some()
                            {
                                kf_for_rtcp.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        // Accept browser-created "telemetry" DataChannel
        let closed_for_dc = Arc::clone(&closed_flag);
        pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
            let label = dc.label().to_owned();
            if label != "telemetry" {
                return Box::pin(async {});
            }
            let mut rx = telemetry_tx.subscribe();
            let dc_closed = Arc::clone(&closed_for_dc);
            let dc_open = Arc::clone(&dc);
            dc.on_open(Box::new(move || {
                let dc_sender = Arc::clone(&dc_open);
                let stop_flag = Arc::clone(&dc_closed);
                Box::pin(async move {
                    while !stop_flag.load(Ordering::Relaxed) {
                        match rx.recv().await {
                            Ok(json) => {
                                if dc_sender.send_text(json.as_str()).await.is_err() {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                })
            }));
            Box::pin(async {})
        }));

        // Track connection state & cleanup immediately on close/fail
        let peers_map = Arc::clone(&self.peers);
        let closed_for_state = Arc::clone(&closed_flag);
        let pc_for_state = Arc::downgrade(&pc);
        pc.on_peer_connection_state_change(Box::new(move |state: RTCPeerConnectionState| {
            let peers = Arc::clone(&peers_map);
            let c_flag = Arc::clone(&closed_for_state);
            let pc_weak = pc_for_state.clone();
            Box::pin(async move {
                match state {
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        c_flag.store(true, Ordering::Relaxed);
                        peers.write().remove(&peer_id);
                        if let Some(p) = pc_weak.upgrade() {
                            let _ = p.close().await;
                        }
                    }
                    RTCPeerConnectionState::Disconnected => {
                        if let Some(entry) = peers.write().get_mut(&peer_id) {
                            entry.disconnected_since.get_or_insert_with(Instant::now);
                        }
                    }
                    RTCPeerConnectionState::Connected => {
                        if let Some(entry) = peers.write().get_mut(&peer_id) {
                            entry.disconnected_since = None;
                        }
                    }
                    _ => {}
                }
            })
        }));

        if !offer_req.sdp_type.eq_ignore_ascii_case("offer") {
            return Err(format!("Expected SDP type 'offer', got '{}'", offer_req.sdp_type));
        }
        let offer = RTCSessionDescription::offer(offer_req.sdp)
            .map_err(|e| format!("Invalid SDP offer: {e}"))?;

        pc.set_remote_description(offer)
            .await
            .map_err(|e| format!("set_remote_description failed: {e}"))?;

        let answer = pc
            .create_answer(None)
            .await
            .map_err(|e| format!("create_answer failed: {e}"))?;

        let mut gather_complete = pc.gathering_complete_promise().await;
        pc.set_local_description(answer)
            .await
            .map_err(|e| format!("set_local_description failed: {e}"))?;
        let _ = tokio::time::timeout(Duration::from_secs(4), gather_complete.recv()).await;

        let local_sdp = pc
            .local_description()
            .await
            .ok_or_else(|| "Missing local SDP after ICE gather".to_string())?;

        self.peers.write().insert(
            peer_id,
            PeerEntry {
                pc: Arc::clone(&pc),
                disconnected_since: None,
                closed: Arc::clone(&closed_flag),
            },
        );

        // Spawn per-peer zero-copy video sample writer
        let mut rx = playhead_rx;
        let kf_flag = Arc::clone(&awaiting_keyframe);
        let closed_for_media = Arc::clone(&closed_flag);
        tokio::spawn(async move {
            while !closed_for_media.load(Ordering::Relaxed) {
                match rx.recv().await {
                    Ok(playhead) => {
                        if kf_flag.load(Ordering::Relaxed) {
                            if !playhead.frame.is_keyframe {
                                continue;
                            }
                            kf_flag.store(false, Ordering::Relaxed);
                        }
                        let fps = playhead.frame.measured_fps.max(5.0);
                        let sample = Sample {
                            data: playhead.annexb_data.clone(),
                            duration: Duration::from_secs_f32(1.0 / fps),
                            ..Default::default()
                        };
                        if video_track.write_sample(&sample).await.is_err() {
                            break;
                        }
                        metrics.record_rtc();
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        kf_flag.store(true, Ordering::Relaxed);
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        Ok(SdpAnswerResponse {
            sdp: local_sdp.sdp,
            sdp_type: "answer".to_string(),
        })
    }
}
