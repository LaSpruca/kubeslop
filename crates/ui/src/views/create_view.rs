use std::{cell::Cell, rc::Rc, time::Duration};

use editor::{Assist, Completion, Diagnostic, Editor, EditorEvent, Hover, Severity};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, IntoElement, ParentElement, Render, SharedString,
    Styled, Task, UniformListScrollHandle, Window, div, point, prelude::*, px,
};
use services_api::{ContextId, ErrorKind, Kind, ObjectRef, Request, Response, ServiceError, Tone};

use super::{
    keys_editor::KeysEditor,
    labels_input::LabelsInput,
    object_view::ObjectView,
    review::{self, DiffLine},
    yaml_view::Review,
};
use crate::{
    assets::IconName,
    components::{
        Button, Icon, MenuItem, ScrollbarState, banner, checkbox, page_header, page_tab, page_tabs,
        tooltip,
    },
    config_data::{ConfigForm, DataEntry, DataValue, SECRET_TYPES},
    overlays,
    schema::{KnownValues, Schema, SchemaAssist, Step as PathStep, structural_problems, value_at},
    shell,
    stores::{
        AppState,
        contexts::Selected,
        resources::{ListKey, ResourceList},
    },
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
    /// What the new object starts as, read as data, for telling whether anything was written.
    template: Option<serde_json::Value>,
    /// Whether the YAML was more than the template, as of a version of the editor's text. Tabs
    /// ask on every redraw, and reading the YAML each time would be slow for a long manifest.
    yaml_unsaved: Cell<Option<(usize, bool)>>,
    schema: Option<Rc<Schema>>,
    step: Step,
    error: Option<ServiceError>,
    diff_scroll: UniformListScrollHandle,
    diff_bar: ScrollbarState,
    check: Option<Task<()>>,
    working: Option<Task<()>>,
    _schema: Option<Task<()>>,
    /// ConfigMaps and Secrets can also be written in a form.
    form: Option<Form>,
    /// Every namespace in the clusters in view, for suggesting and checking the one written.
    namespaces: Entity<ResourceList>,
    mode: Mode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Form,
    Yaml,
}

/// The common properties of a ConfigMap or Secret, and its keys, edited as the Data tab edits
/// those of an existing one.
struct Form {
    secret: bool,
    name: Entity<Editor>,
    namespace: Entity<Editor>,
    labels: Entity<LabelsInput>,
    secret_type: String,
    immutable: bool,
    keys: Entity<KeysEditor>,
    /// The manifest the form was last read from, so fields it doesn't show survive.
    rest: serde_json::Value,
    /// Every namespace in the clusters in view, for suggesting and checking the one typed.
    namespaces: Entity<ResourceList>,
}

/// Labels as `ConfigForm` writes them, one per chip.
fn split_labels(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_string)
        .collect()
}

/// Suggests the namespaces of the cluster an object is being written for.
struct NamespaceAssist {
    namespaces: Entity<ResourceList>,
    context: ContextId,
}

/// Says so when `context` has no namespace `name`, once its namespaces are known.
fn missing_namespace(
    list: &Entity<ResourceList>,
    context: &ContextId,
    cluster: &str,
    name: &str,
    cx: &App,
) -> Option<String> {
    let known = namespaces_in(list, context, cx);
    let loading = list.read(cx).is_loading();
    (!loading && !known.is_empty() && !known.iter().any(|known| known == name))
        .then(|| format!("{cluster} has no namespace {name}. Pick one it has, or create it first."))
}

/// The namespaces `context` has, as far as is known yet.
fn namespaces_in(list: &Entity<ResourceList>, context: &ContextId, cx: &App) -> Vec<String> {
    let mut names: Vec<String> = list
        .read(cx)
        .entries()
        .into_iter()
        .filter(|entry| entry.row.object.context == *context)
        .map(|entry| entry.row.object.name.to_string())
        .collect();
    names.sort();
    names.dedup();
    names
}

impl Assist for NamespaceAssist {
    /// Typing narrows the list. Asking for it, by opening the field or pressing Down, shows
    /// every namespace when the field already holds one, so it can be swapped for another.
    fn completions(
        &self,
        text: &ropey::Rope,
        _: usize,
        explicit: bool,
        cx: &mut App,
    ) -> Task<Vec<Completion>> {
        let known = KnownValues {
            values: namespaces_in(&self.namespaces, &self.context, cx),
            detail: "namespace",
        };
        let typed = text.to_string();
        Task::ready(known.complete(typed.trim(), 0..text.len_bytes(), "", explicit))
    }

