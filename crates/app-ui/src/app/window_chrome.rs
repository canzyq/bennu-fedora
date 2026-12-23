use iced::{window, Task};

use super::FileBrowser;
use crate::model::{Message, WindowFrameState};

impl FileBrowser {
    pub(crate) fn main_window_id(&self) -> window::Id {
        self.main_window
    }

    pub(crate) fn window_frame_state(&self, window: window::Id) -> WindowFrameState {
        if self.maximized_windows.contains(&window) {
            WindowFrameState::Maximized
        } else {
            WindowFrameState::Restored
        }
    }

    fn application_window_is_open(&self, window: window::Id) -> bool {
        self.application_shutdown_phase.is_running()
            && (window == self.main_window || self.auxiliary_window(window).is_some())
    }

    pub(super) fn minimize_window(&self, window: window::Id) -> Task<Message> {
        window::minimize(window, true)
    }

    pub(super) fn toggle_window_maximized(&self, window: window::Id) -> Task<Message> {
        window::toggle_maximize(window).chain(self.observe_window_maximized(window))
    }

    pub(super) fn observe_window_maximized(&self, window: window::Id) -> Task<Message> {
        window::is_maximized(window).map(move |is_maximized| {
            let frame_state = if is_maximized {
                WindowFrameState::Maximized
            } else {
                WindowFrameState::Restored
            };
            Message::WindowMaximizedObserved(window, frame_state)
        })
    }

    pub(super) fn accept_window_maximized_observation(
        &mut self,
        window: window::Id,
        frame_state: WindowFrameState,
    ) -> Task<Message> {
        if !self.application_window_is_open(window) {
            return Task::none();
        }
        match frame_state {
            WindowFrameState::Restored => {
                self.maximized_windows.remove(&window);
                if self.preview_engine.preview_window == Some(window) {
                    self.preview_engine.preview_window_maximized = false;
                }
            }
            WindowFrameState::Maximized => {
                self.maximized_windows.insert(window);
                if self.preview_engine.preview_window == Some(window) {
                    self.preview_engine.preview_window_maximized = true;
                    self.preview_engine.pending_preview_resize = None;
                }
            }
        }
        Task::none()
    }

    pub(super) fn start_window_drag(&mut self, window: window::Id) -> Task<Message> {
        self.preview_engine.begin_preview_window_move(window);
        window::drag(window)
    }

    pub(super) fn start_window_resize(
        &mut self,
        window: window::Id,
        direction: window::Direction,
    ) -> Task<Message> {
        match self.window_frame_state(window) {
            WindowFrameState::Restored => {
                self.preview_engine.begin_preview_window_move(window);
                window::drag_resize(window, direction)
            }
            WindowFrameState::Maximized => Task::none(),
        }
    }
}

#[cfg(test)]
#[path = "window_chrome_tests.rs"]
mod tests;
