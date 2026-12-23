//! 3D 模型交互预览面板（空格独立窗口与右侧停靠面板共用）。
//! 左键拖动旋转视角、滚轮缩放、双击复位视角；底部栏提供着色/线框/法线模式、网格开关与统计信息。

use bennu_localization::tr;
use bennu_theme::controls::{icon_button, normal_button, toggle_button_style};
use bennu_theme::icons::{themed_icon, IconSymbol, IconTone};
use bennu_theme::styles::muted_text_color;
use bennu_theme::typography::CAPTION_SIZE;
use iced::widget::{column, container, image, row, Space};
use iced::{mouse, Alignment, ContentFit, Element, Length};

use crate::model3d_preview::{
    Model3dPreview, Model3dPreviewMessage, Model3dRenderMode, Model3dStats,
};
use crate::panel_text::readable_text;
use crate::pointer_area::pointer_area;
use crate::preview_message::PreviewMessage;
use crate::text_status_bar::group_digits;

const BAR_PADDING: [u16; 2] = [8, 12];
const DOCKED_PADDING: u16 = 8;
const ICON_SIZE: f32 = 14.0;

/// 空格预览窗口：主渲染区（可拖转/缩放）+ 底部模式控制与几何信息栏。
pub(crate) fn model3d_preview_panel<Message>(model: &Model3dPreview) -> Element<'static, Message>
where
    Message: 'static + Clone + From<PreviewMessage>,
{
    let viewport = interactive_viewport(model);
    let controls = control_bar(model);
    column![viewport, controls]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// 右侧停靠面板：紧凑版交互视口 + 一行模型格式与顶点数/三角面数。
pub(crate) fn docked_model3d_preview_panel<Message>(
    model: &Model3dPreview,
) -> Element<'static, Message>
where
    Message: 'static + Clone + From<PreviewMessage>,
{
    let viewport = interactive_viewport(model);
    let summary = readable_text(stats_line(model.scene.format.label(), &model.scene.stats))
        .size(CAPTION_SIZE)
        .style(|theme: &iced::Theme| iced::widget::text::Style {
            color: Some(muted_text_color(theme)),
        });
    column![
        viewport,
        container(summary)
            .padding([6, DOCKED_PADDING as u16])
            .width(Length::Fill)
            .align_x(Alignment::Center),
    ]
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn interactive_viewport<Message>(model: &Model3dPreview) -> Element<'static, Message>
where
    Message: 'static + Clone + From<PreviewMessage>,
{
    let canvas = container(
        image(model.frame.clone())
            .width(Length::Fill)
            .height(Length::Fill)
            .content_fit(ContentFit::Contain),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill);

    let dragging = model.camera.drag_last.is_some();
    let mut area = pointer_area(canvas)
        .on_press(|point| Message::from(PreviewMessage::Model3d(Model3dPreviewMessage::PointerPressed(point))))
        .on_release(Message::from(PreviewMessage::Model3d(
            Model3dPreviewMessage::PointerReleased,
        )))
        .on_double_click(|_| {
            Message::from(PreviewMessage::Model3d(Model3dPreviewMessage::ResetCamera))
        })
        .on_scroll(|delta, _| {
            let lines = match delta {
                mouse::ScrollDelta::Lines { y, .. } => y,
                mouse::ScrollDelta::Pixels { y, .. } => y / 36.0,
            };
            let factor = if lines > 0.0 {
                0.88_f32.powf(lines.clamp(0.25, 3.0))
            } else {
                1.14_f32.powf((-lines).clamp(0.25, 3.0))
            };
            Message::from(PreviewMessage::Model3d(Model3dPreviewMessage::Scrolled(
                factor,
            )))
        })
        .interaction(if dragging {
            mouse::Interaction::Grabbing
        } else {
            mouse::Interaction::Grab
        });

    if dragging {
        area = area.on_move(|point| {
            Message::from(PreviewMessage::Model3d(Model3dPreviewMessage::PointerMoved(
                point,
            )))
        });
    }

    area.into()
}

fn control_bar<Message>(model: &Model3dPreview) -> Element<'static, Message>
where
    Message: 'static + Clone + From<PreviewMessage>,
{
    let mut mode_row = row![].spacing(4).align_y(Alignment::Center);
    for mode in Model3dRenderMode::ALL {
        let active = model.camera.render_mode == mode;
        let label = match mode {
            Model3dRenderMode::Shaded => tr!("Shaded"),
            Model3dRenderMode::ShadedWireframe => tr!("Wire Overlay"),
            Model3dRenderMode::Wireframe => tr!("Wireframe"),
            Model3dRenderMode::Normals => tr!("Normals"),
        };
        let btn = normal_button(readable_text(label).size(CAPTION_SIZE))
            .style(toggle_button_style(active))
            .on_press(Message::from(PreviewMessage::Model3d(
                Model3dPreviewMessage::RenderModeSelected(mode),
            )));
        mode_row = mode_row.push(btn);
    }

    let grid_active = model.camera.show_grid;
    let grid_btn = normal_button(readable_text(tr!("Grid")).size(CAPTION_SIZE))
        .style(toggle_button_style(grid_active))
        .on_press(Message::from(PreviewMessage::Model3d(
            Model3dPreviewMessage::GridToggled,
        )));

    let zoom_out = icon_button(themed_icon(
        IconSymbol::ZoomOut,
        IconTone::Normal,
        ICON_SIZE,
    ))
    .on_press(Message::from(PreviewMessage::Model3d(
        Model3dPreviewMessage::ZoomOut,
    )));
    let zoom_in = icon_button(themed_icon(
        IconSymbol::ZoomIn,
        IconTone::Normal,
        ICON_SIZE,
    ))
    .on_press(Message::from(PreviewMessage::Model3d(
        Model3dPreviewMessage::ZoomIn,
    )));
    let reset = icon_button(themed_icon(
        IconSymbol::RotateCcw,
        IconTone::Normal,
        ICON_SIZE,
    ))
    .on_press(Message::from(PreviewMessage::Model3d(
        Model3dPreviewMessage::ResetCamera,
    )));

    let stats = readable_text(stats_line(model.scene.format.label(), &model.scene.stats))
        .size(CAPTION_SIZE)
        .style(|theme: &iced::Theme| iced::widget::text::Style {
            color: Some(muted_text_color(theme)),
        });

    let top_row = row![
        mode_row,
        grid_btn,
        Space::new().width(Length::Fill),
        zoom_out,
        zoom_in,
        reset,
    ]
    .spacing(6)
    .align_y(Alignment::Center);

    let bottom_row = row![
        stats,
        Space::new().width(Length::Fill),
        readable_text(tr!("Drag to orbit · Scroll to zoom · Double-click to reset"))
            .size(CAPTION_SIZE)
            .style(|theme: &iced::Theme| iced::widget::text::Style {
                color: Some(muted_text_color(theme)),
            }),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    container(column![top_row, bottom_row].spacing(6).width(Length::Fill))
        .padding(BAR_PADDING)
        .width(Length::Fill)
        .into()
}

fn stats_line(format_label: &str, stats: &Model3dStats) -> String {
    let verts = group_digits(stats.vertices as u64);
    if stats.is_point_cloud {
        tr!("%1 · %2 points (Point Cloud)", format_label, verts)
    } else {
        let tris = group_digits(stats.triangles as u64);
        tr!("%1 · %2 vertices · %3 triangles", format_label, verts, tris)
    }
}
