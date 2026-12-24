//! Axum HTTP + WebDAV + Web UI server lifecycle, routing, and live access log broadcasting.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::Router;
use chrono::Local;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

use crate::auth::{is_authenticated, requires_auth, unauthorized_response};
use crate::config::ShareConfig;
use crate::error::ShareError;
use crate::media::serve_file;
use crate::network::server_urls;
use crate::path::{has_hidden_segment, normalize_rel_path, resolve_existing, PathError};
use crate::webdav::{
    handle_copy_or_move, handle_delete, handle_lock, handle_mkcol, handle_options,
    handle_propfind, handle_proppatch, handle_put, handle_unlock, LockStore,
};
use crate::webui::{
    api_auth_check, api_delete, api_list, api_mkdir, api_qr, api_rename, api_upload, api_zip,
    index_html, DeleteBody, MkdirBody, PathQuery, QrQuery, RenameBody, UploadQuery,
};

const EVENT_CHANNEL_CAPACITY: usize = 256;

/// One HTTP/WebDAV request recorded by the server for live monitoring.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AccessLogEntry {
    pub timestamp: String,
    pub client_ip: String,
    pub method: String,
    pub path: String,
    pub status: u16,
}

/// Lifecycle & telemetry events emitted by a running file-share server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareEvent {
    Access(AccessLogEntry),
    Stopped,
}

struct SharedState {
    canonical_root: PathBuf,
    config: ShareConfig,
    locks: Arc<LockStore>,
    events: broadcast::Sender<ShareEvent>,
}

impl SharedState {
    fn emit_access(&self, client: SocketAddr, method: &Method, path: &str, status: StatusCode) {
        let entry = AccessLogEntry {
            timestamp: Local::now().format("%H:%M:%S").to_string(),
            client_ip: client.ip().to_string(),
            method: method.as_str().to_owned(),
            path: path.to_owned(),
            status: status.as_u16(),
        };
        let _ = self.events.send(ShareEvent::Access(entry));
    }
}

