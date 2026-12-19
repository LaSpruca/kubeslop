use gpui::{
    App, ClickEvent, ElementId, IntoElement, ParentElement, RenderOnce, SharedString, Styled,
    Window, div, prelude::*, px,
};

use super::{Icon, spinner, tooltip};
use crate::{assets::IconName, theme};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    icon: Option<IconName>,
    danger: bool,
    primary: bool,
    disabled: bool,
    busy: bool,
    tooltip: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            danger: false,
            primary: false,
            disabled: false,
            busy: false,
            tooltip: None,
            on_click: None,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    pub fn primary(mut self) -> Self {
        self.primary = true;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn busy(mut self, busy: bool) -> Self {
        self.busy = busy;
        self
    }

    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for Button {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let inactive = self.disabled || self.busy;
        let color = match (self.primary, self.danger) {
            (true, _) => theme::on_accent(),
            (_, true) => theme::error(),
            _ => theme::text(),
        };
        let (background, border) = if self.primary {
            (theme::accent(), theme::accent())
        } else {
            (theme::raised(), theme::border())
        };
        div()
            .id(self.id)
            .flex_none()
            .flex()
            .items_center()
            .gap_1p5()
            .px_2p5()
            .h(px(25.))
            .rounded_md()
            .border_1()
            .border_color(border)
            .bg(background)
            .text_size(px(12.))
            .text_color(color)
            .when(inactive, |this| this.opacity(0.5))
            .when(self.busy, |this| this.child(spinner(11.)))
            .when_some(self.icon.filter(|_| !self.busy), |this, icon| {
                this.child(Icon::new(icon).size(13.).color(color))
            })
            .child(self.label)
            .when_some(self.tooltip, |this, text| this.tooltip(tooltip(text)))
            .when(!inactive, |this| {
                this.cursor_pointer()
                    .hover(|this| this.border_color(theme::faint()))
                    .when_some(self.on_click, |this, handler| this.on_click(handler))
            })
    }
}

#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    icon: IconName,
    size: f32,
    active: bool,
    disabled: bool,
    danger: bool,
    tooltip: SharedString,
    on_click: Option<ClickHandler>,
}

impl IconButton {
    /// The tooltip is required because an icon alone has no name.
    pub fn new(id: impl Into<ElementId>, icon: IconName, tooltip: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            icon,
            size: 14.,
            active: false,
            disabled: false,
            danger: false,
            tooltip: tooltip.into(),
            on_click: None,
        }
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Red, for one that ends or removes something.
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let color = if self.danger {
            theme::error()
        } else if self.active {
            theme::text()
        } else {
            theme::muted()
        };
        div()
            .id(self.id)
            .flex_none()
            .p(px(3.))
            .rounded_sm()
            .when(self.active, |this| this.bg(theme::raised()))
            .when(self.disabled, |this| this.opacity(0.35))
            .child(Icon::new(self.icon).size(self.size).color(color))
            .tooltip(tooltip(self.tooltip))
            .when(!self.disabled, |this| {
                this.cursor_pointer()
                    .hover(|this| this.bg(theme::raised()))
                    .when_some(self.on_click, |this, handler| {
                        this.on_click(move |event, window, cx| {
                            // Buttons sit inside rows that react to clicks themselves.
                            cx.stop_propagation();
                            handler(event, window, cx)
                        })
                    })
            })
    }
}
