//! Small stateless pieces. Anything that remembers something is a view instead.

mod button;
pub(crate) mod menu;
mod scrollbar;

use std::time::Duration;

use gpui::{
    AnyView, App, AppContext as _, Div, ElementId, Hsla, IntoElement, ParentElement, Pixels,
    Render, RenderOnce, SharedString, Stateful, StyleRefinement, Styled, TimedTransformation,
    Transformation, Window, div, prelude::*, px, radians, relative, svg,
};
use services_api::{Connection, Status, Tone};

pub use button::{Button, IconButton};
pub use menu::{Menu, MenuItem};
pub use scrollbar::{ScrollbarState, scrollbar};

use crate::{assets::IconName, copy_menu::CopyMenu as _, stores::contexts::Selected, theme};

/// The layout of a view whose drawing is kept between frames: it fills its parent. A kept view
/// is laid out without being drawn, so it can't size itself to what it holds.
///
/// A kept view draws again only when it, or a view inside it, is notified. So it has to observe
/// every store it reads while drawing, rather than counting on some other view's change to
/// redraw the window.
pub fn kept() -> StyleRefinement {
    StyleRefinement::default().size_full()
}

#[derive(IntoElement)]
pub struct Icon {
    name: IconName,
    size: Pixels,
    color: Option<Hsla>,
    spin: bool,
    open: bool,
}

impl Icon {
    pub fn new(name: IconName) -> Self {
        Self {
            name,
            size: px(15.),
            color: None,
            spin: false,
            open: false,
        }
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = px(size);
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    /// Turns a chevron to point down.
    pub fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }
}

impl RenderOnce for Icon {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let icon = svg()
            .path(self.name.path())
            .size(self.size)
            .flex_none()
            .text_color(self.color.unwrap_or_else(theme::muted));
        if self.spin {
            icon.with_timed_transformation(TimedTransformation::rotation(
                Duration::from_millis(800),
                Transformation::default(),
            ))
        } else if self.open {
            icon.with_transformation(Transformation::rotate(radians(std::f32::consts::FRAC_PI_2)))
        } else {
            icon
        }
    }
}

pub fn spinner(size: f32) -> Icon {
    Icon {
        spin: true,
        ..Icon::new(IconName::Spinner)
            .size(size)
            .color(theme::accent())
    }
}

pub fn dot(color: Hsla) -> Div {
    div().size(px(8.)).flex_none().rounded_full().bg(color)
}

/// The state of a cluster connection. Colour is backed up by the note next to it.
pub fn connection_dot(connection: &Connection) -> gpui::AnyElement {
    match connection {
        Connection::Disconnected => dot(theme::faint()).into_any_element(),
        Connection::Connecting => spinner(10.).into_any_element(),
        Connection::Connected { .. } => dot(theme::good()).into_any_element(),
        Connection::Error(_) => dot(theme::error()).into_any_element(),
    }
}

/// Shows a status in `container`, which can be a cell of its own.
pub fn status_label(container: Div, status: &Status) -> Div {
    let color = theme::tone(status.tone);
    container
        .flex()
        .items_center()
        .gap_1p5()
        .min_w_0()
        .text_color(color)
        .when(!status.text.is_empty(), |this| {
            this.child(dot(color)).child(
                div()
                    .truncate()
                    .child(SharedString::from(status.text.clone())),
            )
        })
}

pub fn pods_bar(ready: u32, wanted: u32) -> Div {
    let fraction = if wanted == 0 {
        0.
    } else {
        (ready as f32 / wanted as f32).min(1.)
    };
    let color = match (ready, wanted) {
        (_, 0) => theme::faint(),
        (0, _) => theme::error(),
        (ready, wanted) if ready < wanted => theme::warning(),
        _ => theme::good(),
    };
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(54.))
                .h(px(5.))
                .flex_none()
                .rounded_sm()
                .bg(theme::track())
                .child(div().h_full().w(relative(fraction)).rounded_sm().bg(color)),
        )
        .child(format!("{ready}/{wanted}"))
}

