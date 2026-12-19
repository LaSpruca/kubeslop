use std::{rc::Rc, sync::Arc};

use gpui::{
    App, Context, Entity, FocusHandle, Focusable, IntoElement, ParentElement, Render, Styled, Task,
    UniformListScrollHandle, Window, div, prelude::*, px,
};
use services_api::{ErrorKind, ObjectDetail, ObjectRef, Response, ServiceError, Tone};

use super::{
    keys_editor::KeysEditor,
    review::{self, DiffLine},
    yaml_view::Review,
};
use crate::{
    assets::IconName,
    components::{Button, ScrollbarState, banner, empty},
    config_data::{self, DataEntry, DataValue, size_text},
    stores::AppState,
    theme,
};

pub fn bind_keys(cx: &mut App) {
    editor::bind(
        cx,
        Some("DataView"),
        vec![("secondary-s", Box::new(Review))],
    );
}

/// Edits the keys of a ConfigMap or Secret one at a time, as plain text. Secret values are
/// decoded for editing and encoded again when saved. Like the YAML editor, nothing reaches the
/// cluster before it has checked the change and the user has seen what it would do.
pub struct DataView {
    object: ObjectRef,
    secret: bool,
    /// The manifest the edit started from, which saving rewrites.
    base_manifest: String,
    base_version: String,
    base: Vec<DataEntry>,
    /// Newer than the base, when the object changed under unsaved edits.
    latest: Option<Arc<ObjectDetail>>,
    keys: Entity<KeysEditor>,
    hidden: bool,
    /// Why the manifest's keys couldn't be read, such as a value that isn't base64.
    unreadable: Option<String>,
    step: Step,
    error: Option<ServiceError>,
    diff_scroll: UniformListScrollHandle,
    diff_bar: ScrollbarState,
    working: Option<Task<()>>,
}

enum Step {
    Editing,
    Reviewing {
        manifest: String,
        diff: Rc<Vec<DiffLine>>,
    },
}

