//! Menus and dialogs. They belong to the window rather than to whatever opened them, so any
//! view can ask for one and only one of each is ever open.

use std::rc::Rc;

use editor::Editor;
use gpui::{
    AnyView, App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, Global, IntoElement, ManagedView, ParentElement, Pixels, Point, Render,
    SharedString, Styled, Subscription, Window, actions, anchored, deferred, div, prelude::*, px,
};

use crate::{
    components::{Button, Menu, MenuItem, menu},
    theme,
};

actions!(dialog, [ConfirmDialog]);

/// How many names a dialog lists, since each is laid out whether it is in view or not.
const MOST_ITEMS: usize = 200;

#[derive(Default)]
pub struct Overlays {
    menu: Option<(AnyView, Point<Pixels>, Subscription)>,
    dialog: Option<(AnyView, Subscription)>,
    /// What to focus again once everything has closed.
    previous_focus: Option<FocusHandle>,
}

struct Handle(Entity<Overlays>);

impl Global for Handle {}

impl Overlays {
    pub fn init(cx: &mut App) -> Entity<Self> {
        let overlays = cx.new(|_| Self::default());
        cx.set_global(Handle(overlays.clone()));
        editor::set_context_menu_handler(cx, show_editor_menu);
        overlays
    }

    pub fn has_dialog(&self) -> bool {
        self.dialog.is_some()
    }

    fn take_focus(&mut self, handle: &FocusHandle, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.is_none() && self.dialog.is_none() {
            self.previous_focus = window.focused(cx);
        }
        window.focus(handle, cx);
    }

    fn closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.is_none()
            && self.dialog.is_none()
            && let Some(previous) = self.previous_focus.take()
        {
            window.focus(&previous, cx);
        }
        cx.notify();
    }
}

/// A key as the title bar writes them: symbols on a Mac, and words elsewhere, as in "Ctrl Shift Z".
fn keys_text(keystroke: &gpui::KeybindingKeystroke, os: gpui::OperatingSystem) -> String {
    if os == gpui::OperatingSystem::Mac {
        return keystroke.display(os).to_string();
    }
    let modifiers = keystroke.modifiers();
    let mut parts: Vec<String> = [
        (modifiers.control, "Ctrl"),
        (modifiers.alt, "Alt"),
        (modifiers.shift, "Shift"),
        (modifiers.platform, "Super"),
    ]
    .into_iter()
    .filter(|(held, _)| *held)
    .map(|(_, name)| name.to_string())
    .collect();
    let key = keystroke.key();
    let mut letters = key.chars();
    parts.push(match (letters.next(), letters.as_str()) {
        (Some(first), rest) => first.to_uppercase().chain(rest.chars()).collect(),
        (None, _) => String::new(),
    });
    parts.join(" ")
}

/// The menu for a right click in any editor or text field, in the style of the app's other menus,
/// with each command's keys beside it.
fn show_editor_menu(request: editor::ContextMenuRequest, window: &mut Window, cx: &mut App) {
    let items = request
        .entries
        .into_iter()
        .map(|entry| match entry {
            editor::ContextMenuEntry::Separator => MenuItem::Separator,
            editor::ContextMenuEntry::Command {
                label,
                action,
                enabled,
            } => command(label, action, enabled, &request.focus, window, cx),
        })
        .collect();
    show_menu(items, request.position, window, cx);
}

/// A menu item that sends `action` to what `focus` belongs to, showing the keys that do the same.
pub fn command(
    label: impl Into<SharedString>,
    action: Box<dyn gpui::Action>,
    enabled: bool,
    focus: &FocusHandle,
    window: &Window,
    cx: &App,
) -> MenuItem {
    let os = cx.platform_info().os;
    let keys = window
        .highest_precedence_binding_for_action_in(action.as_ref(), focus)
        .map(|binding| {
            let keys = binding.keystrokes().iter();
            let keys = keys.map(|keystroke| keys_text(keystroke, os));
            keys.collect::<Vec<_>>().join(", ").into()
        });
    let focus = focus.clone();
    MenuItem::plain(label, move |window, cx| {
        window.focus(&focus, cx);
        window.dispatch_action(action.boxed_clone(), cx);
    })
    .disabled(!enabled)
    .shortcut(keys)
}

pub fn show_menu(items: Vec<MenuItem>, position: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let menu = cx.new(|cx| Menu::new(items, cx));
    show_popover(menu, position, window, cx);
}

pub fn show_popover<V: ManagedView>(
    view: Entity<V>,
    position: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let overlays = cx.global::<Handle>().0.clone();
    overlays.update(cx, |overlays, cx| {
        overlays.take_focus(&view.focus_handle(cx), window, cx);
        let subscription =
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.menu = None;
                this.closed(window, cx);
            });
        overlays.menu = Some((view.into(), position, subscription));
        cx.notify();
    });
}

/// The dialog on show, when it is a `V`.
#[cfg(test)]
pub fn dialog<V: ManagedView>(cx: &App) -> Option<Entity<V>> {
    let overlays = cx.global::<Handle>().0.read(cx);
    let (view, _) = overlays.dialog.as_ref()?;
    view.clone().downcast::<V>().ok()
}

pub fn show_dialog<V: ManagedView>(view: Entity<V>, window: &mut Window, cx: &mut App) {
    let overlays = cx.global::<Handle>().0.clone();
    overlays.update(cx, |overlays, cx| {
        overlays.take_focus(&view.focus_handle(cx), window, cx);
        let subscription =
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.dialog = None;
                this.closed(window, cx);
            });
        overlays.dialog = Some((view.into(), subscription));
        cx.notify();
    });
}

