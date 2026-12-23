//! 局域网文件共享控制面板窗口（HTTP Web UI + WebDAV，参考 EchoFS）。

use iced::widget::{button, column, container, image, row, scrollable, Space};
use iced::{Alignment, Background, Element, Length, Theme};

use crate::app::file_share::{FileShareMessage, FileSharePage, FileShareRuntime};
use crate::app::FileBrowser;
use crate::appearance::muted_text_color;
use crate::formatting::format_middle_ellipsized_text;
use crate::model::Message;
use bennu_preview::panel_text::readable_text;
use bennu_preview::window_shell::HeaderBar;
use bennu_theme::controls::{
    destructive_button, icon_button, normal_button, suggested_button, switch, text_field,
    toggle_button_style, tooltip, tooltip_bubble_style,
};
use bennu_theme::icons::IconSymbol;
use bennu_theme::typography::{BOLD, CAPTION_SIZE};
use bennu_theme::ui_colors;

use super::local_send_window::{error_text, panel};
use super::settings_group::muted_setting_text;
use super::{themed_icon, IconTone};

const WINDOW_PADDING: f32 = 16.0;
const SECTION_SPACING: f32 = 14.0;
const HEADER_ICON_SIZE: f32 = 16.0;
const QR_DISPLAY_SIZE: f32 = 190.0;
const PATH_MAX_CHARS: usize = 46;

pub(crate) fn file_share_header(browser: &FileBrowser) -> HeaderBar<'static, Message> {
    let page = |target| Message::FileShare(FileShareMessage::PageSelected(target));
    match browser.file_share.page {
        FileSharePage::Logs => HeaderBar::new()
            .title(tr!("Access logs"))
            .start(header_button(
                IconSymbol::ArrowLeft,
                tr!("Back"),
                Some(page(FileSharePage::Control)),
                false,
            ))
            .end(header_button(
                IconSymbol::Trash,
                tr!("Clear logs"),
                (!browser.file_share.access_logs.is_empty())
                    .then_some(Message::FileShare(FileShareMessage::ClearLogsPressed)),
                false,
            )),
        FileSharePage::Control => HeaderBar::new()
            .title(tr!("File Share"))
            .end(header_button(
                IconSymbol::History,
                tr!("Access logs"),
                Some(page(FileSharePage::Logs)),
                false,
            )),
    }
}

fn header_button(
    symbol: IconSymbol,
    label: String,
    message: Option<Message>,
    active: bool,
) -> Element<'static, Message> {
    let tone = if active {
        IconTone::OnAccent
    } else {
        IconTone::Normal
    };
    let btn = icon_button(themed_icon(symbol, tone, HEADER_ICON_SIZE)).on_press_maybe(message);
    let btn = if active {
        btn.style(toggle_button_style(true))
    } else {
        btn
    };
    tooltip(
        btn,
        container(readable_text(label).size(CAPTION_SIZE))
            .padding([5, 7])
            .style(tooltip_bubble_style),
        iced::widget::tooltip::Position::Bottom,
    )
    .into()
}

pub(crate) fn view_file_share_window(browser: &FileBrowser) -> Element<'_, Message> {
    match browser.file_share.page {
        FileSharePage::Logs => view_logs_page(browser),
        FileSharePage::Control => view_control_page(browser),
    }
}

fn view_control_page(browser: &FileBrowser) -> Element<'_, Message> {
    let mut body = column![]
        .spacing(SECTION_SPACING)
        .padding(WINDOW_PADDING)
        .width(Length::Fill);

    body = body.push(panel(folder_and_status_section(browser)));

    if let Some(error) = &browser.file_share.error {
        body = body.push(panel(error_text(error.clone())));
    }

    if let Some(runtime) = &browser.file_share.runtime {
        body = body.push(panel(access_and_qr_section(runtime, browser)));
    }

    body = body.push(panel(settings_section(browser)));

    column![
        scrollable(body).height(Length::Fill),
        status_footer(browser),
    ]
    .into()
}

fn folder_and_status_section(browser: &FileBrowser) -> Element<'_, Message> {
    let folder_display = browser
        .file_share
        .root_dir
        .as_ref()
        .map(|p| {
            let text = p.to_string_lossy();
            format_middle_ellipsized_text(&text, PATH_MAX_CHARS)
        })
        .unwrap_or_else(|| tr!("No folder selected"));

    let running = browser.file_share.is_running();
    let starting = browser.file_share.starting;

    let toggle_btn: Element<'_, Message> = if running {
        destructive_button(readable_text(tr!("Stop sharing")))
            .on_press(Message::FileShare(FileShareMessage::StopPressed))
            .into()
    } else if starting {
        normal_button(readable_text(tr!("Starting server..."))).into()
    } else {
        suggested_button(readable_text(tr!("Start sharing")))
            .on_press_maybe(
                browser
                    .file_share
                    .root_dir
                    .is_some()
                    .then_some(Message::FileShare(FileShareMessage::StartPressed)),
            )
            .into()
    };

    let choose_btn = normal_button(readable_text(tr!("Choose folder...")))
        .on_press(Message::FileShare(FileShareMessage::ChooseFolderPressed));

    column![
        readable_text(tr!("Shared folder")).font(BOLD),
        row![
            themed_icon(IconSymbol::Folder, IconTone::Normal, 16.0),
            readable_text(folder_display).width(Length::Fill),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
        row![choose_btn, Space::new().width(Length::Fill), toggle_btn]
            .spacing(8)
            .align_y(Alignment::Center),
    ]
    .spacing(10)
    .width(Length::Fill)
    .into()
}

