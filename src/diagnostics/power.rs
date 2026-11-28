use crate::net::webrtc::WebRtcHub;
use crate::pipeline::StreamManager;
use std::process::Command;

#[derive(Debug, Clone, Copy)]
pub enum PowerAction {
    Restart,
    Shutdown,
}

/// Flushes active MP4 recordings, closes all WebRTC peers, and executes macOS power action.
pub async fn perform_power_action(
    mgr: &StreamManager,
    rtc: &WebRtcHub,
    action: PowerAction,
) -> Result<String, String> {
    tracing::warn!("Power action requested: {action:?}; flushing recordings & closing peers");
    mgr.stop_server().await;
    rtc.close_all_peers().await;

    let shutdown_flag = match action {
        PowerAction::Restart => "-r",
        PowerAction::Shutdown => "-h",
    };

    let sudo_res = Command::new("sudo")
        .args(["-n", "/sbin/shutdown", shutdown_flag, "now"])
        .output();

    if let Ok(out) = sudo_res {
        if out.status.success() {
            return Ok(format!("Executed `sudo -n /sbin/shutdown {shutdown_flag} now`"));
        }
    }

    let script = match action {
        PowerAction::Restart => "tell application \"System Events\" to restart",
        PowerAction::Shutdown => "tell application \"System Events\" to shut down",
    };
    let osa_out = Command::new("osascript")
        .args(["-e", script])
        .output()
        .map_err(|e| format!("Power command failed (sudo and osascript unavailable): {e}"))?;

    if osa_out.status.success() {
        Ok("Executed macOS power action via AppleScript".into())
    } else {
        let err = String::from_utf8_lossy(&osa_out.stderr);
        Err(format!("Power action failed: {err}"))
    }
}
