use crate::diagnostics::autostart;
use crate::diagnostics::power::{self, PowerAction};
use crate::diagnostics::run_diagnostics;
use crate::logger::tail_log_file;
use crate::net::webrtc::{SdpOfferRequest, WebRtcHub};
use crate::pipeline::StreamManager;
use crate::config::SettingsPatch;
use crate::updater;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use rust_embed::Embed;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::broadcast;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;

#[derive(Embed)]
#[folder = "static/"]
struct StaticAssets;

#[derive(Clone)]
pub struct AppState {
    pub stream: Arc<StreamManager>,
    pub rtc: Arc<WebRtcHub>,
}

#[derive(Deserialize)]
pub struct CameraSelectRequest {
    pub unique_id: Option<String>,
    pub index: Option<i32>,
    pub name: Option<String>,
}

#[derive(Deserialize)]
pub struct ClipQuery {
    pub seconds: Option<u32>,
}

#[derive(Deserialize)]
pub struct ClipBody {
    pub seconds: Option<u32>,
    pub end_seq: Option<u64>,
}

#[derive(Deserialize)]
pub struct SnapshotQuery {
    pub burn_overlays: Option<bool>,
    pub source: Option<String>,
}

#[derive(Deserialize)]
pub struct LogsQuery {
    pub lines: Option<usize>,
    pub kind: Option<String>,
}

#[derive(Deserialize)]
pub struct PluginConfigRequest {
    pub enabled: bool,
    #[serde(default)]
    pub config: Value,
}

#[derive(Deserialize)]
pub struct AutostartRequest {
    pub enabled: bool,
}

pub fn build_router(state: AppState) -> Router {
    let cfg = state.stream.config_snapshot();
    let rec_dir = cfg.recording.recordings_dir.clone();
    let thumb_dir = cfg.recording.thumbnails_dir.clone();

    Router::new()
        .route("/", get(serve_index))
        .route("/gallery", get(serve_gallery))
        .route("/favicon.ico", get(serve_favicon))
        .route("/static/{*path}", get(serve_static))
        .nest_service("/recordings", ServeDir::new(rec_dir))
        .nest_service("/thumbnails", ServeDir::new(thumb_dir))
        .route("/offer", post(handle_offer))
        .route("/cameras", get(list_cameras))
        .route("/cameras/select", post(select_camera))
        .route("/status", get(get_status))
        .route("/server/start", post(server_start))
        .route("/server/stop", post(server_stop))
        .route("/server/restart", post(server_restart))
        .route("/stream/start", post(stream_start))
        .route("/stream/stop", post(stream_stop))
        .route("/stream/pause", post(stream_pause))
        .route("/stream/resume", post(stream_resume))
        .route("/settings", get(get_settings).patch(patch_settings))
        .route("/snapshot", get(get_snapshot))
        .route("/record/start", post(record_start))
        .route("/record/stop", post(record_stop))
        .route("/record/clip", post(record_clip))
        .route("/videos", get(list_videos))
        .route("/videos/{filename}", delete(delete_video))
        .route("/ws/telemetry", get(ws_telemetry))
        .route("/diagnostics", get(get_diagnostics))
        .route("/logs", get(get_logs))
        .route("/diagnostics/recover", post(diagnostics_recover))
        .route("/diagnostics/test-pattern", post(diagnostics_test_pattern))
        .route("/system/restart-mac", post(system_restart_mac))
        .route("/system/shutdown-mac", post(system_shutdown_mac))
        .route("/plugins", get(list_plugins))
        .route("/plugins/{id}/config", post(configure_plugin))
        .route("/ws/plugin", get(ws_plugin))
        .route("/system/version", get(system_version))
        .route("/system/update", post(system_update))
        .route("/system/autostart", get(get_autostart).post(set_autostart))
        .route("/healthz", get(healthz))
        .route("/metrics", get(prometheus_metrics))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

fn check_privileged_auth(state: &AppState, headers: &HeaderMap) -> Option<Response> {
    let expected = state.stream.config_snapshot().api_token;
    if expected.trim().is_empty() {
        return None;
    }
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let provided = auth.strip_prefix("Bearer ").unwrap_or("").trim();
    if provided == expected.trim() {
        None
    } else {
        Some(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "Unauthorized: invalid or missing Bearer api_token" })),
            )
                .into_response(),
        )
    }
}

async fn serve_index() -> Response {
    serve_embedded("index.html")
}

async fn serve_gallery() -> Response {
    serve_embedded("gallery.html")
}

async fn serve_favicon() -> Response {
    if let Some(asset) = StaticAssets::get("favicon.ico") {
        ([(header::CONTENT_TYPE, "image/x-icon")], asset.data.into_owned()).into_response()
    } else {
        StatusCode::NO_CONTENT.into_response()
    }
}

