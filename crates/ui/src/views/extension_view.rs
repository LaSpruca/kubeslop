//! Draws what an extension describes. Extensions never draw for themselves: they answer with a
//! tree of parts, and this turns it into the same components the rest of kubeslop is made of,
//! so they look at home and can't do more than the parts allow.

use std::collections::HashMap;

use editor::{Editor, Language};
use gpui::{
    AnyElement, Context, Div, Entity, IntoElement, ParentElement, Render, ScrollHandle,
    SharedString, Styled, Task, Window, div, prelude::*, px, relative,
};
use serde_json::{Map, Value};
use services_api::{
    ActionResult, CallAnswer, CallKind, ContextId, ErrorKind, ExtensionCall, FieldKind, ObjectRef,
    Request, Response, ServiceError, Tone, UiNode,
};

use super::object_view::object_link;
use crate::{
    components::{Button, ScrollbarState, banner, empty, scrollbar, section_title, status_label},
    copy_menu::CopyMenu as _,
    overlays,
    stores::AppState,
    theme,
};

/// Where a view is drawn, and which of the extension's views it is.
#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub extension: String,
    pub context: ContextId,
    pub object: Option<ObjectRef>,
    pub view: String,
}

/// A form field's value while it is being filled in.
enum FieldState {
    Typed(Entity<Editor>),
    Checked(bool),
}

pub struct ExtensionView {
    place: Place,
    tree: Option<UiNode>,
    error: Option<ServiceError>,
    action_error: Option<String>,
    /// The label of the button whose action is running.
    busy: Option<String>,
    loading: bool,
    fields: HashMap<String, FieldState>,
    /// Read-only editors for YAML parts, in the order the tree has them.
    documents: Vec<Entity<Editor>>,
    scroll: ScrollHandle,
    scrollbar: ScrollbarState,
    _call: Option<Task<()>>,
}

impl ExtensionView {
    pub fn new(place: Place, cx: &mut Context<Self>) -> Self {
        let state = AppState::get(cx).clone();
        cx.observe(&state.capabilities, |_, _, cx| cx.notify())
            .detach();
        let mut view = Self {
            place,
            tree: None,
            error: None,
            action_error: None,
            busy: None,
            loading: false,
            fields: HashMap::new(),
            documents: Vec::new(),
            scroll: ScrollHandle::new(),
            scrollbar: ScrollbarState::default(),
            _call: None,
        };
        view.reload(cx);
        view
    }

    pub fn place(&self) -> &Place {
        &self.place
    }

