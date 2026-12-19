use gpui::{
    Context, EventEmitter, IntoElement, ParentElement, Render, Styled, Window, div, prelude::*, px,
};

use crate::{
    assets::IconName,
    components::{IconButton, dot, empty},
    copy_menu::CopyMenu as _,
    stores::AppState,
    theme, time,
};

/// The panel that slides over the right edge. Opening it marks everything as read.
pub struct NotificationDrawer;

pub struct CloseDrawer;

impl EventEmitter<CloseDrawer> for NotificationDrawer {}

impl NotificationDrawer {
    pub fn new(cx: &mut Context<Self>) -> Self {
        cx.observe(&AppState::get(cx).notifications.clone(), |_, _, cx| {
            cx.notify()
        })
        .detach();
        Self
    }
}

impl Render for NotificationDrawer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = AppState::get(cx).notifications.clone();
        let items = store.read(cx).items();
        let header = div()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .h(px(40.))
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex_1()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("Notifications"),
            )
            .when(!items.is_empty(), |this| {
                let store = store.clone();
                this.child(
                    div()
                        .id("clear")
                        .text_size(px(12.))
                        .text_color(theme::accent())
                        .cursor_pointer()
                        .child("Clear")
                        .on_click(move |_, _, cx| store.update(cx, |store, cx| store.clear(cx))),
                )
            })
            .child(
                IconButton::new("close-drawer", IconName::Close, "Close")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(CloseDrawer))),
            );
        div()
            .occlude()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::panel())
            .border_l_1()
            .border_color(theme::border())
            .shadow_lg()
            .child(header)
            .child(if items.is_empty() {
                empty("Nothing has needed your attention").into_any_element()
            } else {
                div()
                    .id("notifications")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .restrict_scroll_to_axis()
                    .children(items.iter().map(|item| {
                        div()
                            .copy_menu(format!("{}\n{}", item.title, item.body))
                            .flex()
                            .gap_2p5()
                            .px_3()
                            .py_2p5()
                            .border_b_1()
                            .border_color(theme::row_border())
                            .when(item.unread, |this| this.bg(theme::accent().opacity(0.06)))
                            .child(div().pt(px(5.)).child(dot(theme::tone(item.tone))))
                            .child(
                                div().flex_1().min_w_0().child(item.title.clone()).child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(theme::muted())
                                        .child(item.body.clone()),
                                ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(11.))
                                    .text_color(theme::faint())
                                    .child(time::age(item.time)),
                            )
                    }))
                    .into_any_element()
            })
    }
}
