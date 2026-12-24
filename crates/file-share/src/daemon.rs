//! Background daemon and local Unix-socket IPC for persistent HTTP / WebDAV file sharing.
//!
//! Sharing runs in a detached background process (`bennu --file-share-daemon`) so closing
//! either the File Share window or the main Bennu window never interrupts active transfers.
//! Reopening Bennu attaches to the running daemon over the user-private Unix socket; the
//! daemon exits only when the user explicitly stops sharing (or if idle with no active share).

use std::collections::VecDeque;
use std::fs::{File, OpenOptions, Permissions, TryLockError};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, watch, Mutex};
use tokio::task::JoinHandle;

use crate::config::ShareConfig;
use crate::error::ShareError;
use crate::server::{AccessLogEntry, ShareEvent, ShareHandle, ShareServer};

pub const MAX_DAEMON_ACCESS_LOGS: usize = 200;
const EVENT_CHANNEL_CAPACITY: usize = 256;
const MAX_IPC_LINE_BYTES: usize = 1024 * 1024;
const IDLE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);
const SPAWN_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const SPAWN_CONNECT_POLL: Duration = Duration::from_millis(25);
const SOCKET_NAME: &str = "bennu-file-share.sock";

/// Active share metadata returned over IPC (never includes plaintext password).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareSessionInfo {
    pub session_id: u64,
    pub root: PathBuf,
    pub bind: String,
    pub port: u16,
    pub webdav_enabled: bool,
    pub read_only: bool,
    pub show_hidden: bool,
    pub auth_user: Option<String>,
    pub has_auth_pass: bool,
    pub webui_auth: bool,
    pub urls: Vec<String>,
}

impl ShareSessionInfo {
    fn from_handle(session_id: u64, handle: &ShareHandle) -> Self {
        let cfg = handle.config();
        Self {
            session_id,
            root: cfg.root.clone(),
            bind: cfg.bind.clone(),
            port: handle.port(),
            webdav_enabled: cfg.webdav_enabled,
            read_only: cfg.read_only,
            show_hidden: cfg.show_hidden,
            auth_user: cfg.auth_user.clone(),
            has_auth_pass: cfg.auth_pass.as_ref().is_some_and(|p| !p.is_empty()),
            webui_auth: cfg.webui_auth,
            urls: handle.urls().to_vec(),
        }
    }
}

/// Request sent from a UI client to the file-share daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DaemonRequest {
    Start(ShareConfig),
    Stop,
    Status,
    ClearLogs,
    Subscribe,
}

/// One-shot response returned by the daemon for non-streaming requests.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DaemonResponse {
    Started(ShareSessionInfo),
    Stopped,
    Status {
        session: Option<ShareSessionInfo>,
        access_logs: Vec<AccessLogEntry>,
    },
    LogsCleared,
    Error(DaemonErrorKind),
}

/// Structured error returned by the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonErrorKind {
    PortInUse { port: u16 },
    InvalidRoot { path: PathBuf },
    Message(String),
}

/// Event streamed on a `DaemonRequest::Subscribe` connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonEvent {
    Snapshot {
        session: Option<ShareSessionInfo>,
        access_logs: Vec<AccessLogEntry>,
    },
    Started(ShareSessionInfo),
    Access {
        session_id: u64,
        entry: AccessLogEntry,
    },
    LogsCleared,
    Stopped,
}

/// Client-side error talking to the background file-share daemon.
#[derive(Debug, Error)]
pub enum DaemonClientError {
    #[error("port {port} is already in use")]
    PortInUse { port: u16 },

    #[error("shared folder does not exist or is not a directory: {path}")]
    InvalidRoot { path: PathBuf },

    #[error("{0}")]
    Daemon(String),

    #[error("could not start background file-share daemon: {0}")]
    Spawn(String),

    #[error("IPC I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("invalid IPC payload: {0}")]
    Codec(#[from] serde_json::Error),
}

impl From<DaemonErrorKind> for DaemonClientError {
    fn from(kind: DaemonErrorKind) -> Self {
        match kind {
            DaemonErrorKind::PortInUse { port } => Self::PortInUse { port },
            DaemonErrorKind::InvalidRoot { path } => Self::InvalidRoot { path },
            DaemonErrorKind::Message(msg) => Self::Daemon(msg),
        }
    }
}

/// Default per-user Unix socket path for the file-share daemon.
pub fn default_socket_path() -> PathBuf {
    if let Some(override_path) = std::env::var_os("BENNU_FILE_SHARE_SOCKET")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return override_path;
    }
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return runtime_dir.join(SOCKET_NAME);
    }
    let uid = std::fs::metadata("/proc/self")
        .map(|meta| meta.uid())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("bennu-file-share-{uid}.sock"))
}

