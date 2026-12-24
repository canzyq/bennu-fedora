//! Lightweight HTTP file server + modern Web UI + read-write WebDAV server
//! (inspired by EchoFS) for sharing local directories over the LAN.

mod auth;
mod config;
pub mod daemon;
mod error;
mod media;
mod network;
mod path;
mod server;
mod webdav;
mod webui;

pub use config::{ShareConfig, DEFAULT_BIND_LAN, DEFAULT_BIND_LOCAL, DEFAULT_PORT};
pub use daemon::{
    default_socket_path, run_daemon, DaemonClientError, DaemonErrorKind, DaemonEvent,
    DaemonRequest, DaemonResponse, ShareSessionInfo,
};
pub use error::ShareError;
pub use network::{qr_image, qr_svg, server_urls, QrImage};
pub use server::{AccessLogEntry, ShareEvent, ShareHandle, ShareServer};

#[cfg(test)]
mod tests;
