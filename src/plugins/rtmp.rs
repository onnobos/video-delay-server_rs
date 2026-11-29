use super::MediaPlugin;
use crate::pipeline::ring_buffer::PlayheadFrame;
use arc_swap::ArcSwapOption;
use async_trait::async_trait;
use bytes::{BufMut, Bytes, BytesMut};
use parking_lot::RwLock;
use rml_rtmp::handshake::{Handshake, HandshakeProcessResult, PeerType};
use rml_rtmp::sessions::{
    ClientSession, ClientSessionConfig, ClientSessionEvent, ClientSessionResult,
    PublishRequestType, StreamMetadata,
};
use rml_rtmp::time::RtmpTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex};
use tokio_rustls::rustls;
use tokio_rustls::TlsConnector;
use url::Url;

trait AsyncRtmpStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncRtmpStream for T {}

// Valid 44.1 kHz Stereo AAC-LC AudioSpecificConfig + silent raw AAC frame (1024 samples)
const FLV_AAC_SEQ_HEADER: &[u8] = &[0xAF, 0x00, 0x12, 0x10];
const FLV_AAC_SILENT_FRAME: &[u8] = &[0xAF, 0x01, 0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtmpConfig {
    #[serde(default = "default_platform")]
    pub platform: String, // "youtube" | "youtube_tls" | "twitch" | "custom"
    #[serde(default)]
    pub rtmp_url: String,
    #[serde(default)]
    pub stream_key: String,
}

fn default_platform() -> String {
    "youtube".to_string()
}

impl Default for RtmpConfig {
    fn default() -> Self {
        Self {
            platform: default_platform(),
            rtmp_url: "rtmp://a.rtmp.youtube.com/live2".to_string(),
            stream_key: String::new(),
        }
    }
}

pub fn preset_url_for_platform(platform: &str) -> Option<&'static str> {
    match platform {
        "youtube" => Some("rtmp://a.rtmp.youtube.com/live2"),
        "youtube_tls" => Some("rtmps://a.rtmps.youtube.com/live2"),
        "twitch" => Some("rtmp://live.twitch.tv/app"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRtmpTarget {
    pub use_tls: bool,
    pub host: String,
    pub port: u16,
    pub app_name: String,
    pub tc_url: String,
}

pub fn parse_rtmp_url(raw_url: &str) -> Result<ParsedRtmpTarget, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err("RTMP URL cannot be empty".into());
    }
    let parsed = Url::parse(trimmed).map_err(|e| format!("Invalid RTMP URL: {e}"))?;
    let use_tls = match parsed.scheme() {
        "rtmp" => false,
        "rtmps" => true,
        other => return Err(format!("Unsupported RTMP scheme '{other}' (use rtmp:// or rtmps://)")),
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| "RTMP URL is missing hostname".to_string())?
        .to_string();
    let default_port = if use_tls { 443 } else { 1935 };
    let port = parsed.port().unwrap_or(default_port);
    let app_name = parsed.path().trim_matches('/').to_string();
    if app_name.is_empty() {
        return Err("RTMP URL is missing application path (e.g. /live2 or /app)".into());
    }
    let tc_url = if parsed.port().is_some() {
        format!("{}://{}:{}/{}", parsed.scheme(), host, port, app_name)
    } else {
        format!("{}://{}/{}", parsed.scheme(), host, app_name)
    };
    Ok(ParsedRtmpTarget {
        use_tls,
        host,
        port,
        app_name,
        tc_url,
    })
}

pub fn build_flv_avc_seq_header(sps: &[u8], pps: &[u8]) -> Option<Bytes> {
    if sps.len() < 4 || pps.is_empty() {
        return None;
    }
    let mut out = BytesMut::with_capacity(16 + sps.len() + pps.len());
    // FLV VideoTagHeader: Keyframe (1) + AVC (7) = 0x17, AVCPacketType=0 (seq header), CompositionTime=0
    out.put_slice(&[0x17, 0x00, 0x00, 0x00, 0x00]);
    // AVCDecoderConfigurationRecord (ISO 14496-15)
    out.put_u8(0x01);
    out.put_u8(sps[1]);
    out.put_u8(sps[2]);
    out.put_u8(sps[3]);
    out.put_u8(0xFF); // 4-byte NALU lengthSizeMinusOne = 3
    out.put_u8(0xE1); // 1 SPS
    out.put_u16(sps.len() as u16);
    out.put_slice(sps);
    out.put_u8(0x01); // 1 PPS
    out.put_u16(pps.len() as u16);
    out.put_slice(pps);
    Some(out.freeze())
}

pub fn build_flv_avc_video_tag(is_keyframe: bool, avcc_data: &[u8]) -> Bytes {
    let mut out = BytesMut::with_capacity(5 + avcc_data.len());
    out.put_u8(if is_keyframe { 0x17 } else { 0x27 });
    out.put_u8(0x01); // AVC NALU
    out.put_slice(&[0x00, 0x00, 0x00]); // CTS = 0 (no B-frames)
    out.put_slice(avcc_data);
    out.freeze()
}

pub struct RtmpPlugin {
    enabled: AtomicBool,
    cfg: RwLock<RtmpConfig>,
    status: Arc<RwLock<String>>,
    active_tx: ArcSwapOption<mpsc::Sender<Arc<PlayheadFrame>>>,
    session_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Default for RtmpPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl RtmpPlugin {
    pub fn new() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            cfg: RwLock::new(RtmpConfig::default()),
            status: Arc::new(RwLock::new("disabled".to_string())),
            active_tx: ArcSwapOption::empty(),
            session_task: Mutex::new(None),
        }
    }

    async fn disconnect(&self) {
        self.active_tx.store(None);
        if let Some(task) = self.session_task.lock().await.take() {
            task.abort();
        }
    }

    async fn connect(&self, cfg: &RtmpConfig) -> Result<(), String> {
        if cfg.stream_key.trim().is_empty() {
            return Err("Stream key cannot be empty".into());
        }
        let target = parse_rtmp_url(&cfg.rtmp_url)?;
        let addr = format!("{}:{}", target.host, target.port);

        let tcp = tokio::time::timeout(std::time::Duration::from_secs(8), TcpStream::connect(&addr))
            .await
            .map_err(|_| format!("Timed out connecting to {addr}"))?
            .map_err(|e| format!("TCP connect to {addr} failed: {e}"))?;
        let _ = tcp.set_nodelay(true);

        let mut stream: Box<dyn AsyncRtmpStream> = if target.use_tls {
            let mut root_store = rustls::RootCertStore::empty();
            root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS config error: {e}"))?
            .with_root_certificates(root_store)
            .with_no_client_auth();
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let server_name = rustls::pki_types::ServerName::try_from(target.host.clone())
                .map_err(|_| format!("Invalid TLS server name '{}'", target.host))?;
            let tls_stream = connector
                .connect(server_name, tcp)
                .await
                .map_err(|e| format!("RTMPS TLS handshake failed: {e}"))?;
            Box::new(tls_stream)
        } else {
            Box::new(tcp)
        };

        // 1. RTMP Handshake
        let mut hs = Handshake::new(PeerType::Client);
        let c0_c1 = hs
            .generate_outbound_p0_and_p1()
            .map_err(|e| format!("RTMP handshake gen failed: {e:?}"))?;
        stream.write_all(&c0_c1).await.map_err(|e| e.to_string())?;
        stream.flush().await.map_err(|e| e.to_string())?;

        let mut buf = [0u8; 4096];
        let leftover = loop {
            let n = tokio::time::timeout(std::time::Duration::from_secs(8), stream.read(&mut buf))
                .await
                .map_err(|_| "RTMP handshake timed out".to_string())?
                .map_err(|e| format!("RTMP handshake read error: {e}"))?;
            if n == 0 {
                return Err("Remote closed connection during RTMP handshake".into());
            }
            match hs
                .process_bytes(&buf[..n])
                .map_err(|e| format!("RTMP handshake failed: {e:?}"))?
            {
                HandshakeProcessResult::InProgress { response_bytes } => {
                    if !response_bytes.is_empty() {
                        stream
                            .write_all(&response_bytes)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                }
                HandshakeProcessResult::Completed {
                    response_bytes,
                    remaining_bytes,
                } => {
                    if !response_bytes.is_empty() {
                        stream
                            .write_all(&response_bytes)
                            .await
                            .map_err(|e| e.to_string())?;
                        stream.flush().await.map_err(|e| e.to_string())?;
                    }
                    break remaining_bytes;
                }
            }
        };

        // 2. RTMP Connect & Publish negotiation
        let mut sess_cfg = ClientSessionConfig::new();
        sess_cfg.tc_url = Some(target.tc_url.clone());
        let (mut session, initial_results) = ClientSession::new(sess_cfg)
            .map_err(|e| format!("ClientSession init failed: {e:?}"))?;
        flush_results(&mut stream, initial_results).await?;

        let conn_pkt = session
            .request_connection(target.app_name.clone())
            .map_err(|e| format!("RTMP connect request failed: {e:?}"))?;
        flush_results(&mut stream, vec![conn_pkt]).await?;

        let mut connected = false;
        let mut publishing = false;
        if !leftover.is_empty() {
            let res = session
                .handle_input(&leftover)
                .map_err(|e| format!("RTMP input error: {e:?}"))?;
            process_handshake_events(
                &mut stream,
                &mut session,
                res,
                cfg.stream_key.trim(),
                &mut connected,
                &mut publishing,
            )
            .await?;
        }

        while !publishing {
            let n = tokio::time::timeout(std::time::Duration::from_secs(10), stream.read(&mut buf))
                .await
                .map_err(|_| "Timed out waiting for RTMP publish approval".to_string())?
                .map_err(|e| format!("RTMP socket read error: {e}"))?;
            if n == 0 {
                return Err("RTMP server closed connection before publishing".into());
            }
            let res = session
                .handle_input(&buf[..n])
                .map_err(|e| format!("RTMP protocol error: {e:?}"))?;
            process_handshake_events(
                &mut stream,
                &mut session,
                res,
                cfg.stream_key.trim(),
                &mut connected,
                &mut publishing,
            )
            .await?;
        }

        let (tx, mut rx) = mpsc::channel::<Arc<PlayheadFrame>>(64);
        let status_arc = Arc::clone(&self.status);
        let platform_label = cfg.platform.clone();

        let task = tokio::spawn(async move {
            let mut awaiting_idr = true;
            let mut sent_headers = false;
            let mut first_pts_us: Option<i64> = None;
            let mut last_video_ts_ms: u32 = 0;
            let mut audio_sample_count: u64 = 0;
            let mut read_buf = [0u8; 4096];

            *status_arc.write() = format!("live on {platform_label}");

            loop {
                tokio::select! {
                    maybe_frame = rx.recv() => {
                        let Some(playhead) = maybe_frame else { break; };
                        let frame = &playhead.frame;
                        if awaiting_idr {
                            if !frame.is_keyframe {
                                continue;
                            }
                            awaiting_idr = false;
                        }

                        if !sent_headers {
                            let (Some(sps), Some(pps)) = (frame.sps.as_ref(), frame.pps.as_ref()) else {
                                awaiting_idr = true;
                                continue;
                            };
                            let Some(seq_hdr) = build_flv_avc_seq_header(sps, pps) else {
                                awaiting_idr = true;
                                continue;
                            };

                            let meta = StreamMetadata {
                                video_width: Some(frame.width),
                                video_height: Some(frame.height),
                                video_codec_id: Some(7),
                                video_frame_rate: Some(frame.measured_fps.max(1.0)),
                                video_bitrate_kbps: Some(5000),
                                audio_codec_id: Some(10),
                                audio_bitrate_kbps: Some(64),
                                audio_sample_rate: Some(44100),
                                audio_channels: Some(2),
                                audio_is_stereo: Some(true),
                                encoder: Some("VideoDelayServer-RS 3.1".to_string()),
                            };
                            if let Ok(r) = session.publish_metadata(&meta) {
                                let _ = flush_results(&mut stream, vec![r]).await;
                            }
                            if let Ok(r) = session.publish_audio_data(
                                Bytes::from_static(FLV_AAC_SEQ_HEADER),
                                RtmpTimestamp::new(0),
                                false,
                            ) {
                                let _ = flush_results(&mut stream, vec![r]).await;
                            }
                            if let Ok(r) = session.publish_video_data(
                                seq_hdr,
                                RtmpTimestamp::new(0),
                                false,
                            ) {
                                let _ = flush_results(&mut stream, vec![r]).await;
                            }
                            first_pts_us = Some(frame.pts_us);
                            sent_headers = true;
                        }

                        let base_pts = first_pts_us.unwrap_or(frame.pts_us);
                        let raw_ms = ((frame.pts_us.saturating_sub(base_pts)).max(0) / 1000) as u32;
                        let ts_ms = if raw_ms < last_video_ts_ms || (raw_ms - last_video_ts_ms) > 1000 {
                            last_video_ts_ms.saturating_add((playhead.duration_us / 1000).max(1) as u32)
                        } else {
                            raw_ms
                        };
                        last_video_ts_ms = ts_ms;

                        // Keep silent AAC-LC audio stream synchronized so YouTube/Twitch ingest accepts video,
                        // batching TCP writes and flushing once per video frame.
                        loop {
                            let audio_ms = ((audio_sample_count * 1000) / 44_100) as u32;
                            if audio_ms > ts_ms {
                                break;
                            }
                            if let Ok(r) = session.publish_audio_data(
                                Bytes::from_static(FLV_AAC_SILENT_FRAME),
                                RtmpTimestamp::new(audio_ms),
                                true,
                            ) {
                                if write_results_unflushed(&mut stream, vec![r]).await.is_err() {
                                    *status_arc.write() = "error: RTMP audio write failed".into();
                                    return;
                                }
                            }
                            audio_sample_count += 1024;
                        }

                        let flv_video = build_flv_avc_video_tag(frame.is_keyframe, &frame.avcc_data);
                        match session.publish_video_data(
                            flv_video,
                            RtmpTimestamp::new(ts_ms),
                            !frame.is_keyframe,
                        ) {
                            Ok(r) => {
                                if flush_results(&mut stream, vec![r]).await.is_err() {
                                    *status_arc.write() = "error: RTMP video write failed".into();
                                    return;
                                }
                            }
                            Err(e) => {
                                *status_arc.write() = format!("error: {e:?}");
                                return;
                            }
                        }
                    }
                    read_res = stream.read(&mut read_buf) => {
                        match read_res {
                            Ok(0) | Err(_) => {
                                *status_arc.write() = "disconnected from RTMP ingest".into();
                                return;
                            }
                            Ok(n) => {
                                if let Ok(results) = session.handle_input(&read_buf[..n]) {
                                    let _ = flush_results(&mut stream, results).await;
                                }
                            }
                        }
                    }
                }
            }
        });

        self.active_tx.store(Some(Arc::new(tx)));
        *self.session_task.lock().await = Some(task);
        Ok(())
    }
}

async fn write_results_unflushed(
    stream: &mut Box<dyn AsyncRtmpStream>,
    results: Vec<ClientSessionResult>,
) -> Result<(), String> {
    for res in results {
        if let ClientSessionResult::OutboundResponse(pkt) = res {
            stream
                .write_all(&pkt.bytes)
                .await
                .map_err(|e| format!("RTMP write error: {e}"))?;
        }
    }
    Ok(())
}

async fn flush_results(
    stream: &mut Box<dyn AsyncRtmpStream>,
    results: Vec<ClientSessionResult>,
) -> Result<(), String> {
    write_results_unflushed(stream, results).await?;
    stream.flush().await.map_err(|e| format!("RTMP flush error: {e}"))
}

async fn process_handshake_events(
    stream: &mut Box<dyn AsyncRtmpStream>,
    session: &mut ClientSession,
    results: Vec<ClientSessionResult>,
    stream_key: &str,
    connected: &mut bool,
    publishing: &mut bool,
) -> Result<(), String> {
    let mut outbound = Vec::new();
    let mut events = Vec::new();
    for r in results {
        match r {
            ClientSessionResult::OutboundResponse(pkt) => {
                outbound.push(ClientSessionResult::OutboundResponse(pkt));
            }
            ClientSessionResult::RaisedEvent(ev) => events.push(ev),
            ClientSessionResult::UnhandleableMessageReceived(_) => {}
        }
    }
    if !outbound.is_empty() {
        flush_results(stream, outbound).await?;
    }
    for ev in events {
        match ev {
            ClientSessionEvent::ConnectionRequestAccepted if !*connected => {
                *connected = true;
                let pub_req = session
                    .request_publishing(stream_key.to_string(), PublishRequestType::Live)
                    .map_err(|e| format!("RTMP request_publishing failed: {e:?}"))?;
                flush_results(stream, vec![pub_req]).await?;
            }
            ClientSessionEvent::ConnectionRequestRejected { description } => {
                return Err(format!("RTMP connection rejected: {description}"));
            }
            ClientSessionEvent::PublishRequestAccepted => {
                *publishing = true;
            }
            ClientSessionEvent::UnhandleableOnStatusCode { code }
                if code.contains("BadName")
                    || code.contains("Failed")
                    || code.contains("Rejected") =>
            {
                return Err(format!("RTMP publish rejected ({code})"));
            }
            _ => {}
        }
    }
    Ok(())
}

#[async_trait]
impl MediaPlugin for RtmpPlugin {
    fn id(&self) -> &'static str {
        "rtmp"
    }

    fn display_name(&self) -> &'static str {
        "YouTube / Twitch Live Streaming (RTMP / RTMPS)"
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn wants_encoded_frames(&self) -> bool {
        true
    }

    fn status_summary(&self) -> String {
        self.status.read().clone()
    }

    fn current_config(&self) -> Value {
        let cfg = self.cfg.read().clone();
        serde_json::json!({
            "platform": cfg.platform,
            "rtmp_url": cfg.rtmp_url,
            "has_stream_key": !cfg.stream_key.is_empty(),
        })
    }

    async fn set_enabled(&self, enabled: bool, config: Value) -> Result<(), String> {
        self.disconnect().await;

        if !config.is_null() {
            let mut cur = self.cfg.read().clone();
            if let Some(plat) = config.get("platform").and_then(|v| v.as_str()) {
                cur.platform = plat.to_string();
                if let Some(preset) = preset_url_for_platform(plat) {
                    if config.get("rtmp_url").and_then(|v| v.as_str()).unwrap_or("").trim().is_empty() {
                        cur.rtmp_url = preset.to_string();
                    }
                }
            }
            if let Some(url) = config.get("rtmp_url").and_then(|v| v.as_str()) {
                if !url.trim().is_empty() {
                    cur.rtmp_url = url.trim().to_string();
                }
            }
            if let Some(key) = config.get("stream_key").and_then(|v| v.as_str()) {
                if !key.trim().is_empty() {
                    cur.stream_key = key.trim().to_string();
                }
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
        if !self.is_enabled() {
            return;
        }
        if let Some(tx) = self.active_tx.load().as_deref() {
            let _ = tx.try_send(playhead);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_youtube_twitch_and_custom_urls() {
        let yt = parse_rtmp_url("rtmp://a.rtmp.youtube.com/live2").unwrap();
        assert!(!yt.use_tls);
        assert_eq!(yt.host, "a.rtmp.youtube.com");
        assert_eq!(yt.port, 1935);
        assert_eq!(yt.app_name, "live2");

        let yt_tls = parse_rtmp_url("rtmps://a.rtmps.youtube.com/live2").unwrap();
        assert!(yt_tls.use_tls);
        assert_eq!(yt_tls.port, 443);

        let tw = parse_rtmp_url("rtmp://live.twitch.tv/app").unwrap();
        assert_eq!(tw.host, "live.twitch.tv");
        assert_eq!(tw.app_name, "app");

        assert!(parse_rtmp_url("http://example.com/live").is_err());
        assert!(parse_rtmp_url("rtmp://example.com/").is_err());
    }

    #[test]
    fn builds_valid_flv_avc_sequence_header_and_tag() {
        let sps = [0x67, 0x42, 0xe0, 0x1f, 0xda, 0x01];
        let pps = [0x68, 0xce, 0x3c, 0x80];
        let seq = build_flv_avc_seq_header(&sps, &pps).expect("avcC header");
        assert_eq!(&seq[..5], &[0x17, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(seq[5], 0x01); // avcC configurationVersion
        assert_eq!(&seq[6..9], &[0x42, 0xe0, 0x1f]);

        let tag = build_flv_avc_video_tag(true, &[0x00, 0x00, 0x00, 0x02, 0x65, 0x88]);
        assert_eq!(&tag[..5], &[0x17, 0x01, 0x00, 0x00, 0x00]);
    }
}
