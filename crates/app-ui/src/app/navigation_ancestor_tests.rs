//! 往上级走：列表、图标里选中刚出来的子文件夹，列表到了滚到它；多栏里那串栏和选中的都留着。

use std::path::{Path, PathBuf};

use super::FileBrowser;
use crate::config;
use crate::model::{BrowserLocation, BrowserViewMode, DirectoryCollectionPhase, NavigationMode};

fn browser_in(directory: &Path, view_mode: BrowserViewMode) -> FileBrowser {
    let (mut browser, _) = FileBrowser::new(config::default_user_config());
    browser.tab_mut().location = BrowserLocation::Directory(directory.to_path_buf());
    browser.tab_mut().choose_view_mode(view_mode);
    browser.tab_mut().directory_collection_phase = DirectoryCollectionPhase::Ready;
    browser
}

#[test]
fn going_up_selects_the_folder_just_left() {
    for view_mode in [BrowserViewMode::List, BrowserViewMode::Icons] {
        let mut browser = browser_in(Path::new("/w/a/b"), view_mode);

        drop(browser.navigate_up());

        assert_eq!(browser.tab().current_directory(), Some(Path::new("/w/a")));
        assert_eq!(browser.tab().selected.as_deref(), Some(Path::new("/w/a/b")));
        assert_eq!(
            browser.pending_selection_reveal,
            Some((browser.active_pane_id(), PathBuf::from("/w/a/b")))
        );
    }
}

/// 跳好几级（点面包屑、地址栏）选中途经的那一个；去别处什么都不选。
#[test]
fn a_far_ancestor_selects_the_child_on_the_way_and_elsewhere_selects_nothing() {
    let mut browser = browser_in(Path::new("/w/a/b/c"), BrowserViewMode::List);
    drop(browser.navigate_to(PathBuf::from("/w"), NavigationMode::RecordHistory));
    assert_eq!(browser.tab().selected.as_deref(), Some(Path::new("/w/a")));

    drop(browser.navigate_to(PathBuf::from("/x"), NavigationMode::RecordHistory));
    assert_eq!(browser.tab().selected, None);
    assert_eq!(browser.pending_selection_reveal, None);
}

/// 后退回到上级同样选中刚出来的。
#[test]
fn going_back_to_the_parent_selects_the_folder_just_left() {
    let mut browser = browser_in(Path::new("/w/a"), BrowserViewMode::List);
    drop(browser.navigate_to(PathBuf::from("/w/a/b"), NavigationMode::RecordHistory));

    drop(browser.navigate_back());

    assert_eq!(browser.tab().current_directory(), Some(Path::new("/w/a")));
    assert_eq!(browser.tab().selected.as_deref(), Some(Path::new("/w/a/b")));
}

#[test]
fn going_up_in_columns_keeps_the_open_columns_and_the_selection() {
    let mut browser = browser_in(Path::new("/w/a"), BrowserViewMode::Columns);
    browser.tab_mut().deepest_open_column_directory = Some(PathBuf::from("/w/a/b"));
    browser.select_path(PathBuf::from("/w/a/b/f.txt"));

    drop(browser.navigate_up());

    let tab = browser.tab();
    assert_eq!(tab.current_directory(), Some(Path::new("/w")));
    assert_eq!(
        tab.deepest_open_column_directory.as_deref(),
        Some(Path::new("/w/a/b"))
    );
    assert_eq!(tab.selected.as_deref(), Some(Path::new("/w/a/b/f.txt")));
}

/// 列表到了才知道选中的子文件夹在哪一行：这时滚到它，挂着的等待撤掉。
#[tokio::test]
async fn the_folder_just_left_is_scrolled_to_once_the_list_arrives() {
    let temp = tempfile::tempdir().unwrap();
    for name in ["a", "b", "c"] {
        std::fs::create_dir(temp.path().join(name)).unwrap();
    }
    let mut browser = browser_in(&temp.path().join("b"), BrowserViewMode::List);
    drop(browser.navigate_up());
    let request = browser.next_directory_load_request(temp.path().to_path_buf());
    let scan = file_core::scan_directory(
        temp.path(),
        browser.listing_options(browser.active_pane_id()),
    )
    .await
    .unwrap();

    drop(browser.accept_complete_directory_fixture(request, scan));

    assert_eq!(browser.pending_selection_reveal, None);
    assert_eq!(
        browser.tab().selected.as_deref(),
        Some(temp.path().join("b").as_path())
    );
}

