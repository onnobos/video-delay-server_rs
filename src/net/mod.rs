pub mod api;
pub mod webrtc;

use qrcode::render::unicode;
use qrcode::QrCode;
use std::net::IpAddr;

pub fn detect_lan_ip() -> String {
    match local_ip_address::local_ip() {
        Ok(IpAddr::V4(v4)) => v4.to_string(),
        Ok(IpAddr::V6(v6)) => format!("[{v6}]"),
        Err(_) => "127.0.0.1".to_string(),
    }
}

pub fn print_qr_banner(port: u16) {
    let ip = detect_lan_ip();
    let url = format!("http://{ip}:{port}");
    println!("\n==========================================================");
    println!("  Video Delay Server (Rust + VideoToolbox) v3.0.0");
    println!("  Open on iPhone / iPad / Laptop: {url}");
    println!("==========================================================\n");

    if let Ok(code) = QrCode::new(url.as_bytes()) {
        let rendered = code
            .render::<unicode::Dense1x2>()
            .dark_color(unicode::Dense1x2::Light)
            .light_color(unicode::Dense1x2::Dark)
            .quiet_zone(true)
            .build();
        println!("{rendered}\n");
    }
}
