//! Full RFC 4918 WebDAV server handler:
//! OPTIONS, PROPFIND (Depth 0/1), PROPPATCH, MKCOL, PUT, DELETE, COPY, MOVE, LOCK, UNLOCK.
//!
//! Designed for compatibility with macOS Finder, Windows Explorer, Linux GVfs/Nautilus/Dolphin,
//! rclone, and mobile WebDAV clients.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use parking_lot::Mutex;
use tokio::io::AsyncWriteExt;

use crate::config::ShareConfig;
use crate::media::{compute_etag, guess_mime};
use crate::path::{
    encode_href, has_hidden_segment, normalize_rel_path, resolve_existing, resolve_target,
    PathError,
};

const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone)]
struct LockEntry {
    token: String,
    path: String,
    owner: String,
    expires_at: Instant,
}

/// Simple in-memory WebDAV lock store (RFC 4918 Class 2 compliance for Finder/Explorer).
#[derive(Default)]
pub(crate) struct LockStore {
    locks: Mutex<HashMap<String, LockEntry>>,
}

impl LockStore {
    fn purge_expired(map: &mut HashMap<String, LockEntry>) {
        let now = Instant::now();
        map.retain(|_, lock| lock.expires_at > now);
    }

    pub(crate) fn acquire(&self, path: &str, owner: String) -> String {
        let mut map = self.locks.lock();
        Self::purge_expired(&mut map);
        let token = format!("urn:uuid:{}", random_uuid_v4());
        map.insert(
            token.clone(),
            LockEntry {
                token: token.clone(),
                path: path.to_owned(),
                owner,
                expires_at: Instant::now() + DEFAULT_LOCK_TIMEOUT,
            },
        );
        token
    }

    fn refresh(&self, token: &str) -> Option<LockEntry> {
        let mut map = self.locks.lock();
        Self::purge_expired(&mut map);
        if let Some(entry) = map.get_mut(token) {
            entry.expires_at = Instant::now() + DEFAULT_LOCK_TIMEOUT;
            return Some(entry.clone());
        }
        None
    }

    pub(crate) fn release(&self, token: &str) -> bool {
        let mut map = self.locks.lock();
        Self::purge_expired(&mut map);
        map.remove(token).is_some()
    }
}

pub(crate) fn handle_options(webdav_enabled: bool, read_only: bool) -> Response {
    let allow = if !webdav_enabled {
        "OPTIONS, GET, HEAD"
    } else if read_only {
        "OPTIONS, GET, HEAD, PROPFIND"
    } else {
        "OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK"
    };
    let mut resp = StatusCode::OK.into_response();
    resp.headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static(allow));
    if webdav_enabled {
        resp.headers_mut()
            .insert("DAV", HeaderValue::from_static("1, 2"));
        resp.headers_mut()
            .insert("MS-Author-Via", HeaderValue::from_static("DAV"));
    }
    resp
}

pub(crate) async fn handle_propfind(
    canonical_root: &Path,
    config: &ShareConfig,
    segments: &[String],
    headers: &HeaderMap,
) -> Response {
    if !config.show_hidden && has_hidden_segment(segments) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let target = match resolve_existing(canonical_root, segments) {
        Ok(path) => path,
        Err(PathError::NotFound) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::FORBIDDEN.into_response(),
    };
    let meta = match tokio::fs::metadata(&target).await {
        Ok(m) => m,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let depth = headers
        .get("depth")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("1");

    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:multistatus xmlns:d=\"DAV:\">\n",
    );
    append_propfind_response(&mut xml, segments, &target, &meta);

    if meta.is_dir() && depth != "0" {
        if let Ok(mut entries) = tokio::fs::read_dir(&target).await {
            let mut children = Vec::new();
            while let Ok(Some(entry)) = entries.next_entry().await {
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
                if let Ok(child_meta) = tokio::fs::metadata(&canonical).await {
                    children.push((name, canonical, child_meta));
                }
            }
            children.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
            for (name, child_path, child_meta) in children {
                let mut child_segments = segments.to_vec();
                child_segments.push(name);
                append_propfind_response(&mut xml, &child_segments, &child_path, &child_meta);
            }
        }
    }

    xml.push_str("</d:multistatus>\n");
    (
        StatusCode::MULTI_STATUS,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        xml,
    )
        .into_response()
}

