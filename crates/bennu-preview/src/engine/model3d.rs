//! 3D 模型预览交互状态机：处理拖动旋转、滚轮缩放、视图模式切换与网格开关。

use iced::Task;

use crate::model3d_preview::{Model3dPreviewMessage, RenderQuality};
use crate::preview::{PreviewContent, PreviewState};
use crate::preview_message::PreviewMessage;

impl super::PreviewEngine {
    pub(super) fn handle_model3d_message(
        &mut self,
        message: Model3dPreviewMessage,
    ) -> Task<PreviewMessage> {
        let Some(PreviewState::Ready(PreviewContent::Model3d(model))) = &mut self.preview else {
            return Task::none();
        };

        match message {
            Model3dPreviewMessage::PointerPressed(point) => {
                model.camera.drag_last = Some(point);
            }
            Model3dPreviewMessage::PointerMoved(point) => {
                if let Some(prev) = model.camera.drag_last {
                    let dx = point.x - prev.x;
                    let dy = point.y - prev.y;
                    model.camera.drag_last = Some(point);
                    if dx.abs() > 0.01 || dy.abs() > 0.01 {
                        model.camera.orbit_by(dx, dy);
                        model.invalidate_frame(RenderQuality::Interactive);
                    }
                }
            }
            Model3dPreviewMessage::PointerReleased => {
                if model.camera.drag_last.take().is_some() {
                    model.invalidate_frame(RenderQuality::Idle);
                }
            }
            Model3dPreviewMessage::Scrolled(factor) => {
                model.camera.zoom_by(factor);
                model.invalidate_frame(RenderQuality::Idle);
            }
            Model3dPreviewMessage::ZoomIn => {
                model.camera.zoom_by(0.82);
                model.invalidate_frame(RenderQuality::Idle);
            }
            Model3dPreviewMessage::ZoomOut => {
                model.camera.zoom_by(1.22);
                model.invalidate_frame(RenderQuality::Idle);
            }
            Model3dPreviewMessage::ResetCamera => {
                model.camera.reset();
                model.invalidate_frame(RenderQuality::Idle);
            }
            Model3dPreviewMessage::RenderModeSelected(mode) => {
                if model.camera.render_mode != mode {
                    model.camera.render_mode = mode;
                    model.invalidate_frame(RenderQuality::Idle);
                }
            }
            Model3dPreviewMessage::GridToggled => {
                model.camera.show_grid = !model.camera.show_grid;
                model.invalidate_frame(RenderQuality::Idle);
            }
        }

        Task::none()
    }
}
