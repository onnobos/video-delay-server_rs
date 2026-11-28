use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;
use video_delay_server::config::AppConfig;
use video_delay_server::diagnostics::run_diagnostics;
use video_delay_server::logger::init_logging;
use video_delay_server::net::api::{build_router, AppState};
use video_delay_server::net::print_qr_banner;
use video_delay_server::net::webrtc::WebRtcHub;
use video_delay_server::pipeline::StreamManager;
use video_delay_server::plugins::PluginManager;

#[derive(Parser, Debug)]
#[command(name = "video-delay-server", version, about = "Rust + VideoToolbox Live Video Delay Server")]
struct Cli {
    /// Start HTTP + WebRTC API server
    #[arg(long)]
    api: bool,

    /// Override bind host (default from config.toml)
    #[arg(long)]
    host: Option<String>,

    /// Override bind port (default from config.toml)
    #[arg(long)]
    port: Option<u16>,

    /// Path to configuration TOML file
    #[arg(long, default_value = "config.toml")]
    config: PathBuf,

    /// List discovered AVFoundation cameras and exit
    #[arg(long)]
    list_cameras: bool,

    /// Run 6-point headless diagnostics and exit
    #[arg(long)]
    doctor: bool,

    /// Force synthetic SMPTE test pattern instead of physical camera
    #[arg(long)]
    test_pattern: bool,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let mut cfg = AppConfig::load_or_default(&cli.config);
    if let Some(h) = cli.host {
        cfg.host = h;
    }
    if let Some(p) = cli.port {
        cfg.port = p;
    }

    let _log_guards = init_logging(&cfg.recording.logs_dir);

    let (cmd_tx, cmd_rx) = mpsc::channel(128);
    let plugin_mgr = PluginManager::new(cmd_tx.clone());
    let stream = StreamManager::new(cli.config.clone(), cfg.clone(), Arc::clone(&plugin_mgr), cmd_rx);

    if cli.list_cameras {
        let cams = stream.list_cameras();
        println!("Discovered cameras ({}):", cams.len());
        for c in cams {
            println!(
                "  [{}] {} | type={} | capture_card={} | default={} | uid={}",
                c.index, c.name, c.device_type, c.is_capture_card, c.is_default, c.unique_id
            );
        }
        return;
    }

    if cli.doctor {
        let report = run_diagnostics(&stream).await;
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        return;
    }

    #[cfg(feature = "plugin-ipc")]
    {
        let ipc = video_delay_server::plugins::ipc_bridge::IpcBridgePlugin::new(cmd_tx.clone());
        plugin_mgr.set_ipc_bridge(Arc::clone(&ipc));
        plugin_mgr.register(ipc);
    }
    #[cfg(feature = "plugin-whip")]
    {
        plugin_mgr.register(Arc::new(video_delay_server::plugins::whip::WhipPlugin::new()));
    }
    #[cfg(feature = "plugin-rtmp")]
    {
        plugin_mgr.register(Arc::new(video_delay_server::plugins::rtmp::RtmpPlugin::new()));
    }
    {
        let vis = video_delay_server::plugins::vision_ane::VisionAnePlugin::new(
            cfg.vision_ane.clone(),
            stream.backend(),
            cmd_tx,
        );
        plugin_mgr.set_vision_ane(Arc::clone(&vis));
        plugin_mgr.register(vis);
    }

    let stream_hp = Arc::clone(&stream);
    stream.backend().set_hotplug_callback(Box::new(move |connected| {
        stream_hp.notify_hotplug(connected);
    }));

    let rtc = WebRtcHub::new();
    let rtc_for_count = Arc::clone(&rtc);
    stream.set_peer_count_provider(Arc::new(move || rtc_for_count.peer_count()));
    stream.start_playhead_ticker();

    if cli.test_pattern {
        match stream.start_server_capture(true).await {
            Ok(cam) => tracing::info!("Test pattern active: {cam}"),
            Err(e) => tracing::warn!("Test pattern start failed: {e}"),
        }
    } else {
        tracing::info!("Server ready (idle) — camera will start on POST /stream/start");
    }

    let bind_addr = format!("{}:{}", cfg.host, cfg.port);
    let app = build_router(AppState {
        stream: Arc::clone(&stream),
        rtc: Arc::clone(&rtc),
    });

    print_qr_banner(cfg.port);
    tracing::info!("Listening on http://{bind_addr}");

    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .expect("Failed to bind HTTP listener");

    let stream_shutdown = Arc::clone(&stream);
    let rtc_shutdown = Arc::clone(&rtc);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            tracing::info!("Graceful shutdown triggered: flushing recordings & closing WebRTC peers");
            stream_shutdown.stop_server().await;
            rtc_shutdown.close_all_peers().await;
        })
        .await
        .expect("Axum server exited with error");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
