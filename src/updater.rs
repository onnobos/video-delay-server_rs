use serde::Serialize;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Serialize)]
pub struct VersionInfo {
    pub version: &'static str,
    pub git_commit: String,
    pub arch: &'static str,
    pub os: &'static str,
}

pub fn current_version() -> VersionInfo {
    let git_commit = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    VersionInfo {
        version: env!("CARGO_PKG_VERSION"),
        git_commit,
        arch: std::env::consts::ARCH,
        os: std::env::consts::OS,
    }
}

/// Spawns detached `./server.sh update` so restarting the LaunchAgent does not kill
/// the 10-second health-check & automatic rollback watchdog.
pub fn spawn_detached_update() -> Result<String, String> {
    let script = Path::new("./server.sh");
    if !script.exists() {
        return Err("./server.sh not found in working directory".into());
    }
    Command::new("nohup")
        .args(["./server.sh", "update"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed spawning detached updater: {e}"))?;
    Ok("Detached `./server.sh update` started with 10s health-check rollback".into())
}
