use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
pub struct AutostartStatus {
    pub enabled: bool,
    pub label: String,
    pub plist_path: String,
}

pub fn default_label() -> String {
    let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    format!("com.{user}.video_delay_server_rs")
}

pub fn default_plist_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let label = default_label();
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{label}.plist"))
}

pub fn get_status_at(plist_path: &Path, label: &str) -> AutostartStatus {
    let enabled = fs::read_to_string(plist_path)
        .map(|content| plist_has_run_at_load_true(&content))
        .unwrap_or(false);
    AutostartStatus {
        enabled,
        label: label.to_string(),
        plist_path: plist_path.to_string_lossy().into_owned(),
    }
}

pub fn get_status() -> AutostartStatus {
    let label = default_label();
    let path = default_plist_path();
    get_status_at(&path, &label)
}

fn plist_has_run_at_load_true(xml: &str) -> bool {
    let mut lines = xml.lines().map(|l| l.trim());
    while let Some(line) = lines.next() {
        if line == "<key>RunAtLoad</key>" {
            if let Some(next) = lines.next() {
                return next == "<true/>";
            }
        }
    }
    false
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn set_enabled_at(
    plist_path: &Path,
    label: &str,
    enabled: bool,
    bin_path: &Path,
    config_path: &Path,
    work_dir: &Path,
) -> Result<AutostartStatus, String> {
    if !enabled {
        if plist_path.exists() {
            fs::remove_file(plist_path)
                .map_err(|e| format!("Failed removing {}: {e}", plist_path.display()))?;
        }
        return Ok(get_status_at(plist_path, label));
    }

    if let Some(parent) = plist_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating {}: {e}", parent.display()))?;
    }

    let logs_dir = work_dir.join("logs");
    let _ = fs::create_dir_all(&logs_dir);

    let plist_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>--api</string>
        <string>--config</string>
        <string>{cfg}</string>
    </array>
    <key>WorkingDirectory</key>
    <string>{wd}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>LowPriorityIO</key>
    <false/>
    <key>StandardOutPath</key>
    <string>{stdout_log}</string>
    <key>StandardErrorPath</key>
    <string>{stderr_log}</string>
</dict>
</plist>
"#,
        label = xml_escape(label),
        bin = xml_escape(&bin_path.display().to_string()),
        cfg = xml_escape(&config_path.display().to_string()),
        wd = xml_escape(&work_dir.display().to_string()),
        stdout_log = xml_escape(&logs_dir.join("launchd_stdout.log").display().to_string()),
        stderr_log = xml_escape(&logs_dir.join("launchd_stderr.log").display().to_string()),
    );

    fs::write(plist_path, plist_xml)
        .map_err(|e| format!("Failed writing {}: {e}", plist_path.display()))?;
    Ok(get_status_at(plist_path, label))
}

pub fn set_enabled(enabled: bool, config_path: &Path) -> Result<AutostartStatus, String> {
    let work_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let installed_bin = work_dir.join("bin").join("video-delay-server");
    let bin_path = if installed_bin.exists() {
        installed_bin
    } else {
        std::env::current_exe().unwrap_or(installed_bin)
    };
    let abs_cfg = if config_path.is_absolute() {
        config_path.to_path_buf()
    } else {
        work_dir.join(config_path)
    };
    let label = default_label();
    let plist_path = default_plist_path();
    set_enabled_at(&plist_path, &label, enabled, &bin_path, &abs_cfg, &work_dir)
}
