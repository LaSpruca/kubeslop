use std::ops::Range;

use gpui::{
    Anchor, AnyElement, Context, FontWeight, IntoElement, MouseButton, ParentElement, Styled,
    Window, anchored, deferred, div, point, prelude::*, px, uniform_list,
};

use crate::{Editor, style::EditorStyle};

/// Above everything else floating, the app's dialogs and menus included: suggestions belong to
/// the editor being typed in, wherever it is, and an editor drops them once it loses focus.
const POPOVER_PRIORITY: usize = 10;

const ROW_HEIGHT: f32 = 24.;
const MAX_ROWS: usize = 10;

impl Editor {
    pub(crate) fn render_completions(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = self.completions.as_ref()?;
        let selected = menu.items.get(menu.selected)?;
        let positions = self.positions.as_ref()?;
        let caret = positions.caret_bounds(self, selected.replace.start)?;
        let style = EditorStyle::get(cx);
        let count = menu.items.len();
        let height = px(ROW_HEIGHT * count.min(MAX_ROWS) as f32);
        let below = caret.bottom() + height + px(16.) < window.viewport_size().height;
        let documentation = selected.documentation.clone();
        let list = uniform_list(
            "completions",
            count,
            cx.processor(|this, range: Range<usize>, _, cx| {
                let style = EditorStyle::get(cx);
                let Some(menu) = &this.completions else {
                    return Vec::new();
                };
                range
                    .filter_map(|index| {
                        let item = menu.items.get(index)?;
                        Some(
                            div()
                                .id(index)
                                .h(px(ROW_HEIGHT))
                                .px_2()
                                .flex()
                                .items_center()
                                .gap_4()
                                .rounded_sm()
                                .when(index == menu.selected, |row| row.bg(style.popover_selected))
                                .hover(|row| row.bg(style.popover_selected))
                                .child(div().text_color(style.text).child(item.label.clone()))
                                .child(
                                    div()
                                        .ml_auto()
                                        .text_xs()
                                        .text_color(style.muted)
                                        .child(item.detail.clone()),
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, window, cx| {
                                        // Keep focus in the editor.
                                        window.prevent_default();
                                        if let Some(menu) = &mut this.completions {
                                            menu.selected = index;
                                        }
                                        this.accept_completion(cx);
                                        cx.stop_propagation();
                                    }),
                                ),
                        )
                    })
                    .collect()
            }),
        )
        .track_scroll(&menu.scroll)
        .h(height);
        let content = div()
            .w(px(380.))
            .occlude()
            .p_1()
            .bg(style.popover)
            .border_1()
            .border_color(style.popover_border)
            .rounded_md()
            .shadow_lg()
            .font(style.font.clone())
            .text_size(px(12.))
            .child(list)
            .when(!documentation.is_empty(), |this| {
                this.child(
                    div()
                        .mt_1()
                        .px_2()
                        .py_1p5()
                        .border_t_1()
                        .border_color(style.popover_border)
                        .font_family("IBM Plex Sans")
                        .text_color(style.muted)
                        .line_clamp(4)
                        .child(documentation),
                )
            });
        let (anchor, position) = if below {
            (
                Anchor::TopLeft,
                point(caret.left(), caret.bottom() + px(2.)),
            )
        } else {
            (
                Anchor::BottomLeft,
                point(caret.left(), caret.top() - px(2.)),
            )
        };
        Some(floating(content, anchor, position))
    }

    pub(crate) fn render_hover(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let hover = self.hover.as_ref()?;
        let bounds = self
            .positions
            .as_ref()?
            .caret_bounds(self, hover.range.start)?;
        let style = EditorStyle::get(cx);
        let content = div()
            .max_w(px(480.))
            .occlude()
            .px_3()
            .py_2()
            .flex()
            .flex_col()
            .gap_1()
            .bg(style.popover)
            .border_1()
            .border_color(style.popover_border)
            .rounded_md()
            .shadow_lg()
            .font_family("IBM Plex Sans")
            .text_size(px(12.))
            .line_height(px(17.))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(style.text)
                    .child(hover.title.clone()),
            )
            .child(div().text_color(style.muted).child(hover.text.clone()));
        let position = point(bounds.left(), bounds.top() - px(4.));
        Some(floating(content, Anchor::BottomLeft, position))
    }
}

fn floating(
    content: impl IntoElement,
    anchor: Anchor,
    position: gpui::Point<gpui::Pixels>,
) -> AnyElement {
    deferred(
        anchored()
            .anchor(anchor)
            .position(position)
            .snap_to_window_with_margin(px(8.))
            .child(content),
    )
    .with_priority(POPOVER_PRIORITY)
    .into_any_element()
}
