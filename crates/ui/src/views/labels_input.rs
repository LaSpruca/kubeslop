//! Labels typed as `key=value` and kept as chips. Enter, a comma or leaving the field turns what
//! was typed into a chip; clicking a chip, or Backspace in the empty field, brings it back to be
//! edited; the cross on a chip removes it.

use editor::{Editor, EditorEvent};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, IntoElement, ParentElement, Render, SharedString,
    Styled, Window, div, prelude::*, px,
};

use crate::{assets::IconName, components::Icon, theme};

pub struct LabelsInput {
    chips: Vec<String>,
    field: Entity<Editor>,
    /// Why the text in the field couldn't become a chip.
    problem: Option<SharedString>,
}

impl LabelsInput {
    pub fn new(chips: Vec<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let field = editor::text_field("key=value", window, cx);
        cx.subscribe(&field, |this, field, event, cx| match event {
            EditorEvent::Edited => {
                this.problem = None;
                // A comma ends a label, as when pasting several at once.
                let text = field.read(cx).text();
                if let Some((done, rest)) = text.rsplit_once(',') {
                    let done = done.to_string();
                    let rest = rest.trim_start().to_string();
                    field.update(cx, |field, cx| field.set_text(&rest, cx));
                    for part in done.split(',') {
                        this.add(part, cx);
                    }
                }
                cx.notify();
            }
            EditorEvent::Blurred => this.commit(cx),
            _ => {}
        })
        .detach();
        Self {
            chips,
            field,
            problem: None,
        }
    }

    /// Every label, including one still being typed.
    pub fn labels(&self, cx: &App) -> Vec<String> {
        let pending = self.field.read(cx).text();
        let pending = pending.trim();
        let mut labels = self.chips.clone();
        if !pending.is_empty() {
            labels.push(pending.to_string());
        }
        labels
    }

    pub fn set_labels(&mut self, labels: Vec<String>, cx: &mut Context<Self>) {
        if self.labels(cx) != labels {
            self.chips = labels;
            self.problem = None;
            self.field.update(cx, |field, cx| field.set_text("", cx));
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn chips(&self) -> &[String] {
        &self.chips
    }

    /// Adds one label, or says what is wrong with it. A label already there isn't added twice.
    fn add(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let text = text.trim();
        if text.is_empty() {
            return true;
        }
        let Some((key, value)) = text.split_once('=') else {
            self.problem = Some("Write a label as key=value".into());
            return false;
        };
        let label = format!("{}={}", key.trim(), value.trim());
        if key.trim().is_empty() {
            self.problem = Some("A label needs a key before the =".into());
            return false;
        }
        // A key appears once; the newer value wins.
        let key = key.trim();
        self.chips
            .retain(|chip| chip.split('=').next() != Some(key));
        self.chips.push(label);
        cx.notify();
        true
    }

    /// Turns what was typed into a chip, leaving it in the field if it can't be one.
    fn commit(&mut self, cx: &mut Context<Self>) {
        let text = self.field.read(cx).text();
        if self.add(&text, cx) {
            self.field.update(cx, |field, cx| field.set_text("", cx));
        }
        cx.notify();
    }

    /// Takes a chip back into the field to be changed.
    fn edit(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.chips.len() {
            return;
        }
        self.commit(cx);
        let text = self.chips.remove(index);
        self.field.update(cx, |field, cx| {
            field.set_text(&text, cx);
            field.go_to(text.len()..text.len(), cx);
        });
        window.focus(&self.field.focus_handle(cx), cx);
        cx.notify();
    }

    fn remove(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.chips.len() {
            self.chips.remove(index);
            cx.notify();
        }
    }

    fn render_chip(
        &self,
        index: usize,
        label: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (key, value) = label.split_once('=').unwrap_or((label, ""));
        let selector = label.to_string();
        div()
            .id(("label", index))
            .debug_selector(move || format!("label {selector}"))
            .flex_none()
            .flex()
            .items_center()
            .gap_1()
            .pl_2()
            .pr_1()
            .h(px(20.))
            .rounded_full()
            .bg(theme::raised())
            .border_1()
            .border_color(theme::border())
            .text_size(px(12.))
            .cursor_pointer()
            .hover(|this| this.border_color(theme::faint()))
            .child(div().text_color(theme::text()).child(key.to_string()))
            .child(div().text_color(theme::faint()).child("="))
            .child(div().text_color(theme::accent()).child(value.to_string()))
            .on_click(cx.listener(move |this, _, window, cx| this.edit(index, window, cx)))
            .child(
                div()
                    .id("remove")
                    .debug_selector(move || format!("remove label {index}"))
                    .ml_0p5()
                    .p(px(2.))
                    .rounded_full()
                    .hover(|this| this.bg(theme::track()))
                    .child(Icon::new(IconName::Close).size(10.).color(theme::faint()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        // Not an edit of the chip it sits on.
                        cx.stop_propagation();
                        this.remove(index, cx);
                    })),
            )
    }
}

impl Focusable for LabelsInput {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.field.focus_handle(cx)
    }
}

