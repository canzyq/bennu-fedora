//! 局域网 HTTP + WebDAV 文件共享状态机（参考 EchoFS）。
//!
//! 职责边界：
//! - 窗口（`bennu-file-share`）作为辅助窗口由 `AuxiliaryWindow::FileShare` 统一登记；
//! - 服务启动后可在后台常驻运行（关窗不中断共享，侧栏入口高亮提示运行中），
//!   点「停止共享」或应用退出时彻底关闭并释放端口；
//! - 端口、监听范围、WebDAV、只读、隐藏文件、用户名与网页登录要求随 `UserConfig` 持久化，
//!   密码仅留内存会话不落明文配置。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use file_share::{
    AccessLogEntry, ShareConfig, ShareError, ShareEvent, ShareHandle, ShareServer,
    DEFAULT_BIND_LAN, DEFAULT_BIND_LOCAL,
};
use iced::futures::SinkExt;
use iced::widget::image;
use iced::{window, Size, Task};
use tokio::sync::broadcast;

use super::FileBrowser;
use crate::config::FileSharePreferences;
use crate::model::Message;
use bennu_preview::window_shell::{open_child_window, HEADER_BAR_HEIGHT};

const FILE_SHARE_WINDOW_APP_ID: &str = "bennu-file-share";
const DEFAULT_WIDTH: f32 = 460.0;
const DEFAULT_HEIGHT: f32 = 620.0;
const MIN_WIDTH: f32 = 380.0;
const MIN_HEIGHT: f32 = 460.0;
const MAX_ACCESS_LOGS: usize = 200;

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
        result: Result<StartedShare, String>,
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
    /// 服务事件流。
    ServerEvent {
        generation: u64,
        event: ShareEvent,
    },
    ClearLogsPressed,
}

/// 跨异步边界传回主线程的启动结果（包装成 `Clone` 以满足 `Message: Clone`）。
#[derive(Clone)]
pub(crate) struct StartedShare {
    pub(crate) handle: Arc<ShareHandle>,
    pub(crate) urls: Vec<String>,
}

impl std::fmt::Debug for StartedShare {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartedShare")
            .field("urls", &self.urls)
            .finish()
    }
}

pub(crate) struct FileShareRuntime {
    pub(crate) generation: u64,
    pub(crate) handle: Arc<ShareHandle>,
    pub(crate) events: broadcast::Receiver<ShareEvent>,
    pub(crate) urls: Vec<String>,
    pub(crate) selected_url: usize,
    pub(crate) qr_handle: Option<image::Handle>,
    pub(crate) copied_url: bool,
}

impl FileShareRuntime {
    pub(crate) fn current_url(&self) -> Option<&str> {
        self.urls.get(self.selected_url).map(String::as_str)
    }
}

pub(crate) struct FileShareState {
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

/// 事件订阅键：按 generation 去重，服务重启后自动切换订阅流。
struct FileShareEventKey {
    generation: u64,
    seed: broadcast::Receiver<ShareEvent>,
}

impl PartialEq for FileShareEventKey {
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation
    }
}

impl Eq for FileShareEventKey {}

impl std::hash::Hash for FileShareEventKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.generation.hash(state);
    }
}

pub(crate) fn file_share_event_subscription(
    generation: u64,
    seed: broadcast::Receiver<ShareEvent>,
) -> iced::Subscription<Message> {
    iced::Subscription::run_with(
        FileShareEventKey { generation, seed },
        file_share_event_stream,
    )
}