struct SocketIdentity {
    dev: u64,
    ino: u64,
}

struct BoundDaemonSocket {
    listener: UnixListener,
    socket_path: PathBuf,
    identity: SocketIdentity,
    _lock_file: File,
}

impl BoundDaemonSocket {
    fn bind(socket_path: PathBuf) -> io::Result<Option<Self>> {
        if let Some(parent) = socket_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let lock_path = lock_path_for(&socket_path);
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)?;
        let _ = lock_file.set_permissions(Permissions::from_mode(0o600));

        match lock_file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(err)) => return Err(err),
        }

        if let Err(err) = std::fs::remove_file(&socket_path) {
            if err.kind() != io::ErrorKind::NotFound {
                return Err(err);
            }
        }

        let listener = UnixListener::bind(&socket_path)?;
        std::fs::set_permissions(&socket_path, Permissions::from_mode(0o600))?;
        let meta = std::fs::symlink_metadata(&socket_path)?;
        let identity = SocketIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        };

        Ok(Some(Self {
            listener,
            socket_path,
            identity,
            _lock_file: lock_file,
        }))
    }
}

impl Drop for BoundDaemonSocket {
    fn drop(&mut self) {
        if let Ok(meta) = std::fs::symlink_metadata(&self.socket_path) {
            if meta.dev() == self.identity.dev && meta.ino() == self.identity.ino {
                let _ = std::fs::remove_file(&self.socket_path);
            }
        }
    }
}

