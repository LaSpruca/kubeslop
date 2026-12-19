//! What a right click offers. The editor knows which commands make sense where it was clicked;
//! showing them is left to the app, which registers a handler once, so that every editor and
//! text field gets the same menu as the rest of the app's menus.

use std::rc::Rc;

use gpui::{
    Action, App, Context, FocusHandle, Global, Pixels, Point as ScreenPoint, SharedString, Window,
};

use crate::{Editor, Mode, actions::*};

pub enum ContextMenuEntry {
    Command {
        label: SharedString,
        action: Box<dyn Action>,
        enabled: bool,
    },
    Separator,
}

pub struct ContextMenuRequest {
    pub entries: Vec<ContextMenuEntry>,
    pub position: ScreenPoint<Pixels>,
    /// The editor the commands are for, which they are dispatched to.
    pub focus: FocusHandle,
}

struct Handler(Rc<dyn Fn(ContextMenuRequest, &mut Window, &mut App)>);

impl Global for Handler {}

/// Shows the menus that right clicks in editors ask for.
pub fn set_context_menu_handler(
    cx: &mut App,
    handler: impl Fn(ContextMenuRequest, &mut Window, &mut App) + 'static,
) {
    cx.set_global(Handler(Rc::new(handler)));
}

impl Editor {
    /// The commands for a right click, given what is selected, what can be undone and whether
    /// the text can be changed at all.
    pub(crate) fn context_menu_entries(&self, cx: &App) -> Vec<ContextMenuEntry> {
        let command = |label: &'static str, action: Box<dyn Action>, enabled: bool| {
            ContextMenuEntry::Command {
                label: label.into(),
                action,
                enabled,
            }
        };
        let selected = !self.selection.is_empty();
        let writable = !self.read_only;
        let clipboard = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .is_some_and(|text| !text.is_empty());
        let mut entries = Vec::new();
        if writable {
            entries.extend([
                command("Undo", Box::new(Undo), self.buffer.can_undo()),
                command("Redo", Box::new(Redo), self.buffer.can_redo()),
                ContextMenuEntry::Separator,
                command("Cut", Box::new(Cut), selected),
            ]);
        }
        entries.push(command("Copy", Box::new(Copy), selected));
        if writable {
            entries.push(command("Paste", Box::new(Paste), clipboard));
        }
        entries.extend([
            ContextMenuEntry::Separator,
            command("Select all", Box::new(SelectAll), !self.buffer.is_empty()),
        ]);
        if self.mode == Mode::Full {
            entries.extend([
                ContextMenuEntry::Separator,
                command("Find…", Box::new(Find), true),
            ]);
            if writable && self.language.comment().is_some() {
                entries.push(command("Toggle comment", Box::new(ToggleComment), true));
            }
            entries.extend([
                ContextMenuEntry::Separator,
                command("Fold all", Box::new(FoldAll), true),
                command("Unfold all", Box::new(UnfoldAll), true),
            ]);
        }
        entries
    }

    /// Opens the menu for a right click at `position`. A click outside the selection moves the
    /// caret there first, as it does in other editors, so the commands act where it was clicked.
    pub(crate) fn open_context_menu(
        &mut self,
        position: ScreenPoint<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if let Some(offset) = self
            .positions
            .as_ref()
            .map(|positions| positions.offset_at(self, position))
            && !self.selection.range().contains(&offset)
            && self.selection.range().end != offset
        {
            self.move_head(offset, false, cx);
        }
        self.dismiss_popovers();
        let Some(handler) = cx.try_global::<Handler>().map(|handler| handler.0.clone()) else {
            return;
        };
        let request = ContextMenuRequest {
            entries: self.context_menu_entries(cx),
            position,
            focus: self.focus_handle.clone(),
        };
        // Not while the editor is being updated: the handler may read it.
        window.defer(cx, move |window, cx| handler(request, window, cx));
    }
}