/// 地址栏打的是文件：读不了（不是文件夹）就退回上级并选中它，多栏里也一样，不把文件当栏开。
#[tokio::test]
async fn a_typed_file_opens_its_folder_with_the_file_selected() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("notes.txt");
    std::fs::write(&file, b"x").unwrap();
    for view_mode in [BrowserViewMode::List, BrowserViewMode::Columns] {
        let mut browser = browser_in(temp.path(), view_mode);
        drop(browser.navigate_to(file.clone(), NavigationMode::RecordHistory));
        let request = browser.next_directory_load_request(file.clone());
        let failure = crate::model::DirectoryLoadFailure::DirectoryUnavailable {
            message: "not a directory".to_owned(),
        };

        drop(browser.accept_directory_load_failure(request, failure));

        assert_eq!(browser.tab().current_directory(), Some(temp.path()));
        assert_eq!(browser.tab().selected.as_deref(), Some(file.as_path()));
        assert_eq!(browser.tab().deepest_open_column_directory, None);
        let request = browser.next_directory_load_request(temp.path().to_path_buf());
        let scan = file_core::scan_directory(
            temp.path(),
            browser.listing_options(browser.active_pane_id()),
        )
        .await
        .unwrap();
        drop(browser.accept_complete_directory_fixture(request, scan));
        assert_eq!(browser.tab().selected.as_deref(), Some(file.as_path()));
    }
}

/// 看着的文件夹没了：退回上级，列表里已经没有它，就什么都不选。
#[tokio::test]
async fn a_vanished_folder_is_not_left_selected_in_its_parent() {
    let temp = tempfile::tempdir().unwrap();
    let gone = temp.path().join("gone");
    let mut browser = browser_in(&gone, BrowserViewMode::List);
    browser.tab_mut().directory_collection_phase = DirectoryCollectionPhase::Discovering;
    let request = browser.next_directory_load_request(gone.clone());
    let failure = crate::model::DirectoryLoadFailure::DirectoryUnavailable {
        message: "no such directory".to_owned(),
    };
    drop(browser.accept_directory_load_failure(request, failure));

    let request = browser.next_directory_load_request(temp.path().to_path_buf());
    let scan = file_core::scan_directory(
        temp.path(),
        browser.listing_options(browser.active_pane_id()),
    )
    .await
    .unwrap();
    drop(browser.accept_complete_directory_fixture(request, scan));

    assert_eq!(browser.tab().current_directory(), Some(temp.path()));
    assert_eq!(browser.tab().selected, None);
    assert_eq!(browser.pending_selection_reveal, None);
}

#[derive(Default)]
struct RecordedColumnScroll {
    x_offsets: Vec<f32>,
}

impl iced::advanced::widget::operation::Scrollable for RecordedColumnScroll {
    fn snap_to(&mut self, _offset: iced::widget::scrollable::RelativeOffset<Option<f32>>) {}

    fn scroll_to(&mut self, offset: iced::widget::scrollable::AbsoluteOffset<Option<f32>>) {
        if let Some(x) = offset.x {
            self.x_offsets.push(x);
        }
    }

    fn scroll_by(
        &mut self,
        _offset: iced::widget::scrollable::AbsoluteOffset,
        _bounds: iced::Rectangle,
        _content_bounds: iced::Rectangle,
    ) {
    }
}

async fn collect_column_scroll_x_offsets(
    task: iced::Task<crate::model::Message>,
    pane_id: crate::model::BrowserPaneId,
    current_offset_x: f32,
    viewport_width: f32,
    content_width: f32,
) -> Vec<f32> {
    use iced::futures::StreamExt;
    use iced_runtime::Action;

    let Some(mut stream) = iced_runtime::task::into_stream(task) else {
        return Vec::new();
    };
    let target_id: iced::advanced::widget::Id = crate::view::column_browser_scroll_id(pane_id).into();
    let mut recorded = RecordedColumnScroll::default();
    let bounds = iced::Rectangle {
        x: 0.0,
        y: 0.0,
        width: viewport_width,
        height: 600.0,
    };
    let content_bounds = iced::Rectangle {
        x: 0.0,
        y: 0.0,
        width: content_width,
        height: 600.0,
    };
    let translation = iced::Vector::new(current_offset_x, 0.0);
    // 收集任务流中所有 widget 操作：用短超时兜底，避免任何挂起的后台任务阻塞测试。
    let _ = tokio::time::timeout(std::time::Duration::from_millis(200), async {
        while let Some(action) = stream.next().await {
            if let Action::Widget(mut operation) = action {
                operation.scrollable(
                    Some(&target_id),
                    bounds,
                    content_bounds,
                    translation,
                    &mut recorded,
                );
            }
        }
    })
    .await;
    recorded.x_offsets
}