fn lock_path_for(socket_path: &Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

struct ActiveShare {
    session_id: u64,
    info: ShareSessionInfo,
    handle: ShareHandle,
    forwarder: JoinHandle<()>,
}

struct DaemonInner {
    next_session_id: u64,
    active: Option<ActiveShare>,
    access_logs: VecDeque<AccessLogEntry>,
}

struct DaemonContext {
    op_lock: Mutex<()>,
    state: Mutex<DaemonInner>,
    events: broadcast::Sender<DaemonEvent>,
    shutdown_tx: watch::Sender<bool>,
    idle_reset_tx: watch::Sender<u64>,
}

impl DaemonContext {
    fn new(shutdown_tx: watch::Sender<bool>, idle_reset_tx: watch::Sender<u64>) -> Self {
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            op_lock: Mutex::new(()),
            state: Mutex::new(DaemonInner {
                next_session_id: 0,
                active: None,
                access_logs: VecDeque::new(),
            }),
            events,
            shutdown_tx,
            idle_reset_tx,
        }
    }

    fn bump_idle_timer(&self) {
        let next = self.idle_reset_tx.borrow().wrapping_add(1);
        let _ = self.idle_reset_tx.send(next);
    }

    async fn is_active(&self) -> bool {
        self.state.lock().await.active.is_some()
    }

    async fn snapshot(&self) -> (Option<ShareSessionInfo>, Vec<AccessLogEntry>) {
        let guard = self.state.lock().await;
        let session = guard.active.as_ref().map(|a| a.info.clone());
        let logs = guard.access_logs.iter().cloned().collect();
        (session, logs)
    }

    async fn handle_start(self: &Arc<Self>, config: ShareConfig) -> DaemonResponse {
        let _op = self.op_lock.lock().await;

        let previous = {
            let mut guard = self.state.lock().await;
            guard.active.take()
        };
        if let Some(prev) = previous {
            prev.forwarder.abort();
            prev.handle.stop_and_wait().await;
        }

        match ShareServer::start(config).await {
            Ok(handle) => {
                let mut rx = handle.subscribe();
                let info = {
                    let mut guard = self.state.lock().await;
                    guard.next_session_id = guard.next_session_id.wrapping_add(1);
                    let session_id = guard.next_session_id;
                    let info = ShareSessionInfo::from_handle(session_id, &handle);
                    let ctx = Arc::clone(self);
                    let forwarder = tokio::spawn(async move {
                        loop {
                            match rx.recv().await {
                                Ok(ShareEvent::Access(entry)) => {
                                    {
                                        let mut state = ctx.state.lock().await;
                                        if state
                                            .active
                                            .as_ref()
                                            .is_none_or(|a| a.session_id != session_id)
                                        {
                                            return;
                                        }
                                        state.access_logs.push_front(entry.clone());
                                        while state.access_logs.len() > MAX_DAEMON_ACCESS_LOGS {
                                            state.access_logs.pop_back();
                                        }
                                    }
                                    let _ = ctx.events.send(DaemonEvent::Access {
                                        session_id,
                                        entry,
                                    });
                                }
                                Ok(ShareEvent::Stopped) => {
                                    let mut state = ctx.state.lock().await;
                                    if state
                                        .active
                                        .as_ref()
                                        .is_some_and(|a| a.session_id == session_id)
                                    {
                                        state.active = None;
                                        drop(state);
                                        let _ = ctx.events.send(DaemonEvent::Stopped);
                                        ctx.bump_idle_timer();
                                    }
                                    return;
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(broadcast::error::RecvError::Closed) => return,
                            }
                        }
                    });
                    guard.active = Some(ActiveShare {
                        session_id,
                        info: info.clone(),
                        handle,
                        forwarder,
                    });
                    info
                };
                self.bump_idle_timer();
                let _ = self.events.send(DaemonEvent::Started(info.clone()));
                DaemonResponse::Started(info)
            }
            Err(error) => {
                self.bump_idle_timer();
                let kind = match error {
                    ShareError::PortInUse { port } => DaemonErrorKind::PortInUse { port },
                    ShareError::InvalidRoot { path } => DaemonErrorKind::InvalidRoot { path },
                    other => DaemonErrorKind::Message(other.to_string()),
                };
                DaemonResponse::Error(kind)
            }
        }
    }

    async fn handle_stop(&self) -> DaemonResponse {
        let _op = self.op_lock.lock().await;
        let previous = {
            let mut guard = self.state.lock().await;
            guard.active.take()
        };
        if let Some(prev) = previous {
            prev.forwarder.abort();
            prev.handle.stop_and_wait().await;
        }
        let _ = self.events.send(DaemonEvent::Stopped);
        let _ = self.shutdown_tx.send(true);
        DaemonResponse::Stopped
    }

    async fn handle_clear_logs(&self) -> DaemonResponse {
        {
            let mut guard = self.state.lock().await;
            guard.access_logs.clear();
        }
        let _ = self.events.send(DaemonEvent::LogsCleared);
        DaemonResponse::LogsCleared
    }
}

/// Run the background file-share daemon listening on `socket_path`.
///
/// Returns `Ok(())` immediately if another daemon already owns `socket_path`,
/// or once `DaemonRequest::Stop` is processed (or idle timeout expires while stopped).
pub async fn run_daemon(socket_path: PathBuf) -> io::Result<()> {
    run_daemon_with_idle_timeout(socket_path, IDLE_SHUTDOWN_TIMEOUT).await
}

/// Same as [`run_daemon`], with a custom idle timeout for tests.
pub async fn run_daemon_with_idle_timeout(
    socket_path: PathBuf,
    idle_timeout: Duration,
) -> io::Result<()> {
    let Some(bound) = BoundDaemonSocket::bind(socket_path)? else {
        return Ok(());
    };

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let (idle_reset_tx, mut idle_reset_rx) = watch::channel(0u64);
    let ctx = Arc::new(DaemonContext::new(shutdown_tx.clone(), idle_reset_tx));

    // Idle watchdog: only shuts the daemon down if no share is active for `idle_timeout`.
    let watchdog_ctx = Arc::clone(&ctx);
    let watchdog_shutdown = shutdown_tx.clone();
    let watchdog = tokio::spawn(async move {
        loop {
            let sleep = tokio::time::sleep(idle_timeout);
            tokio::pin!(sleep);
            tokio::select! {
                _ = &mut sleep => {
                    if !watchdog_ctx.is_active().await {
                        let _ = watchdog_shutdown.send(true);
                        return;
                    }
                    // Active share is running: wait until state changes.
                    if idle_reset_rx.changed().await.is_err() {
                        return;
                    }
                }
                changed = idle_reset_rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    });

    loop {
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = bound.listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let conn_ctx = Arc::clone(&ctx);
                        let conn_shutdown = shutdown_rx.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, conn_ctx, conn_shutdown).await;
                        });
                    }
                    Err(err) => {
                        tracing::warn!(%err, "file-share daemon accept error");
                    }
                }
            }
        }
    }

    watchdog.abort();
    // Ensure any active share is stopped cleanly before releasing the socket and lock.
    let active = ctx.state.lock().await.active.take();
    if let Some(prev) = active {
        prev.forwarder.abort();
        prev.handle.stop_and_wait().await;
    }
    // Release listener, socket file, and exclusive lock immediately so a rapid
    // Stop -> Start sequence can spawn a fresh daemon without colliding on the lock.
    drop(bound);
    // Give already-accepted connections a brief moment to flush final responses/events.
    tokio::time::sleep(Duration::from_millis(25)).await;
    Ok(())
}