    fn hover(&self, _: &ropey::Rope, _: usize, _: &mut App) -> Option<Hover> {
        None
    }
}

impl Form {
    fn new(
        kind_name: &str,
        secret: bool,
        read: ConfigForm,
        context: &ContextId,
        namespaces: Entity<ResourceList>,
        window: &mut Window,
        cx: &mut Context<CreateView>,
    ) -> Self {
        let field =
            |placeholder: &str, text: &str, window: &mut Window, cx: &mut Context<CreateView>| {
                let field = editor::text_field(placeholder, window, cx);
                field.update(cx, |field, cx| field.set_text(text, cx));
                cx.subscribe(&field, |this, _, event, cx| {
                    if *event == EditorEvent::Edited {
                        this.step = Step::Editing;
                        cx.notify();
                    }
                })
                .detach();
                field
            };
        let name = field("Name", &read.name, window, cx);
        // The name is the first thing to change.
        name.update(cx, |name, cx| name.go_to(0..read.name.len(), cx));
        let namespace = field("Namespace", &read.namespace, window, cx);
        let labels = cx.new(|cx| LabelsInput::new(split_labels(&read.labels), window, cx));
        cx.observe(&labels, |this, _, cx| {
            this.step = Step::Editing;
            cx.notify();
        })
        .detach();
        let entries = read.entries.clone();
        let keys = cx.new(|cx| {
            KeysEditor::new(
                kind_name.to_string(),
                entries,
                Vec::new(),
                false,
                true,
                window,
                cx,
            )
        });
        cx.observe(&keys, |this, _, cx| {
            this.step = Step::Editing;
            cx.notify();
        })
        .detach();
        Self {
            secret,
            name,
            namespace,
            labels,
            secret_type: read.secret_type,
            immutable: read.immutable,
            keys,
            rest: read.rest,
            namespaces,
        }
        .with_namespace_suggestions(context, cx)
    }

    /// Points the namespace field's suggestions at `context`.
    fn with_namespace_suggestions(self, context: &ContextId, cx: &mut App) -> Self {
        let assist = Rc::new(NamespaceAssist {
            namespaces: self.namespaces.clone(),
            context: context.clone(),
        });
        self.namespace.update(cx, |field, _| {
            field.set_assist(assist);
            field.set_suggest_on_focus(true);
        });
        self
    }

    /// Why the namespace typed won't do, once the cluster's namespaces are known.
    fn namespace_problem(&self, context: &ContextId, cluster: &str, cx: &App) -> Option<String> {
        let typed = self.namespace.read(cx).text();
        let typed = typed.trim();
        if typed.is_empty() {
            return Some("Say which namespace it goes in".into());
        }
        missing_namespace(&self.namespaces, context, cluster, typed, cx)
    }

    fn read(&self, cx: &App) -> ConfigForm {
        ConfigForm {
            name: self.name.read(cx).text(),
            namespace: self.namespace.read(cx).text(),
            labels: self.labels.read(cx).labels(cx).join(", "),
            secret_type: self.secret_type.clone(),
            immutable: self.immutable,
            entries: self.keys.read(cx).current(cx),
            rest: self.rest.clone(),
        }
    }

