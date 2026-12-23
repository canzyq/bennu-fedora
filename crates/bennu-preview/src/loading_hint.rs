//! 加载久了才显出来的「加载中」：转圈加一行有光扫过的灰字，放在内容区正中。预览窗口、侧边面板
//! 和主程序里等结果的地方（搜索）共用一个样子。

use std::path::Path;

use iced::widget::{column, container};
use iced::{Alignment, Element, Length};

use bennu_localization::tr;
use bennu_theme::controls::spinner;
use bennu_theme::styles::muted_text_color;
use bennu_theme::typography::CAPTION_SIZE;

use crate::model3d_preview::Model3dFormat;
use crate::panel_text::readable_text;
use crate::preview_reveal::{preview_reveal, RevealPhase};
use crate::shimmer_text::shimmer_text;

const SPINNER_SIZE: f32 = 28.0;
const MODEL3D_SPINNER_SIZE: f32 = 34.0;

pub(crate) fn loading_hint<'a, Message: 'a>() -> Element<'a, Message> {
    waiting_hint(tr!("Loading preview..."))
}

/// 3D 模型解析与首帧渲染耗时较长时，立刻展示旋转加载动画与格式提示（不等待 500ms 延迟）。
pub(crate) fn loading_model3d_hint<'a, Message: 'a>(path: &Path) -> Element<'a, Message> {
    let format = Model3dFormat::from_path(path)
        .map(Model3dFormat::label)
        .unwrap_or("3D");
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let detail = if file_name.is_empty() {
        format.to_owned()
    } else {
        format!("{format} · {file_name}")
    };
    container(
        column![
            spinner(MODEL3D_SPINNER_SIZE),
            shimmer_text(tr!("Loading 3D model...")),
            readable_text(detail)
                .size(CAPTION_SIZE)
                .style(|theme: &iced::Theme| iced::widget::text::Style {
                    color: Some(muted_text_color(theme)),
                }),
        ]
        .spacing(10)
        .align_x(Alignment::Center),
    )
    .center(Length::Fill)
    .into()
}

/// 在等、说不准多久：半秒内等到了就一直空着（不闪），过了才淡入转圈和这行字。铺满给它的
/// 地方、放在正中；画法和预览加载一样，它在的位置换成别的内容就没了。
pub fn delayed_waiting_hint<'a, Message: 'a>(label: String) -> Element<'a, Message> {
    preview_reveal(RevealPhase::Waiting, waiting_hint(label))
}

fn waiting_hint<'a, Message: 'a>(label: String) -> Element<'a, Message> {
    let spinner = spinner(SPINNER_SIZE);
    let label = shimmer_text(label);
    container(
        column![spinner, label]
            .spacing(12)
            .align_x(Alignment::Center),
    )
    .center(Length::Fill)
    .into()
}