async fn handle_connection(
    stream: UnixStream,
    ctx: Arc<DaemonContext>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let Ok(Some(line)) = read_limited_line(&mut reader).await else {
        return;
    };
    let Ok(request) = serde_json::from_str::<DaemonRequest>(&line) else {
        let _ = write_json_line(
            &mut write_half,
            &DaemonResponse::Error(DaemonErrorKind::Message("invalid request".to_owned())),
        )
        .await;
        return;
    };

    match request {
        DaemonRequest::Start(config) => {
            let response = ctx.handle_start(config).await;
            let _ = write_json_line(&mut write_half, &response).await;
        }
        DaemonRequest::Stop => {
            let response = ctx.handle_stop().await;
            let _ = write_json_line(&mut write_half, &response).await;
        }
        DaemonRequest::Status => {
            let (session, access_logs) = ctx.snapshot().await;
            let _ = write_json_line(
                &mut write_half,
                &DaemonResponse::Status {
                    session,
                    access_logs,
                },
            )
            .await;
        }
        DaemonRequest::ClearLogs => {
            let response = ctx.handle_clear_logs().await;
            let _ = write_json_line(&mut write_half, &response).await;
        }
        DaemonRequest::Subscribe => {
            // Subscribe BEFORE snapshotting so no event between snapshot and stream is missed.
            let mut rx = ctx.events.subscribe();
            let (session, access_logs) = ctx.snapshot().await;
            if write_json_line(
                &mut write_half,
                &DaemonEvent::Snapshot {
                    session,
                    access_logs,
                },
            )
            .await
            .is_err()
            {
                return;
            }
            loop {
                tokio::select! {
                    recv = rx.recv() => {
                        match recv {
                            Ok(event) => {
                                let is_stopped = matches!(event, DaemonEvent::Stopped);
                                if write_json_line(&mut write_half, &event).await.is_err() {
                                    return;
                                }
                                if is_stopped && *shutdown_rx.borrow() {
                                    return;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                let (session, access_logs) = ctx.snapshot().await;
                                if write_json_line(
                                    &mut write_half,
                                    &DaemonEvent::Snapshot {
                                        session,
                                        access_logs,
                                    },
                                )
                                .await
                                .is_err()
                                {
                                    return;
                                }
                            }
                            Err(broadcast::error::RecvError::Closed) => return,
                        }
                    }
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            // Drain any remaining `Stopped` event if already queued.
                            while let Ok(event) = rx.try_recv() {
                                let _ = write_json_line(&mut write_half, &event).await;
                            }
                            return;
                        }
                    }
                }
            }
        }
    }
}

async fn read_limited_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..pos];
            if total + chunk.len() > MAX_IPC_LINE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "IPC frame exceeds size limit",
                ));
            }
            buf.extend_from_slice(chunk);
            reader.consume(pos + 1);
            break;
        }
        let len = available.len();
        if total + len > MAX_IPC_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC frame exceeds size limit",
            ));
        }
        buf.extend_from_slice(available);
        total += len;
        reader.consume(len);
    }
    if buf.ends_with(b"\r") {
        buf.pop();
    }
    String::from_utf8(buf).map(Some).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid UTF-8 in IPC frame: {err}"),
        )
    })
}

async fn write_json_line<W: tokio::io::AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> io::Result<()> {
    let mut line = serde_json::to_string(value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

fn is_daemon_absent(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
    )
}

async fn send_request(
    socket_path: &Path,
    request: &DaemonRequest,
) -> Result<DaemonResponse, DaemonClientError> {
    let stream = UnixStream::connect(socket_path).await?;
    let (read_half, mut write_half) = stream.into_split();
    write_json_line(&mut write_half, request).await?;
    let mut reader = BufReader::new(read_half);
    let Some(line) = read_limited_line(&mut reader).await? else {
        return Err(DaemonClientError::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "daemon closed connection without replying",
        )));
    };
    Ok(serde_json::from_str(&line)?)
}

