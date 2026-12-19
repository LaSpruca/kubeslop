use std::{rc::Rc, sync::Arc, time::Duration};

use editor::{Editor, EditorEvent, Severity};
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, IntoElement, ParentElement, Render,
    SharedString, Styled, Task, UniformListScrollHandle, Window, actions, div, prelude::*, px,
    uniform_list,
};
use services_api::{ErrorKind, ObjectDetail, ObjectRef, Request, Response, ServiceError, Tone};
use similar::{ChangeTag, TextDiff};

use crate::{
    assets::IconName,
    components::{Button, Icon, OneWayScroll as _, ScrollbarState, banner, empty, scrollbar},
    schema::{Schema, SchemaAssist, structural_problems},
    stores::AppState,
    theme,
};

actions!(yaml, [Review]);

/// Edits a manifest. Nothing reaches the cluster before it has checked the change and the user
/// has seen exactly what it would do.
pub struct YamlView {
    object: ObjectRef,
    editor: Entity<Editor>,
    schema: Option<Rc<Schema>>,
    /// What the edit started from.
    base: String,
    base_version: String,
    /// Newer than `base`, when the object changed under unsaved edits.
    latest: Option<Arc<ObjectDetail>>,
    secret_hidden: bool,
    step: Step,
    error: Option<ServiceError>,
    diff_scroll: UniformListScrollHandle,
    diff_bar: ScrollbarState,
    check: Option<Task<()>>,
    working: Option<Task<()>>,
}

enum Step {
    Editing,
    Reviewing {
        manifest: String,
        diff: Rc<Vec<DiffLine>>,
    },
}

struct DiffLine {
    tag: Option<ChangeTag>,
    old: Option<usize>,
    new: Option<usize>,
    text: SharedString,
}

pub fn bind_keys(cx: &mut App) {
    editor::bind(
        cx,
        Some("YamlView"),
        vec![("secondary-s", Box::new(Review))],
    );
}

impl YamlView {
    pub fn new(detail: Arc<ObjectDetail>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let object = detail.row.object.clone();
        let state = AppState::get(cx).clone();
        let editor = cx.new(|cx| Editor::yaml(&detail.manifest, window, cx));
        let can_edit = state.capabilities.read(cx).edit;
        editor.update(cx, |editor, cx| {
            editor.set_read_only(!can_edit, cx);
            // Until the schema arrives, or if it never does.
            editor.set_assist(Rc::new(SchemaAssist(Rc::new(Schema::empty()))));
        });
        cx.subscribe(&editor, |this, _, event, cx| {
            if *event == EditorEvent::Edited {
                this.check_soon(cx);
                cx.notify();
            }
        })
        .detach();
        let schema = state.services.request(Request::Schema {
            context: object.context.clone(),
            kind: object.kind.clone(),
        });
        cx.spawn(async move |this, cx| {
            let schema = match schema.await {
                Ok(Response::Schema(schema)) => Rc::new(Schema::new(schema)),
                Ok(_) => return,
                // Editing works without it, only with less help.
                Err(error) => return log::warn!("no schema: {error}"),
            };
            this.update(cx, |this, cx| {
                this.schema = Some(schema.clone());
                this.editor.update(cx, |editor, _| {
                    editor.set_assist(Rc::new(SchemaAssist(schema)))
                });
                this.check_soon(cx);
            })
            .ok();
        })
        .detach();
        Self {
            secret_hidden: object.kind.is("", "secrets"),
            object,
            editor,
            schema: None,
            base: detail.manifest.clone(),
            base_version: detail.resource_version.clone(),
            latest: None,
            step: Step::Editing,
            error: None,
            diff_scroll: UniformListScrollHandle::new(),
            diff_bar: ScrollbarState::default(),
            check: None,
            working: None,
        }
    }

    #[cfg(test)]
    pub fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    #[cfg(test)]
    pub fn is_reviewing(&self) -> bool {
        matches!(self.step, Step::Reviewing { .. })
    }

    #[cfg(test)]
    pub fn changed_underneath(&self) -> bool {
        self.latest.is_some()
    }

