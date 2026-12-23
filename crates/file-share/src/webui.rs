//! Web UI REST API (`/ __bennu__/api/*`) and embedded SPA page.

use std::path::Path;
use std::time::UNIX_EPOCH;

use axum::body::Body;
use axum::extract::Query;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::auth::{is_authenticated, unauthorized_response};
use crate::config::ShareConfig;
use crate::media::{guess_mime, serve_dir_zip};
use crate::network::qr_svg;
use crate::path::{
    encode_href, has_hidden_segment, join_rel_path, normalize_rel_path, resolve_existing,
    resolve_target, validate_entry_name, PathError,
};
use crate::webdav::stream_body_to_file;

const WEBUI_HTML: &str = include_str!("webui.html");

pub(crate) fn index_html() -> Response {
    Html(WEBUI_HTML).into_response()
}

#[derive(Deserialize)]
pub(crate) struct PathQuery {
    #[serde(default)]
    pub(crate) path: String,
}

#[derive(Deserialize)]
pub(crate) struct UploadQuery {
    #[serde(default)]
    pub(crate) path: String,
    pub(crate) name: String,
}

#[derive(Deserialize)]
pub(crate) struct QrQuery {
    pub(crate) url: String,
}

#[derive(Deserialize)]
pub(crate) struct MkdirBody {
    #[serde(default)]
    pub(crate) path: String,
    pub(crate) name: String,
}

#[derive(Deserialize)]
pub(crate) struct RenameBody {
    pub(crate) path: String,
    pub(crate) new_name: String,
}

#[derive(Deserialize)]
pub(crate) struct DeleteBody {
    pub(crate) path: String,
}

#[derive(Serialize)]
struct ListingResponse {
    root_name: String,
    path: String,
    breadcrumbs: Vec<Breadcrumb>,
    entries: Vec<FileEntry>,
    read_only: bool,
    webdav_enabled: bool,
    auth_configured: bool,
    authenticated: bool,
}

#[derive(Serialize)]
struct Breadcrumb {
    name: String,
    path: String,
}

#[derive(Serialize)]
struct FileEntry {
    name: String,
    path: String,
    href: String,
    is_dir: bool,
    size: u64,
    modified: Option<i64>,
    mime: String,
    preview_kind: &'static str,
}

#[derive(Serialize)]
struct ApiError {
    error: String,
}

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(ApiError { error: msg.into() })).into_response()
}

pub(crate) async fn api_list(
    canonical_root: &Path,
    config: &ShareConfig,
    headers: &HeaderMap,
    Query(query): Query<PathQuery>,
) -> Response {
    if config.webui_auth && !is_authenticated(headers, config) {
        return unauthorized_response();
    }
    let segments = match normalize_rel_path(&query.path) {
        Ok(s) => s,
        Err(PathError::Forbidden) => return json_error(StatusCode::FORBIDDEN, "Forbidden path"),
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid path"),
    };
    if !config.show_hidden && has_hidden_segment(&segments) {
        return json_error(StatusCode::NOT_FOUND, "Directory not found");
    }
    let target = match resolve_existing(canonical_root, &segments) {
        Ok(p) if p.is_dir() => p,
        Ok(_) => return json_error(StatusCode::BAD_REQUEST, "Path is not a directory"),
        Err(PathError::NotFound) => return json_error(StatusCode::NOT_FOUND, "Directory not found"),
        Err(_) => return json_error(StatusCode::FORBIDDEN, "Forbidden path"),
    };

    let mut entries = Vec::new();
    let mut rd = match tokio::fs::read_dir(&target).await {
        Ok(rd) => rd,
        Err(_) => return json_error(StatusCode::FORBIDDEN, "Cannot read directory"),
    };

    while let Ok(Some(entry)) = rd.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        if !config.show_hidden && name.starts_with('.') {
            continue;
        }
        let child_path = entry.path();
        let Ok(canonical) = std::fs::canonicalize(&child_path) else {
            continue;
        };
        if !canonical.starts_with(canonical_root) {
            continue;
        }
        let Ok(meta) = tokio::fs::metadata(&canonical).await else {
            continue;
        };
        let is_dir = meta.is_dir();
        let mut child_segments = segments.clone();
        child_segments.push(name.clone());
        let rel = join_rel_path(&child_segments);
        let href = encode_href(&child_segments, is_dir);
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        let mime = if is_dir {
            "inode/directory".to_owned()
        } else {
            guess_mime(&canonical)
        };
        let preview_kind = if is_dir {
            "dir"
        } else {
            classify_preview(&canonical, &mime)
        };
        entries.push(FileEntry {
            name,
            path: rel,
            href,
            is_dir,
            size: if is_dir { 0 } else { meta.len() },
            modified,
            mime,
            preview_kind,
        });
    }

    // Default sort: directories first, then case-insensitive name
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    let root_name = canonical_root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("Root")
        .to_owned();

    let mut breadcrumbs = vec![Breadcrumb {
        name: root_name.clone(),
        path: String::new(),
    }];
    let mut acc = Vec::new();
    for seg in &segments {
        acc.push(seg.clone());
        breadcrumbs.push(Breadcrumb {
            name: seg.clone(),
            path: join_rel_path(&acc),
        });
    }

    Json(ListingResponse {
        root_name,
        path: join_rel_path(&segments),
        breadcrumbs,
        entries,
        read_only: config.read_only,
        webdav_enabled: config.webdav_enabled,
        auth_configured: config.credentials().is_some(),
        authenticated: is_authenticated(headers, config),
    })
    .into_response()
}