fn access_and_qr_section<'a>(
    runtime: &'a FileShareRuntime,
    browser: &'a FileBrowser,
) -> Element<'a, Message> {
    let mut content = column![readable_text(tr!("Access address")).font(BOLD)]
        .spacing(10)
        .width(Length::Fill);

    // LAN / loopback URL selector pills
    if runtime.urls.len() > 1 {
        let mut addr_row = row![].spacing(6);
        for (idx, url) in runtime.urls.iter().enumerate() {
            let active = idx == runtime.selected_url;
            let short = url.strip_prefix("http://").unwrap_or(url);
            let btn = normal_button(readable_text(short.to_owned()).size(CAPTION_SIZE))
                .style(toggle_button_style(active))
                .on_press(Message::FileShare(FileShareMessage::AddressSelected(idx)));
            addr_row = addr_row.push(btn);
        }
        content = content.push(addr_row.wrap());
    }

    if let Some(qr) = &runtime.qr_handle {
        content = content.push(
            container(
                image(qr.clone())
                    .filter_method(image::FilterMethod::Nearest)
                    .width(Length::Fixed(QR_DISPLAY_SIZE))
                    .height(Length::Fixed(QR_DISPLAY_SIZE)),
            )
            .center_x(Length::Fill),
        );
    }

    if let Some(url) = runtime.current_url() {
        content = content.push(muted_setting_text(tr!(
            "Scan to browse, preview, and transfer files on your phone: %1",
            url
        )));

        let copy_label = if runtime.copied_url {
            tr!("Copied")
        } else {
            tr!("Copy link")
        };
        content = content.push(
            row![
                normal_button(readable_text(copy_label))
                    .on_press(Message::FileShare(FileShareMessage::CopyUrlPressed)),
                normal_button(readable_text(tr!("Open in browser")))
                    .on_press(Message::FileShare(FileShareMessage::OpenInBrowserPressed)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );

        if browser.user_config().file_share.webdav_enabled {
            let dav_url = format!("{url}/");
            content = content.push(muted_setting_text(tr!(
                "WebDAV network drive: mount %1 in Finder, Explorer, or file managers.",
                dav_url
            )));
        }
    }

    content.into()
}

fn settings_section(browser: &FileBrowser) -> Element<'_, Message> {
    let prefs = &browser.user_config().file_share;
    let locked = browser.file_share.is_running() || browser.file_share.starting;

    let mut content = column![readable_text(tr!("Server settings")).font(BOLD)]
        .spacing(12)
        .width(Length::Fill);

    if locked {
        content = content.push(muted_setting_text(tr!(
            "Stop sharing to edit server settings."
        )));
    }

    // Port row
    let port_input = text_field(
        &file_share::DEFAULT_PORT.to_string(),
        &browser.file_share.port_input,
    )
    .on_input_maybe(
        (!locked).then_some(|v| Message::FileShare(FileShareMessage::PortInputChanged(v))),
    )
    .width(Length::Fixed(108.0));

    let mut port_block = column![row![
        readable_text(tr!("Port")).width(Length::Fill),
        port_input,
    ]
    .spacing(10)
    .align_y(Alignment::Center)]
    .spacing(4);

    if browser.file_share.port_invalid {
        port_block = port_block.push(error_text(tr!("Enter a valid port (1–65535).")));
    }
    content = content.push(port_block);

    // Switches
    content = content
        .push(setting_switch_row(
            tr!("Listen on LAN"),
            tr!("Allow other devices on the local network (0.0.0.0) to connect. Turn off for this computer only (127.0.0.1)."),
            prefs.bind_lan,
            (!locked).then_some(Message::FileShare(FileShareMessage::BindLanToggled)),
        ))
        .push(setting_switch_row(
            tr!("Enable WebDAV"),
            tr!("Expose the shared folder as a read-write WebDAV network drive."),
            prefs.webdav_enabled,
            (!locked).then_some(Message::FileShare(FileShareMessage::WebdavToggled)),
        ))
        .push(setting_switch_row(
            tr!("Read-only mode"),
            tr!("Disallow uploads, folder creation, renaming, and deletion."),
            prefs.read_only,
            (!locked).then_some(Message::FileShare(FileShareMessage::ReadOnlyToggled)),
        ))
        .push(setting_switch_row(
            tr!("Share hidden files"),
            tr!("Include files and folders starting with a dot."),
            prefs.show_hidden,
            (!locked).then_some(Message::FileShare(FileShareMessage::ShowHiddenToggled)),
        ));

    // Authentication block
    let auth_user_field = text_field(&tr!("Optional"), &prefs.auth_user)
        .on_input_maybe(
            (!locked).then_some(|v| Message::FileShare(FileShareMessage::AuthUserChanged(v))),
        )
        .width(Length::Fixed(180.0));
    let auth_pass_field = text_field(&tr!("Optional"), &browser.file_share.auth_pass)
        .secure(true)
        .on_input_maybe(
            (!locked).then_some(|v| Message::FileShare(FileShareMessage::AuthPassChanged(v))),
        )
        .width(Length::Fixed(180.0));

    let has_user = !prefs.auth_user.trim().is_empty();
    let mut auth_block = column![
        readable_text(tr!("Authentication")).font(BOLD),
        muted_setting_text(tr!(
            "Optional HTTP Basic Auth for WebDAV and Web UI management actions."
        )),
        row![
            readable_text(tr!("Username")).width(Length::Fill),
            auth_user_field,
        ]
        .spacing(10)
        .align_y(Alignment::Center),
        row![
            readable_text(tr!("Password")).width(Length::Fill),
            auth_pass_field,
        ]
        .spacing(10)
        .align_y(Alignment::Center),
    ]
    .spacing(8);

    if has_user {
        auth_block = auth_block.push(setting_switch_row(
            tr!("Require login to browse Web UI"),
            tr!("Also require username and password for read-only browser access."),
            prefs.webui_auth,
            (!locked).then_some(Message::FileShare(FileShareMessage::WebuiAuthToggled)),
        ));
    }

    content = content.push(auth_block);
    content.into()
}

