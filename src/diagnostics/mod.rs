pub mod autostart;
pub mod power;

use crate::net::detect_lan_ip;
use crate::pipeline::metrics::FrameHealthSummary;
use crate::pipeline::StreamManager;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use sysinfo::Disks;

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticCheck {
    pub name: &'static str,
    pub ok: bool,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticsReport {
    pub status: String,
    pub checks: Vec<DiagnosticCheck>,
    pub lan_ip: String,
    pub active_peers: usize,
    pub health: FrameHealthSummary,
}

struct CachedUsb {
    checked_at: Instant,
    check: DiagnosticCheck,
}

static USB_CACHE: Mutex<Option<CachedUsb>> = Mutex::new(None);

pub async fn run_diagnostics(mgr: &StreamManager) -> DiagnosticsReport {
    let tcc = check_tcc(mgr.tcc_status());
    let arch = check_native_arch();
    let usb = check_usb_hardware_cached().await;
    let health_summary = mgr.metrics().summary();
    let frame_health = check_frame_health(&health_summary);
    let active_peers = mgr.peer_count();
    let cfg = mgr.config_snapshot();
    let lan_ip = detect_lan_ip();
    let storage = check_storage_network(&cfg.recording.recordings_dir, &lan_ip, active_peers);
    let power = check_power_control().await;

    let checks = vec![tcc, arch, usb, frame_health, storage, power];
    let all_ok = checks.iter().all(|c| c.ok);

    DiagnosticsReport {
        status: if all_ok { "healthy" } else { "degraded" }.to_string(),
        checks,
        lan_ip,
        active_peers,
        health: health_summary,
    }
}

fn check_tcc(code: i32) -> DiagnosticCheck {
    let (ok, status, detail) = match code {
        3 => (true, "authorized", "AVCaptureDevice camera authorization granted"),
        0 => (false, "not_determined", "Camera TCC prompt not yet approved"),
        1 => (false, "restricted", "Camera access restricted by system policy"),
        2 => (false, "denied", "Camera permission denied in System Settings -> Privacy & Security"),
        _ => (false, "unknown", "Unrecognized TCC authorization status"),
    };
    DiagnosticCheck {
        name: "tcc_permission",
        ok,
        status: status.to_string(),
        detail: detail.to_string(),
    }
}

fn check_native_arch() -> DiagnosticCheck {
    #[cfg(target_os = "macos")]
    {
        let arch = std::env::consts::ARCH;
        let mut translated: i32 = 0;
        let mut size = std::mem::size_of::<i32>();
        let cname = std::ffi::CString::new("sysctl.proc_translated").unwrap();
        let rc = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                &mut translated as *mut i32 as *mut libc::c_void,
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        let is_rosetta = rc == 0 && translated == 1;
        let ok = arch == "aarch64" && !is_rosetta;
        DiagnosticCheck {
            name: "native_arch",
            ok,
            status: if is_rosetta {
                "rosetta_translated".into()
            } else {
                arch.to_string()
            },
            detail: if ok {
                "Running natively on Apple Silicon arm64".into()
            } else if is_rosetta {
                "Running under Rosetta 2 translation (recompile natively for arm64)".into()
            } else {
                format!("Running on architecture {arch}")
            },
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        DiagnosticCheck {
            name: "native_arch",
            ok: true,
            status: std::env::consts::ARCH.to_string(),
            detail: "Non-macOS host".into(),
        }
    }
}

async fn check_usb_hardware_cached() -> DiagnosticCheck {
    {
        let guard = USB_CACHE.lock();
        if let Some(ref cached) = *guard {
            if cached.checked_at.elapsed() < Duration::from_secs(30) {
                return cached.check.clone();
            }
        }
    }

    let check = match tokio::process::Command::new("system_profiler")
        .args(["SPUSBDataType", "-json"])
        .output()
        .await
    {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            inspect_usb_json(&text)
        }
        Ok(_) => DiagnosticCheck {
            name: "usb_hardware",
            ok: true,
            status: "unavailable".into(),
            detail: "system_profiler returned non-zero status".into(),
        },
        Err(e) => DiagnosticCheck {
            name: "usb_hardware",
            ok: true,
            status: "unavailable".into(),
            detail: format!("Failed invoking system_profiler: {e}"),
        },
    };

    *USB_CACHE.lock() = Some(CachedUsb {
        checked_at: Instant::now(),
        check: check.clone(),
    });
    check
}

fn inspect_usb_json(raw: &str) -> DiagnosticCheck {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return DiagnosticCheck {
            name: "usb_hardware",
            ok: true,
            status: "parse_skipped".into(),
            detail: "Could not parse SPUSBDataType JSON".into(),
        };
    };

    let mut found_cards: Vec<(String, String)> = Vec::new();
    walk_usb_tree(&val, &mut found_cards);

    if found_cards.is_empty() {
        return DiagnosticCheck {
            name: "usb_hardware",
            ok: true,
            status: "no_usb_capture_card".into(),
            detail: "No USB capture card detected (using built-in/Continuity/test pattern)".into(),
        };
    }

    let mut slow_warnings = Vec::new();
    for (name, speed) in &found_cards {
        let lower_speed = speed.to_lowercase();
        if lower_speed.contains("480") || lower_speed.contains("high_speed") {
            slow_warnings.push(format!("{name} negotiated USB 2.0 ({speed})"));
        }
    }

    if slow_warnings.is_empty() {
        let summary = found_cards
            .iter()
            .map(|(n, s)| format!("{n} ({s})"))
            .collect::<Vec<_>>()
            .join(", ");
        DiagnosticCheck {
            name: "usb_hardware",
            ok: true,
            status: "usb3_superspeed".into(),
            detail: summary,
        }
    } else {
        DiagnosticCheck {
            name: "usb_hardware",
            ok: false,
            status: "usb2_bottleneck".into(),
            detail: slow_warnings.join("; "),
        }
    }
}