pub fn checkbox(id: impl Into<ElementId>, state: Selected) -> Stateful<Div> {
    let on = state != Selected::None;
    div()
        .id(id)
        .size(px(13.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(3.))
        .border_1()
        .border_color(if on { theme::accent() } else { theme::faint() })
        .bg(if on {
            theme::accent()
        } else {
            theme::background()
        })
        .hover(|this| this.border_color(theme::muted()))
        .when(on, |this| {
            let icon = if state == Selected::All {
                IconName::Check
            } else {
                IconName::Dash
            };
            this.child(Icon::new(icon).size(11.).color(theme::on_accent()))
        })
}

pub fn tag(text: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .px_1p5()
        .rounded_sm()
        .border_1()
        .border_color(theme::border())
        .bg(theme::raised())
        .font_family(theme::MONO)
        .text_size(px(11.))
        .child(text.into())
}

/// The top of a page about one object: its name, then whatever is added after it. Actions go at
/// the right, after a spacer.
pub fn page_header(title: impl Into<SharedString>) -> Div {
    let title = title.into();
    div()
        .flex_none()
        .px_4()
        .pt_3()
        .flex()
        .items_center()
        .gap_3()
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(18.))
                .line_height(px(26.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .debug_selector(|| "page title".into())
                .copy_menu(title.clone())
                .child(title),
        )
}

/// The row of tabs under a page's header.
pub fn page_tabs() -> Div {
    div()
        .flex_none()
        .px_4()
        .mt_2()
        .flex()
        .gap_5()
        .border_b_1()
        .border_color(theme::border())
}

pub fn page_tab(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    on: bool,
) -> Stateful<Div> {
    let label = label.into();
    let name = label.clone();
    div()
        .id(id)
        .debug_selector(move || format!("page tab {name}"))
        .flex()
        .items_center()
        .gap_1p5()
        .py_1p5()
        .border_b_2()
        .border_color(if on {
            theme::accent()
        } else {
            gpui::transparent_black()
        })
        .text_color(if on { theme::text() } else { theme::muted() })
        .cursor_pointer()
        .hover(|this| this.text_color(theme::text()))
        .child(label)
}

pub fn section_title(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(11.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::faint())
        .child(text.into())
}

pub fn empty(text: impl Into<SharedString>) -> Div {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .p_8()
        .text_center()
        .text_color(theme::muted())
        .child(div().max_w(px(440.)).child(text.into()))
}

pub fn banner(tone: Tone, text: impl Into<SharedString>) -> Div {
    let color = theme::tone(tone);
    let text = text.into();
    div()
        .copy_menu(text.clone())
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_1p5()
        .text_size(px(12.))
        .bg(color.opacity(0.1))
        .border_b_1()
        .border_color(color.opacity(0.3))
        .child(Icon::new(IconName::Warning).size(14.).color(color))
        .child(div().flex_1().min_w_0().child(text))
}

/// The panel that menus, suggestions and tooltips sit on.
pub fn popover() -> Div {
    div()
        .occlude()
        .bg(theme::raised())
        .border_1()
        .border_color(theme::border())
        .rounded_md()
        .shadow_lg()
        .text_color(theme::text())
        .text_size(px(13.))
        .font_family(theme::SANS)
}

struct Tooltip(SharedString);

impl Render for Tooltip {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        popover()
            .max_w(px(420.))
            .px_2()
            .py_1()
            .text_size(px(12.))
            .children(self.0.lines().map(|line| div().child(line.to_string())))
    }
}

pub fn tooltip(
    text: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |_, cx| cx.new(|_| Tooltip(text.clone())).into()
}

/// What follows the pointer while something is dragged.
pub struct DragPreview(pub SharedString);

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        // Not a popover: that blocks the mouse, and this sits under it, so whatever is being
        // dropped on would never hear of the drop.
        div()
            .bg(theme::raised())
            .border_1()
            .border_color(theme::accent())
            .rounded_md()
            .shadow_lg()
            .text_color(theme::text())
            .text_size(px(13.))
            .px_3()
            .py_1()
            .child(self.0.clone())
    }
}

/// For drags that only move a divider.
pub struct NoPreview;

impl Render for NoPreview {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

/// For lists, which lack gpui's own `restrict_scroll_to_axis`.
pub trait OneWayScroll: InteractiveElement + Sized {
    /// Keeps a scroll gesture to the direction it started in.
    fn one_way_scroll(mut self) -> Self {
        self.interactivity().base_style.restrict_scroll_to_axis = Some(true);
        self
    }
}

impl OneWayScroll for gpui::UniformList {}