fn file_share_event_stream(
    key: &FileShareEventKey,
) -> impl iced::futures::Stream<Item = Message> + 'static {
    let generation = key.generation;
    let mut events = key.seed.resubscribe();
    iced::stream::channel(128, async move |mut output| loop {
        match events.recv().await {
            Ok(event) => {
                let stopped = matches!(event, ShareEvent::Stopped);
                let _ = output
                    .send(Message::FileShare(FileShareMessage::ServerEvent {
                        generation,
                        event,
                    }))
                    .await;
                if stopped {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return,
        }
    })
}

fn qr_image_handle(url: &str) -> image::Handle {
    let img = file_share::qr_image(url);
    image::Handle::from_rgba(img.edge, img.edge, img.rgba)
}

fn file_share_window_settings() -> window::Settings {
    let mut settings = window::Settings {
        size: Size::new(DEFAULT_WIDTH, DEFAULT_HEIGHT + HEADER_BAR_HEIGHT),
        min_size: Some(Size::new(MIN_WIDTH, MIN_HEIGHT + HEADER_BAR_HEIGHT)),
        decorations: false,
        exit_on_close_request: false,
        ..window::Settings::default()
    };
    settings.platform_specific.application_id = FILE_SHARE_WINDOW_APP_ID.to_owned();
    settings.icon = crate::app_icon::startup_window_icon();
    settings
}

impl FileBrowser {
    pub(crate) fn sync_file_share_inputs_from_config(&mut self) {
        self.file_share.port_input = self.user_config.file_share.port.to_string();
        self.file_share.port_invalid = false;
    }

    pub(crate) fn stop_file_share_server(&mut self) {
        self.file_share.starting = false;
        self.file_share.generation = self.file_share.generation.wrapping_add(1);
        if let Some(runtime) = self.file_share.runtime.take() {
            runtime.handle.stop();
        }
    }

    pub(crate) fn open_file_share_window(&mut self) -> Task<Message> {
        if self.file_share.root_dir.is_none() {
            if let Some(dir) = self.active_local_directory() {
                self.file_share.root_dir = Some(dir);
            }
        }
        Task::batch([
            self.prepare_auxiliary_window_open(),
            self.ensure_file_share_window(),
        ])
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
        let (window, command) = open_child_window(self.main_window, file_share_window_settings());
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
                    .is_some_and(|rt| rt.handle.config().root == path);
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
            FileShareMessage::StopPressed => {
                self.stop_file_share_server();
                self.file_share.error = None;
                Task::none()
            }
            FileShareMessage::StartCompleted { generation, result } => {
                if generation != self.file_share.generation {
                    // 过期结果：立即停掉旧句柄防止端口泄漏。
                    if let Ok(started) = result {
                        started.handle.stop();
                    }
                    return Task::none();
                }
                self.file_share.starting = false;
                match result {
                    Ok(started) => {
                        let events = started.handle.subscribe();
                        let qr_handle = started.urls.first().map(|url| qr_image_handle(url));
                        self.file_share.error = None;
                        self.file_share.runtime = Some(FileShareRuntime {
                            generation,
                            handle: started.handle,
                            events,
                            urls: started.urls,
                            selected_url: 0,
                            qr_handle,
                            copied_url: false,
                        });
                    }
                    Err(error) => {
                        self.file_share.error = Some(error);
                    }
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
            FileShareMessage::ServerEvent { generation, event } => {
                if self
                    .file_share
                    .runtime
                    .as_ref()
                    .is_none_or(|rt| rt.generation != generation)
                {
                    return Task::none();
                }
                match event {
                    ShareEvent::Access(entry) => {
                        self.file_share.access_logs.push_front(entry);
                        while self.file_share.access_logs.len() > MAX_ACCESS_LOGS {
                            self.file_share.access_logs.pop_back();
                        }
                    }
                    ShareEvent::Stopped => {
                        self.file_share.runtime = None;
                    }
                }
                Task::none()
            }
            FileShareMessage::ClearLogsPressed => {
                self.file_share.access_logs.clear();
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

        // 如果已有运行中的服务，先停掉再按新配置启动。
        let previous = self.file_share.runtime.take().map(|rt| rt.handle);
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

        Task::perform(
            async move {
                if let Some(prev) = previous {
                    prev.stop();
                    // 给内核极短窗口释放监听套接字，避免同端口重启误报 AddrInUse。
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                }
                match ShareServer::start(config).await {
                    Ok(handle) => {
                        let urls = handle.urls().to_vec();
                        Ok(StartedShare {
                            handle: Arc::new(handle),
                            urls,
                        })
                    }
                    Err(ShareError::PortInUse { port }) => Err(tr!(
                        "Port %1 is already in use. Choose another port.",
                        port
                    )),
                    Err(error) => Err(tr!("Could not start file share: %1", error)),
                }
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
    fn settings_toggles_and_port_validation_update_preferences() {
        let (mut browser, _) = FileBrowser::new(crate::config::default_user_config());
        assert_eq!(browser.user_config().file_share.port, file_share::DEFAULT_PORT);
        assert!(browser.user_config().file_share.webdav_enabled);
        assert!(!browser.user_config().file_share.read_only);

        let _ = browser.handle_file_share_message(FileShareMessage::PortInputChanged("0".into()));
        assert!(browser.file_share.port_invalid);
        assert_eq!(browser.user_config().file_share.port, file_share::DEFAULT_PORT);

        let _ = browser.handle_file_share_message(FileShareMessage::PortInputChanged("9090".into()));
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
        let stored = crate::config::UserPreferences::from_user_config(browser.user_config()).to_stored();
        let reloaded = crate::config::UserPreferences::from_stored(
            stored,
            &crate::config::default_user_config(),
        );
        assert_eq!(reloaded.preferences.file_share, *prefs);
    }

    #[test]
    fn access_logs_are_capped_and_cleared() {
        let (mut browser, _) = FileBrowser::new(crate::config::default_user_config());
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut cfg = ShareConfig::new(dir.path().to_path_buf());
        cfg.bind = "127.0.0.1".to_owned();
        cfg.port = 0;
        let handle = rt.block_on(ShareServer::start(cfg)).unwrap();
        let events = handle.subscribe();
        let urls = handle.urls().to_vec();
        browser.file_share.runtime = Some(FileShareRuntime {
            generation: 1,
            handle: Arc::new(handle),
            events,
            urls,
            selected_url: 0,
            qr_handle: None,
            copied_url: false,
        });

        for i in 0..(MAX_ACCESS_LOGS + 10) {
            let _ = browser.handle_file_share_message(FileShareMessage::ServerEvent {
                generation: 1,
                event: ShareEvent::Access(AccessLogEntry {
                    timestamp: "12:00:00".into(),
                    client_ip: "127.0.0.1".into(),
                    method: "GET".into(),
                    path: format!("/file-{i}.txt"),
                    status: 200,
                }),
            });
        }
        assert_eq!(browser.file_share.access_logs.len(), MAX_ACCESS_LOGS);

        let _ = browser.handle_file_share_message(FileShareMessage::ClearLogsPressed);
        assert!(browser.file_share.access_logs.is_empty());

        browser.stop_file_share_server();
        assert!(!browser.file_share.is_running());
    }
}
