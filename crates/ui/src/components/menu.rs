use std::rc::Rc;

use gpui::{
    App, Context, DismissEvent, EventEmitter, FocusHandle, Focusable, IntoElement, ParentElement,
    Render, ScrollHandle, SharedString, Styled, Window, actions, div, prelude::*, px,
};

use super::{Icon, popover, section_title, tooltip};
use crate::{assets::IconName, theme};

actions!(menu, [SelectNext, SelectPrevious, Confirm, Cancel]);

type Handler = Rc<dyn Fn(&mut Window, &mut App)>;
type IconHandler = Rc<dyn Fn(usize, &mut Window, &mut App)>;

pub enum MenuItem {
    Action {
        label: SharedString,
        icon: Option<IconName>,
        checked: bool,
        danger: bool,
        disabled: bool,
        /// The keys that do the same, shown at the right.
        shortcut: Option<SharedString>,
        handler: Handler,
    },
    Header(SharedString),
    Separator,
    Icons {
        icons: Vec<(SharedString, IconName)>,
        selected: usize,
        handler: IconHandler,
    },
}

impl MenuItem {
    pub fn new(
        label: impl Into<SharedString>,
        icon: IconName,
        handler: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self::Action {
            label: label.into(),
            icon: Some(icon),
            checked: false,
            danger: false,
            disabled: false,
            shortcut: None,
            handler: Rc::new(handler),
        }
    }

    pub fn plain(
        label: impl Into<SharedString>,
        handler: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self::Action {
            label: label.into(),
            icon: None,
            checked: false,
            danger: false,
            disabled: false,
            shortcut: None,
            handler: Rc::new(handler),
        }
    }

    pub fn checked(mut self, value: bool) -> Self {
        if let Self::Action { checked, .. } = &mut self {
            *checked = value;
        }
        self
    }

    pub fn danger(mut self) -> Self {
        if let Self::Action { danger, .. } = &mut self {
            *danger = true;
        }
        self
    }

    pub fn disabled(mut self, value: bool) -> Self {
        if let Self::Action { disabled, .. } = &mut self {
            *disabled = value;
        }
        self
    }

    pub fn shortcut(mut self, keys: Option<SharedString>) -> Self {
        if let Self::Action { shortcut, .. } = &mut self {
            *shortcut = keys;
        }
        self
    }

    fn is_selectable(&self) -> bool {
        matches!(
            self,
            Self::Action {
                disabled: false,
                ..
            }
        )
    }
}

pub struct Menu {
    items: Vec<MenuItem>,
    selected: Option<usize>,
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
}

impl EventEmitter<DismissEvent> for Menu {}

impl Focusable for Menu {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Menu {
    pub fn new(items: Vec<MenuItem>, cx: &mut Context<Self>) -> Self {
        Self {
            items,
            selected: None,
            focus_handle: cx.focus_handle(),
            scroll: ScrollHandle::new(),
        }
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let count = self.items.len();
        let start = self
            .selected
            .unwrap_or(if forward { count.saturating_sub(1) } else { 0 });
        self.selected = (1..=count)
            .map(|step| if forward { start + step } else { start + count * 2 - step } % count)
            .find(|index| self.items[*index].is_selectable());
        if let Some(index) = self.selected {
            self.scroll.scroll_to_item(index);
        }
        cx.notify();
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(MenuItem::Action {
            handler,
            disabled: false,
            ..
        }) = self.selected.and_then(|index| self.items.get(index))
        {
            let handler = handler.clone();
            cx.emit(DismissEvent);
            // After the menu has gone, so that whatever opens next can take the focus.
            window.defer(cx, move |window, cx| handler(window, cx));
        }
    }
}

impl Render for Menu {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        popover()
            .id("menu")
            .key_context("Menu")
            .track_focus(&self.focus_handle)
            .track_scroll(&self.scroll)
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .max_h(window.viewport_size().height - px(16.))
            .w(px(220.))
            .p_1()
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(true, cx)))
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.step(false, cx)))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(DismissEvent)))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .children(self.items.iter().enumerate().map(|(index, item)| {
                match item {
                    MenuItem::Header(text) => section_title(text.clone())
                        .px_2()
                        .pt_2()
                        .pb_0p5()
                        .into_any_element(),
                    MenuItem::Separator => div()
                        .h(px(1.))
                        .my_1()
                        .bg(theme::border())
                        .into_any_element(),
                    MenuItem::Icons {
                        icons,
                        selected,
                        handler,
                    } => div()
                        .flex()
                        .flex_wrap()
                        .gap_0p5()
                        .px_1()
                        .pb_1()
                        .children(icons.iter().enumerate().map(|(choice, (name, icon))| {
                            let handler = handler.clone();
                            let on = choice == *selected;
                            div()
                                .id(("icon", choice))
                                .p(px(5.))
                                .rounded_sm()
                                .cursor_pointer()
                                .hover(|this| this.bg(theme::selected()))
                                .tooltip(tooltip(name.clone()))
                                .child(Icon::new(*icon).color(if on {
                                    theme::accent()
                                } else {
                                    theme::muted()
                                }))
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    cx.emit(DismissEvent);
                                    let handler = handler.clone();
                                    window.defer(cx, move |window, cx| handler(choice, window, cx));
                                }))
                        }))
                        .into_any_element(),
                    MenuItem::Action {
                        label,
                        icon,
                        checked,
                        danger,
                        disabled,
                        shortcut,
                        ..
                    } => {
                        let color = match (*danger, *disabled) {
                            (_, true) => theme::faint(),
                            (true, _) => theme::error(),
                            _ => theme::text(),
                        };
                        let icon_color = if *danger { color } else { theme::muted() };
                        div()
                            .id(index)
                            .debug_selector({
                                let label = label.clone();
                                move || format!("menu {label}")
                            })
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .h(px(27.))
                            .rounded_sm()
                            .text_color(color)
                            .when(self.selected == Some(index), |this| {
                                this.bg(theme::selected())
                            })
                            .children(icon.map(|icon| Icon::new(icon).size(14.).color(icon_color)))
                            .child(div().flex_1().truncate().child(label.clone()))
                            .children(shortcut.clone().map(|keys| {
                                div()
                                    .flex_none()
                                    .pl_4()
                                    .text_size(px(11.))
                                    .text_color(theme::faint())
                                    .child(keys)
                            }))
                            .when(*checked, |this| {
                                this.child(
                                    Icon::new(IconName::Check).size(12.).color(theme::accent()),
                                )
                            })
                            .when(!disabled, |this| {
                                this.cursor_pointer()
                                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                                        if this.selected != Some(index) {
                                            this.selected = Some(index);
                                            cx.notify();
                                        }
                                    }))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.selected = Some(index);
                                        this.confirm(window, cx);
                                    }))
                            })
                            .into_any_element()
                    }
                }
            }))
    }
}

pub(crate) fn bind_keys(cx: &mut App) {
    editor::bind(
        cx,
        Some("Menu"),
        vec![
            ("down", Box::new(SelectNext)),
            ("up", Box::new(SelectPrevious)),
            ("enter", Box::new(Confirm)),
            ("escape", Box::new(Cancel)),
        ],
    );
}
