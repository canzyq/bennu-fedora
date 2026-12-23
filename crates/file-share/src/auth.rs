//! HTTP Basic Authentication & authorization policy (matching EchoFS semantics).

use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;

use crate::config::ShareConfig;

const REALM: &str = "Basic realm=\"Bennu File Share\", charset=\"UTF-8\"";

/// Check whether a request carries valid HTTP Basic credentials matching `config`.
/// If no credentials are configured, always returns `true`.
pub(crate) fn is_authenticated(headers: &HeaderMap, config: &ShareConfig) -> bool {
    let Some((expected_user, expected_pass)) = config.credentials() else {
        return true;
    };
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(encoded) = value
        .strip_prefix("Basic ")
        .or_else(|| value.strip_prefix("basic "))
    else {
        return false;
    };
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded.trim()) else {
        return false;
    };
    let Ok(pair) = std::str::from_utf8(&decoded) else {
        return false;
    };
    let Some((user, pass)) = pair.split_once(':') else {
        return false;
    };
    constant_time_eq(user.as_bytes(), expected_user.as_bytes())
        && constant_time_eq(pass.as_bytes(), expected_pass.as_bytes())
}

/// EchoFS auth rules:
/// - If no credentials are configured -> no auth required.
/// - WebDAV methods (`PROPFIND`, `PROPPATCH`, `MKCOL`, `PUT`, `DELETE`, `COPY`, `MOVE`, `LOCK`, `UNLOCK`)
///   and Web UI write APIs always require credentials.
/// - Browser `GET`/`HEAD` (Web UI browsing & downloads) require credentials only when `webui_auth` is enabled.
/// - `OPTIONS` is allowed without auth or challenged only if `webui_auth`? Wait: WebDAV clients (macOS Finder,
///   Windows Explorer, GVfs) discover capabilities via `OPTIONS` and often send `OPTIONS` before authenticating,
///   so allowing `OPTIONS` to advertise DAV headers and challenging `PROPFIND` / writes gives best compatibility.
pub(crate) fn requires_auth(method: &Method, is_webui_write: bool, config: &ShareConfig) -> bool {
    if config.credentials().is_none() {
        return false;
    }
    if is_webui_write {
        return true;
    }
    if *method == Method::OPTIONS {
        return false;
    }
    if *method == Method::GET || *method == Method::HEAD {
        return config.webui_auth;
    }
    // All other methods (PUT, DELETE, POST, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK)
    true
}

/// Build a 401 Unauthorized response with `WWW-Authenticate: Basic`.
pub(crate) fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, REALM)],
        "Unauthorized",
    )
        .into_response()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