pub(crate) async fn api_upload(
    canonical_root: &Path,
    config: &ShareConfig,
    headers: &HeaderMap,
    Query(query): Query<UploadQuery>,
    body: Body,
) -> Response {
    if config.read_only {
        return json_error(StatusCode::FORBIDDEN, "Server is in read-only mode");
    }
    if !is_authenticated(headers, config) {
        return unauthorized_response();
    }
    let name = match validate_entry_name(&query.name) {
        Ok(n) => n.to_owned(),
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid file name"),
    };
    let mut segments = match normalize_rel_path(&query.path) {
        Ok(s) => s,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid target path"),
    };
    let parent_dir = match resolve_existing(canonical_root, &segments) {
        Ok(p) if p.is_dir() => p,
        Ok(_) => return json_error(StatusCode::BAD_REQUEST, "Target is not a directory"),
        Err(PathError::NotFound) => return json_error(StatusCode::NOT_FOUND, "Directory not found"),
        Err(_) => return json_error(StatusCode::FORBIDDEN, "Forbidden path"),
    };
    let _ = parent_dir;
    segments.push(name);
    let target = match resolve_target(canonical_root, &segments) {
        Ok(p) => p,
        Err(_) => return json_error(StatusCode::FORBIDDEN, "Forbidden target path"),
    };
    if target.is_dir() {
        return json_error(StatusCode::CONFLICT, "A folder with that name already exists");
    }
    match stream_body_to_file(&target, body).await {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(crate) async fn api_mkdir(
    canonical_root: &Path,
    config: &ShareConfig,
    headers: &HeaderMap,
    Json(payload): Json<MkdirBody>,
) -> Response {
    if config.read_only {
        return json_error(StatusCode::FORBIDDEN, "Server is in read-only mode");
    }
    if !is_authenticated(headers, config) {
        return unauthorized_response();
    }
    let name = match validate_entry_name(&payload.name) {
        Ok(n) => n.to_owned(),
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid folder name"),
    };
    let mut segments = match normalize_rel_path(&payload.path) {
        Ok(s) => s,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid path"),
    };
    if !matches!(resolve_existing(canonical_root, &segments), Ok(p) if p.is_dir()) {
        return json_error(StatusCode::NOT_FOUND, "Parent directory not found");
    }
    segments.push(name);
    let target = match resolve_target(canonical_root, &segments) {
        Ok(p) => p,
        Err(_) => return json_error(StatusCode::FORBIDDEN, "Forbidden path"),
    };
    if target.exists() {
        return json_error(StatusCode::CONFLICT, "Already exists");
    }
    match tokio::fs::create_dir(&target).await {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(crate) async fn api_rename(
    canonical_root: &Path,
    config: &ShareConfig,
    headers: &HeaderMap,
    Json(payload): Json<RenameBody>,
) -> Response {
    if config.read_only {
        return json_error(StatusCode::FORBIDDEN, "Server is in read-only mode");
    }
    if !is_authenticated(headers, config) {
        return unauthorized_response();
    }
    let new_name = match validate_entry_name(&payload.new_name) {
        Ok(n) => n.to_owned(),
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid new name"),
    };
    let segments = match normalize_rel_path(&payload.path) {
        Ok(s) if !s.is_empty() => s,
        _ => return json_error(StatusCode::BAD_REQUEST, "Invalid source path"),
    };
    let src = match resolve_existing(canonical_root, &segments) {
        Ok(p) => p,
        Err(PathError::NotFound) => return json_error(StatusCode::NOT_FOUND, "Item not found"),
        Err(_) => return json_error(StatusCode::FORBIDDEN, "Forbidden path"),
    };
    let mut dst_segments = segments[..segments.len() - 1].to_vec();
    dst_segments.push(new_name);
    let dst = match resolve_target(canonical_root, &dst_segments) {
        Ok(p) => p,
        Err(_) => return json_error(StatusCode::FORBIDDEN, "Forbidden destination"),
    };
    if dst.exists() {
        return json_error(StatusCode::CONFLICT, "An item with that name already exists");
    }
    match tokio::fs::rename(&src, &dst).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(crate) async fn api_delete(
    canonical_root: &Path,
    config: &ShareConfig,
    headers: &HeaderMap,
    Json(payload): Json<DeleteBody>,
) -> Response {
    if config.read_only {
        return json_error(StatusCode::FORBIDDEN, "Server is in read-only mode");
    }
    if !is_authenticated(headers, config) {
        return unauthorized_response();
    }
    let segments = match normalize_rel_path(&payload.path) {
        Ok(s) if !s.is_empty() => s,
        _ => return json_error(StatusCode::BAD_REQUEST, "Invalid path"),
    };
    let target = match resolve_existing(canonical_root, &segments) {
        Ok(p) => p,
        Err(PathError::NotFound) => return json_error(StatusCode::NOT_FOUND, "Item not found"),
        Err(_) => return json_error(StatusCode::FORBIDDEN, "Forbidden path"),
    };
    if target == canonical_root {
        return json_error(StatusCode::FORBIDDEN, "Cannot delete root folder");
    }
    let res = if target.is_dir() {
        tokio::fs::remove_dir_all(&target).await
    } else {
        tokio::fs::remove_file(&target).await
    };
    match res {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

pub(crate) async fn api_zip(
    canonical_root: &Path,
    config: &ShareConfig,
    headers: &HeaderMap,
    Query(query): Query<PathQuery>,
) -> Response {
    if config.webui_auth && !is_authenticated(headers, config) {
        return unauthorized_response();
    }
    let segments = match normalize_rel_path(&query.path) {
        Ok(s) => s,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    if !config.show_hidden && has_hidden_segment(&segments) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let target = match resolve_existing(canonical_root, &segments) {
        Ok(p) if p.is_dir() => p,
        Ok(_) => return StatusCode::BAD_REQUEST.into_response(),
        Err(PathError::NotFound) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::FORBIDDEN.into_response(),
    };
    let base = segments
        .last()
        .cloned()
        .or_else(|| {
            canonical_root
                .file_name()
                .and_then(|n| n.to_str())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "share".to_owned());
    let zip_name = format!("{base}.zip");
    serve_dir_zip(&target, canonical_root, &zip_name, config.show_hidden).await
}

pub(crate) async fn api_qr(
    config: &ShareConfig,
    headers: &HeaderMap,
    Query(query): Query<QrQuery>,
) -> Response {
    if config.webui_auth && !is_authenticated(headers, config) {
        return unauthorized_response();
    }
    if query.url.is_empty() || query.url.len() > 2048 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match qr_svg(&query.url) {
        Some(svg) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "image/svg+xml; charset=utf-8")],
            svg,
        )
            .into_response(),
        None => StatusCode::BAD_REQUEST.into_response(),
    }
}

pub(crate) async fn api_auth_check(config: &ShareConfig, headers: &HeaderMap) -> Response {
    if !is_authenticated(headers, config) {
        return unauthorized_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

fn classify_preview(path: &Path, mime: &str) -> &'static str {
    if mime.starts_with("image/") {
        return "image";
    }
    if mime.starts_with("video/") {
        return "video";
    }
    if mime.starts_with("audio/") {
        return "audio";
    }
    if mime == "application/pdf" {
        return "pdf";
    }
    if mime.starts_with("text/")
        || mime.contains("json")
        || mime.contains("xml")
        || mime.contains("javascript")
    {
        return "text";
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        ext.as_str(),
        "txt"
            | "md"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
            | "rs"
            | "py"
            | "js"
            | "ts"
            | "html"
            | "css"
            | "sh"
            | "csv"
            | "log"
            | "xml"
            | "ini"
            | "conf"
    ) {
        return "text";
    }
    "none"
}
