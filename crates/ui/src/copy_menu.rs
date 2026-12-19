//! A right-click menu for text that can't be selected, such as names, values and messages, so
//! that it can still be copied.

use gpui::{ClipboardItem, InteractiveElement, MouseButton, MouseDownEvent, SharedString};

use crate::{components::MenuItem, overlays};

pub trait CopyMenu: InteractiveElement + Sized {
    /// Offers to copy `text`, all of it, on a right click.
    fn copy_menu(self, text: impl Into<SharedString>) -> Self {
        let text = text.into();
        self.on_mouse_down(
            MouseButton::Right,
            move |event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                let text = text.clone();
                let copy = MenuItem::plain("Copy", move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()))
                });
                overlays::show_menu(vec![copy], event.position, window, cx);
            },
        )
    }
}

impl<E: InteractiveElement> CopyMenu for E {}
