use std::{rc::Rc, time::Duration};

use editor::{Editor, EditorEvent, Severity};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, IntoElement, ParentElement, Render, SharedString,
    Styled, Task, UniformListScrollHandle, Window, div, point, prelude::*, px,
};
use services_api::{ContextId, ErrorKind, Kind, ObjectRef, Request, Response, ServiceError, Tone};

use super::{
    object_view::ObjectView,
    review::{self, DiffLine},
    yaml_view::Review,
};
use crate::{
    assets::IconName,
    components::{Button, Icon, MenuItem, ScrollbarState, banner},
    overlays,
    schema::{Schema, SchemaAssist, structural_problems},
    shell,
    stores::AppState,
    theme,
    workspace::pane::Item,
};

pub fn bind_keys(cx: &mut App) {
    editor::bind(
        cx,
        Some("CreateView"),
        vec![("secondary-s", Box::new(Review))],
    );
}

/// Writes a new object. As with edits, the cluster checks it and shows what it would make
/// before anything is created.
pub struct CreateView {
    kind: Kind,
    /// The clusters that serve the kind, of those being looked at.
    contexts: Vec<ContextId>,
    context: ContextId,
    editor: Entity<Editor>,
    template: String,
    schema: Option<Rc<Schema>>,
    step: Step,
    error: Option<ServiceError>,
    diff_scroll: UniformListScrollHandle,
    diff_bar: ScrollbarState,
    check: Option<Task<()>>,
    working: Option<Task<()>>,
    _schema: Option<Task<()>>,
}

enum Step {
    Editing,
    Reviewing {
        manifest: String,
        created: ObjectRef,
        diff: Rc<Vec<DiffLine>>,
    },
}

pub fn key(kind: &Kind) -> String {
    format!("create:{}/{}", kind.id.group, kind.id.plural)
}