#[tokio::test]
async fn sidebar_jump_from_deep_columns_resets_horizontal_scroll_to_first_column() {
    let mut browser = browser_in(Path::new("/home/user/project"), BrowserViewMode::Columns);
    let deep = PathBuf::from("/home/user/project/a/b/c/d/e");
    browser.tab_mut().deepest_open_column_directory = Some(deep.clone());
    browser.select_path(deep.join("file.rs"));
    browser.pane_mut().column_browser_viewport = crate::model::ColumnBrowserViewport {
        offset_x: 1200.0,
        width: 720.0,
    };

    // 1) 跳到另一个快捷目录：清掉深层栏并把横向滚动归零。
    let task = browser.navigate_to_sidebar_directory(PathBuf::from("/home/user/other"));
    let offsets =
        collect_column_scroll_x_offsets(task, browser.active_pane_id(), 1200.0, 720.0, 2100.0)
            .await;

    assert_eq!(
        browser.tab().current_directory(),
        Some(Path::new("/home/user/other"))
    );
    assert_eq!(browser.tab().deepest_open_column_directory, None);
    assert_eq!(browser.pane().column_browser_viewport.offset_x, 0.0);
    assert_eq!(offsets, vec![0.0]);
}

#[tokio::test]
async fn sidebar_jump_to_ancestor_from_deep_columns_shows_target_root_without_trailing_deep_columns() {
    let mut browser = browser_in(Path::new("/home/user/project"), BrowserViewMode::Columns);
    let deep = PathBuf::from("/home/user/project/a/b/c/d/e");
    browser.tab_mut().deepest_open_column_directory = Some(deep.clone());
    browser.select_path(deep.join("file.rs"));
    browser.pane_mut().column_browser_viewport = crate::model::ColumnBrowserViewport {
        offset_x: 1200.0,
        width: 720.0,
    };

    // 2) 点侧栏上级目录（例如主目录 / 工作区）：不沿用旧深层栏链，直接把目标目录显示在最左首栏。
    let task = browser.navigate_to_sidebar_directory(PathBuf::from("/home/user"));
    let offsets =
        collect_column_scroll_x_offsets(task, browser.active_pane_id(), 1200.0, 720.0, 2100.0)
            .await;

    assert_eq!(
        browser.tab().current_directory(),
        Some(Path::new("/home/user"))
    );
    assert_eq!(browser.tab().deepest_open_column_directory, None);
    assert_eq!(browser.tab().selected, None);
    assert_eq!(browser.pane().column_browser_viewport.offset_x, 0.0);
    assert_eq!(offsets, vec![0.0]);
}

#[tokio::test]
async fn going_up_from_deep_columns_keeps_chain_and_scrolls_first_column_into_view() {
    let mut browser = browser_in(Path::new("/w/a"), BrowserViewMode::Columns);
    let deep = PathBuf::from("/w/a/b/c/d/e");
    browser.tab_mut().deepest_open_column_directory = Some(deep.clone());
    browser.select_path(deep.join("f.txt"));
    browser.pane_mut().column_browser_viewport = crate::model::ColumnBrowserViewport {
        offset_x: 1200.0,
        width: 720.0,
    };

    let task = browser.navigate_up();
    let offsets =
        collect_column_scroll_x_offsets(task, browser.active_pane_id(), 1200.0, 720.0, 2100.0)
            .await;

    assert_eq!(browser.tab().current_directory(), Some(Path::new("/w")));
    assert_eq!(
        browser.tab().deepest_open_column_directory.as_deref(),
        Some(deep.as_path())
    );
    assert_eq!(offsets, vec![0.0]);
}

#[tokio::test]
async fn reveal_in_columns_still_focuses_latest_column_without_conflicting_reset() {
    let mut browser = browser_in(Path::new("/other"), BrowserViewMode::Columns);
    let target = PathBuf::from("/w/a/b/c/d/e");

    let task = browser.reveal_in_columns(target.clone(), Some(target.join("hit.rs")));
    let offsets =
        collect_column_scroll_x_offsets(task, browser.active_pane_id(), 0.0, 720.0, 2400.0).await;

    assert_eq!(offsets.len(), 1);
    assert!(
        offsets[0] > 0.0,
        "reveal_in_columns should scroll right to the deepest target column, got {offsets:?}"
    );
}