fn walk_usb_tree(val: &Value, out: &mut Vec<(String, String)>) {
    match val {
        Value::Object(map) => {
            if let Some(name) = map.get("_name").and_then(|v| v.as_str()) {
                let lower = name.to_lowercase();
                if ["elgato", "hd60", "cam link", "capture", "uvc"]
                    .iter()
                    .any(|kw| lower.contains(kw))
                {
                    let speed = map
                        .get("device_speed")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string();
                    out.push((name.to_string(), speed));
                }
            }
            for child in map.values() {
                walk_usb_tree(child, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                walk_usb_tree(item, out);
            }
        }
        _ => {}
    }
}

fn check_frame_health(health: &FrameHealthSummary) -> DiagnosticCheck {
    let ok = !health.is_black_frame && !health.is_frozen_frame;
    let status = if health.is_frozen_frame {
        "frozen_frame"
    } else if health.is_black_frame {
        "black_frame"
    } else if health.total_captured == 0 {
        "idle"
    } else {
        "ok"
    };
    DiagnosticCheck {
        name: "frame_health",
        ok,
        status: status.to_string(),
        detail: format!(
            "cap={:.1}fps tx={:.1}fps rtc={:.1}fps luma={:.1} ram={:.1}MB",
            health.cap_fps, health.tx_fps, health.rtc_fps, health.luma_mean, health.ram_mb
        ),
    }
}

fn check_storage_network(recordings_dir: &Path, lan_ip: &str, peers: usize) -> DiagnosticCheck {
    let disks = Disks::new_with_refreshed_list();
    let target = recordings_dir
        .canonicalize()
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| recordings_dir.to_path_buf()));

    let best_disk = disks
        .iter()
        .filter(|d| target.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len());

    let free_gb = best_disk
        .map(|d| d.available_space() as f64 / (1024.0 * 1024.0 * 1024.0))
        .unwrap_or(0.0);
    let ok = best_disk.is_none() || free_gb >= 1.0;

    DiagnosticCheck {
        name: "storage_network",
        ok,
        status: if ok { "ok" } else { "low_disk" }.to_string(),
        detail: format!("free_disk={free_gb:.1}GB lan_ip={lan_ip} viewers={peers}"),
    }
}

async fn check_power_control() -> DiagnosticCheck {
    let sudoers_exists = Path::new("/etc/sudoers.d/video_delay_server").exists();
    let sudo_ok = tokio::task::spawn_blocking(|| {
        Command::new("sudo")
            .args(["-n", "-l", "/sbin/shutdown"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false);

    DiagnosticCheck {
        name: "power_control",
        ok: true,
        status: if sudo_ok {
            "passwordless_sudo_ready"
        } else if sudoers_exists {
            "sudoers_present_unverified"
        } else {
            "applescript_fallback"
        }
        .to_string(),
        detail: if sudo_ok {
            "Passwordless `sudo -n /sbin/shutdown` available".into()
        } else {
            "Run `./server.sh setup-power` for headless sudo shutdown; AppleScript fallback active".into()
        },
    }
}
