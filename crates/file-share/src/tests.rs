//! Unit and end-to-end integration tests for `file-share`.

use std::path::PathBuf;

use reqwest::Method;

use crate::{qr_image, qr_svg, DaemonEvent, ShareConfig, ShareError, ShareEvent, ShareServer};

fn loopback_config(root: PathBuf) -> ShareConfig {
    let mut cfg = ShareConfig::new(root);
    cfg.bind = "127.0.0.1".to_owned();
    cfg.port = 0;
    cfg
}

#[tokio::test]
async fn serves_webui_html_files_range_and_etag() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hello.txt"), b"0123456789abcdef").unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("sub/nested.txt"), b"inside").unwrap();

    let handle = ShareServer::start(loopback_config(dir.path().to_path_buf()))
        .await
        .unwrap();
    let base = handle.urls()[0].clone();
    let client = reqwest::Client::new();

    // Directory root returns Web UI HTML
    let root_resp = client.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(root_resp.status(), 200);
    let html = root_resp.text().await.unwrap();
    assert!(html.contains("Bennu File Share"));

    // File GET returns exact bytes + Accept-Ranges + ETag
    let file_resp = client.get(format!("{base}/hello.txt")).send().await.unwrap();
    assert_eq!(file_resp.status(), 200);
    assert_eq!(
        file_resp.headers().get("accept-ranges").unwrap(),
        "bytes"
    );
    let etag = file_resp
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(file_resp.bytes().await.unwrap().as_ref(), b"0123456789abcdef");

    // ETag conditional GET -> 304 Not Modified
    let not_mod = client
        .get(format!("{base}/hello.txt"))
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(not_mod.status(), 304);

    // Partial Range request -> 206 Partial Content
    let partial = client
        .get(format!("{base}/hello.txt"))
        .header("range", "bytes=4-9")
        .send()
        .await
        .unwrap();
    assert_eq!(partial.status(), 206);
    assert_eq!(
        partial.headers().get("content-range").unwrap(),
        "bytes 4-9/16"
    );
    assert_eq!(partial.bytes().await.unwrap().as_ref(), b"456789");

    // Out-of-bounds Range -> 416 Range Not Satisfiable
    let bad_range = client
        .get(format!("{base}/hello.txt"))
        .header("range", "bytes=999-1000")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_range.status(), 416);

    // HEAD returns headers with empty body
    let head = client.head(format!("{base}/hello.txt")).send().await.unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers().get("content-length").unwrap(), "16");
    assert!(head.bytes().await.unwrap().is_empty());

    // Forced download sets Content-Disposition attachment
    let dl = client
        .get(format!("{base}/hello.txt?download=1"))
        .send()
        .await
        .unwrap();
    assert!(dl
        .headers()
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("attachment;"));

    handle.stop_and_wait().await;
}

