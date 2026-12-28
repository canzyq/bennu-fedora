//! 局域网 HTTP + WebDAV 文件共享状态机（参考 EchoFS）。
//!
//! 职责边界：
//! - 窗口（`bennu-file-share`）作为辅助窗口由 `AuxiliaryWindow::FileShare` 统一登记；
//! - 共享服务托管在独立的后台守护进程（`bennu --file-share-daemon`）中，经用户私有 Unix
//!   Socket 通信：关闭共享窗口或关闭整个 Bennu 主界面都不会中断共享；重新打开 Bennu 后会
//!   自动接管运行中会话并高亮侧栏入口，仅在用户主动点击「停止共享」时彻底停止并释放端口；
//! - 端口、监听范围、WebDAV、只读、隐藏文件、用户名与网页登录要求随 `UserConfig` 持久化，
//!   密码仅留内存会话不落明文配置。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

use file_share::{
    AccessLogEntry, DaemonClientError, DaemonEvent, ShareConfig, ShareSessionInfo,
    DEFAULT_BIND_LAN, DEFAULT_BIND_LOCAL,
};
use iced::futures::SinkExt;
use iced::widget::image;
use iced::{window, Size, Task};

use super::FileBrowser;
use crate::config::FileSharePreferences;
use crate::model::Message;
use bennu_preview::window_shell::{open_child_window, HEADER_BAR_HEIGHT};

const FILE_SHARE_WINDOW_APP_ID: &str = "bennu-file-share";
const DEFAULT_WIDTH: f32 = 460.0;
const DEFAULT_HEIGHT: f32 = 620.0;
const MIN_WIDTH: f32 = 380.0;
const MIN_HEIGHT: f32 = 460.0;
const MAX_ACCESS_LOGS: usize = file_share::daemon::MAX_DAEMON_ACCESS_LOGS;

