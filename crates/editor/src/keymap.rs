use std::rc::Rc;

use gpui::{Action, App, KeyBinding, KeyBindingContextPredicate, OperatingSystem};

use crate::actions::*;

/// Binds keys where `secondary` means Command on a Mac and Control elsewhere. That includes the
/// browser, where the operating system is only known at run time.
pub fn bind(cx: &mut App, context: Option<&str>, bindings: Vec<(&str, Box<dyn Action>)>) {
    let predicate = context.and_then(|context| {
        KeyBindingContextPredicate::parse(context)
            .inspect_err(|error| log::error!("invalid key context {context:?}: {error}"))
            .ok()
            .map(Rc::new)
    });
    let bindings: Vec<_> = bindings
        .into_iter()
        .filter_map(|(keys, action)| {
            KeyBinding::load(keys, action, predicate.clone(), false, None, cx)
                .inspect_err(|error| log::error!("invalid key binding {keys:?}: {error}"))
                .ok()
        })
        .collect();
    cx.bind_keys(bindings);
}

pub fn bind_keys(cx: &mut App) {
    macro_rules! keys {
        ($($keys:literal => $action:ident),* $(,)?) => {
            vec![$(($keys, Box::new($action) as Box<dyn Action>)),*]
        };
    }
    bind(
        cx,
        Some("Editor"),
        keys! {
            "backspace" => Backspace, "shift-backspace" => Backspace, "delete" => Delete,
            "enter" => Newline, "shift-enter" => Newline, "tab" => Indent, "shift-tab" => Outdent,
            "escape" => Escape,
            "left" => MoveLeft, "right" => MoveRight, "up" => MoveUp, "down" => MoveDown,
            "shift-left" => SelectLeft, "shift-right" => SelectRight,
            "shift-up" => SelectUp, "shift-down" => SelectDown,
            "home" => MoveToLineStart, "end" => MoveToLineEnd,
            "shift-home" => SelectToLineStart, "shift-end" => SelectToLineEnd,
            "pageup" => PageUp, "pagedown" => PageDown,
            "secondary-a" => SelectAll, "secondary-c" => Copy, "secondary-x" => Cut,
            "secondary-z" => Undo, "secondary-shift-z" => Redo,
            "ctrl-space" => ShowCompletions,
        },
    );
    bind(
        cx,
        Some("Editor && mode == full"),
        keys! {
            "secondary-/" => ToggleComment, "secondary-l" => SelectLine,
            "secondary-shift-k" => DeleteLine, "alt-up" => MoveLineUp, "alt-down" => MoveLineDown,
            "secondary-alt-[" => Fold, "secondary-alt-]" => Unfold,
            "secondary-alt-shift-[" => FoldAll, "secondary-alt-shift-]" => UnfoldAll,
            "alt-z" => ToggleSoftWrap,
            "secondary-f" => Find, "secondary-g" => FindNext,
            "secondary-shift-g" => FindPrevious,
        },
    );
    // A browser hands over what is pasted only when the page leaves these keys to it.
    if !cfg!(target_family = "wasm") {
        bind(cx, Some("Editor"), keys! { "secondary-v" => Paste });
    }
    if cx.platform_info().os == OperatingSystem::Mac {
        bind(
            cx,
            Some("Editor"),
            keys! {
                "alt-left" => MoveWordLeft, "alt-right" => MoveWordRight,
                "alt-shift-left" => SelectWordLeft, "alt-shift-right" => SelectWordRight,
                "cmd-left" => MoveToLineStart, "cmd-right" => MoveToLineEnd,
                "cmd-shift-left" => SelectToLineStart, "cmd-shift-right" => SelectToLineEnd,
                "cmd-up" => MoveToStart, "cmd-down" => MoveToEnd,
                "cmd-shift-up" => SelectToStart, "cmd-shift-down" => SelectToEnd,
                "alt-backspace" => DeleteWordLeft, "alt-delete" => DeleteWordRight,
                "cmd-backspace" => DeleteToLineStart, "ctrl-k" => DeleteToLineEnd,
                "ctrl-a" => MoveToLineStart, "ctrl-e" => MoveToLineEnd,
            },
        );
    } else {
        bind(
            cx,
            Some("Editor"),
            keys! {
                "ctrl-left" => MoveWordLeft, "ctrl-right" => MoveWordRight,
                "ctrl-shift-left" => SelectWordLeft, "ctrl-shift-right" => SelectWordRight,
                "ctrl-home" => MoveToStart, "ctrl-end" => MoveToEnd,
                "ctrl-shift-home" => SelectToStart, "ctrl-shift-end" => SelectToEnd,
                "ctrl-backspace" => DeleteWordLeft, "ctrl-delete" => DeleteWordRight,
                "ctrl-y" => Redo,
            },
        );
    }
}
