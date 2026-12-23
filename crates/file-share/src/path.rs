//! Secure path resolution preventing directory traversal and symlink escapes.

use std::path::{Component, Path, PathBuf};

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

/// Characters safe in URL path segments (RFC 3986 pchar minus '/' so each segment is encoded cleanly).
const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Error returned when a client-supplied path is invalid or escapes the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathError {
    Invalid,
    Forbidden,
    NotFound,
}

/// Normalize a client-supplied relative URL path (e.g. `"/docs/a%20b.txt"` or `"docs/sub"`).
/// Rejects NUL bytes, backslashes, `..` traversal, and Windows drive prefixes.
pub(crate) fn normalize_rel_path(raw: &str) -> Result<Vec<String>, PathError> {
    let decoded = percent_decode_str(raw)
        .decode_utf8()
        .map_err(|_| PathError::Invalid)?;
    if decoded.contains('\0') || decoded.contains('\\') {
        return Err(PathError::Invalid);
    }
    let mut segments = Vec::new();
    for part in decoded.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(PathError::Forbidden);
        }
        segments.push(part.to_owned());
    }
    Ok(segments)
}

/// Validate a single file or folder name (for mkdir, upload, rename).
pub(crate) fn validate_entry_name(name: &str) -> Result<&str, PathError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(PathError::Invalid);
    }
    Ok(trimmed)
}

/// Whether any component in the relative path starts with `.`.
pub(crate) fn has_hidden_segment(segments: &[String]) -> bool {
    segments.iter().any(|segment| segment.starts_with('.'))
}

/// Resolve an existing path strictly inside `canonical_root`.
/// Symlinks pointing outside `canonical_root` are rejected with `PathError::Forbidden`.
pub(crate) fn resolve_existing(
    canonical_root: &Path,
    segments: &[String],
) -> Result<PathBuf, PathError> {
    let mut candidate = canonical_root.to_path_buf();
    for segment in segments {
        candidate.push(segment);
    }
    let canonical = match std::fs::canonicalize(&candidate) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(PathError::NotFound);
        }
        Err(_) => return Err(PathError::Forbidden),
    };
    if !canonical.starts_with(canonical_root) {
        return Err(PathError::Forbidden);
    }
    Ok(canonical)
}

/// Resolve a target path that may not exist yet (for PUT, MKCOL, upload, COPY/MOVE destination).
/// Verifies that the nearest existing ancestor canonicalizes strictly inside `canonical_root`,
/// and that no remaining components traverse upward.
pub(crate) fn resolve_target(
    canonical_root: &Path,
    segments: &[String],
) -> Result<PathBuf, PathError> {
    if segments.is_empty() {
        return Ok(canonical_root.to_path_buf());
    }
    let mut existing = canonical_root.to_path_buf();
    let mut remaining_start = 0;
    for (idx, segment) in segments.iter().enumerate() {
        let next = existing.join(segment);
        if next.exists() || next.symlink_metadata().is_ok() {
            let canonical = std::fs::canonicalize(&next).map_err(|_| PathError::Forbidden)?;
            if !canonical.starts_with(canonical_root) {
                return Err(PathError::Forbidden);
            }
            existing = canonical;
            remaining_start = idx + 1;
        } else {
            break;
        }
    }
    let mut target = existing;
    for segment in &segments[remaining_start..] {
        for component in Path::new(segment).components() {
            match component {
                Component::Normal(os) => target.push(os),
                _ => return Err(PathError::Forbidden),
            }
        }
    }
    if !target.starts_with(canonical_root) {
        return Err(PathError::Forbidden);
    }
    Ok(target)
}

/// Format relative segments into a percent-encoded href starting with `/` (and trailing `/` for dirs).
pub(crate) fn encode_href(segments: &[String], is_dir: bool) -> String {
    if segments.is_empty() {
        return "/".to_owned();
    }
    let mut href = String::new();
    for segment in segments {
        href.push('/');
        href.extend(utf8_percent_encode(segment, PATH_SEGMENT_ENCODE_SET));
    }
    if is_dir {
        href.push('/');
    }
    href
}

/// Join normalized segments into a clean display path (e.g. `""` or `"docs/notes"`).
pub(crate) fn join_rel_path(segments: &[String]) -> String {
    segments.join("/")
}