impl Render for Overlays {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        div()
            .absolute()
            .top_0()
            .left_0()
            .children(self.dialog.as_ref().map(|(dialog, _)| {
                deferred(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .w(viewport.width)
                        .h(viewport.height)
                        .occlude()
                        .bg(gpui::black().opacity(0.4))
                        .flex()
                        .flex_col()
                        .items_center()
                        .pt(px(90.))
                        .child(dialog.clone()),
                )
                .with_priority(3)
            }))
            .children(self.menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .snap_to_window_with_margin(px(6.))
                        .child(menu.clone()),
                )
                .with_priority(4)
            }))
    }
}

pub struct Confirmation {
    title: SharedString,
    body: SharedString,
    /// What is affected, when that is more than fits in a sentence.
    items: Vec<SharedString>,
    action: SharedString,
    danger: bool,
    input: Option<Entity<Editor>>,
    handler: Rc<dyn Fn(&str, &mut Window, &mut App)>,
    focus_handle: FocusHandle,
}

impl EventEmitter<DismissEvent> for Confirmation {}

impl Focusable for Confirmation {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.input {
            Some(input) => input.focus_handle(cx),
            None => self.focus_handle.clone(),
        }
    }
}

/// Asks before doing something that can't be taken back.
pub fn confirm(
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    action: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
    handler: impl Fn(&mut Window, &mut App) + 'static,
) {
    confirm_all(title, body, Vec::new(), action, window, cx, handler);
}

/// Asks before doing something to several things, and names them.
pub fn confirm_all(
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    items: Vec<SharedString>,
    action: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
    handler: impl Fn(&mut Window, &mut App) + 'static,
) {
    let view = cx.new(|cx| Confirmation {
        title: title.into(),
        body: body.into(),
        items,
        action: action.into(),
        danger: true,
        input: None,
        handler: Rc::new(move |_, window, cx| handler(window, cx)),
        focus_handle: cx.focus_handle(),
    });
    show_dialog(view, window, cx);
}

/// Asks for one line of text.
pub fn prompt(
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    action: impl Into<SharedString>,
    value: &str,
    window: &mut Window,
    cx: &mut App,
    handler: impl Fn(&str, &mut Window, &mut App) + 'static,
) {
    let input = editor::text_field("", window, cx);
    input.update(cx, |input, cx| {
        input.set_text(value, cx);
        input.go_to(0..value.len(), cx);
    });
    let view = cx.new(|cx| Confirmation {
        title: title.into(),
        body: body.into(),
        items: Vec::new(),
        action: action.into(),
        danger: false,
        input: Some(input),
        handler: Rc::new(handler),
        focus_handle: cx.focus_handle(),
    });
    show_dialog(view, window, cx);
}

impl Confirmation {
    fn finish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let handler = self.handler.clone();
        let value = self
            .input
            .as_ref()
            .map(|input| input.read(cx).text())
            .unwrap_or_default();
        cx.emit(DismissEvent);
        window.defer(cx, move |window, cx| handler(&value, window, cx));
    }
}

impl Render for Confirmation {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let action = Button::new("confirm", self.action.clone())
            .on_click(cx.listener(|this, _, window, cx| this.finish(window, cx)));
        crate::components::popover()
            .key_context("Dialog")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &ConfirmDialog, window, cx| this.finish(window, cx)))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .w(px(420.))
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_size(px(15.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(self.title.clone()),
            )
            .when(!self.body.is_empty(), |this| {
                this.child(div().text_color(theme::muted()).child(self.body.clone()))
            })
            .when(!self.items.is_empty(), |this| {
                let more = self.items.len().saturating_sub(MOST_ITEMS);
                let shown = self.items.iter().take(MOST_ITEMS);
                this.child(
                    div()
                        .id("items")
                        .max_h(px(220.))
                        .overflow_y_scroll()
                        .px_2()
                        .py_1()
                        .bg(theme::background())
                        .border_1()
                        .border_color(theme::border())
                        .rounded_md()
                        .text_size(px(12.))
                        .children(shown.map(|item| div().truncate().child(item.clone())))
                        .when(more > 0, |this| this.child(format!("and {more} more"))),
                )
            })
            .children(self.input.clone().map(|input| {
                div()
                    .px_2()
                    .py_1()
                    .bg(theme::background())
                    .border_1()
                    .border_color(theme::accent())
                    .rounded_md()
                    .child(input)
            }))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel", "Cancel")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(if self.danger {
                        action.danger()
                    } else {
                        action.primary()
                    }),
            )
    }
}

pub(crate) fn bind_keys(cx: &mut App) {
    editor::bind(
        cx,
        Some("Dialog"),
        vec![
            ("enter", Box::new(ConfirmDialog)),
            ("escape", Box::new(menu::Cancel)),
        ],
    );
}

#[cfg(test)]
mod tests {
    use gpui::{KeybindingKeystroke, Keystroke, OperatingSystem};

    use super::keys_text;

    #[test]
    fn writes_keys_as_the_title_bar_does() {
        let keys = |text: &'static str, os| {
            let keystroke = Keystroke::parse(text).expect("a valid keystroke");
            keys_text(&KeybindingKeystroke::from_keystroke(keystroke), os)
        };
        assert_eq!(keys("ctrl-c", OperatingSystem::Linux), "Ctrl C");
        assert_eq!(
            keys("ctrl-shift-z", OperatingSystem::Windows),
            "Ctrl Shift Z"
        );
        assert_eq!(
            keys("ctrl-alt-shift-[", OperatingSystem::Linux),
            "Ctrl Alt Shift ["
        );
        assert_eq!(keys("ctrl-space", OperatingSystem::Linux), "Ctrl Space");
        assert_eq!(keys("cmd-c", OperatingSystem::Mac), "⌘C");
    }
}