/// `bennu --file-share-daemon` 入口：仅起轻量化 Tokio 运行时托管 HTTP / WebDAV 服务，不拉起 GUI。
pub(crate) fn run_daemon_process() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("bennu: could not start file-share daemon runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let socket_path = file_share::default_socket_path();
    match runtime.block_on(file_share::run_daemon(socket_path)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bennu: file-share daemon exited with error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn spawn_detached_daemon() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg(crate::command_line::FILE_SHARE_DAEMON_ARGUMENT)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // 放入独立会话，关终端或退出 Bennu 主进程时不向守护进程传播信号。
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.spawn().map_err(|error| error.to_string())?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum FileSharePage {
    #[default]
    Control,
    Logs,
}

#[derive(Debug, Clone)]
pub(crate) enum FileShareMessage {
    /// 侧栏或超级输入框打开/聚焦窗口。
    WindowRequested,
    /// 右键菜单：以指定本地文件夹打开共享窗口并立即启动共享。
    ShareFolderRequested(PathBuf),
    /// 顶栏切换「控制面板 / 访问日志」。
    PageSelected(FileSharePage),
    /// 选择共享目录。
    ChooseFolderPressed,
    FolderChosen(Result<Option<PathBuf>, String>),
    /// 启停服务。
    StartPressed,
    StopPressed,
    StartCompleted {
        generation: u64,
        result: Result<ShareSessionInfo, String>,
    },
    StopCompleted(Result<(), String>),
    /// 启动或打开窗口时探测是否已有后台共享守护进程运行中。
    DaemonStatusProbed {
        generation: u64,
        result: Option<(Option<ShareSessionInfo>, Vec<AccessLogEntry>)>,
    },
    /// 切换展示的局域网地址（同步更新二维码与复制链接目标）。
    AddressSelected(usize),
    CopyUrlPressed,
    OpenInBrowserPressed,
    OpenInBrowserFailed(Option<String>),
    /// 设置表单交互。
    PortInputChanged(String),
    BindLanToggled,
    WebdavToggled,
    ReadOnlyToggled,
    ShowHiddenToggled,
    AuthUserChanged(String),
    AuthPassChanged(String),
    WebuiAuthToggled,
    /// 守护进程事件流。
    DaemonEvent {
        generation: u64,
        event: DaemonEvent,
    },
    DaemonDisconnected {
        generation: u64,
    },
    ClearLogsPressed,
}

pub(crate) struct FileShareRuntime {
    pub(crate) generation: u64,
    pub(crate) info: ShareSessionInfo,
    pub(crate) urls: Vec<String>,
    pub(crate) selected_url: usize,
    pub(crate) qr_handle: Option<image::Handle>,
    pub(crate) copied_url: bool,
}

impl FileShareRuntime {
    pub(crate) fn from_info(generation: u64, info: ShareSessionInfo) -> Self {
        let urls = info.urls.clone();
        let qr_handle = urls.first().map(|url| qr_image_handle(url));
        Self {
            generation,
            info,
            urls,
            selected_url: 0,
            qr_handle,
            copied_url: false,
        }
    }

    pub(crate) fn current_url(&self) -> Option<&str> {
        self.urls.get(self.selected_url).map(String::as_str)
    }
}

pub(crate) struct FileShareState {
    pub(crate) socket_path: PathBuf,
    pub(crate) page: FileSharePage,
    pub(crate) root_dir: Option<PathBuf>,
    pub(crate) port_input: String,
    pub(crate) port_invalid: bool,
    pub(crate) auth_pass: String,
    pub(crate) starting: bool,
    pub(crate) generation: u64,
    pub(crate) runtime: Option<FileShareRuntime>,
    pub(crate) error: Option<String>,
    pub(crate) access_logs: VecDeque<AccessLogEntry>,
}

impl FileShareState {
    pub(crate) fn from_preferences(prefs: &FileSharePreferences) -> Self {
        Self {
            socket_path: file_share::default_socket_path(),
            page: FileSharePage::Control,
            root_dir: None,
            port_input: prefs.port.to_string(),
            port_invalid: false,
            auth_pass: String::new(),
            starting: false,
            generation: 0,
            runtime: None,
            error: None,
            access_logs: VecDeque::new(),
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.runtime.is_some()
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FileShareSubscriptionKey {
    socket_path: PathBuf,
    generation: u64,
}

pub(crate) fn file_share_event_subscription(
    socket_path: PathBuf,
    generation: u64,
) -> iced::Subscription<Message> {
    iced::Subscription::run_with(
        FileShareSubscriptionKey {
            socket_path,
            generation,
        },
        file_share_event_stream,
    )
}

fn file_share_event_stream(
    key: &FileShareSubscriptionKey,
) -> impl iced::futures::Stream<Item = Message> + 'static {
    let socket_path = key.socket_path.clone();
    let generation = key.generation;
    iced::stream::channel(128, async move |mut output| {
        let Ok(mut sub) = file_share::daemon::DaemonSubscription::connect(&socket_path).await
        else {
            let _ = output
                .send(Message::FileShare(FileShareMessage::DaemonDisconnected {
                    generation,
                }))
                .await;
            return;
        };
        loop {
            match sub.next_event().await {
                Ok(Some(event)) => {
                    let stopped = matches!(event, DaemonEvent::Stopped);
                    if output
                        .send(Message::FileShare(FileShareMessage::DaemonEvent {
                            generation,
                            event,
                        }))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    if stopped {
                        return;
                    }
                }
                Ok(None) | Err(_) => {
                    let _ = output
                        .send(Message::FileShare(FileShareMessage::DaemonDisconnected {
                            generation,
                        }))
                        .await;
                    return;
                }
            }
        }
    })
}

fn qr_image_handle(url: &str) -> image::Handle {
    let img = file_share::qr_image(url);
    image::Handle::from_rgba(img.edge, img.edge, img.rgba)
}

fn file_share_window_settings(icon: Option<window::Icon>) -> window::Settings {
    let mut settings = window::Settings {
        size: Size::new(DEFAULT_WIDTH, DEFAULT_HEIGHT + HEADER_BAR_HEIGHT),
        min_size: Some(Size::new(MIN_WIDTH, MIN_HEIGHT + HEADER_BAR_HEIGHT)),
        decorations: false,
        exit_on_close_request: false,
        ..window::Settings::default()
    };
    settings.platform_specific.application_id = FILE_SHARE_WINDOW_APP_ID.to_owned();
    settings.icon = icon;
    settings
}

fn format_daemon_start_error(error: DaemonClientError) -> String {
    match error {
        DaemonClientError::PortInUse { port } => tr!(
            "Port %1 is already in use. Choose another port.",
            port
        ),
        other => tr!("Could not start file share: %1", other),
    }
}

impl FileBrowser {
    pub(crate) fn sync_file_share_inputs_from_config(&mut self) {
        self.file_share.port_input = self.user_config.file_share.port.to_string();
        self.file_share.port_invalid = false;
    }

    /// 启动时或打开共享窗口时向后台守护进程探测是否已有运行中的共享会话。
    pub(crate) fn probe_file_share_daemon(&self) -> Task<Message> {
        let socket_path = self.file_share.socket_path.clone();
        let generation = self.file_share.generation;
        Task::perform(
            async move { file_share::daemon::query_status(&socket_path).await.ok().flatten() },
            move |result| {
                Message::FileShare(FileShareMessage::DaemonStatusProbed { generation, result })
            },
        )
    }

    /// 主动停止后台文件共享守护进程（仅在用户点击「停止共享」时调用）。
    pub(crate) fn stop_file_share_server(&mut self) -> Task<Message> {
        self.file_share.starting = false;
        self.file_share.generation = self.file_share.generation.wrapping_add(1);
        self.file_share.runtime = None;
        self.file_share.error = None;
        let socket_path = self.file_share.socket_path.clone();
        Task::perform(
            async move {
                file_share::daemon::stop_share(&socket_path)
                    .await
                    .map_err(|error| error.to_string())
            },
            |result| Message::FileShare(FileShareMessage::StopCompleted(result)),
        )
    }

    pub(crate) fn open_file_share_window(&mut self) -> Task<Message> {
        if self.file_share.root_dir.is_none() {
            if let Some(dir) = self.active_local_directory() {
                self.file_share.root_dir = Some(dir);
            }
        }
        let mut tasks = vec![
            self.prepare_auxiliary_window_open(),
            self.ensure_file_share_window(),
        ];
        if !self.file_share.is_running() && !self.file_share.starting {
            tasks.push(self.probe_file_share_daemon());
        }
        Task::batch(tasks)
    }

    fn active_local_directory(&self) -> Option<PathBuf> {
        let dir = self.tab().current_directory()?;
        is_shareable_local_dir(dir).then(|| dir.to_path_buf())
    }

    fn ensure_file_share_window(&mut self) -> Task<Message> {
        if let Some(window) = self.file_share_window {
            self.focused_window = window;
            return window::gain_focus(window);
        }
        let (window, command) = open_child_window(
            self.main_window,
            file_share_window_settings(self.window_icon()),
        );
        self.file_share_window = Some(window);
        self.focused_window = window;
        command.discard()
    }

    /// 关窗只关闭辅助窗口，不中断后台运行中的共享服务（用户可通过侧栏重新打开查看或停止）。
    pub(in crate::app) fn close_file_share_window(&mut self) -> Task<Message> {
        let Some(window) = self.file_share_window.take() else {
            return Task::none();
        };
        self.clear_closed_window_focus(window);
        window::close(window)
    }

    fn adopt_running_session(
        &mut self,
        info: ShareSessionInfo,
        access_logs: Option<Vec<AccessLogEntry>>,
    ) {
        self.file_share.root_dir = Some(info.root.clone());
        self.file_share.port_input = info.port.to_string();
        self.file_share.port_invalid = false;
        self.file_share.error = None;
        if let Some(logs) = access_logs {
            self.file_share.access_logs = logs.into_iter().take(MAX_ACCESS_LOGS).collect();
        }
        if let Some(existing) = &mut self.file_share.runtime {
            if existing.info.session_id == info.session_id {
                existing.info = info;
                return;
            }
        }
        self.file_share.generation = self.file_share.generation.wrapping_add(1);
        let generation = self.file_share.generation;
        self.file_share.runtime = Some(FileShareRuntime::from_info(generation, info));
    }

    pub(crate) fn handle_file_share_message(&mut self, message: FileShareMessage) -> Task<Message> {
        match message {
            FileShareMessage::WindowRequested => self.open_file_share_window(),
            FileShareMessage::ShareFolderRequested(path) => {
                if !is_shareable_local_dir(&path) {
                    self.show_global_error(tr!(
                        "Only local folders can be shared via HTTP / WebDAV."
                    ));
                    return Task::none();
                }
                let same_running = self
                    .file_share
                    .runtime
                    .as_ref()
                    .is_some_and(|rt| rt.info.root == path);
                self.file_share.root_dir = Some(path);
                self.file_share.page = FileSharePage::Control;
                let open = self.open_file_share_window();
                if same_running {
                    open
                } else {
                    let start = self.start_file_share_server();
                    Task::batch([open, start])
                }
            }
            FileShareMessage::PageSelected(page) => {
                self.file_share.page = page;
                Task::none()
            }
            FileShareMessage::ChooseFolderPressed => {
                let current = self.file_share.root_dir.clone();
                Task::perform(choose_share_folder(current), |outcome| {
                    Message::FileShare(FileShareMessage::FolderChosen(outcome))
                })
            }
            FileShareMessage::FolderChosen(Ok(Some(path))) => {
                if !is_shareable_local_dir(&path) {
                    self.file_share.error =
                        Some(tr!("Only local folders can be shared via HTTP / WebDAV."));
                    return Task::none();
                }
                self.file_share.error = None;
                self.file_share.root_dir = Some(path);
                if self.file_share.is_running() {
                    return self.start_file_share_server();
                }
                Task::none()
            }
            FileShareMessage::FolderChosen(Ok(None)) => Task::none(),
            FileShareMessage::FolderChosen(Err(error)) => {
                self.file_share.error = Some(error);
                Task::none()
            }
            FileShareMessage::StartPressed => self.start_file_share_server(),
            FileShareMessage::StopPressed => self.stop_file_share_server(),
            FileShareMessage::StopCompleted(Ok(())) => Task::none(),
            FileShareMessage::StopCompleted(Err(error)) => {
                self.file_share.error = Some(error);
                Task::none()
            }
            FileShareMessage::StartCompleted { generation, result } => {
                if generation != self.file_share.generation {
                    // 启动期间用户已点「停止共享」：补发一次停止避免后台残留。
                    if result.is_ok()
                        && !self.file_share.starting
                        && !self.file_share.is_running()
                    {
                        let socket_path = self.file_share.socket_path.clone();
                        return Task::future(async move {
                            let _ = file_share::daemon::stop_share(&socket_path).await;
                        })
                        .discard();
                    }
                    return Task::none();
                }
                self.file_share.starting = false;
                match result {
                    Ok(info) => {
                        self.file_share.error = None;
                        self.file_share.root_dir = Some(info.root.clone());
                        self.file_share.runtime =
                            Some(FileShareRuntime::from_info(generation, info));
                    }
                    Err(error) => {
                        self.file_share.error = Some(error);
                    }
                }
                Task::none()
            }
            FileShareMessage::DaemonStatusProbed { generation, result } => {
                if generation != self.file_share.generation || self.file_share.starting {
                    return Task::none();
                }
                if let Some((Some(info), access_logs)) = result {
                    self.adopt_running_session(info, Some(access_logs));
                }
                Task::none()
            }
            FileShareMessage::AddressSelected(index) => {
                if let Some(rt) = &mut self.file_share.runtime {
                    if let Some(url) = rt.urls.get(index) {
                        rt.selected_url = index;
                        rt.qr_handle = Some(qr_image_handle(url));
                        rt.copied_url = false;
                    }
                }
                Task::none()
            }
            FileShareMessage::CopyUrlPressed => {
                let Some(rt) = &mut self.file_share.runtime else {
                    return Task::none();
                };
                let Some(url) = rt.urls.get(rt.selected_url).cloned() else {
                    return Task::none();
                };
                rt.copied_url = true;
                iced::clipboard::write(url)
            }
            FileShareMessage::OpenInBrowserPressed => {
                let Some(url) = self
                    .file_share
                    .runtime
                    .as_ref()
                    .and_then(|rt| rt.current_url())
                    .map(ToOwned::to_owned)
                else {
                    return Task::none();
                };
                Task::perform(
                    async move {
                        desktop_linux::open_url(&url)
                            .await
                            .map_err(|error| error.to_string())
                    },
                    |outcome| {
                        Message::FileShare(FileShareMessage::OpenInBrowserFailed(outcome.err()))
                    },
                )
            }
            FileShareMessage::OpenInBrowserFailed(Some(error)) => {
                self.file_share.error = Some(error);
                Task::none()
            }
            FileShareMessage::OpenInBrowserFailed(None) => Task::none(),
            FileShareMessage::PortInputChanged(value) => {
                self.file_share.port_input = value.clone();
                match parse_port(&value) {
                    Some(port) => {
                        self.file_share.port_invalid = false;
                        self.user_config.file_share.port = port;
                        self.persist_user_preferences_command()
                    }
                    None => {
                        self.file_share.port_invalid = true;
                        Task::none()
                    }
                }
            }
            FileShareMessage::BindLanToggled => {
                self.user_config.file_share.bind_lan = !self.user_config.file_share.bind_lan;
                self.persist_user_preferences_command()
            }
            FileShareMessage::WebdavToggled => {
                self.user_config.file_share.webdav_enabled =
                    !self.user_config.file_share.webdav_enabled;
                self.persist_user_preferences_command()
            }
            FileShareMessage::ReadOnlyToggled => {
                self.user_config.file_share.read_only = !self.user_config.file_share.read_only;
                self.persist_user_preferences_command()
            }
            FileShareMessage::ShowHiddenToggled => {
                self.user_config.file_share.show_hidden = !self.user_config.file_share.show_hidden;
                self.persist_user_preferences_command()
            }
            FileShareMessage::AuthUserChanged(value) => {
                self.user_config.file_share.auth_user = value;
                self.persist_user_preferences_command()
            }
            FileShareMessage::AuthPassChanged(value) => {
                self.file_share.auth_pass = value;
                Task::none()
            }
            FileShareMessage::WebuiAuthToggled => {
                self.user_config.file_share.webui_auth = !self.user_config.file_share.webui_auth;
                self.persist_user_preferences_command()
            }
            FileShareMessage::DaemonEvent { generation, event } => {
                if self
                    .file_share
                    .runtime
                    .as_ref()
                    .is_none_or(|rt| rt.generation != generation)
                {
                    return Task::none();
                }
                match event {
                    DaemonEvent::Snapshot {
                        session,
                        access_logs,
                    } => {
                        self.file_share.access_logs =
                            access_logs.into_iter().take(MAX_ACCESS_LOGS).collect();
                        match session {
                            Some(info) => {
                                self.file_share.root_dir = Some(info.root.clone());
                                if let Some(rt) = &mut self.file_share.runtime {
                                    if rt.info.session_id != info.session_id {
                                        *rt = FileShareRuntime::from_info(generation, info);
                                    } else {
                                        rt.info = info;
                                    }
                                }
                            }
                            None => {
                                self.file_share.runtime = None;
                            }
                        }
                    }
                    DaemonEvent::Started(info) => {
                        self.file_share.root_dir = Some(info.root.clone());
                        self.file_share.error = None;
                        self.file_share.runtime =
                            Some(FileShareRuntime::from_info(generation, info));
                    }
                    DaemonEvent::Access { session_id, entry } => {
                        if self
                            .file_share
                            .runtime
                            .as_ref()
                            .is_some_and(|rt| rt.info.session_id == session_id)
                        {
                            self.file_share.access_logs.push_front(entry);
                            while self.file_share.access_logs.len() > MAX_ACCESS_LOGS {
                                self.file_share.access_logs.pop_back();
                            }
                        }
                    }
                    DaemonEvent::LogsCleared => {
                        self.file_share.access_logs.clear();
                    }
                    DaemonEvent::Stopped => {
                        self.file_share.runtime = None;
                    }
                }
                Task::none()
            }
            FileShareMessage::DaemonDisconnected { generation } => {
                if self
                    .file_share
                    .runtime
                    .as_ref()
                    .is_some_and(|rt| rt.generation == generation)
                {
                    self.file_share.runtime = None;
                }
                Task::none()
            }
            FileShareMessage::ClearLogsPressed => {
                self.file_share.access_logs.clear();
                if self.file_share.is_running() {
                    let socket_path = self.file_share.socket_path.clone();
                    return Task::future(async move {
                        let _ = file_share::daemon::clear_logs(&socket_path).await;
                    })
                    .discard();
                }
                Task::none()
            }
        }
    }

    fn start_file_share_server(&mut self) -> Task<Message> {
        let Some(root) = self.file_share.root_dir.clone() else {
            self.file_share.error = Some(tr!("No folder selected"));
            return Task::none();
        };
        let Some(port) = parse_port(&self.file_share.port_input) else {
            self.file_share.port_invalid = true;
            self.file_share.error = Some(tr!("Enter a valid port (1–65535)."));
            return Task::none();
        };
        self.file_share.port_invalid = false;
        self.user_config.file_share.port = port;

        self.file_share.runtime = None;
        self.file_share.generation = self.file_share.generation.wrapping_add(1);
        let generation = self.file_share.generation;
        self.file_share.starting = true;
        self.file_share.error = None;

        let prefs = &self.user_config.file_share;
        let auth_user = {
            let trimmed = prefs.auth_user.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        let auth_pass = auth_user.as_ref().map(|_| self.file_share.auth_pass.clone());

        let config = ShareConfig {
            root,
            bind: if prefs.bind_lan {
                DEFAULT_BIND_LAN.to_owned()
            } else {
                DEFAULT_BIND_LOCAL.to_owned()
            },
            port,
            webdav_enabled: prefs.webdav_enabled,
            read_only: prefs.read_only,
            show_hidden: prefs.show_hidden,
            auth_user,
            auth_pass,
            webui_auth: prefs.webui_auth,
        };
        let socket_path = self.file_share.socket_path.clone();

        Task::perform(
            async move {
                file_share::daemon::start_or_spawn(&socket_path, config, spawn_detached_daemon)
                    .await
                    .map_err(format_daemon_start_error)
            },
            move |result| {
                Message::FileShare(FileShareMessage::StartCompleted { generation, result })
            },
        )
    }
}

pub(crate) fn is_shareable_local_dir(path: &std::path::Path) -> bool {
    file_core::archive_path_identity(path) != file_core::ArchivePathIdentity::InsideArchive
        && path.is_dir()
}

fn parse_port(input: &str) -> Option<u16> {
    let port: u16 = input.trim().parse().ok()?;
    (port >= 1).then_some(port)
}

async fn choose_share_folder(current: Option<PathBuf>) -> Result<Option<PathBuf>, String> {
    let title = tr!("Choose folder to share");
    let accept_label = tr!("Select");
    let mut request = ashpd::desktop::file_chooser::SelectedFiles::open_file()
        .title(title.as_str())
        .accept_label(accept_label.as_str())
        .modal(true)
        .directory(true)
        .multiple(false);
    if let Some(dir) = current.filter(|d| d.is_dir()) {
        request = request
            .current_folder(dir)
            .map_err(|error| error.to_string())?;
    }
    let response = request
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let selected = match response.response() {
        Ok(selected) => selected,
        Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let Some(uri) = selected.uris().first() else {
        return Ok(None);
    };
    let path = uri
        .to_file_path()
        .map_err(|_| tr!("the selected location is not a local directory"))?;
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::auxiliary_window::AuxiliaryWindow;

    fn sample_session_info(root: PathBuf, session_id: u64) -> ShareSessionInfo {
        ShareSessionInfo {
            session_id,
            root,
            bind: DEFAULT_BIND_LOCAL.to_owned(),
            port: 8080,
            webdav_enabled: true,
            read_only: false,
            show_hidden: false,
            auth_user: None,
            has_auth_pass: false,
            webui_auth: false,
            urls: vec!["http://127.0.0.1:8080".to_owned()],
        }
    }

    #[test]
    fn opening_and_closing_window_tracks_auxiliary_window_id() {
        let (mut browser, _) = FileBrowser::new(crate::config::default_user_config());
        assert_eq!(browser.file_share_window, None);

        let _ = browser.handle_file_share_message(FileShareMessage::WindowRequested);
        let id = browser
            .file_share_window
            .expect("file share window should open");
        assert_eq!(browser.auxiliary_window(id), Some(AuxiliaryWindow::FileShare));

        let _ = browser.close_file_share_window();
        assert_eq!(browser.file_share_window, None);
    }

    #[test]
    fn closing_file_share_window_keeps_sharing_running() {
        let (mut browser, _) = FileBrowser::new(crate::config::default_user_config());
        let dir = tempfile::tempdir().unwrap();
        let info = sample_session_info(dir.path().to_path_buf(), 1);
        browser.file_share.generation = 1;
        browser.file_share.runtime = Some(FileShareRuntime::from_info(1, info));

        let _ = browser.handle_file_share_message(FileShareMessage::WindowRequested);
        assert!(browser.file_share_window.is_some());
        let _ = browser.close_file_share_window();

        assert_eq!(browser.file_share_window, None);
        assert!(
            browser.file_share.is_running(),
            "closing the file share window must not stop sharing"
        );
    }

    #[test]
    fn application_shutdown_does_not_stop_background_file_share() {
        let (mut browser, _) = FileBrowser::new(crate::config::default_user_config());
        let dir = tempfile::tempdir().unwrap();
        let info = sample_session_info(dir.path().to_path_buf(), 1);
        browser.file_share.generation = 1;
        browser.file_share.runtime = Some(FileShareRuntime::from_info(1, info));

        let _ = browser.begin_application_shutdown();

        assert!(
            browser.file_share.is_running(),
            "closing the Bennu UI must leave the background file-share session running"
        );
    }

    #[test]
    fn probing_running_daemon_reattaches_session_and_logs() {
        let (mut browser, _) = FileBrowser::new(crate::config::default_user_config());
        let dir = tempfile::tempdir().unwrap();
        let info = sample_session_info(dir.path().to_path_buf(), 7);
        let entry = AccessLogEntry {
            timestamp: "12:34:56".into(),
            client_ip: "192.168.1.5".into(),
            method: "GET".into(),
            path: "/hello.txt".into(),
            status: 200,
        };

        let _ = browser.handle_file_share_message(FileShareMessage::DaemonStatusProbed {
            generation: browser.file_share.generation,
            result: Some((Some(info.clone()), vec![entry.clone()])),
        });

        assert!(browser.file_share.is_running());
        assert_eq!(browser.file_share.root_dir.as_deref(), Some(dir.path()));
        assert_eq!(
            browser.file_share.runtime.as_ref().unwrap().info,
            info
        );
        assert_eq!(browser.file_share.access_logs.len(), 1);
        assert_eq!(browser.file_share.access_logs[0], entry);
    }

    #[test]
    fn settings_toggles_and_port_validation_update_preferences() {
        let (mut browser, _) = FileBrowser::new(crate::config::default_user_config());
        assert_eq!(
            browser.user_config().file_share.port,
            file_share::DEFAULT_PORT
        );
        assert!(browser.user_config().file_share.webdav_enabled);
        assert!(!browser.user_config().file_share.read_only);

        let _ = browser.handle_file_share_message(FileShareMessage::PortInputChanged("0".into()));
        assert!(browser.file_share.port_invalid);
        assert_eq!(
            browser.user_config().file_share.port,
            file_share::DEFAULT_PORT
        );

        let _ =
            browser.handle_file_share_message(FileShareMessage::PortInputChanged("9090".into()));
        assert!(!browser.file_share.port_invalid);
        assert_eq!(browser.user_config().file_share.port, 9090);

        let _ = browser.handle_file_share_message(FileShareMessage::ReadOnlyToggled);
        let _ = browser.handle_file_share_message(FileShareMessage::WebdavToggled);
        let _ = browser.handle_file_share_message(FileShareMessage::ShowHiddenToggled);
        let _ = browser.handle_file_share_message(FileShareMessage::BindLanToggled);
        let _ = browser.handle_file_share_message(FileShareMessage::AuthUserChanged("admin".into()));
        let _ = browser.handle_file_share_message(FileShareMessage::WebuiAuthToggled);

        let prefs = &browser.user_config().file_share;
        assert!(prefs.read_only);
        assert!(!prefs.webdav_enabled);
        assert!(prefs.show_hidden);
        assert!(!prefs.bind_lan);
        assert_eq!(prefs.auth_user, "admin");
        assert!(prefs.webui_auth);

        // Round-trip through UserPreferences -> StoredUserPreferences -> UserPreferences
        let stored =
            crate::config::UserPreferences::from_user_config(browser.user_config()).to_stored();
        let reloaded = crate::config::UserPreferences::from_stored(
            stored,
            &crate::config::default_user_config(),
        );
        assert_eq!(reloaded.preferences.file_share, *prefs);
    }

    #[test]
    fn access_logs_are_capped_and_cleared_and_stop_clears_runtime() {
        let (mut browser, _) = FileBrowser::new(crate::config::default_user_config());
        let dir = tempfile::tempdir().unwrap();
        let socket_dir = tempfile::tempdir().unwrap();
        browser.file_share.socket_path = socket_dir.path().join("test.sock");
        let info = sample_session_info(dir.path().to_path_buf(), 1);
        browser.file_share.generation = 1;
        browser.file_share.runtime = Some(FileShareRuntime::from_info(1, info));

        for i in 0..(MAX_ACCESS_LOGS + 10) {
            let _ = browser.handle_file_share_message(FileShareMessage::DaemonEvent {
                generation: 1,
                event: DaemonEvent::Access {
                    session_id: 1,
                    entry: AccessLogEntry {
                        timestamp: "12:00:00".into(),
                        client_ip: "127.0.0.1".into(),
                        method: "GET".into(),
                        path: format!("/file-{i}.txt"),
                        status: 200,
                    },
                },
            });
        }
        assert_eq!(browser.file_share.access_logs.len(), MAX_ACCESS_LOGS);

        let _ = browser.handle_file_share_message(FileShareMessage::ClearLogsPressed);
        assert!(browser.file_share.access_logs.is_empty());

        let _ = browser.handle_file_share_message(FileShareMessage::StopPressed);
        assert!(!browser.file_share.is_running());
    }
}
