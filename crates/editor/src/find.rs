use std::ops::Range;

use gpui::{
    AnyElement, AppContext as _, Context, Entity, Focusable as _, IntoElement, ParentElement,
    Styled, Subscription, Window, div, prelude::*, px,
};

use crate::{
    Editor, EditorEvent, Escape, FindNext, FindPrevious, MoveDown, MoveUp, Newline, Selection,
    style::EditorStyle,
};

pub(crate) struct FindState {
    query: Entity<Editor>,
    pub matches: Vec<Range<usize>>,
    _subscription: Subscription,
}

impl Editor {
    pub(crate) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == crate::Mode::SingleLine {
            cx.propagate();
            return;
        }
        if self.find.is_none() {
            let query = cx.new(|cx| Editor::single_line("Find", window, cx));
            let subscription = cx.subscribe(&query, |this, _, event, cx| {
                if *event == EditorEvent::Edited {
                    this.find_text = None;
                    this.refresh_find_with(cx);
                    this.find_from(this.selection.range().start, cx);
                }
            });
            self.find = Some(FindState {
                query,
                matches: Vec::new(),
                _subscription: subscription,
            });
        }
        let selected = self.buffer.slice(self.selection.range()).to_string();
        if let Some(find) = &self.find {
            let query = find.query.clone();
            query.update(cx, |query, cx| {
                if !selected.is_empty() && !selected.contains('\n') {
                    query.set_text(&selected, cx);
                }
                query.selection = Selection {
                    tail: 0,
                    head: query.buffer.len(),
                };
            });
            window.focus(&query.focus_handle(cx), cx);
        }
        cx.notify();
    }

    pub(crate) fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find = None;
        self.find_text = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn refresh_find_with(&mut self, cx: &mut Context<Self>) {
        if let Some(find) = &self.find {
            self.find_text = Some(find.query.read(cx).text());
        }
        self.refresh_find();
        cx.notify();
    }

    pub(crate) fn refresh_find(&mut self) {
        if let (Some(find), Some(text)) = (&mut self.find, &self.find_text) {
            find.matches = self.buffer.find(text);
        }
    }

    fn find_from(&mut self, offset: usize, cx: &mut Context<Self>) {
        let Some(find) = &self.find else { return };
        let next = find.matches.iter().find(|range| range.start >= offset);
        if let Some(range) = next.or(find.matches.first()).cloned() {
            self.go_to(range, cx);
        }
    }

    pub(crate) fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if forward {
            let range = self.selection.range();
            let past = if range.is_empty() {
                range.start
            } else {
                range.start + 1
            };
            self.find_from(past, cx);
        } else if let Some(find) = &self.find {
            let start = self.selection.range().start;
            let previous = find.matches.iter().rev().find(|range| range.start < start);
            if let Some(range) = previous.or(find.matches.last()).cloned() {
                self.go_to(range, cx);
            }
        }
    }

    pub(crate) fn render_find(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let find = self.find.as_ref()?;
        let style = EditorStyle::get(cx);
        let range = self.selection.range();
        let count = find.matches.len();
        let label = match find.matches.iter().position(|found| *found == range) {
            Some(index) => format!("{} of {count}", index + 1),
            None if count == 0 => "No results".into(),
            None => format!("{count} found"),
        };
        Some(
            div()
                .absolute()
                .top_2()
                .right_4()
                .w(px(300.))
                .occlude()
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .bg(style.popover)
                .border_1()
                .border_color(style.popover_border)
                .rounded_md()
                .shadow_md()
                .text_size(px(12.))
                .text_color(style.text)
                .on_action(cx.listener(|this, _: &Newline, _, cx| this.find_step(true, cx)))
                .on_action(cx.listener(|this, _: &FindNext, _, cx| this.find_step(true, cx)))
                .on_action(cx.listener(|this, _: &FindPrevious, _, cx| this.find_step(false, cx)))
                .on_action(cx.listener(|this, _: &MoveDown, _, cx| this.find_step(true, cx)))
                .on_action(cx.listener(|this, _: &MoveUp, _, cx| this.find_step(false, cx)))
                .on_action(cx.listener(|this, _: &Escape, window, cx| this.close_find(window, cx)))
                .child(div().flex_1().child(find.query.clone()))
                .child(div().flex_none().text_color(style.muted).child(label))
                .into_any_element(),
        )
    }
}
