//! 主窗口哪里能拖窗口：侧栏列表下面的空白按下就拖，列表行上不拖；顶栏控件长按再挪开才拖，
//! 编辑工具栏时不拖（按住是拖起那一项）。

use iced::advanced::clipboard;
use iced::time::{Duration, Instant};
use iced::{event, mouse, window, Event, Font, Pixels, Point, Size};
use iced_runtime::user_interface::{Cache, UserInterface};

use bennu_preview::window_shell::HEADER_BAR_HEIGHT;
use bennu_theme::sidebar_rows::{SIDEBAR_LIST_PADDING_TOP, SIDEBAR_ROW_HEIGHT};

use crate::app::toolbar::ToolbarMessage;
use crate::app::FileBrowser;
use crate::model::Message;
use crate::view::toolbar_layout_tests::browser;

/// 主窗口里依次收到 `events`（同一棵树），返回发出的消息和每个事件有没有被接走。
fn send(browser: &FileBrowser, events: &[Event]) -> (Vec<Message>, Vec<event::Status>) {
    let mut renderer =
        iced::Renderer::Secondary(iced_tiny_skia::Renderer::new(Font::DEFAULT, Pixels(13.0)));
    let mut ui = UserInterface::build(
        crate::view::view_browser(browser),
        Size::new(browser.main_window_width, browser.main_window_height),
        Cache::default(),
        &mut renderer,
    );
    let mut messages = Vec::new();
    let mut statuses = Vec::new();
    let mut cursor = mouse::Cursor::Unavailable;
    for event in events {
        if let Event::Mouse(mouse::Event::CursorMoved { position }) = event {
            cursor = mouse::Cursor::Available(*position);
        }
        let (_, status) = ui.update(
            std::slice::from_ref(event),
            cursor,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        statuses.extend(status);
    }
    (messages, statuses)
}

fn moved_to(position: Point) -> Event {
    Event::Mouse(mouse::Event::CursorMoved { position })
}

fn pressed() -> Event {
    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
}

fn drags_the_window(messages: &[Message]) -> bool {
    messages
        .iter()
        .any(|message| matches!(message, Message::WindowDragRequested(_)))
}

fn toggles_maximize(messages: &[Message]) -> bool {
    messages
        .iter()
        .any(|message| matches!(message, Message::WindowMaximizeToggled(_)))
}

#[test]
fn the_blank_under_the_sidebar_list_moves_the_window_and_its_rows_do_not() {
    let browser = browser(1200.0);
    let first_row = Point::new(
        60.0,
        HEADER_BAR_HEIGHT + SIDEBAR_LIST_PADDING_TOP + SIDEBAR_ROW_HEIGHT / 2.0,
    );
    let (messages, _) = send(&browser, &[moved_to(first_row), pressed()]);
    assert!(!drags_the_window(&messages), "{messages:?}");

    let blank = Point::new(60.0, browser.main_window_height - 50.0);
    let (messages, _) = send(&browser, &[moved_to(blank), pressed()]);
    assert!(drags_the_window(&messages), "{messages:?}");
}

#[test]
fn sidebar_section_headers_drag_and_double_click_maximize_while_rows_and_buttons_stay_clickable() {
    use bennu_sidebar::{SidebarLocation, SidebarLocationKind};
    use bennu_theme::sidebar_rows::{SIDEBAR_ROW_SPACING, SIDEBAR_SECTION_LABEL_HEIGHT};
    use std::path::PathBuf;

    let mut browser = browser(1200.0);
    browser.sidebar_locations = vec![
        SidebarLocation {
            kind: SidebarLocationKind::Home,
            label: "Home".into(),
            path: PathBuf::from("/home/u"),
        },
        SidebarLocation {
            kind: SidebarLocationKind::Bookmark,
            label: "Work".into(),
            path: PathBuf::from("/home/u/Work"),
        },
    ];
    // 顶部固定 4 行（Home / Trash / LocalSend / File Share），后面紧接 Favorites 分组标题。
    let top_rows_height = 4.0 * SIDEBAR_ROW_HEIGHT + 4.0 * SIDEBAR_ROW_SPACING;
    let favorites_header_top = HEADER_BAR_HEIGHT + SIDEBAR_LIST_PADDING_TOP + top_rows_height;
    let favorites_blank = Point::new(60.0, favorites_header_top + 6.0);
    let (messages, _) = send(&browser, &[moved_to(favorites_blank), pressed()]);
    assert!(
        drags_the_window(&messages),
        "Favorites header blank should drag: {messages:?}"
    );
    let (messages, _) = send(
        &browser,
        &[
            moved_to(favorites_blank),
            pressed(),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            pressed(),
        ],
    );
    assert!(
        toggles_maximize(&messages),
        "double-clicking Favorites header blank should toggle maximize: {messages:?}"
    );

    // Favorites 标题下面的收藏行本身照常接点击，不触发拖窗。
    let favorite_row = Point::new(
        60.0,
        favorites_header_top
            + SIDEBAR_SECTION_LABEL_HEIGHT
            + SIDEBAR_ROW_SPACING
            + SIDEBAR_ROW_HEIGHT / 2.0,
    );
    let (messages, _) = send(&browser, &[moved_to(favorite_row), pressed()]);
    assert!(
        !drags_the_window(&messages),
        "Favorite row should not drag window: {messages:?}"
    );

    // Network 分组标题的留白可拖窗，但其右侧「+」按钮仍正常响应添加连接。
    let network_header_top = favorites_header_top
        + SIDEBAR_SECTION_LABEL_HEIGHT
        + SIDEBAR_ROW_SPACING
        + SIDEBAR_ROW_HEIGHT
        + SIDEBAR_ROW_SPACING;
    let network_blank = Point::new(60.0, network_header_top + 8.0);
    let (messages, _) = send(&browser, &[moved_to(network_blank), pressed()]);
    assert!(
        drags_the_window(&messages),
        "Network header blank should drag: {messages:?}"
    );

    let add_network_button = Point::new(
        browser.sidebar_layout_width() - 24.0,
        network_header_top + SIDEBAR_SECTION_LABEL_HEIGHT - 10.0,
    );
    let (messages, _) = send(
        &browser,
        &[
            moved_to(add_network_button),
            pressed(),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
    );
    assert!(
        !drags_the_window(&messages),
        "Network '+' button must not drag window: {messages:?}"
    );
    assert!(
        messages.iter().any(|message| matches!(
            message,
            Message::NetworkConnection(crate::network_connections::NetworkConnectionMessage::AddRequested)
        )),
        "Network '+' button must still emit AddRequested: {messages:?}"
    );

    // 即使窗口较矮导致侧栏溢出可滚动，分组标题上方空白仍可拖窗，且滚动条轨道不被抢走。
    browser.main_window_height = 360.0;
    let (messages, _) = send(&browser, &[moved_to(favorites_blank), pressed()]);
    assert!(
        drags_the_window(&messages),
        "Favorites header blank should still drag when sidebar overflows: {messages:?}"
    );
    let scrollbar_track = Point::new(browser.sidebar_layout_width() - 10.0, 120.0);
    let (messages, _) = send(&browser, &[moved_to(scrollbar_track), pressed()]);
    assert!(
        !drags_the_window(&messages),
        "Sidebar scrollbar track must not start window drag: {messages:?}"
    );
}

/// 顶栏第一行里第一个接按下的控件（禁用的按钮不接，按下落到拖动面上）。
fn first_control_in_the_top_bar(browser: &FileBrowser) -> Point {
    (browser.sidebar_layout_width() as u32..browser.main_window_width as u32)
        .step_by(4)
        .map(|x| Point::new(x as f32, HEADER_BAR_HEIGHT / 2.0))
        .find(|&at| {
            let (messages, statuses) = send(browser, &[moved_to(at), pressed()]);
            statuses[1] == event::Status::Captured && !drags_the_window(&messages)
        })
        .expect("the top bar has a control")
}

fn held_then_moved(browser: &FileBrowser) -> Vec<Message> {
    let at = first_control_in_the_top_bar(browser);
    let (messages, _) = send(
        browser,
        &[
            moved_to(at),
            pressed(),
            // 事件先造好再送进去，按下记的时刻比这里晚，多留余量。
            Event::Window(window::Event::RedrawRequested(
                Instant::now() + Duration::from_secs(5),
            )),
            moved_to(Point::new(at.x + 30.0, at.y)),
        ],
    );
    messages
}

#[test]
fn holding_a_top_bar_control_moves_the_window_except_while_arranging_the_toolbar() {
    let mut browser = browser(1200.0);
    let messages = held_then_moved(&browser);
    assert!(drags_the_window(&messages), "{messages:?}");

    drop(browser.update(Message::Toolbar(ToolbarMessage::CustomizeRequested)));
    let messages = held_then_moved(&browser);
    assert!(!drags_the_window(&messages), "{messages:?}");
}