fn append_propfind_response(
    xml: &mut String,
    segments: &[String],
    path: &Path,
    meta: &std::fs::Metadata,
) {
    let is_dir = meta.is_dir();
    let href = encode_href(segments, is_dir);
    let display_name = segments
        .last()
        .cloned()
        .unwrap_or_else(|| "/".to_owned());
    let modified = meta.modified().ok();
    let last_modified = modified
        .map(httpdate::fmt_http_date)
        .unwrap_or_default();
    let creation_date = meta
        .created()
        .ok()
        .or(modified)
        .map(|t| {
            let dt: chrono::DateTime<chrono::Utc> = t.into();
            dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        })
        .unwrap_or_default();
    let etag = compute_etag(meta.len(), modified);

    xml.push_str("  <d:response>\n");
    xml.push_str(&format!("    <d:href>{}</d:href>\n", xml_escape(&href)));
    xml.push_str("    <d:propstat>\n      <d:prop>\n");
    xml.push_str(&format!(
        "        <d:displayname>{}</d:displayname>\n",
        xml_escape(&display_name)
    ));
    if is_dir {
        xml.push_str("        <d:resourcetype><d:collection/></d:resourcetype>\n");
    } else {
        xml.push_str("        <d:resourcetype/>\n");
        xml.push_str(&format!(
            "        <d:getcontentlength>{}</d:getcontentlength>\n",
            meta.len()
        ));
        xml.push_str(&format!(
            "        <d:getcontenttype>{}</d:getcontenttype>\n",
            xml_escape(&guess_mime(path))
        ));
    }
    if !last_modified.is_empty() {
        xml.push_str(&format!(
            "        <d:getlastmodified>{}</d:getlastmodified>\n",
            xml_escape(&last_modified)
        ));
    }
    if !creation_date.is_empty() {
        xml.push_str(&format!(
            "        <d:creationdate>{}</d:creationdate>\n",
            xml_escape(&creation_date)
        ));
    }
    xml.push_str(&format!(
        "        <d:getetag>{}</d:getetag>\n",
        xml_escape(&etag)
    ));
    xml.push_str(
        "        <d:supportedlock>\
         <d:lockentry><d:lockscope><d:exclusive/></d:lockscope>\
         <d:locktype><d:write/></d:locktype></d:lockentry>\
         </d:supportedlock>\n",
    );
    xml.push_str("      </d:prop>\n      <d:status>HTTP/1.1 200 OK</d:status>\n    </d:propstat>\n  </d:response>\n");
}