#[tokio::test]
async fn webui_api_list_upload_mkdir_rename_delete_zip_and_qr() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("visible.txt"), b"hello").unwrap();
    std::fs::write(dir.path().join(".secret"), b"hidden").unwrap();

    let handle = ShareServer::start(loopback_config(dir.path().to_path_buf()))
        .await
        .unwrap();
    let base = handle.urls()[0].clone();
    let client = reqwest::Client::new();

    // Hidden files excluded by default
    let list: serde_json::Value = client
        .get(format!("{base}/__bennu__/api/list"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = list["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["visible.txt"]);

    // Mkdir
    let mk = client
        .post(format!("{base}/__bennu__/api/mkdir"))
        .json(&serde_json::json!({ "path": "", "name": "photos" }))
        .send()
        .await
        .unwrap();
    assert_eq!(mk.status(), 201);
    assert!(dir.path().join("photos").is_dir());

    // Upload into subfolder
    let up = client
        .post(format!(
            "{base}/__bennu__/api/upload?path=photos&name=note.txt"
        ))
        .body("uploaded content")
        .send()
        .await
        .unwrap();
    assert_eq!(up.status(), 201);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("photos/note.txt")).unwrap(),
        "uploaded content"
    );

    // Rename
    let ren = client
        .post(format!("{base}/__bennu__/api/rename"))
        .json(&serde_json::json!({ "path": "photos/note.txt", "new_name": "renamed.txt" }))
        .send()
        .await
        .unwrap();
    assert_eq!(ren.status(), 204);
    assert!(dir.path().join("photos/renamed.txt").is_file());

    // Download folder as ZIP
    let zip_resp = client
        .get(format!("{base}/__bennu__/api/zip?path=photos"))
        .send()
        .await
        .unwrap();
    assert_eq!(zip_resp.status(), 200);
    assert_eq!(zip_resp.headers().get("content-type").unwrap(), "application/zip");
    let zip_bytes = zip_resp.bytes().await.unwrap();
    assert!(zip_bytes.starts_with(b"PK"));

    // QR SVG API
    let qr_resp = client
        .get(format!(
            "{base}/__bennu__/api/qr?url=http%3A%2F%2F127.0.0.1%3A8080%2F"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(qr_resp.status(), 200);
    let svg = qr_resp.text().await.unwrap();
    assert!(svg.starts_with("<svg"));

    // Delete folder recursively
    let del = client
        .post(format!("{base}/__bennu__/api/delete"))
        .json(&serde_json::json!({ "path": "photos" }))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 204);
    assert!(!dir.path().join("photos").exists());

    handle.stop_and_wait().await;
}

#[tokio::test]
async fn webdav_full_read_write_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let handle = ShareServer::start(loopback_config(dir.path().to_path_buf()))
        .await
        .unwrap();
    let base = handle.urls()[0].clone();
    let client = reqwest::Client::new();

    // OPTIONS advertises DAV 1, 2
    let opt = client
        .request(Method::OPTIONS, format!("{base}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(opt.status(), 200);
    assert_eq!(opt.headers().get("dav").unwrap(), "1, 2");

    // MKCOL creates directory
    let mkcol = Method::from_bytes(b"MKCOL").unwrap();
    let resp = client
        .request(mkcol, format!("{base}/davdir"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    assert!(dir.path().join("davdir").is_dir());

    // PUT creates file
    let put = client
        .put(format!("{base}/davdir/file.txt"))
        .body("hello webdav")
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 201);

    // PROPFIND Depth: 1 lists directory and file
    let propfind = Method::from_bytes(b"PROPFIND").unwrap();
    let pf = client
        .request(propfind, format!("{base}/davdir/"))
        .header("depth", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(pf.status(), 207);
    let xml = pf.text().await.unwrap();
    assert!(xml.contains("<d:multistatus"));
    assert!(xml.contains("file.txt"));
    assert!(xml.contains("<d:collection/>"));

    // COPY file
    let copy = Method::from_bytes(b"COPY").unwrap();
    let cp = client
        .request(copy, format!("{base}/davdir/file.txt"))
        .header("destination", format!("{base}/davdir/copied.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(cp.status(), 201);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("davdir/copied.txt")).unwrap(),
        "hello webdav"
    );

    // MOVE file with Overwrite: F fails when target exists
    let mv = Method::from_bytes(b"MOVE").unwrap();
    let conflict = client
        .request(mv.clone(), format!("{base}/davdir/file.txt"))
        .header("destination", format!("{base}/davdir/copied.txt"))
        .header("overwrite", "F")
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 412);

    // MOVE file to new name
    let moved = client
        .request(mv, format!("{base}/davdir/file.txt"))
        .header("destination", format!("{base}/davdir/moved.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(moved.status(), 201);
    assert!(!dir.path().join("davdir/file.txt").exists());
    assert!(dir.path().join("davdir/moved.txt").is_file());

    // LOCK & UNLOCK
    let lock = Method::from_bytes(b"LOCK").unwrap();
    let lock_resp = client
        .request(lock, format!("{base}/davdir/moved.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(lock_resp.status(), 200);
    let token = lock_resp
        .headers()
        .get("lock-token")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(token.starts_with("<urn:uuid:"));

    let unlock = Method::from_bytes(b"UNLOCK").unwrap();
    let unlock_resp = client
        .request(unlock, format!("{base}/davdir/moved.txt"))
        .header("lock-token", token)
        .send()
        .await
        .unwrap();
    assert_eq!(unlock_resp.status(), 204);

    // PROPPATCH -> 207
    let proppatch = Method::from_bytes(b"PROPPATCH").unwrap();
    let pp = client
        .request(proppatch, format!("{base}/davdir/moved.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(pp.status(), 207);

    // DELETE collection
    let del = client
        .delete(format!("{base}/davdir"))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 204);
    assert!(!dir.path().join("davdir").exists());

    handle.stop_and_wait().await;
}

#[tokio::test]
async fn auth_policy_matches_echofs_and_read_only_blocks_writes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pub.txt"), b"public").unwrap();

    // Case 1: credentials set, webui_auth = false -> browser GET open, WebDAV & writes require auth
    let mut cfg = loopback_config(dir.path().to_path_buf());
    cfg.auth_user = Some("alice".to_owned());
    cfg.auth_pass = Some("s3cret".to_owned());
    cfg.webui_auth = false;
    let handle = ShareServer::start(cfg).await.unwrap();
    let base = handle.urls()[0].clone();
    let client = reqwest::Client::new();

    // Browser GET succeeds without auth
    assert_eq!(
        client
            .get(format!("{base}/pub.txt"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // WebDAV PROPFIND rejected without auth, succeeds with Basic Auth
    let propfind = Method::from_bytes(b"PROPFIND").unwrap();
    assert_eq!(
        client
            .request(propfind.clone(), format!("{base}/"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .request(propfind, format!("{base}/"))
            .basic_auth("alice", Some("s3cret"))
            .send()
            .await
            .unwrap()
            .status(),
        207
    );

    // Web UI write (mkdir) rejected without auth, succeeds with Basic Auth
    assert_eq!(
        client
            .post(format!("{base}/__bennu__/api/mkdir"))
            .json(&serde_json::json!({ "path": "", "name": "priv" }))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .post(format!("{base}/__bennu__/api/mkdir"))
            .basic_auth("alice", Some("s3cret"))
            .json(&serde_json::json!({ "path": "", "name": "priv" }))
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    handle.stop_and_wait().await;

    // Case 2: webui_auth = true gates GET too
    let mut cfg2 = loopback_config(dir.path().to_path_buf());
    cfg2.auth_user = Some("alice".to_owned());
    cfg2.auth_pass = Some("s3cret".to_owned());
    cfg2.webui_auth = true;
    let handle2 = ShareServer::start(cfg2).await.unwrap();
    let base2 = handle2.urls()[0].clone();

    assert_eq!(
        client
            .get(format!("{base2}/pub.txt"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .get(format!("{base2}/pub.txt"))
            .basic_auth("alice", Some("s3cret"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    handle2.stop_and_wait().await;

    // Case 3: read_only rejects PUT and Web UI mkdir with 403
    let mut cfg3 = loopback_config(dir.path().to_path_buf());
    cfg3.read_only = true;
    let handle3 = ShareServer::start(cfg3).await.unwrap();
    let base3 = handle3.urls()[0].clone();
    assert_eq!(
        client
            .put(format!("{base3}/blocked.txt"))
            .body("no")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        client
            .post(format!("{base3}/__bennu__/api/mkdir"))
            .json(&serde_json::json!({ "path": "", "name": "blocked" }))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    handle3.stop_and_wait().await;
}

#[cfg(unix)]
#[tokio::test]
async fn prevents_path_traversal_and_symlink_escape() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), b"top-secret").unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), root.path().join("escape.txt"))
        .unwrap();

    let handle = ShareServer::start(loopback_config(root.path().to_path_buf()))
        .await
        .unwrap();
    let base = handle.urls()[0].clone();
    let client = reqwest::Client::new();

    // Symlink pointing outside root is forbidden
    let esc = client
        .get(format!("{base}/escape.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(esc.status(), 403);

    // Query-param traversal is forbidden
    let trav = client
        .get(format!("{base}/__bennu__/api/list?path=.."))
        .send()
        .await
        .unwrap();
    assert_eq!(trav.status(), 403);

    // Direct path-segment normalizer rejects both raw and percent-encoded `..`
    assert_eq!(
        crate::path::normalize_rel_path("../secret.txt"),
        Err(crate::path::PathError::Forbidden)
    );
    assert_eq!(
        crate::path::normalize_rel_path("%2e%2e/secret.txt"),
        Err(crate::path::PathError::Forbidden)
    );

    handle.stop_and_wait().await;
}

#[tokio::test]
async fn emits_access_logs_and_reports_port_in_use() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ping.txt"), b"pong").unwrap();

    let handle = ShareServer::start(loopback_config(dir.path().to_path_buf()))
        .await
        .unwrap();
    let port = handle.port();
    let mut events = handle.subscribe();
    let base = handle.urls()[0].clone();

    // Second server on same port cleanly reports PortInUse
    let mut dup_cfg = loopback_config(dir.path().to_path_buf());
    dup_cfg.port = port;
    let err = ShareServer::start(dup_cfg).await.err().unwrap();
    assert!(matches!(err, ShareError::PortInUse { port: p } if p == port));

    // Request emits an Access event
    let client = reqwest::Client::new();
    let resp = client.get(format!("{base}/ping.txt")).send().await.unwrap();
    assert_eq!(resp.status(), 200);

    let ev = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    match ev {
        ShareEvent::Access(log) => {
            assert_eq!(log.method, "GET");
            assert_eq!(log.path, "/ping.txt");
            assert_eq!(log.status, 200);
        }
        other => panic!("expected Access event, got {other:?}"),
    }

    handle.stop_and_wait().await;
}

#[test]
fn qr_generators_produce_valid_outputs() {
    let img = qr_image("http://192.168.1.10:8080");
    assert!(img.edge >= 100);
    assert_eq!(img.rgba.len(), (img.edge * img.edge * 4) as usize);

    let svg = qr_svg("http://192.168.1.10:8080").unwrap();
    assert!(svg.starts_with("<svg"));
    assert!(svg.ends_with("</svg>"));
}

#[tokio::test]
async fn daemon_persists_share_after_client_disconnects_until_explicit_stop() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("readme.txt"), b"still shared").unwrap();
    let sock_dir = tempfile::tempdir().unwrap();
    let sock_path = sock_dir.path().join("share.sock");

    // Before daemon starts, query_status reports None.
    assert!(crate::daemon::query_status(&sock_path)
        .await
        .unwrap()
        .is_none());

    let daemon_sock = sock_path.clone();
    let daemon_task = tokio::spawn(async move {
        crate::daemon::run_daemon_with_idle_timeout(
            daemon_sock,
            std::time::Duration::from_secs(5),
        )
        .await
        .unwrap();
    });

    // Wait for daemon socket to become ready and start sharing via start_or_spawn.
    let info = crate::daemon::start_or_spawn(
        &sock_path,
        loopback_config(dir.path().to_path_buf()),
        || Ok(()),
    )
    .await
    .unwrap();
    let base = info.urls[0].clone();

    // Connect a UI subscriber and verify initial snapshot, then drop it (simulates closing the UI).
    let mut sub = crate::daemon::DaemonSubscription::connect(&sock_path)
        .await
        .unwrap();
    let snapshot = tokio::time::timeout(std::time::Duration::from_secs(2), sub.next_event())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        snapshot,
        DaemonEvent::Snapshot {
            session: Some(ref s),
            ..
        } if s.session_id == info.session_id && s.root == dir.path()
    ));
    drop(sub);

    // With zero UI clients connected, the HTTP share MUST continue serving files.
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/readme.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "still shared");

    // Reopen UI: query_status returns the active session AND access logs collected while closed.
    let (session, logs) = crate::daemon::query_status(&sock_path)
        .await
        .unwrap()
        .expect("daemon must still be running");
    assert_eq!(session.unwrap().session_id, info.session_id);
    assert!(logs.iter().any(|entry| entry.path == "/readme.txt"));

    // Clear logs propagates to daemon.
    crate::daemon::clear_logs(&sock_path).await.unwrap();
    let (_, cleared_logs) = crate::daemon::query_status(&sock_path)
        .await
        .unwrap()
        .unwrap();
    assert!(cleared_logs.is_empty());

    // Attach another subscriber before clicking Stop and verify it receives Stopped.
    let mut sub2 = crate::daemon::DaemonSubscription::connect(&sock_path)
        .await
        .unwrap();
    let _ = sub2.next_event().await.unwrap();

    // Explicit Stop shuts down HTTP server and exits the daemon cleanly.
    crate::daemon::stop_share(&sock_path).await.unwrap();
    let stopped_event = tokio::time::timeout(std::time::Duration::from_secs(2), sub2.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stopped_event, Some(DaemonEvent::Stopped));

    tokio::time::timeout(std::time::Duration::from_secs(2), daemon_task)
        .await
        .expect("daemon should exit after explicit stop")
        .unwrap();

    // HTTP server is no longer accepting connections and socket is cleaned up.
    assert!(client.get(format!("{base}/readme.txt")).send().await.is_err());
    assert!(crate::daemon::query_status(&sock_path)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn daemon_exits_when_idle_without_active_share() {
    let sock_dir = tempfile::tempdir().unwrap();
    let sock_path = sock_dir.path().join("idle.sock");

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        crate::daemon::run_daemon_with_idle_timeout(
            sock_path.clone(),
            std::time::Duration::from_millis(80),
        ),
    )
    .await
    .expect("idle daemon should exit cleanly")
    .unwrap();

    assert!(!sock_path.exists());
}
