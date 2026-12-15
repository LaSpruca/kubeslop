//! A searchable list: the command palette, and any dropdown too long to scan.

use std::{ops::Range, rc::Rc};

use editor::{Editor, EditorEvent};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    ParentElement, Render, ScrollStrategy, SharedString, Styled, UniformListScrollHandle, Window,
    div, prelude::*, px, uniform_list,
};

use crate::{
    assets::IconName,
    components::{Icon, checkbox, popover},
    stores::contexts::Selected,
    theme,
};

#[derive(Clone)]
pub struct PickerItem {
    pub label: SharedString,
    pub detail: SharedString,
    pub icon: Option<IconName>,
    pub handler: Rc<dyn Fn(&mut Window, &mut App)>,
    /// Makes the item a tick box: the picker stays open, so several can be chosen. Asked each
    /// time it is drawn, since choosing one item can change others.
    pub ticked: Option<Rc<dyn Fn(&App) -> bool>>,
}

impl PickerItem {
    pub fn new(
        label: impl Into<SharedString>,
        handler: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            detail: SharedString::default(),
            icon: None,
            handler: Rc::new(handler),
            ticked: None,
        }
    }

    pub fn ticked(mut self, ticked: impl Fn(&App) -> bool + 'static) -> Self {
        self.ticked = Some(Rc::new(ticked));
        self
    }
}

pub struct Picker {
    query: Entity<Editor>,
    items: Vec<PickerItem>,
    matches: Vec<usize>,
    selected: usize,
    scroll: UniformListScrollHandle,
    width: f32,
}

impl EventEmitter<DismissEvent> for Picker {}

impl Focusable for Picker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.query.focus_handle(cx)
    }
}

const ROW_HEIGHT: f32 = 28.;

impl Picker {
    pub fn new(
        placeholder: &str,
        width: f32,
        items: Vec<PickerItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = cx.new(|cx| Editor::single_line(placeholder, window, cx));
        cx.subscribe(&query, |this, query, event, cx| {
            if *event == EditorEvent::Edited {
                let text = query.read(cx).text();
                this.search(&text);
                cx.notify();
            }
        })
        .detach();
        let mut picker = Self {
            query,
            items,
            matches: Vec::new(),
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            width,
        };
        picker.search("");
        picker
    }

    fn search(&mut self, query: &str) {
        let query = query.trim().to_lowercase();
        let mut scored: Vec<_> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let label = score(&item.label.to_lowercase(), &query);
                // The detail helps to find things but shouldn't outrank a name.
                let detail = score(&item.detail.to_lowercase(), &query).map(|score| score - 50);
                Some((label.max(detail)?, index))
            })
            .collect();
        scored.sort_by_key(|(score, index)| (-score, *index));
        self.matches = scored.into_iter().map(|(_, index)| index).collect();
        self.selected = 0;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let count = self.matches.len();
        if count > 0 {
            self.selected = (self.selected + if forward { 1 } else { count - 1 }) % count;
            self.scroll
                .scroll_to_item(self.selected, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let item = self
            .matches
            .get(self.selected)
            .and_then(|index| self.items.get(*index));
        let Some(item) = item else {
            return;
        };
        let handler = item.handler.clone();
        if item.ticked.is_some() {
            let picker = cx.weak_entity();
            window.defer(cx, move |window, cx| {
                handler(window, cx);
                picker.update(cx, |_, cx| cx.notify()).ok();
            });
        } else {
            cx.emit(DismissEvent);
            window.defer(cx, move |window, cx| handler(window, cx));
        }
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<impl IntoElement + use<>> {
        range
            .filter_map(|row| {
                let item = self.items.get(*self.matches.get(row)?)?;
                Some(
                    div()
                        .id(row)
                        .h(px(ROW_HEIGHT))
                        .w_full()
                        .px_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded_sm()
                        .cursor_pointer()
                        .when(row == self.selected, |this| this.bg(theme::selected()))
                        .hover(|this| this.bg(theme::selected()))
                        .children(item.ticked.as_ref().map(|ticked| {
                            let state = if ticked(cx) {
                                Selected::All
                            } else {
                                Selected::None
                            };
                            checkbox(("tick", row), state)
                        }))
                        .children(item.icon.map(Icon::new))
                        .child(
                            div()
                                .flex_none()
                                .max_w(px(320.))
                                .truncate()
                                .child(item.label.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_right()
                                .text_size(px(12.))
                                .text_color(theme::faint())
                                .child(item.detail.clone()),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.selected = row;
                            this.confirm(window, cx);
                        })),
                )
            })
            .collect()
    }
}

/// How well `query` matches: whole substrings beat scattered letters, and starts of words beat
/// middles. Nothing if some letter is missing.
pub fn score(text: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let length = text.len() as i32;
    if let Some(at) = text.find(query) {
        let boundary = at == 0 || !text[..at].ends_with(char::is_alphanumeric);
        return Some(
            1000 - length + if boundary { 300 } else { 0 } + if at == 0 { 200 } else { 0 },
        );
    }
    let mut score = 0;
    let mut rest = text.char_indices();
    let mut previous = None;
    for wanted in query.chars().filter(|character| !character.is_whitespace()) {
        let (at, _) = rest.find(|(_, character)| *character == wanted)?;
        let boundary = at == 0 || !text[..at].ends_with(char::is_alphanumeric);
        let follows = previous.is_some_and(|previous| previous + 1 == at);
        score += if follows {
            10
        } else if boundary {
            8
        } else {
            -4
        };
        previous = Some(at);
    }
    Some(score - length / 4)
}

impl Render for Picker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.matches.len().min(12) as f32;
        popover()
            .key_context("Picker")
            .w(px(self.width))
            .flex()
            .flex_col()
            .on_action(cx.listener(|this, _: &editor::MoveDown, _, cx| this.step(true, cx)))
            .on_action(cx.listener(|this, _: &editor::MoveUp, _, cx| this.step(false, cx)))
            .on_action(
                cx.listener(|this, _: &editor::Newline, window, cx| this.confirm(window, cx)),
            )
            .on_action(cx.listener(|_, _: &editor::Escape, _, cx| cx.emit(DismissEvent)))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme::border())
                    .child(Icon::new(IconName::Search).size(14.))
                    .child(self.query.clone()),
            )
            .child(if self.matches.is_empty() {
                div()
                    .p_3()
                    .text_color(theme::muted())
                    .child("Nothing matches")
                    .into_any_element()
            } else {
                uniform_list(
                    "matches",
                    self.matches.len(),
                    cx.processor(Self::render_rows),
                )
                .track_scroll(&self.scroll)
                .m_1()
                .h(px(rows * ROW_HEIGHT))
                .into_any_element()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::score;

    #[test]
    fn ranks_better_matches_higher() {
        let best = |query: &str, texts: &[&'static str]| {
            let mut texts: Vec<_> = texts
                .iter()
                .filter_map(|text| Some((score(text, query)?, *text)))
                .collect();
            texts.sort_by_key(|(score, _)| -score);
            texts.into_iter().map(|(_, text)| text).collect::<Vec<_>>()
        };
        assert_eq!(
            best("pod", &["my-pods", "pods", "tripods"]),
            ["pods", "my-pods", "tripods"]
        );
        assert_eq!(best("papi", &["payments-api", "cart"]), ["payments-api"]);
        assert_eq!(best("", &["b", "a"]).len(), 2);
    }
}
