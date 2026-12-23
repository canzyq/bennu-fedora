//! Static file streaming with HTTP Range support (206 Partial Content), ETag / 304,
//! and streaming ZIP directory downloads.

use std::path::Path;
use std::time::UNIX_EPOCH;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

const DUPLEX_BUFFER: usize = 64 * 1024;
const COPY_CHUNK_BYTES: usize = 64 * 1024;

/// Serve a local file with full `Accept-Ranges`, `Range` (`206` / `416`), `ETag` (`304`),
/// `Last-Modified`, MIME type detection, optional `HEAD`, and optional `download` attachment disposition.
pub(crate) async fn serve_file(
    path: &Path,
    headers: &HeaderMap,
    head_only: bool,
    force_download: bool,
) -> Response {
    let meta = match tokio::fs::metadata(path).await {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };

    let len = meta.len();
    let modified = meta.modified().ok();
    let etag = compute_etag(len, modified);
    let mime = guess_mime(path);

    if let Some(if_none_match) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    {
        if if_none_match.trim() == etag || if_none_match.trim() == "*" {
            let mut resp = StatusCode::NOT_MODIFIED.into_response();
            insert_common_headers(resp.headers_mut(), &etag, modified, &mime, path, force_download);
            return resp;
        }
    }

    // Handle HTTP Range header (crucial for video/audio seeking and resumable downloads)
    if let Some(range_header) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some(parsed) = parse_single_range(range_header, len) {
            let (start, end) = match parsed {
                Ok(bounds) => bounds,
                Err(()) => {
                    let mut resp = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                    if let Ok(val) = HeaderValue::from_str(&format!("bytes */{len}")) {
                        resp.headers_mut().insert(header::CONTENT_RANGE, val);
                    }
                    return resp;
                }
            };
            let chunk_len = end - start + 1;
            let body = if head_only {
                Body::empty()
            } else {
                let mut file = match tokio::fs::File::open(path).await {
                    Ok(file) => file,
                    Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                };
                if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
                let limited = file.take(chunk_len);
                Body::from_stream(ReaderStream::with_capacity(limited, COPY_CHUNK_BYTES))
            };
            let mut resp = Response::new(body);
            *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
            insert_common_headers(resp.headers_mut(), &etag, modified, &mime, path, force_download);
            if let Ok(val) = HeaderValue::from_str(&format!("bytes {start}-{end}/{len}")) {
                resp.headers_mut().insert(header::CONTENT_RANGE, val);
            }
            if let Ok(val) = HeaderValue::from_str(&chunk_len.to_string()) {
                resp.headers_mut().insert(header::CONTENT_LENGTH, val);
            }
            return resp;
        }
    }

    let body = if head_only {
        Body::empty()
    } else {
        let file = match tokio::fs::File::open(path).await {
            Ok(file) => file,
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
        Body::from_stream(ReaderStream::with_capacity(file, COPY_CHUNK_BYTES))
    };

    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    insert_common_headers(resp.headers_mut(), &etag, modified, &mime, path, force_download);
    if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, val);
    }
    resp
}

fn insert_common_headers(
    headers: &mut HeaderMap,
    etag: &str,
    modified: Option<std::time::SystemTime>,
    mime: &str,
    path: &Path,
    force_download: bool,
) {
    if let Ok(val) = HeaderValue::from_str(mime) {
        headers.insert(header::CONTENT_TYPE, val);
    }
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(val) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, val);
    }
    if let Some(time) = modified {
        if let Ok(val) = HeaderValue::from_str(&httpdate::fmt_http_date(time)) {
            headers.insert(header::LAST_MODIFIED, val);
        }
    }
    if force_download {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download");
        headers.insert(header::CONTENT_DISPOSITION, content_disposition(name));
    }
}

pub(crate) fn compute_etag(len: u64, modified: Option<std::time::SystemTime>) -> String {
    let secs = modified
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    format!("\"{len:x}-{:x}-{:x}\"", secs.0, secs.1)
}

pub(crate) fn guess_mime(path: &Path) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "md" | "markdown" => return "text/markdown; charset=utf-8".to_owned(),
        "rs" | "toml" | "yaml" | "yml" | "ini" | "conf" | "sh" | "bash" | "zsh" | "py" | "go"
        | "c" | "h" | "cpp" | "hpp" | "java" | "kt" | "ts" | "tsx" | "jsx" | "vue" | "sql"
        | "nix" | "log" | "env" | "gitignore" | "dockerfile" => {
            return "text/plain; charset=utf-8".to_owned();
        }
        "mkv" => return "video/x-matroska".to_owned(),
        "webm" => return "video/webm".to_owned(),
        "mp4" | "m4v" => return "video/mp4".to_owned(),
        "flac" => return "audio/flac".to_owned(),
        "ogg" | "opus" => return "audio/ogg".to_owned(),
        "webp" => return "image/webp".to_owned(),
        "avif" => return "image/avif".to_owned(),
        _ => {}
    }
    let guessed = mime_guess::from_path(path).first_or_octet_stream();
    if guessed.type_() == "text" {
        format!("{guessed}; charset=utf-8")
    } else {
        guessed.to_string()
    }
}