impl Render for LabelsInput {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let chips: Vec<_> = self
            .chips
            .clone()
            .iter()
            .enumerate()
            .map(|(index, label)| self.render_chip(index, label, cx))
            .collect();
        let problem = self.problem.clone();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .id("labels")
                    .debug_selector(|| "field labels".into())
                    .min_h(px(28.))
                    .px_1p5()
                    .py(px(3.))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .rounded_md()
                    .border_1()
                    .border_color(if problem.is_some() {
                        theme::error()
                    } else {
                        theme::border()
                    })
                    .bg(theme::panel())
                    .font_family(theme::MONO)
                    .text_size(px(12.))
                    .text_color(theme::text())
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| {
                        window.focus(&this.field.focus_handle(cx), cx)
                    }))
                    .on_action(cx.listener(|this, _: &editor::Newline, _, cx| this.commit(cx)))
                    // Backspace in the empty field takes the last chip back to be edited.
                    .capture_action(cx.listener(|this, _: &editor::Backspace, window, cx| {
                        let empty = this.field.read(cx).is_empty();
                        if empty && !this.chips.is_empty() {
                            cx.stop_propagation();
                            this.edit(this.chips.len() - 1, window, cx);
                        }
                    }))
                    .children(chips)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(90.))
                            .px_0p5()
                            .child(self.field.clone()),
                    ),
            )
            .children(problem.map(|problem| {
                div()
                    .text_size(px(12.))
                    .text_color(theme::error())
                    .child(problem)
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    fn open<'a>(
        chips: &[&str],
        cx: &'a mut TestAppContext,
    ) -> (Entity<LabelsInput>, &'a mut VisualTestContext) {
        cx.update(editor::bind_keys);
        let chips = chips.iter().map(|chip| chip.to_string()).collect();
        let (input, cx) = cx.add_window_view(|window, cx| LabelsInput::new(chips, window, cx));
        cx.update(|window, cx| window.focus(&input.focus_handle(cx), cx));
        cx.run_until_parked();
        (input, cx)
    }

    fn chips(input: &Entity<LabelsInput>, cx: &mut VisualTestContext) -> Vec<String> {
        input.read_with(cx, |input, _| input.chips().to_vec())
    }

    #[gpui::test]
    fn typing_makes_chips(cx: &mut TestAppContext) {
        let (input, cx) = open(&[], cx);
        cx.simulate_input("app = web");
        cx.simulate_keystrokes("enter");
        assert_eq!(chips(&input, cx), ["app=web"]);
        cx.simulate_input("tier=front,team=shop,");
        assert_eq!(chips(&input, cx), ["app=web", "tier=front", "team=shop"]);
        // The same key again replaces the old value.
        cx.simulate_input("app=api");
        cx.simulate_keystrokes("enter");
        assert_eq!(chips(&input, cx), ["tier=front", "team=shop", "app=api"]);

        cx.simulate_input("oops");
        cx.simulate_keystrokes("enter");
        assert_eq!(
            chips(&input, cx).len(),
            3,
            "not a label, so it stays to be fixed"
        );
        assert!(input.read_with(cx, |input, _| input.problem.is_some()));
        let labels = input.read_with(cx, |input, cx| input.labels(cx));
        assert_eq!(labels.last().map(String::as_str), Some("oops"));
    }

    #[gpui::test]
    fn chips_go_back_into_the_field_to_be_edited(cx: &mut TestAppContext) {
        let (input, cx) = open(&["app=web", "tier=front"], cx);
        cx.simulate_keystrokes("backspace");
        assert_eq!(chips(&input, cx), ["app=web"]);
        let text = input.read_with(cx, |input, cx| input.field.read(cx).text());
        assert_eq!(text, "tier=front", "the last chip, ready to change");
        cx.simulate_keystrokes("backspace backspace backspace backspace backspace");
        cx.simulate_input("back");
        cx.simulate_keystrokes("enter");
        assert_eq!(chips(&input, cx), ["app=web", "tier=back"]);

        input.update_in(cx, |input, window, cx| input.edit(0, window, cx));
        assert_eq!(chips(&input, cx), ["tier=back"]);
        input.update(cx, |input, cx| input.remove(0, cx));
        assert!(chips(&input, cx).is_empty());
    }
}
