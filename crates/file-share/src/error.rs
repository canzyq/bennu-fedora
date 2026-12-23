//! Error types for the file-share server.

use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ShareError {
    #[error("shared folder does not exist or is not a directory: {path}")]
    InvalidRoot { path: PathBuf },

    #[error("invalid bind address '{address}': {reason}")]
    InvalidBindAddress { address: String, reason: String },

    #[error("port {port} is already in use")]
    PortInUse { port: u16 },

    #[error("could not bind {address}: {source}")]
    BindFailed {
        address: String,
        #[source]
        source: std::io::Error,
    },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