/// Parse a single HTTP byte range (`bytes=start-end`, `bytes=start-`, `bytes=-suffix`).
/// Returns `None` if header is not a `bytes=` range or has multiple comma-separated ranges
/// (caller falls back to 200 full response), `Some(Err(()))` if unsatisfiable (`416`),
/// or `Some(Ok((start, end_inclusive)))`.
pub(crate) fn parse_single_range(header: &str, total_len: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start_str, end_str) = spec.split_once('-')?;
    let start_str = start_str.trim();
    let end_str = end_str.trim();

    if total_len == 0 {
        return Some(Err(()));
    }

    if start_str.is_empty() {
        // Suffix range: bytes=-N
        let suffix: u64 = end_str.parse().ok()?;
        if suffix == 0 {
            return Some(Err(()));
        }
        let start = total_len.saturating_sub(suffix);
        return Some(Ok((start, total_len - 1)));
    }

    let start: u64 = start_str.parse().ok()?;
    if start >= total_len {
        return Some(Err(()));
    }
    if end_str.is_empty() {
        return Some(Ok((start, total_len - 1)));
    }
    let end: u64 = end_str.parse().ok()?;
    if end < start {
        return Some(Err(()));
    }
    Some(Ok((start, end.min(total_len - 1))))
}

/// Stream a directory as a ZIP archive without writing a temporary file to disk.
pub(crate) async fn serve_dir_zip(
    dir: &Path,
    canonical_root: &Path,
    zip_name: &str,
    show_hidden: bool,
) -> Response {
    let (tx, rx) = tokio::io::duplex(DUPLEX_BUFFER);
    let dir = dir.to_path_buf();
    let canonical_root = canonical_root.to_path_buf();

    tokio::spawn(async move {
        let mut tx = tx;
        if let Err(error) = write_dir_zip(&mut tx, &dir, &canonical_root, show_hidden).await {
            if error.kind() != std::io::ErrorKind::BrokenPipe {
                tracing::warn!(%error, "file-share zip stream error");
            }
        }
        let _ = tx.shutdown().await;
    });

    let body = Body::from_stream(ReaderStream::new(rx));
    let mut response = Response::new(body);
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, content_disposition(zip_name));
    response
}

async fn write_dir_zip(
    sink: &mut tokio::io::DuplexStream,
    dir: &Path,
    canonical_root: &Path,
    show_hidden: bool,
) -> std::io::Result<()> {
    use futures_util::AsyncWriteExt as _;

    let zip_err = |error: async_zip::error::ZipError| std::io::Error::other(error);
    let mut writer = async_zip::tokio::write::ZipFileWriter::with_tokio(sink);
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    let mut buf = vec![0u8; COPY_CHUNK_BYTES];

    while let Some((current, rel)) = stack.pop() {
        let mut entries = match tokio::fs::read_dir(&current).await {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let file_name = entry.file_name().to_string_lossy().to_string();
            if !show_hidden && file_name.starts_with('.') {
                continue;
            }
            let entry_path = entry.path();
            let Ok(canonical) = std::fs::canonicalize(&entry_path) else {
                continue;
            };
            if !canonical.starts_with(canonical_root) {
                continue;
            }
            let Ok(meta) = tokio::fs::metadata(&canonical).await else {
                continue;
            };
            let zip_rel = if rel.is_empty() {
                file_name
            } else {
                format!("{rel}/{file_name}")
            };
            if meta.is_dir() {
                stack.push((canonical, zip_rel));
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let builder = async_zip::ZipEntryBuilder::new(
                zip_rel.into(),
                async_zip::Compression::Deflate,
            );
            let mut entry_writer = writer.write_entry_stream(builder).await.map_err(zip_err)?;
            let mut file = tokio::fs::File::open(&canonical).await?;
            loop {
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                entry_writer.write_all(&buf[..n]).await?;
            }
            entry_writer.close().await.map_err(zip_err)?;
        }
    }

    writer.close().await.map_err(zip_err)?;
    Ok(())
}

pub(crate) fn content_disposition(name: &str) -> HeaderValue {
    let mut encoded = String::from("attachment; filename*=UTF-8''");
    for byte in name.as_bytes() {
        let c = *byte as char;
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '~') {
            encoded.push(c);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    HeaderValue::from_str(&encoded).unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}