    /// Asks the extension to draw the view again.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let request = Request::Extension(ExtensionCall {
            extension: self.place.extension.clone(),
            context: self.place.context.clone(),
            object: self.place.object.clone(),
            kind: CallKind::Render {
                view: self.place.view.clone(),
                input: Value::Null,
            },
        });
        let answer = AppState::get(cx).services.request(request);
        self.loading = true;
        self._call = Some(cx.spawn(async move |this, cx| {
            let answer = answer.await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match answer.and_then(view_of) {
                    Ok(tree) => this.show(tree),
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn show(&mut self, tree: UiNode) {
        self.error = None;
        if self.tree.as_ref() != Some(&tree) {
            // Typing is kept only while the form stays the same.
            self.fields.clear();
            self.documents.clear();
            self.tree = Some(tree);
        }
    }

    /// Runs a button's action, with the values of the form it is in.
    fn invoke(
        &mut self,
        button: services_api::Button,
        form: Option<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        let mut input = match button.input.clone() {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            other => {
                let mut map = Map::new();
                map.insert("value".into(), other);
                map
            }
        };
        for id in form.unwrap_or_default() {
            let value = match self.fields.get(&id) {
                Some(FieldState::Typed(editor)) => Value::String(editor.read(cx).text()),
                Some(FieldState::Checked(checked)) => Value::Bool(*checked),
                None => continue,
            };
            input.insert(id, value);
        }
        let state = AppState::get(cx).clone();
        let request = Request::Extension(ExtensionCall {
            extension: self.place.extension.clone(),
            context: self.place.context.clone(),
            object: self.place.object.clone(),
            kind: CallKind::Invoke {
                action: button.action.clone(),
                input: Value::Object(input),
            },
        });
        let answer = state.services.request(request);
        let label = button.label.clone();
        self.busy = Some(label.clone());
        self.action_error = None;
        self._call = Some(cx.spawn(async move |this, cx| {
            let answer = answer.await.and_then(done_of);
            let title = match &answer {
                Ok(_) => label.clone(),
                Err(_) => format!("{label} failed"),
            };
            match &answer {
                Ok(ActionResult {
                    message: Some(message),
                    tone,
                    ..
                }) => state.notifications.update(cx, |notifications, cx| {
                    notifications.push(*tone, title, message.clone(), cx)
                }),
                Err(error) => state.notifications.update(cx, |notifications, cx| {
                    notifications.push(Tone::Error, title, error.message.clone(), cx)
                }),
                Ok(_) => {}
            }
            this.update(cx, |this, cx| {
                this.busy = None;
                match answer {
                    Ok(ActionResult {
                        view: Some(view), ..
                    }) => this.show(view),
                    Ok(_) => this.reload(cx),
                    Err(error) => this.action_error = Some(error.message),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    #[doc(hidden)]
    pub fn tree(&self) -> Option<&UiNode> {
        self.tree.as_ref()
    }

    #[doc(hidden)]
    pub fn field_editor(&self, id: &str) -> Option<Entity<Editor>> {
        match self.fields.get(id)? {
            FieldState::Typed(editor) => Some(editor.clone()),
            FieldState::Checked(_) => None,
        }
    }

    /// Presses the button labelled `label`, as a click would, without asking first.
    #[doc(hidden)]
    pub fn press(&mut self, label: &str, cx: &mut Context<Self>) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let mut found = None;
        visit(&tree, &mut |node| match node {
            UiNode::Buttons(buttons) => {
                if let Some(button) = buttons.iter().find(|button| button.label == label) {
                    found.get_or_insert((button.clone(), None));
                }
            }
            UiNode::Form { fields, buttons } => {
                if let Some(button) = buttons.iter().find(|button| button.label == label) {
                    let ids = fields.iter().map(|field| field.id.clone()).collect();
                    found.get_or_insert((button.clone(), Some(ids)));
                }
            }
            _ => {}
        });
        if let Some((button, form)) = found {
            self.invoke(button, form, cx);
        }
    }

    /// Makes the editors the tree needs, which can only be made with a window at hand.
    fn prepare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let mut documents = 0;
        visit(&tree, &mut |node| match node {
            UiNode::Yaml(text) => {
                if self.documents.len() <= documents {
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::yaml(text, window, cx);
                        editor.set_read_only(true, cx);
                        editor
                    });
                    self.documents.push(editor);
                }
                documents += 1;
            }
            UiNode::Form { fields, .. } => {
                for field in fields {
                    if self.fields.contains_key(&field.id) {
                        continue;
                    }
                    let state = match &field.kind {
                        FieldKind::Text { value, placeholder } => {
                            let editor = editor::text_field(placeholder, window, cx);
                            editor.update(cx, |editor, cx| editor.set_text(value, cx));
                            FieldState::Typed(editor)
                        }
                        FieldKind::Checkbox { value } => FieldState::Checked(*value),
                        FieldKind::Editor { value, language } => {
                            let language = language_of(language);
                            FieldState::Typed(
                                cx.new(|cx| Editor::code(value, language, window, cx)),
                            )
                        }
                    };
                    self.fields.insert(field.id.clone(), state);
                }
            }
            _ => {}
        });
    }

    fn node(&self, node: &UiNode, ids: &mut Ids, cx: &mut Context<Self>) -> AnyElement {
        match node {
            UiNode::Stack(children) => div()
                .flex()
                .flex_col()
                .gap_3()
                .children(children.iter().map(|child| self.node(child, ids, cx)))
                .into_any_element(),
            UiNode::Columns(children) => div()
                .flex()
                .gap_4()
                .children(children.iter().map(|child| {
                    div()
                        .flex_basis(relative(0.))
                        .flex_grow(1.)
                        .min_w_0()
                        .child(self.node(child, ids, cx))
                }))
                .into_any_element(),
            UiNode::Section { title, children } => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(section_title(title.to_uppercase()))
                .children(children.iter().map(|child| self.node(child, ids, cx)))
                .into_any_element(),
            UiNode::Text(text) => text_part(text.clone()).into_any_element(),
            UiNode::Note(text) => text_part(text.clone())
                .text_color(theme::muted())
                .into_any_element(),
            UiNode::Status { tone, text } => status_label(
                div(),
                &services_api::Status {
                    text: text.as_str().into(),
                    tone: *tone,
                },
            )
            .into_any_element(),
            UiNode::Banner { tone, text } => banner(*tone, text.clone())
                .rounded_md()
                .border_1()
                .into_any_element(),
            UiNode::KeyValue(pairs) => div()
                .flex()
                .flex_col()
                .gap_1()
                .text_size(px(12.))
                .children(pairs.iter().map(|(label, value)| {
                    div()
                        .flex()
                        .gap_3()
                        .child(
                            div()
                                .w(px(150.))
                                .flex_none()
                                .text_color(theme::muted())
                                .child(label.clone()),
                        )
                        .child(div().flex_1().min_w_0().child(self.node(value, ids, cx)))
                }))
                .into_any_element(),
            UiNode::Table { columns, rows } => {
                let header = row()
                    .border_t_0()
                    .bg(theme::panel())
                    .text_color(theme::muted())
                    .children(columns.iter().map(|column| cell().child(column.clone())));
                div()
                    .border_1()
                    .border_color(theme::border())
                    .rounded_lg()
                    .overflow_hidden()
                    .text_size(px(12.))
                    .child(header)
                    .children(rows.iter().map(|cells| {
                        row().children(
                            cells
                                .iter()
                                .map(|value| cell().child(self.node(value, ids, cx))),
                        )
                    }))
                    .when(rows.is_empty(), |this| {
                        this.child(row().text_color(theme::muted()).child("Nothing"))
                    })
                    .into_any_element()
            }
            UiNode::Yaml(_) => {
                let index = ids.document();
                div()
                    .h(px(320.))
                    .border_1()
                    .border_color(theme::border())
                    .rounded_md()
                    .overflow_hidden()
                    .children(self.documents.get(index).cloned())
                    .into_any_element()
            }
            UiNode::Diff {
                left,
                right,
                left_title,
                right_title,
            } => {
                diff(left, right, left_title.as_deref(), right_title.as_deref()).into_any_element()
            }
            UiNode::Log(lines) => div()
                .p_2()
                .rounded_md()
                .bg(theme::panel())
                .font_family(theme::MONO)
                .text_size(px(12.))
                .children(lines.iter().map(|line| div().child(line.clone())))
                .into_any_element(),
            UiNode::Chart {
                title,
                unit,
                points,
            } => chart(title, unit.as_deref(), points).into_any_element(),
            UiNode::Buttons(buttons) => self.buttons(buttons, None, ids, cx).into_any_element(),
            UiNode::Form { fields, buttons } => {
                let ids_of = fields.iter().map(|field| field.id.clone()).collect();
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(fields.iter().map(|field| self.field(field, ids, cx)))
                    .child(self.buttons(buttons, Some(ids_of), ids, cx))
                    .into_any_element()
            }
            UiNode::ObjectLink { text, object } => {
                object_link(ids.next("link"), object.clone(), text.clone()).into_any_element()
            }
            UiNode::Url { text, url } => {
                let url = url.clone();
                div()
                    .id(ids.next("url"))
                    .text_color(theme::accent())
                    .cursor_pointer()
                    .hover(|this| this.underline())
                    .child(text.clone())
                    .on_click(move |_, _, cx| cx.open_url(&url))
                    .into_any_element()
            }
        }
    }

    fn field(
        &self,
        field: &services_api::Field,
        ids: &mut Ids,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = div()
            .text_size(px(12.))
            .text_color(theme::muted())
            .child(field.label.clone());
        match (self.fields.get(&field.id), &field.kind) {
            (Some(FieldState::Checked(checked)), _) => {
                let (id, checked) = (field.id.clone(), *checked);
                div()
                    .id(ids.next("check"))
                    .flex()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .child(crate::components::checkbox(
                        ids.next("box"),
                        match checked {
                            true => crate::stores::contexts::Selected::All,
                            false => crate::stores::contexts::Selected::None,
                        },
                    ))
                    .child(label.text_color(theme::text()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(FieldState::Checked(checked)) = this.fields.get_mut(&id) {
                            *checked = !*checked;
                            cx.notify();
                        }
                    }))
                    .into_any_element()
            }
            (Some(FieldState::Typed(editor)), FieldKind::Editor { .. }) => div()
                .flex()
                .flex_col()
                .gap_1()
                .child(label)
                .child(
                    div()
                        .h(px(260.))
                        .border_1()
                        .border_color(theme::border())
                        .rounded_md()
                        .overflow_hidden()
                        .child(editor.clone()),
                )
                .into_any_element(),
            (Some(FieldState::Typed(editor)), _) => div()
                .flex()
                .items_center()
                .gap_3()
                .child(label.w(px(150.)).flex_none())
                .child(
                    div()
                        .flex_1()
                        .max_w(px(420.))
                        .px_2()
                        .py_1()
                        .border_1()
                        .border_color(theme::border())
                        .rounded_md()
                        .bg(theme::background())
                        .child(editor.clone()),
                )
                .into_any_element(),
            (None, _) => label.into_any_element(),
        }
    }

    fn buttons(
        &self,
        buttons: &[services_api::Button],
        form: Option<Vec<String>>,
        ids: &mut Ids,
        cx: &mut Context<Self>,
    ) -> Div {
        let edit = AppState::get(cx).capabilities.read(cx).edit;
        div()
            .flex()
            .flex_wrap()
            .gap_2()
            .children(buttons.iter().map(|spec| {
                let blocked = spec.mutates && !edit;
                let mut button = Button::new(ids.next("button"), spec.label.clone())
                    .busy(self.busy.as_deref() == Some(&spec.label))
                    .disabled(self.busy.is_some() || blocked);
                if spec.primary {
                    button = button.primary();
                }
                if spec.danger {
                    button = button.danger();
                }
                if blocked {
                    button = button.tooltip("Changes are turned off here");
                }
                let (spec, form) = (spec.clone(), form.clone());
                button.on_click(cx.listener(move |this, _, window, cx| {
                    let (spec, form) = (spec.clone(), form.clone());
                    match spec.confirm.clone() {
                        None => this.invoke(spec, form, cx),
                        Some(question) => {
                            let entity = cx.entity();
                            let label = spec.label.clone();
                            overlays::confirm(
                                format!("{label}?"),
                                question,
                                label,
                                window,
                                cx,
                                move |_, cx| {
                                    let (spec, form) = (spec.clone(), form.clone());
                                    entity.update(cx, |this, cx| this.invoke(spec, form, cx));
                                },
                            );
                        }
                    }
                }))
            }))
    }
}

impl Render for ExtensionView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.prepare(window, cx);
        let page = div().size_full().flex().flex_col();
        let Some(tree) = self.tree.clone() else {
            return page.child(match &self.error {
                Some(error) => empty(error.message.clone()),
                None => empty("Loading…"),
            });
        };
        let mut ids = Ids::default();
        let body = self.node(&tree, &mut ids, cx);
        page.children(
            self.error
                .as_ref()
                .map(|error| banner(Tone::Error, error.message.clone())),
        )
        .children(
            self.action_error
                .clone()
                .map(|error| banner(Tone::Error, error)),
        )
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    div()
                        .id("extension-scroll")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .p_4()
                        .child(body),
                )
                .child(scrollbar(
                    &self.scroll,
                    &self.scrollbar,
                    gpui::Axis::Vertical,
                )),
        )
    }
}

/// Element ids for the parts of one drawing, so that the same part keeps its id between frames.
#[derive(Default)]
struct Ids {
    next: usize,
    documents: usize,
}

impl Ids {
    fn next(&mut self, what: &'static str) -> gpui::ElementId {
        self.next += 1;
        (what, self.next).into()
    }

    fn document(&mut self) -> usize {
        self.documents += 1;
        self.documents - 1
    }
}

fn visit<'a>(node: &'a UiNode, each: &mut impl FnMut(&'a UiNode)) {
    each(node);
    match node {
        UiNode::Stack(children) | UiNode::Columns(children) | UiNode::Section { children, .. } => {
            for child in children {
                visit(child, each);
            }
        }
        UiNode::KeyValue(pairs) => {
            for (_, value) in pairs {
                visit(value, each);
            }
        }
        UiNode::Table { rows, .. } => {
            for cell in rows.iter().flatten() {
                visit(cell, each);
            }
        }
        _ => {}
    }
}

fn view_of(response: Response) -> Result<UiNode, ServiceError> {
    match response {
        Response::Extension(answer) => match *answer {
            CallAnswer::View(view) => Ok(view),
            CallAnswer::Done(_) => Err(unexpected()),
        },
        _ => Err(unexpected()),
    }
}

fn done_of(response: Response) -> Result<ActionResult, ServiceError> {
    match response {
        Response::Extension(answer) => match *answer {
            CallAnswer::Done(done) => Ok(done),
            CallAnswer::View(_) => Err(unexpected()),
        },
        _ => Err(unexpected()),
    }
}

fn unexpected() -> ServiceError {
    ServiceError::new(ErrorKind::Other, "The backend gave an unexpected answer")
}

fn language_of(name: &str) -> Language {
    match name.to_ascii_lowercase().as_str() {
        "yaml" | "yml" => Language::Yaml,
        "json" => Language::Json,
        "toml" => Language::Toml,
        "ini" => Language::Ini,
        "properties" => Language::Properties,
        "nginx" => Language::Nginx,
        "apache" => Language::Apache,
        "shell" | "sh" | "bash" => Language::Shell,
        "php" => Language::Php,
        _ => Language::PlainText,
    }
}

fn text_part(text: String) -> Div {
    let shared = SharedString::from(text);
    div()
        .text_size(px(13.))
        .copy_menu(shared.clone())
        .child(shared)
}

fn row() -> Div {
    div()
        .flex()
        .items_center()
        .gap_3()
        .px_3()
        .min_h(px(28.))
        .border_t_1()
        .border_color(theme::row_border())
}

fn cell() -> Div {
    div()
        .flex_basis(relative(0.))
        .flex_grow(1.)
        .min_w_0()
        .truncate()
}

/// Lines only on the left, then only on the right, around what both share.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Line<'a> {
    Same(&'a str),
    Left(&'a str),
    Right(&'a str),
}

/// The longest run of shared lines decides what changed. Large texts are compared whole.
fn line_diff<'a>(left: &'a str, right: &'a str) -> Vec<Line<'a>> {
    let (a, b): (Vec<_>, Vec<_>) = (left.lines().collect(), right.lines().collect());
    if a.len() * b.len() > 4_000_000 {
        return a
            .iter()
            .map(|line| Line::Left(line))
            .chain(b.iter().map(|line| Line::Right(line)))
            .collect();
    }
    let mut longest = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            longest[i][j] = match a[i] == b[j] {
                true => longest[i + 1][j + 1] + 1,
                false => longest[i + 1][j].max(longest[i][j + 1]),
            };
        }
    }
    let (mut i, mut j, mut lines) = (0, 0, Vec::new());
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            lines.push(Line::Same(a[i]));
            (i, j) = (i + 1, j + 1);
        } else if longest[i + 1][j] >= longest[i][j + 1] {
            lines.push(Line::Left(a[i]));
            i += 1;
        } else {
            lines.push(Line::Right(b[j]));
            j += 1;
        }
    }
    lines.extend(a[i..].iter().map(|line| Line::Left(line)));
    lines.extend(b[j..].iter().map(|line| Line::Right(line)));
    lines
}