async fn serve_static(AxumPath(path): AxumPath<String>) -> Response {
    serve_embedded(path.trim_start_matches('/'))
}

fn serve_embedded(path: &str) -> Response {
    match StaticAssets::get(path) {
        Some(content) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            ([(header::CONTENT_TYPE, mime.as_ref())], content.data.into_owned()).into_response()
        }
        None => Html("<h1>404 Not Found</h1>").into_response(),
    }
}

async fn handle_offer(
    State(state): State<AppState>,
    Json(req): Json<SdpOfferRequest>,
) -> Response {
    match state
        .rtc
        .handle_offer(req, Arc::clone(&state.stream))
        .await
    {
        Ok(ans) => Json(ans).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

async fn list_cameras(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.stream.list_cameras())
}

async fn select_camera(
    State(state): State<AppState>,
    Json(req): Json<CameraSelectRequest>,
) -> Response {
    let key = if let Some(uid) = req.unique_id {
        uid
    } else if let Some(idx) = req.index {
        idx.to_string()
    } else if let Some(name) = req.name {
        name
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Provide unique_id, index, or name" })),
        )
            .into_response();
    };

    match state.stream.select_camera(&key).await {
        Ok(name) => Json(json!({ "ok": true, "active_camera": name })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

async fn get_status(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.stream.status().await)
}

async fn server_start(State(state): State<AppState>) -> Response {
    match state.stream.start_server_capture(false).await {
        Ok(cam) => Json(json!({ "ok": true, "camera": cam })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

async fn server_stop(State(state): State<AppState>) -> impl IntoResponse {
    state.stream.stop_server().await;
    Json(json!({ "ok": true }))
}

async fn server_restart(State(state): State<AppState>) -> Response {
    state.stream.stop_server().await;
    match state.stream.start_server_capture(false).await {
        Ok(cam) => Json(json!({ "ok": true, "camera": cam })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

async fn stream_start(State(state): State<AppState>) -> Response {
    match state.stream.start_stream().await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

async fn stream_stop(State(state): State<AppState>) -> impl IntoResponse {
    state.stream.stop_stream().await;
    Json(json!({ "ok": true }))
}

async fn stream_pause(State(state): State<AppState>) -> impl IntoResponse {
    state.stream.pause_stream();
    Json(json!({ "ok": true, "paused": true }))
}

async fn stream_resume(State(state): State<AppState>) -> impl IntoResponse {
    state.stream.resume_stream();
    Json(json!({ "ok": true, "paused": false }))
}

async fn get_settings(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.stream.config_snapshot().runtime_settings())
}

async fn patch_settings(
    State(state): State<AppState>,
    Json(patch): Json<SettingsPatch>,
) -> impl IntoResponse {
    Json(state.stream.update_settings(patch).await)
}

async fn get_snapshot(
    State(state): State<AppState>,
    Query(q): Query<SnapshotQuery>,
) -> Response {
    let burn = q.burn_overlays.unwrap_or(true);
    let live = q
        .source
        .as_deref()
        .map(|s| s.eq_ignore_ascii_case("live"))
        .unwrap_or(false);

    match state.stream.take_snapshot(burn, live).await {
        Ok(jpeg) => ([(header::CONTENT_TYPE, "image/jpeg")], jpeg).into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": e }))).into_response(),
    }
}

async fn record_start(State(state): State<AppState>) -> Response {
    match state.stream.start_recording().await {
        Ok(filename) => Json(json!({ "ok": true, "filename": filename })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

async fn record_stop(State(state): State<AppState>) -> Response {
    match state.stream.stop_recording().await {
        Ok(info) => Json(json!({ "ok": true, "recording": info })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

async fn record_clip(
    State(state): State<AppState>,
    Query(q): Query<ClipQuery>,
    body: Option<Json<ClipBody>>,
) -> Response {
    let end_seq = body.as_ref().and_then(|b| b.end_seq);
    let seconds = body
        .and_then(|b| b.seconds)
        .or(q.seconds)
        .unwrap_or(30)
        .clamp(5, 120);

    match state.stream.export_clip_at(end_seq, seconds).await {
        Ok(info) => Json(info).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

async fn list_videos(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.stream.list_videos())
}

async fn delete_video(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(filename): AxumPath<String>,
) -> Response {
    if let Some(resp) = check_privileged_auth(&state, &headers) {
        return resp;
    }
    match state.stream.delete_video(&filename) {
        Ok(()) => Json(json!({ "ok": true, "deleted": filename })).into_response(),
        Err(e) => {
            let code = if e.contains("Invalid") || e.contains("Path traversal") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::NOT_FOUND
            };
            (code, Json(json!({ "error": e }))).into_response()
        }
    }
}

async fn ws_telemetry(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    let rx = state.stream.subscribe_telemetry();
    ws.on_upgrade(|socket| handle_telemetry_ws(socket, rx))
}

async fn handle_telemetry_ws(mut socket: WebSocket, mut rx: broadcast::Receiver<Arc<String>>) {
    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Ok(json_str) => {
                        if socket.send(Message::Text(json_str.as_str().into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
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

async fn get_diagnostics(State(state): State<AppState>) -> impl IntoResponse {
    Json(run_diagnostics(&state.stream).await)
}

async fn get_logs(State(state): State<AppState>, Query(q): Query<LogsQuery>) -> impl IntoResponse {
    let n = q.lines.unwrap_or(100).clamp(1, 1000);
    let prefix = match q.kind.as_deref() {
        Some("error") => "videoserver_error.log",
        _ => "videoserver.log",
    };
    let logs_dir = state.stream.config_snapshot().recording.logs_dir;
    let lines = tail_log_file(&logs_dir, prefix, n);
    Json(json!({ "file_prefix": prefix, "lines": lines }))
}

async fn diagnostics_recover(State(state): State<AppState>) -> Response {
    match state.stream.start_server_capture(false).await {
        Ok(cam) => Json(json!({ "ok": true, "recovered_camera": cam })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

async fn diagnostics_test_pattern(State(state): State<AppState>) -> Response {
    match state.stream.start_server_capture(true).await {
        Ok(cam) => Json(json!({ "ok": true, "camera": cam })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

async fn system_restart_mac(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(resp) = check_privileged_auth(&state, &headers) {
        return resp;
    }
    match power::perform_power_action(&state.stream, &state.rtc, PowerAction::Restart).await {
        Ok(msg) => Json(json!({ "ok": true, "message": msg })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

async fn system_shutdown_mac(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(resp) = check_privileged_auth(&state, &headers) {
        return resp;
    }
    match power::perform_power_action(&state.stream, &state.rtc, PowerAction::Shutdown).await {
        Ok(msg) => Json(json!({ "ok": true, "message": msg })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

async fn list_plugins(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.stream.plugin_manager().list_plugins())
}

async fn configure_plugin(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<PluginConfigRequest>,
) -> Response {
    if let Some(resp) = check_privileged_auth(&state, &headers) {
        return resp;
    }
    match state
        .stream
        .plugin_manager()
        .configure_plugin(&id, req.enabled, req.config)
        .await
    {
        Ok(info) => Json(info).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))).into_response(),
    }
}

async fn ws_plugin(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    #[cfg(feature = "plugin-ipc")]
    if let Some(ipc) = state.stream.plugin_manager().ipc_bridge() {
        return ws.on_upgrade(move |socket| ipc.handle_websocket(socket));
    }
    let _ = &state;
    ws.on_upgrade(|mut socket| async move {
        let _ = socket
            .send(Message::Text("IPC plugin bridge is not active".into()))
            .await;
    })
}

async fn system_version() -> impl IntoResponse {
    Json(updater::current_version())
}

async fn system_update(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(resp) = check_privileged_auth(&state, &headers) {
        return resp;
    }
    match updater::spawn_detached_update() {
        Ok(msg) => Json(json!({ "ok": true, "message": msg })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

async fn get_autostart() -> impl IntoResponse {
    Json(autostart::get_status())
}

async fn set_autostart(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<AutostartRequest>,
) -> Response {
    if let Some(resp) = check_privileged_auth(&state, &headers) {
        return resp;
    }
    match autostart::set_enabled(req.enabled, state.stream.config_path()) {
        Ok(st) => Json(st).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response(),
    }
}

async fn healthz() -> impl IntoResponse {
    Json(json!({ "ok": true }))
}

async fn prometheus_metrics(State(state): State<AppState>) -> Response {
    let st = state.stream.status().await;
    let peers = state.rtc.peer_count();
    let ram_bytes = (st.health.ram_mb as f64) * 1024.0 * 1024.0;
    let body = format!(
        "# TYPE vds_cap_fps gauge\nvds_cap_fps {:.2}\n\
         # TYPE vds_tx_fps gauge\nvds_tx_fps {:.2}\n\
         # TYPE vds_rtc_fps gauge\nvds_rtc_fps {:.2}\n\
         # TYPE vds_ram_bytes gauge\nvds_ram_bytes {:.0}\n\
         # TYPE vds_ring_frames gauge\nvds_ring_frames {}\n\
         # TYPE vds_ring_bytes gauge\nvds_ring_bytes {}\n\
         # TYPE vds_active_peers gauge\nvds_active_peers {}\n\
         # TYPE vds_dropped_frames counter\nvds_dropped_frames {}\n\
         # TYPE vds_total_captured counter\nvds_total_captured {}\n",
        st.health.cap_fps,
        st.health.tx_fps,
        st.health.rtc_fps,
        ram_bytes,
        st.ring_frames,
        st.ring_bytes,
        peers,
        st.health.dropped_frames,
        st.health.total_captured
    );
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}
