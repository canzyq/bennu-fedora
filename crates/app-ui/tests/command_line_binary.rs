use std::process::{Command, Output};

fn run_without_gui(arguments: &[&str]) -> Output {
    let root = tempfile::tempdir().expect("create isolated command-line root");
    let mut command = Command::new(env!("CARGO_BIN_EXE_app-ui"));
    command
        .args(arguments)
        .env("HOME", root.path())
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/bennu-test-bus",
        )
        .env("FILE_MANAGER_STARTUP_TRACE", "1")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("NIRI_SOCKET")
        .env_remove("SWAYSOCK")
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE");
    command.output().expect("run app-ui command-line action")
}

#[test]
fn command_line_help_and_version_exit_before_desktop_activation() {
    let help = run_without_gui(&["--help"]);
    let version = run_without_gui(&["--version"]);

    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).starts_with("Usage: bennu"));
    assert!(help.stderr.is_empty());
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).starts_with("bennu "));
    assert!(version.stderr.is_empty());
}

#[test]
fn command_line_usage_errors_exit_before_desktop_activation() {
    let unknown = run_without_gui(&["--unknown"]);
    let activation_with_path = run_without_gui(&["--activation-service", "/"]);
    let renderer_probe_with_path = run_without_gui(&["--renderer-probe", "/"]);
    let combined_hidden_modes = run_without_gui(&["--renderer-probe", "--activation-service"]);

    assert_eq!(unknown.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("--unknown"));
    assert_eq!(activation_with_path.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&activation_with_path.stderr)
        .contains("--activation-service does not accept path arguments"));
    assert_eq!(renderer_probe_with_path.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&renderer_probe_with_path.stderr)
        .contains("--renderer-probe does not accept path arguments"));
    assert_eq!(combined_hidden_modes.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&combined_hidden_modes.stderr)
        .contains("--activation-service and --renderer-probe cannot be used together"));
}

#[test]
fn file_share_daemon_binary_runs_headless_until_explicit_stop() {
    let root = tempfile::tempdir().expect("create isolated daemon root");
    let shared_dir = root.path().join("shared");
    std::fs::create_dir_all(&shared_dir).expect("create shared dir");
    std::fs::write(shared_dir.join("hello.txt"), b"from-daemon").expect("write shared file");
    let socket_path = root.path().join("file-share.sock");

    let mut child = Command::new(env!("CARGO_BIN_EXE_app-ui"))
        .arg("--file-share-daemon")
        .env("HOME", root.path())
        .env("BENNU_FILE_SHARE_SOCKET", &socket_path)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/bennu-test-bus",
        )
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .spawn()
        .expect("spawn app-ui --file-share-daemon");

    let rt = tokio::runtime::Runtime::new().expect("create tokio runtime");
    rt.block_on(async {
        let mut cfg = file_share::ShareConfig::new(shared_dir.clone());
        cfg.bind = file_share::DEFAULT_BIND_LOCAL.to_owned();
        cfg.port = 0;

        let info = file_share::daemon::start_or_spawn(&socket_path, cfg, || Ok(()))
            .await
            .expect("start share via headless daemon");
        assert_eq!(info.root, shared_dir);
        assert!(!info.urls.is_empty());

        // Verify the HTTP server is reachable while no GUI is running.
        let addr = format!("127.0.0.1:{}", info.port);
        let mut stream = tokio::net::TcpStream::connect(&addr)
            .await
            .expect("connect to daemon HTTP server");
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        stream
            .write_all(b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("send HTTP GET");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .await
            .expect("read HTTP response");
        assert!(
            response.contains("200 OK") && response.contains("from-daemon"),
            "unexpected HTTP response: {response}"
        );

        // Status query confirms the session and access log are tracked in the daemon.
        let (session, logs) = file_share::daemon::query_status(&socket_path)
            .await
            .expect("query daemon status")
            .expect("daemon should be running");
        assert_eq!(session.expect("active session").port, info.port);
        assert!(logs.iter().any(|entry| entry.path == "/hello.txt"));

        // Explicit Stop shuts down the server and terminates the daemon cleanly.
        file_share::daemon::stop_share(&socket_path)
            .await
            .expect("stop daemon");
    });

    let status = child.wait().expect("wait for daemon exit");
    assert!(status.success(), "daemon should exit cleanly on stop");
    assert!(!socket_path.exists(), "socket file should be removed");
}