/// Query the daemon's current status.
/// Returns `Ok(None)` if no daemon is currently running.
pub async fn query_status(
    socket_path: &Path,
) -> Result<Option<(Option<ShareSessionInfo>, Vec<AccessLogEntry>)>, DaemonClientError> {
    match send_request(socket_path, &DaemonRequest::Status).await {
        Ok(DaemonResponse::Status {
            session,
            access_logs,
        }) => Ok(Some((session, access_logs))),
        Ok(DaemonResponse::Error(kind)) => Err(kind.into()),
        Ok(_) => Err(DaemonClientError::Daemon(
            "unexpected response to Status".to_owned(),
        )),
        Err(DaemonClientError::Io(err)) if is_daemon_absent(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Start (or restart) file sharing on an already-running daemon.
pub async fn start_share(
    socket_path: &Path,
    config: ShareConfig,
) -> Result<ShareSessionInfo, DaemonClientError> {
    match send_request(socket_path, &DaemonRequest::Start(config)).await? {
        DaemonResponse::Started(info) => Ok(info),
        DaemonResponse::Error(kind) => Err(kind.into()),
        _ => Err(DaemonClientError::Daemon(
            "unexpected response to Start".to_owned(),
        )),
    }
}

/// Start file sharing, spawning a detached daemon first if one is not already listening.
pub async fn start_or_spawn<F>(
    socket_path: &Path,
    config: ShareConfig,
    mut spawn_daemon: F,
) -> Result<ShareSessionInfo, DaemonClientError>
where
    F: FnMut() -> Result<(), String>,
{
    match start_share(socket_path, config.clone()).await {
        Ok(info) => return Ok(info),
        Err(DaemonClientError::Io(err)) if is_daemon_absent(&err) => {}
        Err(err) => return Err(err),
    }

    spawn_daemon().map_err(DaemonClientError::Spawn)?;

    let deadline = tokio::time::Instant::now() + SPAWN_CONNECT_TIMEOUT;
    let mut respawned = false;
    let respawn_after = tokio::time::Instant::now() + Duration::from_millis(250);
    loop {
        match start_share(socket_path, config.clone()).await {
            Ok(info) => return Ok(info),
            Err(DaemonClientError::Io(err))
                if is_daemon_absent(&err) && tokio::time::Instant::now() < deadline =>
            {
                if !respawned && tokio::time::Instant::now() >= respawn_after {
                    respawned = true;
                    let _ = spawn_daemon();
                }
                tokio::time::sleep(SPAWN_CONNECT_POLL).await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Stop the active file share and shut down the background daemon.
/// Succeeds if the daemon is already stopped.
pub async fn stop_share(socket_path: &Path) -> Result<(), DaemonClientError> {
    match send_request(socket_path, &DaemonRequest::Stop).await {
        Ok(DaemonResponse::Stopped) => Ok(()),
        Ok(DaemonResponse::Error(kind)) => Err(kind.into()),
        Ok(_) => Err(DaemonClientError::Daemon(
            "unexpected response to Stop".to_owned(),
        )),
        Err(DaemonClientError::Io(err)) if is_daemon_absent(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

/// Clear stored access logs on the running daemon.
pub async fn clear_logs(socket_path: &Path) -> Result<(), DaemonClientError> {
    match send_request(socket_path, &DaemonRequest::ClearLogs).await {
        Ok(DaemonResponse::LogsCleared) => Ok(()),
        Ok(DaemonResponse::Error(kind)) => Err(kind.into()),
        Ok(_) => Err(DaemonClientError::Daemon(
            "unexpected response to ClearLogs".to_owned(),
        )),
        Err(DaemonClientError::Io(err)) if is_daemon_absent(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

/// Live event subscription stream from the background file-share daemon.
pub struct DaemonSubscription {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    _write_half: tokio::net::unix::OwnedWriteHalf,
}

impl DaemonSubscription {
    pub async fn connect(socket_path: &Path) -> Result<Self, DaemonClientError> {
        let stream = UnixStream::connect(socket_path).await?;
        let (read_half, mut write_half) = stream.into_split();
        write_json_line(&mut write_half, &DaemonRequest::Subscribe).await?;
        Ok(Self {
            reader: BufReader::new(read_half),
            _write_half: write_half,
        })
    }

    pub async fn next_event(&mut self) -> Result<Option<DaemonEvent>, DaemonClientError> {
        let Some(line) = read_limited_line(&mut self.reader).await? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(&line)?))
    }
}