impl CreateView {
    pub fn new(
        kind: Kind,
        contexts: Vec<ContextId>,
        namespace: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let template = template(&kind, namespace.as_deref().unwrap_or("default"));
        let editor = cx.new(|cx| Editor::yaml(&template, window, cx));
        // The name is the first thing to change.
        if let Some(start) = template.find(PLACEHOLDER) {
            editor.update(cx, |editor, cx| {
                editor.go_to(start..start + PLACEHOLDER.len(), cx)
            });
        }
        cx.subscribe(&editor, |this, _, event, cx| {
            if *event == EditorEvent::Edited {
                this.step = Step::Editing;
                this.check_soon(cx);
                cx.notify();
            }
        })
        .detach();
        let context = contexts
            .first()
            .cloned()
            .unwrap_or_else(|| ContextId::from(""));
        let mut view = Self {
            kind,
            contexts,
            context: context.clone(),
            editor,
            template,
            schema: None,
            step: Step::Editing,
            error: None,
            diff_scroll: UniformListScrollHandle::new(),
            diff_bar: ScrollbarState::default(),
            check: None,
            working: None,
            _schema: None,
        };
        view.load_schema(cx);
        view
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
    pub fn error(&self) -> Option<SharedString> {
        self.error
            .as_ref()
            .map(|error| error.message.clone().into())
    }

    fn load_schema(&mut self, cx: &mut Context<Self>) {
        let request = AppState::get(cx).services.request(Request::Schema {
            context: self.context.clone(),
            kind: self.kind.id.clone(),
        });
        self.schema = None;
        self.editor.update(cx, |editor, _| {
            editor.set_assist(Rc::new(SchemaAssist(Rc::new(Schema::empty()))))
        });
        self._schema = Some(cx.spawn(async move |this, cx| {
            let schema = match request.await {
                Ok(Response::Schema(schema)) => Rc::new(Schema::new(schema)),
                Ok(_) => return,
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
        }));
        self.check_soon(cx);
    }

    fn choose_context(&mut self, context: ContextId, cx: &mut Context<Self>) {
        if self.context != context {
            self.context = context;
            self.step = Step::Editing;
            self.error = None;
            self.load_schema(cx);
            cx.notify();
        }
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

    fn review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.working.is_none() {
            let manifest = self.editor.read(cx).text();
            self.send(manifest, true, window, cx);
        }
    }

    /// Creates what was reviewed, which typing since then can't have changed.
    pub fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.working.is_none()
            && let Step::Reviewing { manifest, .. } = &self.step
        {
            let manifest = manifest.clone();
            self.send(manifest, false, window, cx);
        }
    }

    fn send(
        &mut self,
        manifest: String,
        dry_run: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        let request = AppState::get(cx).services.request(Request::Create {
            context: self.context.clone(),
            kind: self.kind.id.clone(),
            manifest: manifest.clone(),
            dry_run,
        });
        self.working = Some(cx.spawn_in(window, async move |this, cx| {
            let result = request.await;
            this.update_in(cx, |this, window, cx| {
                this.working = None;
                match result {
                    Ok(Response::Applied(detail)) if dry_run => {
                        let diff = review::line_diff("", &detail.manifest);
                        this.diff_scroll = UniformListScrollHandle::new();
                        this.step = Step::Reviewing {
                            manifest,
                            created: detail.row.object.clone(),
                            diff: Rc::new(diff),
                        };
                    }
                    Ok(Response::Applied(detail)) => {
                        this.created(detail.row.object.clone(), window, cx)
                    }
                    Ok(_) => {
                        let message = "The backend gave an unexpected answer";
                        this.error = Some(ServiceError::new(ErrorKind::Other, message));
                    }
                    Err(error) => {
                        this.step = Step::Editing;
                        this.error = Some(error);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Shows the new object in this tab's place.
    fn created(&mut self, object: ObjectRef, window: &mut Window, cx: &mut Context<Self>) {
        let title = format!("Created {}", object.name);
        let body = object.kind_name.to_string();
        AppState::get(cx)
            .notifications
            .clone()
            .update(cx, |notifications, cx| {
                notifications.push(Tone::Good, title, body, cx)
            });
        self.step = Step::Editing;
        let me = cx.entity_id();
        // Not while this view is being updated: replacing it reads every open tab.
        window.defer(cx, move |window, cx| {
            let view = cx.new(|cx| ObjectView::new(object, window, cx));
            shell::workspace(cx).update(cx, |workspace, cx| {
                workspace.replace(me, Rc::new(view), window, cx)
            });
        });
    }
}

const PLACEHOLDER: &str = "new-name";

/// A starting point: what every object needs, and the usual shape of common kinds.
fn template(kind: &Kind, namespace: &str) -> String {
    let mut text = format!(
        "apiVersion: {}\nkind: {}\nmetadata:\n  name: {PLACEHOLDER}\n",
        kind.id.api_version(),
        kind.name
    );
    if kind.namespaced {
        text += &format!("  namespace: {namespace}\n");
    }
    let body = match (&*kind.id.group, &*kind.id.plural) {
        ("", "configmaps") => "data:\n  key: value\n",
        // Written as text: the cluster encodes it into `data`.
        ("", "secrets") => "type: Opaque\nstringData:\n  key: value\n",
        ("apps", "deployments" | "statefulsets" | "daemonsets") => {
            let replicas = if &*kind.id.plural == "daemonsets" {
                ""
            } else {
                "  replicas: 1\n"
            };
            return text
                + "spec:\n"
                + replicas
                + &format!(
                    "  selector:\n    matchLabels:\n      app: {PLACEHOLDER}\n  template:\n    metadata:\n      labels:\n        app: {PLACEHOLDER}\n    spec:\n      containers:\n        - name: app\n          image: nginx:latest\n"
                );
        }
        ("", "pods") => "spec:\n  containers:\n    - name: app\n      image: nginx:latest\n",
        ("batch", "jobs") => {
            "spec:\n  template:\n    spec:\n      restartPolicy: Never\n      containers:\n        - name: job\n          image: busybox:latest\n          command: [\"echo\", \"done\"]\n"
        }
        ("batch", "cronjobs") => {
            "spec:\n  schedule: \"0 * * * *\"\n  jobTemplate:\n    spec:\n      template:\n        spec:\n          restartPolicy: Never\n          containers:\n            - name: job\n              image: busybox:latest\n"
        }
        ("", "services") => {
            "spec:\n  selector:\n    app: app\n  ports:\n    - port: 80\n      targetPort: 8080\n"
        }
        _ => "",
    };
    text + body
}

impl Item for CreateView {
    fn title(&self, _: &App) -> SharedString {
        format!("New {}", self.kind.name).into()
    }

    fn tooltip(&self, cx: &App) -> SharedString {
        let label = AppState::get(cx).contexts.read(cx).label(&self.context, cx);
        format!("New {} on {label}", self.kind.name).into()
    }

    fn key(&self, _: &App) -> String {
        key(&self.kind)
    }

    fn has_unsaved_changes(&self, cx: &App) -> bool {
        self.editor.read(cx).text() != self.template
    }
}

impl Focusable for CreateView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for CreateView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.working.is_some();
        let contexts = AppState::get(cx).contexts.read(cx);
        let label = contexts.label(&self.context, cx);
        let choices: Vec<(ContextId, SharedString)> = self
            .contexts
            .iter()
            .map(|context| (context.clone(), contexts.label(context, cx).into()))
            .collect();
        let view = cx.entity().downgrade();
        // Where it goes, which only needs choosing when more than one cluster is in view.
        let place = div()
            .id("create-context")
            .flex_none()
            .h(px(26.))
            .px_2()
            .flex()
            .items_center()
            .gap_1p5()
            .rounded_md()
            .border_1()
            .border_color(theme::border())
            .bg(theme::panel())
            .text_color(theme::text())
            .child(Icon::new(IconName::Cluster).size(12.).color(theme::faint()))
            .child(SharedString::from(label.to_string()))
            .when(choices.len() > 1, |this| {
                let current = self.context.clone();
                this.cursor_pointer()
                    .hover(|this| this.border_color(theme::faint()))
                    .child(
                        Icon::new(IconName::ChevronDown)
                            .size(12.)
                            .color(theme::faint()),
                    )
                    .on_click(move |event, window, cx| {
                        let items = choices
                            .iter()
                            .map(|(context, label)| {
                                let (view, context2) = (view.clone(), context.clone());
                                MenuItem::plain(label.clone(), move |_, cx| {
                                    view.update(cx, |view, cx| {
                                        view.choose_context(context2.clone(), cx)
                                    })
                                    .ok();
                                })
                                .checked(*context == current)
                            })
                            .collect();
                        let position = event.position() + point(px(0.), px(12.));
                        overlays::show_menu(items, position, window, cx);
                    })
            });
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
            Step::Reviewing { created, diff, .. } => {
                let place = match &*created.namespace {
                    "" => label.to_string(),
                    namespace => format!("{namespace} on {label}"),
                };
                let summary = format!(
                    "The cluster accepts this: it would create {} {} in {place}.",
                    created.kind_name, created.name
                );
                let bar = bar
                    .child(div().flex_1().min_w_0().truncate().child(summary))
                    .child(Button::new("back", "Keep editing").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.step = Step::Editing;
                            cx.notify();
                        },
                    )))
                    .child(
                        Button::new("create", "Create")
                            .primary()
                            .busy(busy)
                            .on_click(cx.listener(|this, _, window, cx| this.create(window, cx))),
                    );
                let diff = review::render_diff(diff.clone(), &self.diff_scroll, &self.diff_bar);
                (bar, diff)
            }
            Step::Editing => {
                let problems = self.editor.read(cx).diagnostics();
                let errors = problems
                    .iter()
                    .filter(|problem| problem.severity == Severity::Error)
                    .count();
                let note = match problems.len() {
                    0 => None,
                    1 => Some("1 problem".to_string()),
                    count => Some(format!("{count} problems")),
                };
                let color = if errors > 0 {
                    theme::error()
                } else {
                    theme::warning()
                };
                let bar = bar
                    .child(place)
                    .children(note.map(|note| {
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_color(color)
                            .child(Icon::new(IconName::Warning).size(13.).color(color))
                            .child(note)
                    }))
                    .child(div().flex_1())
                    .child(
                        Button::new("review", "Review")
                            .primary()
                            .busy(busy)
                            .tooltip("See what the cluster would create")
                            .on_click(cx.listener(|this, _, window, cx| this.review(window, cx))),
                    );
                let editor = div()
                    .flex_1()
                    .min_h_0()
                    .child(self.editor.clone())
                    .into_any_element();
                (bar, editor)
            }
        };
        div()
            .key_context("CreateView")
            .on_action(cx.listener(|this, _: &Review, window, cx| this.review(window, cx)))
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .children(
                self.error
                    .as_ref()
                    .map(|error| banner(Tone::Error, error.message.clone())),
            )
            .child(body)
    }
}

/// Opens a tab for writing a new object of `kind`, in one of `contexts`, beside `list` when
/// there is one.
pub fn open(
    kind: Kind,
    contexts: Vec<ContextId>,
    namespace: Option<String>,
    list: Option<gpui::EntityId>,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let key = key(&kind);
        let build = move |window: &mut Window, cx: &mut App| {
            cx.new(|cx| CreateView::new(kind, contexts, namespace, window, cx))
        };
        shell::workspace(cx).update(cx, |workspace, cx| match list {
            Some(list) => workspace.open_beside(list, &key, window, cx, build),
            None => workspace.open(&key, window, cx, build),
        });
    });
}

#[doc(hidden)]
pub fn kinds_to_create(list_is_workloads: bool, cx: &App) -> Vec<Kind> {
    let kinds = shell::kinds(cx);
    if !list_is_workloads {
        return kinds;
    }
    let workloads = [
        ("apps", "deployments"),
        ("apps", "statefulsets"),
        ("apps", "daemonsets"),
        ("batch", "jobs"),
        ("batch", "cronjobs"),
        ("", "pods"),
    ];
    workloads
        .iter()
        .filter_map(|(group, plural)| {
            kinds
                .iter()
                .find(|kind| &*kind.id.group == *group && &*kind.id.plural == *plural)
                .cloned()
        })
        .collect()
}

/// The clusters in view that serve `kind`.
pub fn contexts_serving(kind: &Kind, cx: &App) -> Vec<ContextId> {
    let contexts = AppState::get(cx).contexts.read(cx);
    contexts
        .selected(cx)
        .into_iter()
        .filter(|context| {
            contexts.kinds(context).iter().any(|served| {
                served.id.group == kind.id.group && served.id.plural == kind.id.plural
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use services_api::KindId;
    use std::sync::Arc;

    #[test]
    fn templates_name_the_kind_and_place() {
        let kind = |group, version, plural, name, namespaced| Kind {
            id: KindId::new(group, version, plural),
            name: Arc::from(name),
            namespaced,
            custom: false,
        };
        let secret = template(&kind("", "v1", "secrets", "Secret", true), "shop");
        assert!(secret.starts_with(
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: new-name\n  namespace: shop\n"
        ));
        assert!(secret.contains("stringData:"));
        let node = template(&kind("", "v1", "nodes", "Node", false), "shop");
        assert!(!node.contains("namespace"));
        let deployment = template(
            &kind("apps", "v1", "deployments", "Deployment", true),
            "default",
        );
        assert!(deployment.starts_with("apiVersion: apps/v1\n"));
        assert!(deployment.contains("replicas: 1"));
    }
}
