//! Where language knowledge plugs in.

use std::ops::Range;

use gpui::{App, Context, ScrollStrategy, SharedString, Task, UniformListScrollHandle};
use ropey::Rope;

use crate::{Editor, Mode};

/// Answers questions about the text. Ranges and offsets are in bytes.
pub trait Assist {
    /// Suggestions for the caret. `explicit` is set when the user asked rather than typed.
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        explicit: bool,
        cx: &mut App,
    ) -> Task<Vec<Completion>>;

    fn hover(&self, text: &Rope, offset: usize, cx: &mut App) -> Option<Hover>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    pub label: SharedString,
    pub detail: SharedString,
    pub documentation: SharedString,
    pub replace: Range<usize>,
    pub insert: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hover {
    pub range: Range<usize>,
    pub title: SharedString,
    pub text: SharedString,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub range: Range<usize>,
    pub severity: Severity,
    pub message: SharedString,
}

pub(crate) struct CompletionMenu {
    pub items: Vec<Completion>,
    pub selected: usize,
    pub scroll: UniformListScrollHandle,
}

impl Editor {
    pub(crate) fn request_completions(&mut self, explicit: bool, cx: &mut Context<Self>) {
        let Some(assist) = self.assist.clone().filter(|_| !self.read_only) else {
            return;
        };
        let version = self.buffer.version();
        let offset = self.selection.head;
        let completions = assist.completions(self.buffer.text(), offset, explicit, cx);
        self.completion_task = Some(cx.spawn(async move |this, cx| {
            let items = completions.await;
            this.update(cx, |this, cx| {
                if this.buffer.version() != version || this.selection.head != offset {
                    return;
                }
                this.completions = (!items.is_empty()).then(|| CompletionMenu {
                    items,
                    selected: 0,
                    scroll: UniformListScrollHandle::new(),
                });
                cx.notify();
            })
            .ok();
        }));
    }

    pub(crate) fn move_completion(&mut self, rows: isize, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.completions {
            let last = menu.items.len() as isize - 1;
            let next = menu.selected as isize + rows;
            menu.selected = if rows.abs() > 1 {
                next.clamp(0, last)
            } else {
                next.rem_euclid(last + 1)
            } as usize;
            menu.scroll
                .scroll_to_item(menu.selected, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    pub(crate) fn accept_completion(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.completions.take()
            && let Some(item) = menu.items.into_iter().nth(menu.selected)
        {
            self.completion_task = None;
            self.replace(item.replace, &item.insert, cx);
            // Completing a key usually leads straight to its value.
            if self.mode == Mode::Full {
                self.request_completions(false, cx);
            }
        }
    }

    /// What to show for the text under the pointer: problems first, then documentation.
    pub(crate) fn hover_at(&mut self, offset: usize, cx: &mut Context<Self>) -> Option<Hover> {
        let problem = self
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.range.contains(&offset))
            .min_by_key(|diagnostic| diagnostic.severity);
        if let Some(problem) = problem {
            return Some(Hover {
                range: problem.range.clone(),
                title: match problem.severity {
                    Severity::Error => "Error".into(),
                    Severity::Warning => "Warning".into(),
                },
                text: problem.message.clone(),
            });
        }
        self.assist.clone()?.hover(self.buffer.text(), offset, cx)
    }
}