fn setting_switch_row(
    title: String,
    hint: String,
    checked: bool,
    on_toggle: Option<Message>,
) -> Element<'static, Message> {
    let toggle = button(switch(checked))
        .padding(0)
        .style(|_: &Theme, _| button::Style::default())
        .on_press_maybe(on_toggle);
    row![
        column![readable_text(title), muted_setting_text(hint)]
            .spacing(2)
            .width(Length::Fill),
        toggle,
    ]
    .spacing(10)
    .align_y(Alignment::Center)
    .into()
}

fn view_logs_page(browser: &FileBrowser) -> Element<'_, Message> {
    let mut list = column![]
        .spacing(6)
        .padding(WINDOW_PADDING)
        .width(Length::Fill);

    if browser.file_share.access_logs.is_empty() {
        list = list.push(panel(muted_setting_text(tr!("No requests yet."))));
    } else {
        for entry in &browser.file_share.access_logs {
            let line = row![
                readable_text(entry.timestamp.clone())
                    .size(CAPTION_SIZE)
                    .style(|theme: &Theme| iced::widget::text::Style {
                        color: Some(muted_text_color(theme)),
                    }),
                readable_text(entry.method.clone())
                    .size(CAPTION_SIZE)
                    .font(BOLD),
                readable_text(format_middle_ellipsized_text(&entry.path, 34))
                    .size(CAPTION_SIZE)
                    .width(Length::Fill),
                readable_text(entry.status.to_string())
                    .size(CAPTION_SIZE)
                    .font(BOLD)
                    .style(move |theme: &Theme| {
                        let color = if entry.status >= 400 {
                            ui_colors(theme).error
                        } else {
                            ui_colors(theme).primary
                        };
                        iced::widget::text::Style { color: Some(color) }
                    }),
            ]
            .spacing(8)
            .align_y(Alignment::Center);

            let sub = readable_text(entry.client_ip.clone())
                .size(CAPTION_SIZE)
                .style(|theme: &Theme| iced::widget::text::Style {
                    color: Some(muted_text_color(theme)),
                });

            list = list.push(panel(column![line, sub].spacing(2)));
        }
    }

    scrollable(list).height(Length::Fill).into()
}

fn status_footer(browser: &FileBrowser) -> Element<'_, Message> {
    let status_text = if browser.file_share.is_running() {
        tr!("Sharing active")
    } else if browser.file_share.starting {
        tr!("Starting server...")
    } else {
        tr!("Server stopped")
    };
    let count = browser.file_share.access_logs.len();
    let logs_btn = normal_button(readable_text(tr!("%1 request(s)", count)).size(CAPTION_SIZE))
        .on_press(Message::FileShare(FileShareMessage::PageSelected(
            FileSharePage::Logs,
        )));

    let tone = if browser.file_share.is_running() {
        IconTone::Selected
    } else {
        IconTone::Normal
    };

    let content = row![
        themed_icon(IconSymbol::Network, tone, 16.0),
        readable_text(status_text).width(Length::Fill),
        logs_btn,
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    container(content)
        .padding([10.0, WINDOW_PADDING])
        .width(Length::Fill)
        .style(|theme: &Theme| container::Style {
            background: Some(Background::Color(ui_colors(theme).surface_dim)),
            ..container::Style::default()
        })
        .into()
}
