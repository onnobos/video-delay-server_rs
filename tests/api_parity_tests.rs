use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::Value;
use std::path::PathBuf;
use tokio::sync::mpsc;
use tower::ServiceExt;
use video_delay_server::config::AppConfig;
use video_delay_server::net::api::{build_router, AppState};
use video_delay_server::net::webrtc::WebRtcHub;
use video_delay_server::pipeline::StreamManager;
use video_delay_server::plugins::PluginManager;

fn build_test_app(api_token: &str) -> (axum::Router, PathBuf) {
    let tmp = std::env::temp_dir().join(format!(
        "vds_api_test_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(tmp.join("recordings")).unwrap();
    std::fs::create_dir_all(tmp.join("thumbnails")).unwrap();
    std::fs::create_dir_all(tmp.join("logs")).unwrap();

    let cfg = AppConfig {
        api_token: api_token.to_string(),
        recording: video_delay_server::config::RecordingConfig {
            recordings_dir: tmp.join("recordings"),
            thumbnails_dir: tmp.join("thumbnails"),
            logs_dir: tmp.join("logs"),
            ..Default::default()
        },
        ..Default::default()
    };

    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let pm = PluginManager::new(cmd_tx);
    let stream = StreamManager::new(tmp.join("config.toml"), cfg, pm, cmd_rx);
    let rtc = WebRtcHub::new();

    (build_router(AppState { stream, rtc }), tmp)
}

#[tokio::test]
async fn core_endpoints_and_settings_parity() {
    let (app, tmp) = build_test_app("");

    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/status").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["running"], false);
    assert_eq!(v["streaming"], false);
    assert_eq!(v["delay_seconds"], 5);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/settings")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"delay_seconds": 15, "show_camera_name": true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let patched: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(patched["delay_seconds"], 15);
    assert_eq!(patched["show_camera_name"], true);

    for uri in [
        "/cameras",
        "/videos",
        "/plugins",
        "/system/version",
        "/diagnostics",
        "/healthz",
        "/metrics",
    ] {
        let r = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "GET {uri} failed");
    }

    let metrics_resp = app
        .clone()
        .oneshot(Request::builder().uri("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let metrics_text = String::from_utf8(
        metrics_resp.into_body().collect().await.unwrap().to_bytes().to_vec(),
    )
    .unwrap();
    assert!(metrics_text.contains("vds_cap_fps"));
    assert!(metrics_text.contains("vds_active_peers"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn delete_path_traversal_and_bearer_auth_enforced() {
    let (app, tmp) = build_test_app("secret-token-123");

    // Unauthorized DELETE without Bearer token
    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/videos/clip_1.mp4")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // Path traversal attempt WITH valid Bearer token must still return BAD_REQUEST
    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/videos/..%2Fconfig.toml")
                .header(header::AUTHORIZATION, "Bearer secret-token-123")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // Non-.mp4 filename rejected
    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/videos/notes.txt")
                .header(header::AUTHORIZATION, "Bearer secret-token-123")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // Privileged /system/update requires Bearer token
    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/system/update")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // Privileged /system/autostart requires Bearer token while GET /system/autostart is readable
    let r = app
        .clone()
        .oneshot(Request::builder().uri("/system/autostart").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    let r = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/system/autostart")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"enabled":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn autostart_plist_toggle_roundtrip() {
    use video_delay_server::diagnostics::autostart;

    let tmp = std::env::temp_dir().join(format!(
        "vds_autostart_test_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let plist_path = tmp.join("com.test.video_delay_server_rs.plist");
    let bin_path = tmp.join("bin/video-delay-server");
    let cfg_path = tmp.join("config.toml");

    let st0 = autostart::get_status_at(&plist_path, "com.test.video_delay_server_rs");
    assert!(!st0.enabled);

    let st1 = autostart::set_enabled_at(
        &plist_path,
        "com.test.video_delay_server_rs",
        true,
        &bin_path,
        &cfg_path,
        &tmp,
    )
    .unwrap();
    assert!(st1.enabled);
    assert!(plist_path.exists());

    let st2 = autostart::set_enabled_at(
        &plist_path,
        "com.test.video_delay_server_rs",
        false,
        &bin_path,
        &cfg_path,
        &tmp,
    )
    .unwrap();
    assert!(!st2.enabled);
    assert!(!plist_path.exists());

    let _ = std::fs::remove_dir_all(&tmp);
}