impl DataView {
    pub fn new(detail: Arc<ObjectDetail>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let object = detail.row.object.clone();
        let secret = object.kind.is("", "secrets");
        let can_edit = AppState::get(cx).capabilities.read(cx).edit;
        let (base, unreadable) = match config_data::read(&detail.manifest, secret) {
            Ok(base) => (base, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        let kind_name = object.kind_name.to_string();
        let keys = cx.new(|cx| {
            KeysEditor::new(
                kind_name,
                base.clone(),
                base.clone(),
                true,
                can_edit,
                window,
                cx,
            )
        });
        cx.observe(&keys, |_, _, cx| cx.notify()).detach();
        Self {
            secret,
            hidden: secret,
            object,
            base_manifest: detail.manifest.clone(),
            base_version: detail.resource_version.clone(),
            base,
            latest: None,
            keys,
            unreadable,
            step: Step::Editing,
            error: None,
            diff_scroll: UniformListScrollHandle::new(),
            diff_bar: ScrollbarState::default(),
            working: None,
        }
    }

    #[cfg(test)]
    pub fn reveal(&mut self, cx: &mut Context<Self>) {
        self.hidden = false;
        cx.notify();
    }

    #[doc(hidden)]
    pub fn keys(&self) -> &Entity<KeysEditor> {
        &self.keys
    }

    /// Shows `key` and returns the editor for its value, if it is text.
    pub fn select_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<editor::Editor>> {
        self.keys
            .update(cx, |keys, cx| keys.select_key(key, window, cx))
    }

    #[cfg(test)]
    pub fn is_reviewing(&self) -> bool {
        matches!(self.step, Step::Reviewing { .. })
    }

    #[cfg(test)]
    pub fn language_of(&self, key: &str, cx: &App) -> Option<editor::Language> {
        self.keys.read(cx).language_of(key)
    }

    #[cfg(test)]
    pub fn shown_keys(&self, cx: &App) -> Vec<String> {
        self.keys.read(cx).shown_keys()
    }

    pub fn has_unsaved_changes(&self, cx: &App) -> bool {
        self.keys.read(cx).differs_from(&self.base, cx)
    }

    /// The object changed in the cluster. Edits in progress are never touched.
    pub fn update(&mut self, detail: Arc<ObjectDetail>, cx: &mut Context<Self>) {
        if detail.manifest == self.base_manifest {
            self.base_version = detail.resource_version.clone();
            self.latest = None;
        } else if self.has_unsaved_changes(cx) || matches!(self.step, Step::Reviewing { .. }) {
            self.latest = Some(detail);
        } else {
            self.rebase(&detail);
            self.reload(true, cx);
        }
        cx.notify();
    }

    fn rebase(&mut self, detail: &ObjectDetail) {
        self.base_manifest = detail.manifest.clone();
        self.base_version = detail.resource_version.clone();
        self.latest = None;
        match config_data::read(&detail.manifest, self.secret) {
            Ok(base) => {
                self.base = base;
                self.unreadable = None;
            }
            Err(error) => {
                self.base = Vec::new();
                self.unreadable = Some(error);
            }
        }
    }

    /// Shows the base again.
    fn reload(&mut self, keep_choices: bool, cx: &mut Context<Self>) {
        let base = self.base.clone();
        self.keys.update(cx, |keys, cx| {
            keys.set_base(base.clone(), cx);
            keys.load(base, keep_choices, cx);
        });
    }

    fn current(&self, cx: &App) -> Vec<DataEntry> {
        self.keys.read(cx).current(cx)
    }

    fn revert(&mut self, cx: &mut Context<Self>) {
        if let Some(latest) = self.latest.take() {
            self.rebase(&latest);
        }
        self.error = None;
        self.step = Step::Editing;
        // Editors are made again from the base, which also forgets their history.
        self.reload(false, cx);
    }

    /// Measures the edit against the object as it is now.
    fn compare_with_latest(&mut self, cx: &mut Context<Self>) {
        if let Some(latest) = self.latest.take() {
            self.rebase(&latest);
            let base = self.base.clone();
            self.keys.update(cx, |keys, cx| keys.set_base(base, cx));
        }
        self.review(cx);
    }

    fn review(&mut self, cx: &mut Context<Self>) {
        if self.working.is_some()
            || !self.has_unsaved_changes(cx)
            || !self.keys.read(cx).key_problems().is_empty()
        {
            return;
        }
        match config_data::write(&self.base_manifest, self.secret, &self.current(cx)) {
            Ok(manifest) => self.send(manifest, true, cx),
            Err(error) => self.error = Some(ServiceError::new(ErrorKind::Invalid, error)),
        }
        cx.notify();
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
        let base = self.base_manifest.clone();
        let resource_version = self.base_version.clone();
        let sent = manifest.clone();
        let current = self.current(cx);
        self.working = Some(cx.spawn(async move |this, cx| {
            let (result, latest) =
                review::apply(services, object, sent, base, resource_version, dry_run).await;
            this.update(cx, |this, cx| {
                this.working = None;
                this.finish(result, latest, manifest, current, dry_run, cx);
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
        sent: Vec<DataEntry>,
        dry_run: bool,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(Response::Applied(detail)) if dry_run => {
                // The server's answer rather than the keys as typed.
                let after = config_data::read(&detail.manifest, self.secret).unwrap_or(sent);
                let diff = Rc::new(data_diff(&self.base, &after));
                self.diff_scroll = UniformListScrollHandle::new();
                self.step = Step::Reviewing { manifest, diff };
            }
            Ok(Response::Applied(detail)) => {
                self.step = Step::Editing;
                // Typing while it was being saved stays as a new edit.
                let untouched = self.current(cx) == sent;
                self.rebase(&detail);
                if untouched {
                    self.reload(true, cx);
                } else {
                    let base = self.base.clone();
                    self.keys.update(cx, |keys, cx| keys.set_base(base, cx));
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
}

/// What changed, key by key, in the values as they read rather than as they are stored.
fn data_diff(before: &[DataEntry], after: &[DataEntry]) -> Vec<DiffLine> {
    let find = |entries: &[DataEntry], key: &str| {
        entries
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.value.clone())
    };
    let mut keys: Vec<&str> = before.iter().map(|entry| entry.key.as_str()).collect();
    for entry in after {
        if !keys.contains(&entry.key.as_str()) {
            keys.push(&entry.key);
        }
    }
    let shown = |value: &DataValue| match value {
        DataValue::Text(text) => text.clone(),
        DataValue::Binary { size, .. } => format!("(binary, {})\n", size_text(*size)),
    };
    let mut lines = Vec::new();
    for key in keys {
        let (old, new) = (find(before, key), find(after, key));
        let what = match (&old, &new) {
            (Some(old), Some(new)) if old == new => continue,
            (Some(_), Some(_)) => "changed",
            (None, _) => "added",
            (_, None) => "removed",
        };
        lines.push(DiffLine::heading(format!("{key} · {what}")));
        let text = |value: &Option<DataValue>| value.as_ref().map(shown).unwrap_or_default();
        lines.extend(review::line_diff(&text(&old), &text(&new)));
    }
    lines
}

impl Focusable for DataView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.keys.focus_handle(cx)
    }
}

impl Render for DataView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.secret && self.hidden {
            return empty("The values in this Secret are hidden.")
                .flex_col()
                .gap_3()
                .child(
                    Button::new("reveal", "Reveal")
                        .icon(IconName::Eye)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.hidden = false;
                            window.focus(&this.keys.focus_handle(cx), cx);
                            cx.notify();
                        })),
                )
                .into_any_element();
        }
        if let Some(error) = &self.unreadable {
            return empty(format!("The keys can't be shown as text. {error}")).into_any_element();
        }
        let can_edit = AppState::get(cx).capabilities.read(cx).edit;
        let changed = self.has_unsaved_changes(cx);
        let blocked = !self.keys.read(cx).key_problems().is_empty();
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
                let bar = bar
                    .child(div().flex_1().child(review::summary(diff)))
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
                let diff = review::render_diff(diff.clone(), &self.diff_scroll, &self.diff_bar);
                (bar, diff)
            }
            Step::Editing => {
                let count = match self.keys.read(cx).len() {
                    1 => "1 key".to_string(),
                    count => format!("{count} keys"),
                };
                let bar = bar
                    .child(count)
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
                                .disabled(!changed || blocked)
                                .tooltip(if blocked {
                                    "Fix the names of keys first"
                                } else {
                                    "See what the cluster would change"
                                })
                                .on_click(cx.listener(|this, _, _, cx| this.review(cx))),
                        )
                    });
                let body = div()
                    .flex_1()
                    .min_h_0()
                    .child(self.keys.clone())
                    .into_any_element();
                (bar, body)
            }
        };
        div()
            .key_context("DataView")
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

#[cfg(test)]
mod tests {
    use super::*;

    fn text(key: &str, value: &str) -> DataEntry {
        DataEntry {
            key: key.into(),
            value: DataValue::Text(value.into()),
        }
    }

    #[test]
    fn diffs_key_by_key() {
        let before = [text("a", "1\n2\n"), text("b", "same"), text("c", "gone\n")];
        let after = [text("a", "1\n3\n"), text("b", "same"), text("d", "new\n")];
        let lines: Vec<String> = data_diff(&before, &after)
            .iter()
            .map(|line| format!("{:?} {}", line.kind, line.text))
            .collect();
        assert_eq!(
            lines,
            [
                "Heading a · changed",
                "Same 1",
                "Removed 2",
                "Added 3",
                "Heading c · removed",
                "Removed gone",
                "Heading d · added",
                "Added new",
            ]
        );
    }
}
