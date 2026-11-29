use crate::pipeline::ring_buffer::{PlayheadFrame, ViewerCursor, ViewerMode};
use crate::pipeline::StreamManager;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Notify};
use uuid::Uuid;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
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

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd")]
enum InboundDvrCommand {
    #[serde(rename = "set_speed")]
    SetSpeed { speed: f32 },
    #[serde(rename = "seek")]
    Seek { delta_seconds: i32 },
    #[serde(rename = "step")]
    Step { frames: i32 },
    #[serde(rename = "pause")]
    Pause,
    #[serde(rename = "resume")]
    Resume,
    #[serde(rename = "follow_live")]
    FollowLive,
}

#[derive(Debug, Serialize)]
struct DvrTelemetryView<'a> {
    seq: u64,
    capture_unix_ms: u64,
    fps: f32,
    camera_name: &'a str,
    delay_seconds: u32,
    buffering: bool,
    buffered_seconds: f32,
    paused: bool,
    show_timestamp: bool,
    show_fps: bool,
    show_camera_name: bool,
    show_cv_overlays: bool,
    viewer_mode: &'static str,
    viewer_speed: f32,
    viewer_offset_seconds: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    cv: Option<&'a crate::pipeline::ring_buffer::CvOverlayPayload>,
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
        stream: Arc<StreamManager>,
    ) -> Result<SdpAnswerResponse, String> {
        if !offer_req.sdp_type.eq_ignore_ascii_case("offer") {
            return Err(format!("Expected SDP type 'offer', got '{}'", offer_req.sdp_type));
        }
        let offer = RTCSessionDescription::offer(offer_req.sdp)
            .map_err(|e| format!("Invalid SDP offer: {e}"))?;

        let cfg = stream.config_snapshot();
        let ice_servers: Vec<RTCIceServer> = cfg
            .ice_servers
            .iter()
            .filter(|s| !s.trim().is_empty())
            .map(|u| RTCIceServer {
                urls: vec![u.trim().to_string()],
                ..Default::default()
            })
            .collect();
        let gather_timeout = if ice_servers.is_empty() {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(4)
        };

        let pc = Arc::new(
            self.api
                .new_peer_connection(RTCConfiguration {
                    ice_servers,
                    ..Default::default()
                })
                .await
                .map_err(|e| format!("Failed creating RTCPeerConnection: {e}"))?,
        );

        let peer_id = Uuid::new_v4();
        let closed_flag = Arc::new(AtomicBool::new(false));
        let awaiting_keyframe = Arc::new(AtomicBool::new(true));
        let cursor = Arc::new(Mutex::new(ViewerCursor::new()));
        let dvr_notify = Arc::new(Notify::new());
        let dc_slot: Arc<Mutex<Option<Arc<RTCDataChannel>>>> = Arc::new(Mutex::new(None));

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

        let kf_for_rtcp = Arc::clone(&awaiting_keyframe);
        let cursor_for_rtcp = Arc::clone(&cursor);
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
                                cursor_for_rtcp.lock().awaiting_keyframe = true;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        // Accept browser-created "telemetry" DataChannel for outbound metadata + inbound DVR commands
        let closed_for_dc = Arc::clone(&closed_flag);
        let cursor_for_dc = Arc::clone(&cursor);
        let notify_for_dc = Arc::clone(&dvr_notify);
        let dc_slot_for_dc = Arc::clone(&dc_slot);
        let stream_for_dc = Arc::clone(&stream);
        let track_for_dc = Arc::clone(&video_track);
        let kf_for_dc = Arc::clone(&awaiting_keyframe);

        pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
            if dc.label() != "telemetry" {
                return Box::pin(async {});
            }
            *dc_slot_for_dc.lock() = Some(Arc::clone(&dc));

            let mut rx = stream_for_dc.telemetry_sender().subscribe();
            let dc_closed = Arc::clone(&closed_for_dc);
            let dc_open = Arc::clone(&dc);
            let cursor_for_shared_dc = Arc::clone(&cursor_for_dc);

            dc.on_open(Box::new(move || {
                let dc_sender = Arc::clone(&dc_open);
                let stop_flag = Arc::clone(&dc_closed);
                let cursor_ref = Arc::clone(&cursor_for_shared_dc);
                Box::pin(async move {
                    while !stop_flag.load(Ordering::Relaxed) {
                        match rx.recv().await {
                            Ok(json) => {
                                if cursor_ref.lock().mode == ViewerMode::FollowShared
                                    && dc_sender.send_text(json.as_str()).await.is_err()
                                {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                })
            }));

            let cursor_msg = Arc::clone(&cursor_for_dc);
            let notify_msg = Arc::clone(&notify_for_dc);
            let stream_msg = Arc::clone(&stream_for_dc);
            let track_msg = Arc::clone(&track_for_dc);
            let dc_reply = Arc::clone(&dc);
            let kf_msg = Arc::clone(&kf_for_dc);

            dc.on_message(Box::new(move |msg: DataChannelMessage| {
                let cursor_inner = Arc::clone(&cursor_msg);
                let notify_inner = Arc::clone(&notify_msg);
                let stream_inner = Arc::clone(&stream_msg);
                let track_inner = Arc::clone(&track_msg);
                let dc_inner = Arc::clone(&dc_reply);
                let kf_inner = Arc::clone(&kf_msg);

                Box::pin(async move {
                    let Ok(txt) = std::str::from_utf8(&msg.data) else {
                        return;
                    };
                    let Ok(cmd) = serde_json::from_str::<InboundDvrCommand>(txt) else {
                        return;
                    };
                    let rb_arc = stream_inner.ring_buffer();
                    let mut immediate_frames: Vec<PlayheadFrame> = Vec::new();
                    let mut telemetry_only: Option<PlayheadFrame> = None;

                    {
                        let rb = rb_arc.read();
                        let shared_seq = rb.last_emitted_seq();
                        let mut cur = cursor_inner.lock();
                        match cmd {
                            InboundDvrCommand::FollowLive => {
                                cur.mode = ViewerMode::FollowShared;
                                cur.current_seq = 0;
                                cur.awaiting_keyframe = true;
                                kf_inner.store(true, Ordering::Relaxed);
                            }
                            InboundDvrCommand::Pause => {
                                if cur.current_seq == 0 {
                                    cur.current_seq = shared_seq;
                                }
                                cur.mode = ViewerMode::Paused;
                            }
                            InboundDvrCommand::Resume => {
                                if cur.current_seq == 0 {
                                    cur.current_seq = shared_seq;
                                }
                                cur.mode = ViewerMode::Playback { speed: 1.0 };
                                cur.last_step_instant = Instant::now();
                            }
                            InboundDvrCommand::SetSpeed { speed } => {
                                if cur.current_seq == 0 {
                                    cur.current_seq = shared_seq;
                                }
                                if speed <= 0.0 {
                                    cur.mode = ViewerMode::Paused;
                                } else {
                                    cur.mode = ViewerMode::Playback {
                                        speed: speed.clamp(0.1, 4.0),
                                    };
                                    cur.last_step_instant = Instant::now();
                                }
                            }
                            InboundDvrCommand::Seek { delta_seconds } => {
                                if let Some(pf) =
                                    rb.seek_viewer_relative(&mut cur, delta_seconds, shared_seq)
                                {
                                    immediate_frames.push(pf);
                                }
                            }
                            InboundDvrCommand::Step { frames } => {
                                immediate_frames =
                                    rb.step_viewer_frames(&mut cur, frames, shared_seq);
                            }
                        }
                        if immediate_frames.is_empty() {
                            telemetry_only =
                                rb.telemetry_frame_for_seq(cur.current_seq.max(shared_seq));
                        }
                    }

                    if let Some(pf) = telemetry_only {
                        send_dvr_telemetry(&dc_inner, &stream_inner, &cursor_inner, &pf).await;
                    }
                    for pf in immediate_frames {
                        let sample = Sample {
                            data: pf.annexb_data.clone(),
                            duration: Duration::from_micros(pf.duration_us.max(5_000)),
                            ..Default::default()
                        };
                        let _ = track_inner.write_sample(&sample).await;
                        send_dvr_telemetry(&dc_inner, &stream_inner, &cursor_inner, &pf).await;
                    }
                    notify_inner.notify_one();
                })
            }));

            Box::pin(async {})
        }));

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
        let _ = tokio::time::timeout(gather_timeout, gather_complete.recv()).await;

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

        // Spawn per-peer media fan-out + independent DVR playback loop
        let mut rx = stream.subscribe_playhead();
        let kf_flag = Arc::clone(&awaiting_keyframe);
        let closed_for_media = Arc::clone(&closed_flag);
        let metrics = stream.metrics();
        let stream_for_media = Arc::clone(&stream);

        tokio::spawn(async move {
            let mut dvr_tick = tokio::time::interval(Duration::from_millis(8));
            dvr_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            while !closed_for_media.load(Ordering::Relaxed) {
                let cur_mode = cursor.lock().mode;
                if matches!(cur_mode, ViewerMode::FollowShared | ViewerMode::Paused) {
                    tokio::select! {
                        msg = rx.recv() => {
                            match msg {
                                Ok(playhead) => {
                                    {
                                        let mut cur = cursor.lock();
                                        if cur.mode != ViewerMode::FollowShared {
                                            continue;
                                        }
                                        if kf_flag.load(Ordering::Relaxed) {
                                            if !playhead.frame.is_keyframe {
                                                continue;
                                            }
                                            kf_flag.store(false, Ordering::Relaxed);
                                        }
                                        cur.current_seq = playhead.frame.seq;
                                    }
                                    let sample = Sample {
                                        data: playhead.annexb_data.clone(),
                                        duration: Duration::from_micros(playhead.duration_us.max(5_000)),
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
                        _ = dvr_notify.notified() => {}
                    }
                } else {
                    tokio::select! {
                        msg = rx.recv() => {
                            match msg {
                                Ok(_) => {}
                                Err(broadcast::error::RecvError::Lagged(_)) => {
                                    kf_flag.store(true, Ordering::Relaxed);
                                }
                                Err(broadcast::error::RecvError::Closed) => break,
                            }
                        }
                        _ = dvr_tick.tick() => {
                            let next_dvr = {
                                let rb_arc = stream_for_media.ring_buffer();
                                let rb = rb_arc.read();
                                let mut cur = cursor.lock();
                                rb.step_viewer(&mut cur)
                            };
                            if let Some(pf) = next_dvr {
                                let sample = Sample {
                                    data: pf.annexb_data.clone(),
                                    duration: Duration::from_micros(pf.duration_us.max(5_000)),
                                    ..Default::default()
                                };
                                if video_track.write_sample(&sample).await.is_err() {
                                    break;
                                }
                                metrics.record_rtc();
                                let dc_opt = dc_slot.lock().clone();
                                if let Some(dc) = dc_opt {
                                    send_dvr_telemetry(&dc, &stream_for_media, &cursor, &pf).await;
                                }
                            }
                        }
                        _ = dvr_notify.notified() => {}
                    }
                }
            }
        });

        Ok(SdpAnswerResponse {
            sdp: local_sdp.sdp,
            sdp_type: "answer".to_string(),
        })
    }
}

async fn send_dvr_telemetry(
    dc: &RTCDataChannel,
    stream: &StreamManager,
    cursor: &Mutex<ViewerCursor>,
    pf: &PlayheadFrame,
) {
    let cfg = stream.config_arc();
    let offset = stream.ring_buffer().read().offset_seconds_for_seq(pf.frame.seq);
    let (mode_str, speed, paused) = match cursor.lock().mode {
        ViewerMode::FollowShared => ("follow", 1.0, false),
        ViewerMode::Paused => ("paused", 0.0, true),
        ViewerMode::Playback { speed } => ("dvr", speed, false),
    };
    let msg = DvrTelemetryView {
        seq: pf.frame.seq,
        capture_unix_ms: pf.frame.capture_unix_ms,
        fps: pf.frame.measured_fps,
        camera_name: &pf.frame.camera_name,
        delay_seconds: cfg.delay.delay_seconds,
        buffering: pf.buffering,
        buffered_seconds: (pf.buffered_seconds * 10.0).round() / 10.0,
        paused,
        show_timestamp: cfg.overlays.show_timestamp,
        show_fps: cfg.overlays.show_fps,
        show_camera_name: cfg.overlays.show_camera_name,
        show_cv_overlays: cfg.overlays.show_cv_overlays,
        viewer_mode: mode_str,
        viewer_speed: speed,
        viewer_offset_seconds: (offset * 10.0).round() / 10.0,
        cv: if cfg.overlays.show_cv_overlays {
            pf.cv_overlay.as_deref()
        } else {
            None
        },
    };
    if let Ok(json) = serde_json::to_string(&msg) {
        let _ = dc.send_text(&json).await;
    }
}