pub(crate) async fn handle_mkcol(canonical_root: &Path, segments: &[String]) -> Response {
    if segments.is_empty() {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let target = match resolve_target(canonical_root, segments) {
        Ok(p) => p,
        Err(_) => return StatusCode::FORBIDDEN.into_response(),
    };
    if target.exists() {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let Some(parent) = target.parent() else {
        return StatusCode::CONFLICT.into_response();
    };
    if !parent.is_dir() {
        return StatusCode::CONFLICT.into_response();
    }
    match tokio::fs::create_dir(&target).await {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub(crate) async fn handle_put(
    canonical_root: &Path,
    segments: &[String],
    body: Body,
) -> Response {
    if segments.is_empty() {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let target = match resolve_target(canonical_root, segments) {
        Ok(p) => p,
        Err(_) => return StatusCode::FORBIDDEN.into_response(),
    };
    if target.is_dir() {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let Some(parent) = target.parent() else {
        return StatusCode::CONFLICT.into_response();
    };
    if !parent.is_dir() {
        return StatusCode::CONFLICT.into_response();
    }
    let existed = target.exists();

    match stream_body_to_file(&target, body).await {
        Ok(()) => {
            if existed {
                StatusCode::NO_CONTENT.into_response()
            } else {
                StatusCode::CREATED.into_response()
            }
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// Stream an HTTP request body safely to a temp file in the same parent directory and rename atomically.
pub(crate) async fn stream_body_to_file(target: &Path, body: Body) -> std::io::Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent"))?;
    let tmp_name = format!(".bennu-upload-{}.tmp", random_uuid_v4());
    let tmp_path = parent.join(tmp_name);

    let mut file = tokio::fs::File::create(&tmp_path).await?;
    let mut stream = body.into_data_stream();
    let write_res: std::io::Result<()> = async {
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(std::io::Error::other)?;
            file.write_all(&bytes).await?;
        }
        file.flush().await?;
        Ok(())
    }
    .await;

    if let Err(err) = write_res {
        drop(file);
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    drop(file);
    if let Err(err) = tokio::fs::rename(&tmp_path, target).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(err);
    }
    Ok(())
}

pub(crate) async fn handle_delete(canonical_root: &Path, segments: &[String]) -> Response {
    if segments.is_empty() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let target = match resolve_existing(canonical_root, segments) {
        Ok(p) => p,
        Err(PathError::NotFound) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::FORBIDDEN.into_response(),
    };
    if target == canonical_root {
        return StatusCode::FORBIDDEN.into_response();
    }
    let res = if target.is_dir() {
        tokio::fs::remove_dir_all(&target).await
    } else {
        tokio::fs::remove_file(&target).await
    };
    match res {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub(crate) async fn handle_copy_or_move(
    canonical_root: &Path,
    segments: &[String],
    headers: &HeaderMap,
    is_move: bool,
) -> Response {
    if segments.is_empty() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let src = match resolve_existing(canonical_root, segments) {
        Ok(p) => p,
        Err(PathError::NotFound) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::FORBIDDEN.into_response(),
    };
    let Some(dest_header) = headers
        .get("destination")
        .and_then(|v| v.to_str().ok())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let dest_rel = extract_destination_path(dest_header);
    let dest_segments = match normalize_rel_path(dest_rel) {
        Ok(s) if !s.is_empty() => s,
        _ => return StatusCode::FORBIDDEN.into_response(),
    };
    let dst = match resolve_target(canonical_root, &dest_segments) {
        Ok(p) => p,
        Err(_) => return StatusCode::FORBIDDEN.into_response(),
    };
    if src == dst {
        return StatusCode::FORBIDDEN.into_response();
    }
    if dst.starts_with(&src) && src.is_dir() {
        return StatusCode::CONFLICT.into_response();
    }
    let Some(dst_parent) = dst.parent() else {
        return StatusCode::CONFLICT.into_response();
    };
    if !dst_parent.is_dir() {
        return StatusCode::CONFLICT.into_response();
    }

    let overwrite = headers
        .get("overwrite")
        .and_then(|v| v.to_str().ok())
        .map(|v| !v.eq_ignore_ascii_case("F"))
        .unwrap_or(true);

    let existed = dst.exists();
    if existed {
        if !overwrite {
            return StatusCode::PRECONDITION_FAILED.into_response();
        }
        let rm = if dst.is_dir() {
            tokio::fs::remove_dir_all(&dst).await
        } else {
            tokio::fs::remove_file(&dst).await
        };
        if rm.is_err() {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    let result = if is_move {
        match tokio::fs::rename(&src, &dst).await {
            Ok(()) => Ok(()),
            Err(_) => {
                // Cross-filesystem fallback
                copy_recursive(src.clone(), dst.clone()).await.and_then(|()| {
                    if src.is_dir() {
                        std::fs::remove_dir_all(&src)
                    } else {
                        std::fs::remove_file(&src)
                    }
                })
            }
        }
    } else {
        copy_recursive(src, dst).await
    };

    match result {
        Ok(()) => {
            if existed {
                StatusCode::NO_CONTENT.into_response()
            } else {
                StatusCode::CREATED.into_response()
            }
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn copy_recursive(src: PathBuf, dst: PathBuf) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || copy_recursive_sync(&src, &dst))
        .await
        .map_err(std::io::Error::other)?
}

fn copy_recursive_sync(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = std::fs::metadata(src)?;
    if meta.is_file() {
        std::fs::copy(src, dst)?;
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive_sync(&entry.path(), &dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}

pub(crate) fn handle_proppatch(segments: &[String], canonical_root: &Path) -> Response {
    let is_dir = resolve_existing(canonical_root, segments)
        .map(|p| p.is_dir())
        .unwrap_or(false);
    let href = encode_href(segments, is_dir);
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <d:multistatus xmlns:d=\"DAV:\">\n\
           <d:response>\n\
             <d:href>{}</d:href>\n\
             <d:propstat>\n\
               <d:prop/>\n\
               <d:status>HTTP/1.1 200 OK</d:status>\n\
             </d:propstat>\n\
           </d:response>\n\
         </d:multistatus>\n",
        xml_escape(&href)
    );
    (
        StatusCode::MULTI_STATUS,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        xml,
    )
        .into_response()
}

pub(crate) fn handle_lock(
    locks: &Arc<LockStore>,
    segments: &[String],
    headers: &HeaderMap,
) -> Response {
    let path = encode_href(segments, false);
    // Check if refreshing an existing lock via `If: (<opaquelocktoken:...>)`
    if let Some(if_hdr) = headers.get("if").and_then(|v| v.to_str().ok()) {
        if let Some(token) = extract_lock_token(if_hdr) {
            if let Some(entry) = locks.refresh(token) {
                return lock_xml_response(&entry.token, &entry.path, &entry.owner);
            }
        }
    }
    let owner = "bennu-webdav".to_owned();
    let token = locks.acquire(&path, owner.clone());
    lock_xml_response(&token, &path, &owner)
}

pub(crate) fn handle_unlock(locks: &Arc<LockStore>, headers: &HeaderMap) -> Response {
    let Some(token_hdr) = headers.get("lock-token").and_then(|v| v.to_str().ok()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let token = extract_lock_token(token_hdr).unwrap_or(token_hdr.trim());
    locks.release(token);
    StatusCode::NO_CONTENT.into_response()
}

fn lock_xml_response(token: &str, path: &str, owner: &str) -> Response {
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <d:prop xmlns:d=\"DAV:\">\n\
           <d:lockdiscovery>\n\
             <d:activelock>\n\
               <d:locktype><d:write/></d:locktype>\n\
               <d:lockscope><d:exclusive/></d:lockscope>\n\
               <d:depth>infinity</d:depth>\n\
               <d:owner>{}</d:owner>\n\
               <d:timeout>Second-3600</d:timeout>\n\
               <d:locktoken><d:href>{}</d:href></d:locktoken>\n\
               <d:lockroot><d:href>{}</d:href></d:lockroot>\n\
             </d:activelock>\n\
           </d:lockdiscovery>\n\
         </d:prop>\n",
        xml_escape(owner),
        xml_escape(token),
        xml_escape(path)
    );
    let mut resp = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        xml,
    )
        .into_response();
    if let Ok(val) = HeaderValue::from_str(&format!("<{token}>")) {
        resp.headers_mut().insert("Lock-Token", val);
    }
    resp
}

fn extract_lock_token(value: &str) -> Option<&str> {
    let start = value.find('<')? + 1;
    let end = value[start..].find('>')? + start;
    Some(&value[start..end])
}

fn extract_destination_path(dest: &str) -> &str {
    let trimmed = dest.trim();
    if let Some(after_scheme) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    {
        match after_scheme.find('/') {
            Some(idx) => &after_scheme[idx..],
            None => "/",
        }
    } else {
        trimmed
    }
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn random_uuid_v4() -> String {
    let bytes: [u8; 16] = rand::random();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6] & 0x0f, bytes[7],
        (bytes[8] & 0x3f) | 0x80, bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}