    fn load(&mut self, read: ConfigForm, cx: &mut App) {
        self.labels.update(cx, |labels, cx| {
            labels.set_labels(split_labels(&read.labels), cx)
        });
        for (field, text) in [(&self.name, &read.name), (&self.namespace, &read.namespace)] {
            field.update(cx, |field, cx| {
                if field.text() != *text {
                    field.set_text(text, cx)
                }
            });
        }
        self.secret_type = read.secret_type;
        self.immutable = read.immutable;
        self.rest = read.rest;
        self.keys
            .update(cx, |keys, cx| keys.load(read.entries, true, cx));
    }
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
        let secret = kind.id.group.is_empty() && &*kind.id.plural == "secrets";
        let config = secret || (kind.id.group.is_empty() && &*kind.id.plural == "configmaps");
        let namespaces = AppState::get(cx)
            .resources
            .clone()
            .update(cx, |resources, cx| {
                resources.list(&ListKey::kind("", "namespaces"), cx)
            });
        // The header names the cluster, which can be renamed.
        let contexts_store = AppState::get(cx).contexts.clone();
        cx.observe(&contexts_store, |_, _, cx| cx.notify()).detach();
        // Once they arrive, the namespace written can be checked.
        cx.observe(&namespaces, |this, _, cx| {
            this.check_soon(cx);
            cx.notify();
        })
        .detach();
        let form = config
            .then(|| ConfigForm::read(&template, secret).ok())
            .flatten()
            .map(|read| {
                let first = contexts
                    .first()
                    .cloned()
                    .unwrap_or_else(|| ContextId::from(""));
                Form::new(
                    &kind.name,
                    secret,
                    read,
                    &first,
                    namespaces.clone(),
                    window,
                    cx,
                )
            });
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
            template: read_yaml(&template),
            yaml_unsaved: Cell::new(None),
            schema: None,
            step: Step::Editing,
            error: None,
            diff_scroll: UniformListScrollHandle::new(),
            diff_bar: ScrollbarState::default(),
            check: None,
            working: None,
            _schema: None,
            namespaces,
            mode: if form.is_some() {
                Mode::Form
            } else {
                Mode::Yaml
            },
            form,
        };
        view.load_schema(cx);
        view
    }

    #[doc(hidden)]
    pub fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    #[cfg(test)]
    pub fn mode(&self) -> Mode {
        self.mode
    }

    #[cfg(test)]
    pub fn namespace_suggestions(&self, cx: &App) -> Vec<SharedString> {
        let form = self.form.as_ref();
        form.map(|form| form.namespace.read(cx).suggestions())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn namespace_text(&self, cx: &App) -> Option<String> {
        Some(self.form.as_ref()?.namespace.read(cx).text())
    }

    #[cfg(test)]
    pub fn keys(&self) -> Option<Entity<KeysEditor>> {
        self.form.as_ref().map(|form| form.keys.clone())
    }

    /// What would be sent: the YAML as written, or what the form makes of its fields.
    fn manifest(&self, cx: &App) -> Result<String, String> {
        match (&self.form, self.mode) {
            (Some(form), Mode::Form) => {
                form.read(cx)
                    .write(&self.kind.id.api_version(), &self.kind.name, form.secret)
            }
            _ => Ok(self.editor.read(cx).text()),
        }
    }

    /// Moves between the form and the YAML, carrying everything across.
    pub fn switch_mode(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        if mode == self.mode || self.form.is_none() {
            return;
        }
        let invalid = |message: String| Some(ServiceError::new(ErrorKind::Invalid, message));
        match mode {
            Mode::Yaml => match self.manifest(cx) {
                Ok(manifest) => {
                    self.editor
                        .update(cx, |editor, cx| editor.set_text(&manifest, cx));
                    window.focus(&self.editor.focus_handle(cx), cx);
                }
                Err(error) => return self.error = invalid(error),
            },
            Mode::Form => {
                let secret = self.form.as_ref().is_some_and(|form| form.secret);
                match ConfigForm::read(&self.editor.read(cx).text(), secret) {
                    Ok(read) => {
                        if let Some(form) = &mut self.form {
                            form.load(read, cx);
                            window.focus(&form.name.focus_handle(cx), cx);
                        }
                    }
                    Err(error) => {
                        let message = format!("The YAML can't be shown as a form yet: {error}");
                        return self.error = invalid(message);
                    }
                }
            }
        }
        self.mode = mode;
        self.error = None;
        self.step = Step::Editing;
        cx.notify();
    }

    /// Sets the type of a new Secret, and adds the keys that type expects.
    fn choose_secret_type(&mut self, secret_type: &str, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else {
            return;
        };
        form.secret_type = secret_type.to_string();
        let expected = SECRET_TYPES
            .iter()
            .find(|(name, _)| *name == secret_type)
            .map_or(&[][..], |(_, keys)| *keys);
        form.keys.update(cx, |keys, cx| {
            let mut entries = keys.current(cx);
            let missing: Vec<_> = expected
                .iter()
                .filter(|key| !entries.iter().any(|entry| entry.key == **key))
                .collect();
            if missing.is_empty() {
                return;
            }
            // The template's example key gives way to the real ones.
            entries.retain(|entry| {
                entry.key != "key" || entry.value != DataValue::Text("value".into())
            });
            entries.extend(missing.into_iter().map(|key| DataEntry {
                key: key.to_string(),
                value: DataValue::Text(String::new()),
            }));
            keys.load(entries, true, cx);
        });
        self.step = Step::Editing;
        cx.notify();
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
        let assist = self.assist(Rc::new(Schema::empty()));
        self.editor
            .update(cx, |editor, _| editor.set_assist(Rc::new(assist)));
        self._schema = Some(cx.spawn(async move |this, cx| {
            let schema = match request.await {
                Ok(Response::Schema(schema)) => Rc::new(Schema::new(schema)),
                Ok(_) => return,
                Err(error) => return log::warn!("no schema: {error}"),
            };
            this.update(cx, |this, cx| {
                this.schema = Some(schema.clone());
                let assist = this.assist(schema);
                this.editor
                    .update(cx, |editor, _| editor.set_assist(Rc::new(assist)));
                this.check_soon(cx);
            })
            .ok();
        }));
        self.check_soon(cx);
    }

    /// Completion from the schema, with the cluster's namespaces for `metadata.namespace`.
    fn assist(&self, schema: Rc<Schema>) -> SchemaAssist {
        let assist = SchemaAssist::new(schema);
        if !self.kind.namespaced {
            return assist;
        }
        let (list, context) = (self.namespaces.clone(), self.context.clone());
        assist.with_values(move |path, cx| {
            (path == namespace_path().as_slice()).then(|| KnownValues {
                values: namespaces_in(&list, &context, cx),
                detail: "namespace",
            })
        })
    }

    fn choose_context(&mut self, context: ContextId, cx: &mut Context<Self>) {
        if self.context != context {
            self.context = context;
            if let Some(form) = self.form.take() {
                self.form = Some(form.with_namespace_suggestions(&self.context, cx));
            }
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
                let mut problems = match &this.schema {
                    Some(schema) => schema.diagnostics(&text),
                    None => structural_problems(&text),
                };
                // The same warning as the form's, on the namespace written.
                if this.kind.namespaced
                    && let Some((range, name)) = value_at(&text, &namespace_path())
                    && !name.is_empty()
                {
                    let cluster = AppState::get(cx).contexts.read(cx).label(&this.context, cx);
                    let missing =
                        missing_namespace(&this.namespaces, &this.context, &cluster, &name, cx);
                    if let Some(message) = missing {
                        problems.push(Diagnostic {
                            range,
                            severity: Severity::Warning,
                            message: message.into(),
                        });
                        problems.sort_by_key(|problem| problem.range.start);
                    }
                }
                this.editor
                    .update(cx, |editor, cx| editor.set_diagnostics(problems, cx));
                cx.notify();
            })
            .ok();
        }));
    }

    fn review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.working.is_some() {
            return;
        }
        if let (Some(form), Mode::Form) = (&self.form, self.mode)
            && let Some((_, problem)) = form.keys.read(cx).key_problems().first()
        {
            self.error = Some(ServiceError::new(ErrorKind::Invalid, problem.to_string()));
            return cx.notify();
        }
        match self.manifest(cx) {
            Ok(manifest) => self.send(manifest, true, window, cx),
            Err(error) => {
                self.error = Some(ServiceError::new(ErrorKind::Invalid, error));
                cx.notify();
            }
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

/// Where a manifest says which namespace it goes in.
fn namespace_path() -> [PathStep; 2] {
    [
        PathStep::Key("metadata".into()),
        PathStep::Key("namespace".into()),
    ]
}

/// A starting point: what every object needs, and the usual shape of common kinds.
fn read_yaml(text: &str) -> Option<serde_json::Value> {
    serde_yaml::from_str(text).ok()
}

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
        // Compared as data, since the form writes the same thing in its own way.
        if self.form.is_some() && self.mode == Mode::Form {
            return match self.manifest(cx) {
                Ok(manifest) => read_yaml(&manifest) != self.template,
                Err(_) => true,
            };
        }
        let editor = self.editor.read(cx);
        let version = editor.buffer().version();
        if let Some((seen, unsaved)) = self.yaml_unsaved.get()
            && seen == version
        {
            return unsaved;
        }
        let unsaved = read_yaml(&editor.text()) != self.template;
        self.yaml_unsaved.set(Some((version, unsaved)));
        unsaved
    }
}

