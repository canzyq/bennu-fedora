//! LAN interface discovery and QR code rasterization.

use std::net::{IpAddr, Ipv4Addr};

use fast_qr::qr::QRBuilder;

/// RGBA pixel buffer for a rendered QR code (square `edge x edge`).
#[derive(Debug, Clone)]
pub struct QrImage {
    pub edge: u32,
    pub rgba: Vec<u8>,
}

/// Generate a crisp black-on-white RGBA QR code image for the UI.
pub fn qr_image(content: &str) -> QrImage {
    let qr = QRBuilder::new(content)
        .build()
        .expect("QR code encoding of valid URL should not fail");
    let modules = qr.size;
    let quiet = 4usize;
    let total_modules = modules + quiet * 2;
    let scale = (220 / total_modules).max(4);
    let edge = (total_modules * scale) as u32;
    let mut rgba = vec![255u8; (edge * edge * 4) as usize];

    for y in 0..modules {
        for x in 0..modules {
            if qr[y][x].value() {
                let px0 = (x + quiet) * scale;
                let py0 = (y + quiet) * scale;
                for dy in 0..scale {
                    let row = (py0 + dy) * (edge as usize);
                    for dx in 0..scale {
                        let idx = (row + px0 + dx) * 4;
                        rgba[idx] = 0;
                        rgba[idx + 1] = 0;
                        rgba[idx + 2] = 0;
                        rgba[idx + 3] = 255;
                    }
                }
            }
        }
    }
    QrImage { edge, rgba }
}

/// Generate a clean inline SVG QR code (used directly inside the Web UI for sharing individual files).
pub fn qr_svg(content: &str) -> Option<String> {
    let qr = QRBuilder::new(content).build().ok()?;
    let modules = qr.size;
    let quiet = 2usize;
    let view = modules + quiet * 2;
    let mut path = String::new();
    for y in 0..modules {
        for x in 0..modules {
            if qr[y][x].value() {
                use std::fmt::Write as _;
                let _ = write!(path, "M{},{}h1v1h-1z", x + quiet, y + quiet);
            }
        }
    }
    Some(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {view} {view}\" shape-rendering=\"crispEdges\">\
         <rect width=\"{view}\" height=\"{view}\" fill=\"#ffffff\"/>\
         <path d=\"{path}\" fill=\"#000000\"/></svg>"
    ))
}

/// Enumerate candidate URLs for the running server.
/// - When bound to a specific non-unspecified IP (e.g. `127.0.0.1`), returns only that IP.
/// - When bound to `0.0.0.0` / `::`, enumerates usable LAN IPv4 addresses (RFC 1918 private first,
///   skipping virtual docker/veth/bridge interfaces), and appends `127.0.0.1` as a guaranteed fallback.
pub fn server_urls(bind: &str, port: u16) -> Vec<String> {
    if let Ok(ip) = bind.parse::<IpAddr>() {
        if !ip.is_unspecified() {
            return vec![format_http_url(ip, port)];
        }
    }

    let mut lan = lan_ipv4_candidates();
    if !lan.contains(&Ipv4Addr::LOCALHOST) {
        lan.push(Ipv4Addr::LOCALHOST);
    }
    lan.into_iter()
        .map(|ip| format!("http://{ip}:{port}"))
        .collect()
}

fn format_http_url(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    }
}

fn lan_ipv4_candidates() -> Vec<Ipv4Addr> {
    let mut found: Vec<(u8, Ipv4Addr)> = Vec::new();
    if let Ok(ifaces) = getifaddrs::getifaddrs() {
        for iface in ifaces {
            let name = iface.name.as_str();
            if is_virtual_interface(name) {
                continue;
            }
            if let Some(IpAddr::V4(v4)) = iface.address.ip_addr() {
                if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() {
                    continue;
                }
                let priority = if v4.is_private() { 0 } else { 1 };
                if !found.iter().any(|(_, existing)| *existing == v4) {
                    found.push((priority, v4));
                }
            }
        }
    }
    if found.is_empty() {
        if let Ok(IpAddr::V4(v4)) = local_ip_address::local_ip() {
            if !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified() {
                let priority = if v4.is_private() { 0 } else { 1 };
                found.push((priority, v4));
            }
        }
    }
    found.sort_by_key(|(priority, ip)| (*priority, ip.octets()));
    found.into_iter().map(|(_, ip)| ip).collect()
}

fn is_virtual_interface(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "lo", "docker", "br-", "veth", "virbr", "vmnet", "vboxnet", "cni", "flannel", "podman",
        "tailscale", "wg", "zt", "tun", "tap",
    ];
    PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}
