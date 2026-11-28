use std::fs;
use std::path::Path;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

pub struct LogGuards {
    _app_guard: WorkerGuard,
    _err_guard: WorkerGuard,
}

/// Initializes daily-rotating `videoserver.log` and `videoserver_error.log` plus stderr output.
pub fn init_logging(logs_dir: &Path) -> LogGuards {
    let _ = fs::create_dir_all(logs_dir);

    let app_appender = tracing_appender::rolling::daily(logs_dir, "videoserver.log");
    let (app_writer, app_guard) = tracing_appender::non_blocking(app_appender);

    let err_appender = tracing_appender::rolling::daily(logs_dir, "videoserver_error.log");
    let (err_writer, err_guard) = tracing_appender::non_blocking(err_appender);

    let env_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,webrtc=warn,webrtc_ice=warn,webrtc_sctp=warn"));

    let stdout_layer = fmt::layer()
        .with_target(false)
        .with_filter(env_filter);

    let app_layer = fmt::layer()
        .with_ansi(false)
        .with_writer(app_writer)
        .with_filter(LevelFilter::INFO);

    let err_layer = fmt::layer()
        .with_ansi(false)
        .with_writer(err_writer)
        .with_filter(LevelFilter::ERROR);

    let _ = tracing_subscriber::registry()
        .with(stdout_layer)
        .with(app_layer)
        .with(err_layer)
        .try_init();

    LogGuards {
        _app_guard: app_guard,
        _err_guard: err_guard,
    }
}

/// Reads the last `lines` lines from the most recent daily log file matching `prefix`.
pub fn tail_log_file(logs_dir: &Path, prefix: &str, max_lines: usize) -> Vec<String> {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return Vec::new();
    };
    let mut matching: Vec<_> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .map(|s| s.starts_with(prefix))
                .unwrap_or(false)
        })
        .collect();
    matching.sort_by_key(|e| e.file_name());
    let Some(latest) = matching.pop() else {
        return Vec::new();
    };
    let Ok(content) = fs::read_to_string(latest.path()) else {
        return Vec::new();
    };
    let all_lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    let start = all_lines.len().saturating_sub(max_lines);
    all_lines[start..].to_vec()
}