impl Focusable for CreateView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match (&self.form, self.mode) {
            (Some(form), Mode::Form) => form.name.focus_handle(cx),
            _ => self.editor.focus_handle(cx),
        }
    }
}

impl Render for CreateView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.working.is_some();
        let label = AppState::get(cx).contexts.read(cx).label(&self.context, cx);
        // Laid out as every object's page is: a header with its actions, then tabs.
        let actions: Vec<Button> = match &self.step {
            Step::Reviewing { .. } => vec![
                Button::new("back", "Keep editing").on_click(cx.listener(|this, _, _, cx| {
                    this.step = Step::Editing;
                    cx.notify();
                })),
                Button::new("create", "Create")
                    .primary()
                    .busy(busy)
                    .on_click(cx.listener(|this, _, window, cx| this.create(window, cx))),
            ],
            Step::Editing => vec![
                Button::new("review", "Review")
                    .primary()
                    .busy(busy)
                    .tooltip("See what the cluster would create")
                    .on_click(cx.listener(|this, _, window, cx| this.review(window, cx))),
            ],
        };
        let header = page_header(format!("New {}", self.kind.name))
            .child(self.render_cluster(&label, cx))
            .child(div().flex_1())
            .child(div().flex_none().flex().gap_2().children(actions));

        let editing = matches!(self.step, Step::Editing);
        let in_form = self.form.is_some() && self.mode == Mode::Form;
        let problems = match in_form || !editing {
            true => &[][..],
            false => self.editor.read(cx).diagnostics(),
        };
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
        let mut modes = Vec::new();
        if self.form.is_some() {
            modes.push((Mode::Form, "Form"));
        }
        modes.push((Mode::Yaml, "YAML"));
        let tabs = page_tabs()
            .children(modes.into_iter().map(|(mode, name)| {
                page_tab(name, name, self.mode == mode)
                    .debug_selector(move || format!("mode {name}"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        // Picking the tab shown leaves the review for it.
                        this.step = Step::Editing;
                        this.switch_mode(mode, window, cx);
                        cx.notify();
                    }))
            }))
            .child(div().flex_1())
            .children(note.map(|note| {
                div()
                    .self_center()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(px(12.))
                    .text_color(color)
                    .child(Icon::new(IconName::Warning).size(13.).color(color))
                    .child(note)
            }));

        let body = match &self.step {
            Step::Reviewing { created, diff, .. } => {
                let place = match &*created.namespace {
                    "" => label.to_string(),
                    namespace => format!("{namespace} on {label}"),
                };
                let summary = format!(
                    "The cluster accepts this: it would create {} {} in {place}.",
                    created.kind_name, created.name
                );
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex_none()
                            .h(px(40.))
                            .px_4()
                            .flex()
                            .items_center()
                            .border_b_1()
                            .border_color(theme::border())
                            .text_size(px(12.))
                            .text_color(theme::muted())
                            .child(div().min_w_0().truncate().child(summary)),
                    )
                    .child(review::render_diff(
                        diff.clone(),
                        &self.diff_scroll,
                        &self.diff_bar,
                    ))
                    .into_any_element()
            }
            Step::Editing => match (&self.form, in_form) {
                (Some(form), true) => self.render_form(form, &label, cx),
                _ => div()
                    .flex_1()
                    .min_h_0()
                    .child(self.editor.clone().cached(crate::components::kept()))
                    .into_any_element(),
            },
        };
        div()
            .key_context("CreateView")
            .on_action(cx.listener(|this, _: &Review, window, cx| this.review(window, cx)))
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(tabs)
            .children(
                self.error
                    .as_ref()
                    .map(|error| banner(Tone::Error, error.message.clone())),
            )
            .child(body)
    }
}

