//! File share server configuration.

use std::net::IpAddr;
use std::path::PathBuf;

pub const DEFAULT_PORT: u16 = 8080;
pub const DEFAULT_BIND_LAN: &str = "0.0.0.0";
pub const DEFAULT_BIND_LOCAL: &str = "127.0.0.1";

/// Configuration for an HTTP + WebDAV file-sharing server (inspired by EchoFS).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ShareConfig {
    /// Root directory to expose.
    pub root: PathBuf,
    /// Bind address (e.g. `"0.0.0.0"` for LAN or `"127.0.0.1"` for local-only).
    pub bind: String,
    /// TCP port to listen on (`0` picks an ephemeral port, useful for tests).
    pub port: u16,
    /// Enable full read-write WebDAV protocol support.
    pub webdav_enabled: bool,
    /// Disallow all mutations (uploads, mkdir, rename, delete, WebDAV writes).
    pub read_only: bool,
    /// Include hidden entries (starting with `.`) in listings and WebDAV PROPFIND.
    pub show_hidden: bool,
    /// Optional HTTP Basic Auth username. When `Some` (and non-empty), authentication
    /// is enforced on WebDAV requests and Web UI file-management writes.
    pub auth_user: Option<String>,
    /// Optional HTTP Basic Auth password (paired with `auth_user`).
    pub auth_pass: Option<String>,
    /// When `true` and credentials are configured, browser `GET`/`HEAD` requests
    /// (Web UI browsing & downloads) also require HTTP Basic Auth.
    pub webui_auth: bool,
}

impl ShareConfig {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            bind: DEFAULT_BIND_LAN.to_owned(),
            port: DEFAULT_PORT,
            webdav_enabled: true,
            read_only: false,
            show_hidden: false,
            auth_user: None,
            auth_pass: None,
            webui_auth: false,
        }
    }

    /// Returns normalized `(username, password)` when authentication is active.
    pub fn credentials(&self) -> Option<(&str, &str)> {
        let user = self.auth_user.as_deref().map(str::trim).filter(|u| !u.is_empty())?;
        let pass = self.auth_pass.as_deref().unwrap_or("");
        Some((user, pass))
    }

    /// Whether the bind address exposes the server to other hosts on the LAN.
    pub fn binds_lan(&self) -> bool {
        match self.bind.parse::<IpAddr>() {
            Ok(ip) => ip.is_unspecified() || !ip.is_loopback(),
            Err(_) => self.bind == DEFAULT_BIND_LAN,
        }
    }
}