fn diff(left: &str, right: &str, left_title: Option<&str>, right_title: Option<&str>) -> Div {
    let titles = match (left_title, right_title) {
        (None, None) => None,
        (left, right) => Some(format!(
            "− {}   + {}",
            left.unwrap_or("before"),
            right.unwrap_or("after")
        )),
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .children(titles.map(section_title))
        .child(
            div()
                .p_2()
                .rounded_md()
                .bg(theme::panel())
                .font_family(theme::MONO)
                .text_size(px(12.))
                .children(line_diff(left, right).into_iter().map(|line| {
                    let (mark, text, color) = match line {
                        Line::Same(text) => (" ", text, None),
                        Line::Left(text) => ("−", text, Some(theme::error())),
                        Line::Right(text) => ("+", text, Some(theme::good())),
                    };
                    div()
                        .flex()
                        .gap_2()
                        .px_1()
                        .when_some(color, |this, color| {
                            this.bg(color.opacity(0.12)).text_color(color)
                        })
                        .child(div().w(px(10.)).flex_none().child(mark))
                        .child(text.to_string())
                })),
        )
}

/// A row of bars, one for each point, as tall as its share of the highest.
fn chart(title: &str, unit: Option<&str>, points: &[(f64, f64)]) -> Div {
    let highest = points
        .iter()
        .map(|(_, y)| *y)
        .fold(0., f64::max)
        .max(f64::MIN_POSITIVE);
    let latest = points.last().map(|(_, y)| match unit {
        Some(unit) => format!("{y} {unit}"),
        None => y.to_string(),
    });
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .gap_2()
                .child(section_title(title.to_uppercase()))
                .child(div().flex_1())
                .children(latest.map(|latest| {
                    div()
                        .text_size(px(11.))
                        .text_color(theme::muted())
                        .child(latest)
                })),
        )
        .child(
            div()
                .h(px(80.))
                .flex()
                .items_end()
                .gap(px(1.))
                .p_1()
                .rounded_md()
                .bg(theme::panel())
                .children(points.iter().map(|(_, y)| {
                    div()
                        .flex_1()
                        .h(relative((y / highest).clamp(0., 1.) as f32))
                        .bg(theme::chart_used())
                })),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_lines_are_marked_around_shared_ones() {
        assert_eq!(
            line_diff("a\nb\nc", "a\nB\nc\nd"),
            vec![
                Line::Same("a"),
                Line::Left("b"),
                Line::Right("B"),
                Line::Same("c"),
                Line::Right("d"),
            ]
        );
    }

    #[test]
    fn languages_are_known_by_their_usual_names() {
        assert_eq!(language_of("YAML"), Language::Yaml);
        assert_eq!(language_of("sh"), Language::Shell);
        assert_eq!(language_of("cobol"), Language::PlainText);
    }
}