impl CreateView {
    /// The cluster it goes to, beside the title where an object's status would be. It only needs
    /// choosing when more than one is in view.
    fn render_cluster(&self, label: &str, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let contexts = AppState::get(cx).contexts.read(cx);
        let choices: Vec<(ContextId, SharedString)> = self
            .contexts
            .iter()
            .map(|context| (context.clone(), contexts.label(context, cx).into()))
            .collect();
        let view = cx.entity().downgrade();
        let current = self.context.clone();
        div()
            .id("create-context")
            .debug_selector(|| "create cluster".into())
            .flex_none()
            .flex()
            .items_center()
            .gap_1p5()
            .px_1p5()
            .py_0p5()
            .rounded_md()
            .text_size(px(12.))
            .text_color(theme::muted())
            .child(Icon::new(IconName::Cluster).size(12.).color(theme::faint()))
            .child(SharedString::from(label.to_string()))
            .when(choices.len() > 1, |this| {
                this.cursor_pointer()
                    .hover(|this| this.bg(theme::raised()).text_color(theme::text()))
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
            })
    }

    /// Two columns where there is room for them and one where there isn't, with each label above
    /// its field.
    fn render_form(&self, form: &Form, cluster: &str, cx: &mut Context<Self>) -> gpui::AnyElement {
        const COLUMN: f32 = 240.;
        let field = |name: &'static str, control: gpui::AnyElement, note: Option<String>| {
            div()
                .flex_1()
                .min_w(px(COLUMN))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::muted())
                        .child(name),
                )
                .child(control)
                .children(note.map(|note| {
                    div()
                        .debug_selector(|| "namespace problem".into())
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(12.))
                        .text_color(theme::warning())
                        .child(
                            Icon::new(IconName::Warning)
                                .size(12.)
                                .color(theme::warning()),
                        )
                        .child(note)
                }))
        };
        let boxed = || {
            div()
                .h(px(28.))
                .px_2()
                .flex()
                .items_center()
                .gap_1p5()
                .rounded_md()
                .border_1()
                .border_color(theme::border())
                .bg(theme::panel())
                .text_size(px(12.))
                .font_family(theme::MONO)
                .text_color(theme::text())
        };
        let input = |name: &'static str, editor: &Entity<Editor>| {
            boxed()
                .debug_selector(move || format!("field {name}"))
                .child(div().flex_1().min_w_0().child(editor.clone()))
                .into_any_element()
        };
        // Wraps to one column when two don't fit.
        let row = || div().flex().flex_wrap().gap_x_4().gap_y_3();

        let namespace_problem = form.namespace_problem(&self.context, cluster, cx);
        let first = row()
            .child(field("Name", input("name", &form.name), None))
            .child(field(
                "Namespace",
                input("namespace", &form.namespace),
                namespace_problem,
            ));
        let labels = field("Labels", form.labels.clone().into_any_element(), None);
        let second = if form.secret {
            let current = form.secret_type.clone();
            let view = cx.entity().downgrade();
            let picker = boxed()
                .id("secret-type")
                .debug_selector(|| "secret type".into())
                .cursor_pointer()
                .hover(|this| this.border_color(theme::faint()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(match current.as_str() {
                            "" => "Opaque".to_string(),
                            other => other.to_string(),
                        }),
                )
                .child(
                    Icon::new(IconName::ChevronDown)
                        .size(12.)
                        .color(theme::faint()),
                )
                .on_click(move |event, window, cx| {
                    let items = SECRET_TYPES
                        .iter()
                        .map(|(name, _)| {
                            let view = view.clone();
                            MenuItem::plain(*name, move |_, cx| {
                                view.update(cx, |view, cx| view.choose_secret_type(name, cx))
                                    .ok();
                            })
                            .checked(*name == current || (current.is_empty() && *name == "Opaque"))
                        })
                        .collect();
                    let position = event.position() + point(px(0.), px(12.));
                    overlays::show_menu(items, position, window, cx);
                })
                .into_any_element();
            row().child(labels).child(field("Type", picker, None))
        } else {
            // Keeps labels to one column, lined up with the name above.
            row().child(labels).child(div().flex_1().min_w(px(COLUMN)))
        };
        let immutable = div()
            .id("immutable")
            .debug_selector(|| "immutable".into())
            .flex()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .text_size(px(12.))
            .text_color(theme::text())
            .child(checkbox(
                "immutable-box",
                if form.immutable {
                    Selected::All
                } else {
                    Selected::None
                },
            ))
            .child("Immutable")
            .tooltip(tooltip("Its keys can't be changed once it is created"))
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(form) = &mut this.form {
                    form.immutable = !form.immutable;
                    this.step = Step::Editing;
                    cx.notify();
                }
            }));
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .pt_3()
                    .pb_4()
                    .border_b_1()
                    .border_color(theme::border())
                    .child(
                        div()
                            .max_w(px(COLUMN * 3. + 16.))
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(first)
                            .child(second)
                            .child(div().flex().child(immutable)),
                    ),
            )
            .child(div().flex_1().min_h_0().child(form.keys.clone()))
            .into_any_element()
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
    let mut kinds = shell::kinds(cx);
    // Releases are made by Helm, not written by hand.
    kinds.retain(|kind| !kind.id.is_helm_release());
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