    pub fn has_unsaved_changes(&self, cx: &App) -> bool {
        self.editor.read(cx).text() != self.base
    }

    /// The object changed in the cluster. Edits in progress are never touched.
    pub fn update(&mut self, detail: Arc<ObjectDetail>, cx: &mut Context<Self>) {
        if detail.manifest == self.base {
            // Only its status moved on, so the edit still applies cleanly.
            self.base_version = detail.resource_version.clone();
            self.latest = None;
        } else if self.has_unsaved_changes(cx) || matches!(self.step, Step::Reviewing { .. }) {
            self.latest = Some(detail);
        } else {
            self.rebase(&detail);
            self.editor
                .update(cx, |editor, cx| editor.set_text(&detail.manifest, cx));
        }
        cx.notify();
    }

    fn rebase(&mut self, detail: &ObjectDetail) {
        self.base = detail.manifest.clone();
        self.base_version = detail.resource_version.clone();
        self.latest = None;
    }

    fn check_soon(&mut self, cx: &mut Context<Self>) {
        self.check = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            this.update(cx, |this, cx| {
                let text = this.editor.read(cx).text();
                let problems = match &this.schema {
                    Some(schema) => schema.diagnostics(&text),
                    None => structural_problems(&text),
                };
                this.editor
                    .update(cx, |editor, cx| editor.set_diagnostics(problems, cx));
                cx.notify();
            })
            .ok();
        }));
    }

    fn revert(&mut self, cx: &mut Context<Self>) {
        if let Some(latest) = self.latest.take() {
            self.rebase(&latest);
        }
        self.error = None;
        self.step = Step::Editing;
        let base = self.base.clone();
        self.editor
            .update(cx, |editor, cx| editor.set_text(&base, cx));
        cx.notify();
    }

    /// Measures the edit against the object as it is now, so the review shows what would be
    /// undone as well as what would be added.
    fn compare_with_latest(&mut self, cx: &mut Context<Self>) {
        if let Some(latest) = self.latest.take() {
            self.rebase(&latest);
        }
        self.review(cx);
    }

    fn review(&mut self, cx: &mut Context<Self>) {
        if self.working.is_some() || !self.has_unsaved_changes(cx) {
            return;
        }
        let manifest = self.editor.read(cx).text();
        self.send(manifest, true, cx);
    }

    /// Sends what was reviewed, which typing since then can't have changed.
    pub fn apply(&mut self, cx: &mut Context<Self>) {
        if self.working.is_none()
            && let Step::Reviewing { manifest, .. } = &self.step
        {
            self.send(manifest.clone(), false, cx);
        }
    }

    fn send(&mut self, manifest: String, dry_run: bool, cx: &mut Context<Self>) {
        self.error = None;
        let services = AppState::get(cx).services.clone();
        let object = self.object.clone();
        let base = self.base.clone();
        let mut resource_version = self.base_version.clone();
        self.working = Some(cx.spawn(async move |this, cx| {
            let mut retries = 3;
            let (result, latest) = loop {
                let result = services
                    .request(Request::Apply {
                        object: object.clone(),
                        manifest: manifest.clone(),
                        resource_version: resource_version.clone(),
                        dry_run,
                    })
                    .await;
                if !matches!(&result, Err(error) if error.kind == ErrorKind::Conflict) {
                    break (result, None);
                }
                match services
                    .request(Request::GetObject {
                        object: object.clone(),
                    })
                    .await
                {
                    // Only its status moved on, which happens all the time on a busy object.
                    Ok(Response::Object(detail)) if detail.manifest == base && retries > 0 => {
                        retries -= 1;
                        resource_version = detail.resource_version;
                    }
                    Ok(Response::Object(detail)) => break (result, Some(Arc::from(detail))),
                    Ok(_) => break (result, None),
                    Err(error) => break (Err(error), None),
                }
            };
            this.update(cx, |this, cx| {
                this.working = None;
                this.finish(result, latest, manifest, dry_run, cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn finish(
        &mut self,
        result: Result<Response, ServiceError>,
        latest: Option<Arc<ObjectDetail>>,
        manifest: String,
        dry_run: bool,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(Response::Applied(detail)) if dry_run => {
                // The server's answer rather than the text as typed: it includes whatever
                // defaults and admission hooks would change.
                let diff = Rc::new(diff(&self.base, &detail.manifest));
                self.diff_scroll = UniformListScrollHandle::new();
                self.step = Step::Reviewing { manifest, diff };
            }
            Ok(Response::Applied(detail)) => {
                self.step = Step::Editing;
                // Typing while it was being saved stays as a new edit.
                let untouched = self.editor.read(cx).text() == manifest;
                self.rebase(&detail);
                if untouched {
                    self.editor
                        .update(cx, |editor, cx| editor.set_text(&detail.manifest, cx));
                }
                let title = format!("Saved {}", self.object.name);
                let body = self.object.kind_name.to_string();
                AppState::get(cx)
                    .notifications
                    .clone()
                    .update(cx, |notifications, cx| {
                        notifications.push(Tone::Good, title, body, cx)
                    });
            }
            Ok(_) => {
                let message = "The backend gave an unexpected answer";
                self.error = Some(ServiceError::new(ErrorKind::Other, message));
            }
            Err(error) => {
                self.step = Step::Editing;
                self.latest = latest.or(self.latest.take());
                if error.kind != ErrorKind::Conflict {
                    self.error = Some(error);
                }
            }
        }
    }

    fn render_diff(&self, diff: Rc<Vec<DiffLine>>) -> AnyElement {
        let count = diff.len();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .font_family(theme::MONO)
            .text_size(px(12.))
            .child(
                uniform_list("diff", count, move |range, _, _| {
                    diff.get(range)
                        .unwrap_or_default()
                        .iter()
                        .map(|line| {
                            let number = |number: Option<usize>| {
                                div()
                                    .flex_none()
                                    .w(px(40.))
                                    .pr_2()
                                    .text_right()
                                    .text_color(theme::faint())
                                    .children(number.map(|number| number.to_string()))
                            };
                            let (sign, color) = match line.tag {
                                Some(ChangeTag::Insert) => ("+", Some(theme::good())),
                                Some(ChangeTag::Delete) => ("−", Some(theme::error())),
                                _ => (" ", None),
                            };
                            div()
                                .h(px(19.))
                                .flex()
                                .items_center()
                                .whitespace_nowrap()
                                .when(line.tag.is_none(), |this| {
                                    this.bg(theme::panel()).text_color(theme::faint())
                                })
                                .when_some(color, |this, color| this.bg(color.opacity(0.12)))
                                .child(number(line.old))
                                .child(number(line.new))
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(18.))
                                        .text_color(color.unwrap_or_else(theme::faint))
                                        .child(sign),
                                )
                                .child(line.text.clone())
                        })
                        .collect::<Vec<_>>()
                })
                .track_scroll(&self.diff_scroll)
                .one_way_scroll()
                .with_horizontal_sizing_behavior(gpui::ListHorizontalSizingBehavior::Unconstrained)
                .size_full(),
            )
            .child(scrollbar(
                &self.diff_scroll.0.borrow().base_handle,
                &self.diff_bar,
                gpui::Axis::Vertical,
            ))
            .into_any_element()
    }
}

/// Changed lines with three lines of context around them.
fn diff(old: &str, new: &str) -> Vec<DiffLine> {
    let diff = TextDiff::from_lines(old, new);
    let mut lines = Vec::new();
    for (index, group) in diff.grouped_ops(3).iter().enumerate() {
        if index > 0 {
            lines.push(DiffLine {
                tag: None,
                old: None,
                new: None,
                text: "…".into(),
            });
        }
        for change in group
            .iter()
            .flat_map(|operation| diff.iter_changes(operation))
        {
            lines.push(DiffLine {
                tag: Some(change.tag()),
                old: change.old_index().map(|index| index + 1),
                new: change.new_index().map(|index| index + 1),
                text: change.value().trim_end_matches('\n').to_string().into(),
            });
        }
    }
    lines
}

impl Focusable for YamlView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for YamlView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.secret_hidden {
            return empty("The values in this Secret are hidden.")
                .flex_col()
                .gap_3()
                .child(
                    Button::new("reveal", "Reveal")
                        .icon(IconName::Eye)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.secret_hidden = false;
                            cx.notify();
                        })),
                )
                .into_any_element();
        }
        let can_edit = AppState::get(cx).capabilities.read(cx).edit;
        let changed = self.has_unsaved_changes(cx);
        let busy = self.working.is_some();
        let bar = div()
            .flex_none()
            .h(px(40.))
            .px_4()
            .flex()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(theme::border())
            .text_size(px(12.))
            .text_color(theme::muted());

        let (bar, body) = match &self.step {
            Step::Reviewing { diff, .. } => {
                let count = |tag| diff.iter().filter(|line| line.tag == Some(tag)).count();
                let summary = match (count(ChangeTag::Insert), count(ChangeTag::Delete)) {
                    (0, 0) => "The cluster accepts this, but it changes nothing.".to_string(),
                    (added, removed) => {
                        format!(
                            "The cluster accepts this change: {added} added, {removed} removed."
                        )
                    }
                };
                let bar = bar
                    .child(div().flex_1().child(summary))
                    .child(Button::new("back", "Keep editing").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.step = Step::Editing;
                            cx.notify();
                        },
                    )))
                    .child(
                        Button::new("apply", "Apply")
                            .primary()
                            .busy(busy)
                            .disabled(diff.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
                    );
                (bar, self.render_diff(diff.clone()))
            }
            Step::Editing => {
                let problems = self.editor.read(cx).diagnostics();
                let first = problems.first().map(|problem| problem.range.clone());
                let worst = problems.iter().map(|problem| problem.severity).min();
                let note = match problems.len() {
                    0 => None,
                    1 => Some("1 problem".to_string()),
                    count => Some(format!("{count} problems")),
                };
                let color = if worst == Some(Severity::Error) {
                    theme::error()
                } else {
                    theme::warning()
                };
                let bar = bar
                    .children(note.map(|note| {
                        div()
                            .id("problems")
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .cursor_pointer()
                            .text_color(color)
                            .hover(|this| this.underline())
                            .child(Icon::new(IconName::Warning).size(13.).color(color))
                            .child(note)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(range) = first.clone() {
                                    window.focus(&this.editor.focus_handle(cx), cx);
                                    this.editor.update(cx, |editor, cx| editor.go_to(range, cx));
                                }
                            }))
                    }))
                    .child(div().flex_1())
                    .when(!can_edit, |this| this.child("Read only"))
                    .when(can_edit && changed, |this| {
                        this.child("Not applied yet").child(
                            Button::new("revert", "Discard changes")
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| this.revert(cx))),
                        )
                    })
                    .when(can_edit, |this| {
                        this.child(
                            Button::new("review", "Review changes")
                                .primary()
                                .busy(busy)
                                .disabled(!changed)
                                .on_click(cx.listener(|this, _, _, cx| this.review(cx))),
                        )
                    });
                let editor = div().flex_1().min_h_0().child(self.editor.clone());
                (bar, editor.into_any_element())
            }
        };
        div()
            .key_context("YamlView")
            .on_action(cx.listener(|this, _: &Review, _, cx| this.review(cx)))
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .children(
                self.error
                    .as_ref()
                    .map(|error| banner(Tone::Error, error.message.clone())),
            )
            .children(self.latest.as_ref().map(|_| {
                banner(
                    Tone::Warning,
                    "This object changed in the cluster while you were editing.",
                )
                .child(
                    Button::new("take", "Discard mine")
                        .on_click(cx.listener(|this, _, _, cx| this.revert(cx))),
                )
                .child(
                    Button::new("compare", "Compare with mine")
                        .busy(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.compare_with_latest(cx))),
                )
            }))
            .child(body)
            .into_any_element()
    }
}