/// Handle to a running HTTP + WebDAV file-sharing server.
/// Dropping the handle shuts the server down and releases the port.
pub struct ShareHandle {
    pub local_addr: SocketAddr,
    urls: Vec<String>,
    config: ShareConfig,
    events: broadcast::Sender<ShareEvent>,
    shutdown_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl ShareHandle {
    /// Actual bound port (useful when started with `port = 0`).
    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Candidate access URLs (`http://<ip>:<port>`), LAN addresses first.
    pub fn urls(&self) -> &[String] {
        &self.urls
    }

    /// Active server configuration.
    pub fn config(&self) -> &ShareConfig {
        &self.config
    }

    /// Subscribe to live access logs and stop notifications.
    pub fn subscribe(&self) -> broadcast::Receiver<ShareEvent> {
        self.events.subscribe()
    }

    /// Gracefully stop the server and release the listening socket.
    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Stop and wait until the server task terminates (ensures port is released immediately).
    pub async fn stop_and_wait(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ShareHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

pub struct ShareServer;

impl ShareServer {
    /// Validate configuration, bind the socket, and launch the HTTP + WebDAV server.
    pub async fn start(config: ShareConfig) -> Result<ShareHandle, ShareError> {
        let meta = tokio::fs::metadata(&config.root)
            .await
            .map_err(|_| ShareError::InvalidRoot {
                path: config.root.clone(),
            })?;
        if !meta.is_dir() {
            return Err(ShareError::InvalidRoot {
                path: config.root.clone(),
            });
        }
        let canonical_root =
            std::fs::canonicalize(&config.root).map_err(|_| ShareError::InvalidRoot {
                path: config.root.clone(),
            })?;

        let bind_ip: IpAddr = config
            .bind
            .trim()
            .parse()
            .map_err(|err: std::net::AddrParseError| ShareError::InvalidBindAddress {
                address: config.bind.clone(),
                reason: err.to_string(),
            })?;
        let bind_addr = SocketAddr::new(bind_ip, config.port);
        let listener = tokio::net::TcpListener::bind(bind_addr)
            .await
            .map_err(|source| {
                if source.kind() == std::io::ErrorKind::AddrInUse {
                    ShareError::PortInUse { port: config.port }
                } else {
                    ShareError::BindFailed {
                        address: bind_addr.to_string(),
                        source,
                    }
                }
            })?;
        let local_addr = listener.local_addr()?;
        let urls = server_urls(&config.bind, local_addr.port());

        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let shared = Arc::new(SharedState {
            canonical_root,
            config: config.clone(),
            locks: Arc::new(LockStore::default()),
            events: events.clone(),
        });

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let app = build_router(Arc::clone(&shared));
        let task = tokio::spawn(async move {
            let server = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(wait_for_shutdown(shutdown_rx));
            let _ = server.await;
            let _ = shared.events.send(ShareEvent::Stopped);
        });

        Ok(ShareHandle {
            local_addr,
            urls,
            config,
            events,
            shutdown_tx,
            task: Some(task),
        })
    }
}

async fn wait_for_shutdown(mut rx: watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn build_router(shared: Arc<SharedState>) -> Router {
    Router::new()
        .route("/__bennu__/api/list", get(route_api_list))
        .route("/__bennu__/api/upload", post(route_api_upload))
        .route("/__bennu__/api/mkdir", post(route_api_mkdir))
        .route("/__bennu__/api/rename", post(route_api_rename))
        .route("/__bennu__/api/delete", post(route_api_delete))
        .route("/__bennu__/api/zip", get(route_api_zip))
        .route("/__bennu__/api/qr", get(route_api_qr))
        .route("/__bennu__/api/auth", get(route_api_auth))
        .route("/", any(route_fs_root))
        .route("/{*path}", any(route_fs_path))
        .with_state(shared)
}

async fn route_api_list(
    State(shared): State<Arc<SharedState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    query: Query<PathQuery>,
) -> Response {
    let path_label = format!("/__bennu__/api/list?path={}", query.path);
    let resp = api_list(&shared.canonical_root, &shared.config, &headers, query).await;
    shared.emit_access(addr, &Method::GET, &path_label, resp.status());
    resp
}

async fn route_api_upload(
    State(shared): State<Arc<SharedState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    query: Query<UploadQuery>,
    body: Body,
) -> Response {
    let path_label = format!("/upload/{}", query.name);
    let resp = api_upload(&shared.canonical_root, &shared.config, &headers, query, body).await;
    shared.emit_access(addr, &Method::POST, &path_label, resp.status());
    resp
}

async fn route_api_mkdir(
    State(shared): State<Arc<SharedState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    payload: axum::Json<MkdirBody>,
) -> Response {
    let path_label = format!("/mkdir/{}", payload.name);
    let resp = api_mkdir(&shared.canonical_root, &shared.config, &headers, payload).await;
    shared.emit_access(addr, &Method::POST, &path_label, resp.status());
    resp
}

async fn route_api_rename(
    State(shared): State<Arc<SharedState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    payload: axum::Json<RenameBody>,
) -> Response {
    let path_label = format!("/rename/{}", payload.path);
    let resp = api_rename(&shared.canonical_root, &shared.config, &headers, payload).await;
    shared.emit_access(addr, &Method::POST, &path_label, resp.status());
    resp
}

async fn route_api_delete(
    State(shared): State<Arc<SharedState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    payload: axum::Json<DeleteBody>,
) -> Response {
    let path_label = format!("/delete/{}", payload.path);
    let resp = api_delete(&shared.canonical_root, &shared.config, &headers, payload).await;
    shared.emit_access(addr, &Method::POST, &path_label, resp.status());
    resp
}

async fn route_api_zip(
    State(shared): State<Arc<SharedState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    query: Query<PathQuery>,
) -> Response {
    let path_label = format!("/zip/{}", query.path);
    let resp = api_zip(&shared.canonical_root, &shared.config, &headers, query).await;
    shared.emit_access(addr, &Method::GET, &path_label, resp.status());
    resp
}

async fn route_api_qr(
    State(shared): State<Arc<SharedState>>,
    headers: axum::http::HeaderMap,
    query: Query<QrQuery>,
) -> Response {
    api_qr(&shared.config, &headers, query).await
}

async fn route_api_auth(
    State(shared): State<Arc<SharedState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    api_auth_check(&shared.config, &headers).await
}

async fn route_fs_root(
    State(shared): State<Arc<SharedState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
) -> Response {
    dispatch_fs(shared, addr, String::new(), req).await
}

async fn route_fs_path(
    State(shared): State<Arc<SharedState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    axum::extract::Path(raw_path): axum::extract::Path<String>,
    req: Request,
) -> Response {
    dispatch_fs(shared, addr, raw_path, req).await
}

/// Unified HTTP + WebDAV dispatcher for all filesystem paths.
async fn dispatch_fs(
    shared: Arc<SharedState>,
    addr: SocketAddr,
    raw_path: String,
    req: Request,
) -> Response {
    let method = req.method().clone();
    let uri_path = req.uri().path().to_owned();
    let force_download = req
        .uri()
        .query()
        .is_some_and(|q| q.split('&').any(|pair| pair == "download=1" || pair == "download"));
    let headers = req.headers().clone();

    let resp = dispatch_fs_inner(&shared, &raw_path, &method, &headers, force_download, req.into_body()).await;
    shared.emit_access(addr, &method, &uri_path, resp.status());
    resp
}

async fn dispatch_fs_inner(
    shared: &SharedState,
    raw_path: &str,
    method: &Method,
    headers: &axum::http::HeaderMap,
    force_download: bool,
    body: Body,
) -> Response {
    let config = &shared.config;

    if *method == Method::OPTIONS {
        return handle_options(config.webdav_enabled, config.read_only);
    }

    if requires_auth(method, false, config) && !is_authenticated(headers, config) {
        return unauthorized_response();
    }

    let segments = match normalize_rel_path(raw_path) {
        Ok(s) => s,
        Err(PathError::Forbidden) => return StatusCode::FORBIDDEN.into_response(),
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    // Standard HTTP GET / HEAD
    if *method == Method::GET || *method == Method::HEAD {
        if !config.show_hidden && has_hidden_segment(&segments) {
            return StatusCode::NOT_FOUND.into_response();
        }
        let target = match resolve_existing(&shared.canonical_root, &segments) {
            Ok(p) => p,
            Err(PathError::NotFound) => return StatusCode::NOT_FOUND.into_response(),
            Err(_) => return StatusCode::FORBIDDEN.into_response(),
        };
        if target.is_dir() {
            if *method == Method::HEAD {
                return (
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                )
                    .into_response();
            }
            return index_html();
        }
        return serve_file(&target, headers, *method == Method::HEAD, force_download).await;
    }

    // All other methods belong to WebDAV
    if !config.webdav_enabled {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }

    let method_str = method.as_str();
    if method_str == "PROPFIND" {
        return handle_propfind(&shared.canonical_root, config, &segments, headers).await;
    }

    if config.read_only {
        return StatusCode::FORBIDDEN.into_response();
    }

    match method_str {
        "MKCOL" => handle_mkcol(&shared.canonical_root, &segments).await,
        "PUT" => handle_put(&shared.canonical_root, &segments, body).await,
        "DELETE" => handle_delete(&shared.canonical_root, &segments).await,
        "COPY" => handle_copy_or_move(&shared.canonical_root, &segments, headers, false).await,
        "MOVE" => handle_copy_or_move(&shared.canonical_root, &segments, headers, true).await,
        "PROPPATCH" => handle_proppatch(&segments, &shared.canonical_root),
        "LOCK" => handle_lock(&shared.locks, &segments, headers),
        "UNLOCK" => handle_unlock(&shared.locks, headers),
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}
