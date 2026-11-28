use super::CameraDeviceInfo;

pub const CAPTURE_CARD_KEYWORDS: &[&str] = &[
    "hd60 s+",
    "hd60",
    "game capture",
    "elgato",
    "cam link",
    "capture",
    "hdmi",
];

/// Resolves the best available camera using explicit selection, Continuity name-pinning,
/// capture-card priority, external UVC, and built-in fallback.
pub fn select_preferred_device(
    devices: &[CameraDeviceInfo],
    preferred_unique_id: &str,
    preferred_name: &str,
) -> Option<CameraDeviceInfo> {
    if devices.is_empty() {
        return None;
    }

    // 1a. Exact unique_id match
    if !preferred_unique_id.is_empty() {
        if let Some(dev) = devices.iter().find(|d| d.unique_id == preferred_unique_id) {
            return Some(dev.clone());
        }
    }

    // 1b. Continuity Camera / device name-pinning when unique_id or index rotates
    if !preferred_name.is_empty() {
        let lower_pref = preferred_name.to_lowercase();
        if let Some(dev) = devices
            .iter()
            .find(|d| d.name.to_lowercase() == lower_pref)
        {
            return Some(dev.clone());
        }
    }

    // 2. Capture card priority (Elgato, Cam Link, HDMI)
    if let Some(dev) = devices.iter().find(|d| d.is_capture_card) {
        return Some(dev.clone());
    }

    // 3. External UVC camera (not Continuity unless explicitly selected)
    if let Some(dev) = devices.iter().find(|d| d.device_type == "external") {
        return Some(dev.clone());
    }

    // 4. Continuity camera if present, otherwise built-in fallback
    if let Some(dev) = devices.iter().find(|d| d.device_type == "continuity") {
        return Some(dev.clone());
    }

    devices.first().cloned()
}

pub fn annotate_default_device(mut devices: Vec<CameraDeviceInfo>, preferred_uid: &str, preferred_name: &str) -> Vec<CameraDeviceInfo> {
    let chosen_uid = select_preferred_device(&devices, preferred_uid, preferred_name)
        .map(|d| d.unique_id);
    for d in &mut devices {
        d.is_default = chosen_uid.as_deref() == Some(d.unique_id.as_str());
    }
    devices
}
