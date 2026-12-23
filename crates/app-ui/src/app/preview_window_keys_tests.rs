//! 预览窗里的预览键关窗口，与事件有没有被窗内控件捕获无关。内容路由在辅助窗口里被启用门挡掉，
//! 没被捕获的 Space 若交给它，会被静默丢弃（2026-11-19 键位重写后的回归）。

use iced::event::Status;
use iced::futures::StreamExt;
use iced::keyboard::{key::Named, Key, Modifiers};
use iced::{window, Task};
use iced_runtime::Action;

use super::FileBrowser;
use crate::config;
use crate::model::{Message, PreviewState};

fn browser_with_preview_window() -> (FileBrowser, window::Id) {
    let (mut browser, _) = FileBrowser::new(config::default_user_config());
    let path = std::path::PathBuf::from("/workspace/report.txt");
    let preview_window = window::Id::unique();
    browser.preview_engine.preview_shown_path = Some(path.clone());
    browser.preview_engine.preview = Some(PreviewState::Loading(path));
    browser.preview_engine.preview_window = Some(preview_window);
    (browser, preview_window)
}

fn press_space(browser: &mut FileBrowser, status: Status) -> Task<Message> {
    browser.update(Message::KeyboardKeyPressed {
        key: Key::Named(Named::Space),
        modified_key: Key::Named(Named::Space),
        modifiers: Modifiers::default(),
        status,
    })
}

/// 把“搜索条输入框没在打字”的检查跑一遍并取回它确认后发出的消息；任务没做检查时返回 None。
/// 预览窗里此时没有搜索条，检查必然通过。
async fn find_input_check_outcome(task: Task<Message>) -> Option<Message> {
    let mut stream = iced_runtime::task::into_stream(task)?;
    let Some(Action::Widget(check)) = stream.next().await else {
        return None;
    };
    check.finish();
    // 丢掉检查才会放掉消息通道的发送端，流才能在读完消息后结束。
    drop(check);
    match stream.next().await {
        Some(Action::Output(message)) => Some(message),
        _ => None,
    }
}

#[tokio::test]
async fn preview_key_closes_the_focused_preview_window_whether_or_not_it_was_captured() {
    for status in [Status::Ignored, Status::Captured] {
        let (mut browser, preview_window) = browser_with_preview_window();
        browser.focused_window = preview_window;

        let task = press_space(&mut browser, status);
        let confirmed = find_input_check_outcome(task)
            .await
            .expect("preview window asks whether the find input has focus");
        assert!(matches!(confirmed, Message::PreviewWindowCloseKeyConfirmed));
        // 检查只是查焦点，窗口要等确认消息回来才关。
        assert_eq!(browser.preview_engine.preview_window, Some(preview_window));

        drop(browser.update(confirmed));

        assert!(
            browser.preview_engine.preview_window.is_none(),
            "{status:?}"
        );
        assert!(browser.preview_engine.preview.is_none(), "{status:?}");
        assert_eq!(browser.focused_window, browser.main_window);
    }
}

#[tokio::test]
async fn close_confirmation_does_nothing_once_focus_left_the_preview_window() {
    let (mut browser, preview_window) = browser_with_preview_window();
    browser.focused_window = preview_window;
    let task = press_space(&mut browser, Status::Ignored);
    let confirmed = find_input_check_outcome(task)
        .await
        .expect("find input check");

    browser.focused_window = browser.main_window;
    drop(browser.update(confirmed));

    assert_eq!(browser.preview_engine.preview_window, Some(preview_window));
    assert!(browser.preview_engine.preview.is_some());
}

#[tokio::test]
async fn captured_space_in_the_main_window_leaves_an_open_preview_alone() {
    let (mut browser, preview_window) = browser_with_preview_window();
    browser.focused_window = browser.main_window;

    let task = press_space(&mut browser, Status::Captured);

    assert!(find_input_check_outcome(task).await.is_none());
    assert_eq!(browser.preview_engine.preview_window, Some(preview_window));
    assert!(browser.preview_engine.preview.is_some());
}

fn press_named(browser: &mut FileBrowser, named: Named, status: Status) -> Task<Message> {
    browser.update(Message::KeyboardKeyPressed {
        key: Key::Named(named),
        modified_key: Key::Named(named),
        modifiers: Modifiers::default(),
        status,
    })
}

fn browser_with_folder_and_open_preview() -> (FileBrowser, window::Id, Vec<std::path::PathBuf>) {
    use file_core::{DirectoryEntry, EntryMetadata, FileKind};
    use std::path::PathBuf;

    let (mut browser, _) = FileBrowser::new(config::default_user_config());
    let dir = PathBuf::from("/workspace");
    let first = dir.join("a.glb");
    // `.exe` 属于明确的非文本二进制类型（classify_preview_path 返回 None）
    let unsupported = dir.join("setup.exe");
    let subdir = dir.join("subdir");
    let second = dir.join("b.txt");
    let third = dir.join("c.png");

    browser.tab_mut().location = crate::model::BrowserLocation::Directory(dir);
    browser.tab_mut().choose_view_mode(crate::model::BrowserViewMode::List);
    browser.tab_mut().entries = vec![
        DirectoryEntry::new(first.clone(), FileKind::File, EntryMetadata::default(), false),
        DirectoryEntry::new(
            unsupported.clone(),
            FileKind::File,
            EntryMetadata::default(),
            false,
        ),
        DirectoryEntry::new(
            subdir.clone(),
            FileKind::Directory,
            EntryMetadata::default(),
            false,
        ),
        DirectoryEntry::new(second.clone(), FileKind::File, EntryMetadata::default(), false),
        DirectoryEntry::new(third.clone(), FileKind::File, EntryMetadata::default(), false),
    ]
    .into();
    browser.select_path(first.clone());

    let preview_window = window::Id::unique();
    browser.preview_engine.preview_window = Some(preview_window);
    browser.preview_engine.preview_shown_path = Some(first.clone());
    browser.preview_engine.preview = Some(PreviewState::Loading(first.clone()));
    browser.focused_window = preview_window;

    (
        browser,
        preview_window,
        vec![first, unsupported, subdir, second, third],
    )
}

#[test]
fn arrow_keys_in_focused_preview_window_switch_files_and_follow_previewable_targets() {
    let (mut browser, preview_window, paths) = browser_with_folder_and_open_preview();
    let [first, unsupported, subdir, second, third] = paths.try_into().unwrap();

    // 1. 按 ↓ 移动到无预览的 setup.exe：文件夹选中项切换，预览窗保持原内容不关闭。
    drop(press_named(&mut browser, Named::ArrowDown, Status::Ignored));
    assert_eq!(browser.tab().selected.as_deref(), Some(unsupported.as_path()));
    assert_eq!(browser.preview_engine.preview_window, Some(preview_window));
    assert_eq!(
        browser.preview_engine.preview_shown_path.as_deref(),
        Some(first.as_path())
    );

    // 2. 再按 ↓ 移动到子目录 subdir：选中项切换，预览窗不关闭也不被目录树劫持方向键。
    drop(press_named(&mut browser, Named::ArrowDown, Status::Ignored));
    assert_eq!(browser.tab().selected.as_deref(), Some(subdir.as_path()));
    assert_eq!(
        browser.preview_engine.preview_shown_path.as_deref(),
        Some(first.as_path())
    );

    // 3. 再按 ↓ 移动到可预览文件 b.txt：选中项与当前预览窗口同步切换到 b.txt。
    drop(press_named(&mut browser, Named::ArrowDown, Status::Ignored));
    assert_eq!(browser.tab().selected.as_deref(), Some(second.as_path()));
    assert_eq!(browser.preview_engine.preview_window, Some(preview_window));
    assert_eq!(
        browser.preview_engine.preview_shown_path.as_deref(),
        Some(second.as_path())
    );
    assert!(matches!(
        &browser.preview_engine.preview,
        Some(PreviewState::Loading(path)) if path == &second
    ));

    // 4. 在列表视图下按 → 也能继续切到下一个可预览文件 c.png。
    drop(press_named(&mut browser, Named::ArrowRight, Status::Ignored));
    assert_eq!(browser.tab().selected.as_deref(), Some(third.as_path()));
    assert_eq!(
        browser.preview_engine.preview_shown_path.as_deref(),
        Some(third.as_path())
    );

    // 5. 被预览内控件捕获的方向键（Status::Captured）不切文件。
    drop(press_named(&mut browser, Named::ArrowUp, Status::Captured));
    assert_eq!(browser.tab().selected.as_deref(), Some(third.as_path()));
}

#[tokio::test]
async fn main_window_keyboard_navigation_updates_open_preview_without_stealing_focus() {
    let (mut browser, preview_window, paths) = browser_with_folder_and_open_preview();
    let [_first, _unsupported, _subdir, second, third] = paths.try_into().unwrap();

    // 焦点回到主窗口：预览窗保持打开
    drop(browser.update(Message::WindowUnfocused(preview_window)));
    drop(browser.update(Message::WindowFocused(browser.main_window)));
    assert_eq!(browser.preview_engine.preview_window, Some(preview_window));
    assert_eq!(browser.focused_window, browser.main_window);

    // 主窗口选中 b.txt 后直接同步预览，且不抢占主窗口焦点
    browser.select_path(second.clone());
    drop(browser.sync_standalone_preview_window());
    assert_eq!(
        browser.preview_engine.preview_shown_path.as_deref(),
        Some(second.as_path())
    );
    assert_eq!(browser.focused_window, browser.main_window);
    assert!(!browser.preview_engine.focus_window_on_present);

    // 主窗口按 ↓（经文本框焦点探测回流）切到 c.png：预览同步切换且仍不抢占主窗口焦点
    let task = press_named(&mut browser, Named::ArrowDown, Status::Ignored);
    let routed = find_input_check_outcome(task)
        .await
        .expect("main window arrow key routes through text-input focus probe");
    drop(browser.update(routed));

    assert_eq!(browser.tab().selected.as_deref(), Some(third.as_path()));
    assert_eq!(
        browser.preview_engine.preview_shown_path.as_deref(),
        Some(third.as_path())
    );
    assert_eq!(browser.focused_window, browser.main_window);
    assert!(!browser.preview_engine.focus_window_on_present);
}
