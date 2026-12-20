use std::sync::Arc;

use futures::StreamExt as _;
use gpui::{
    AnyElement, App, Context, Div, Entity, FocusHandle, Focusable, IntoElement, ParentElement,
    Render, ScrollHandle, SharedString, Styled, Task, Window, div, prelude::*, px, relative,
};
use services_api::{
    Column, Event, KindId, ObjectDetail, ObjectRef, Request, ResourceQuery, Response, ServiceError,
    Tone, Topic,
};

use super::{
    data_view::DataView,
    extension_view::{ExtensionView, Place},
    logs_view::LogsView,
    port_forward,
    terminal_view::TerminalView,
    usage_charts::{Metric, UsageCharts, amount_text},
    yaml_view::YamlView,
};
use crate::{
    assets::IconName,
    components::{
        Button, Icon, ScrollbarState, banner, empty, page_header, page_tab, page_tabs, pods_bar,
        scrollbar, section_title, spinner, status_label, tag, tooltip,
    },
    copy_menu::CopyMenu as _,
    overlays, shell,
    stores::{
        AppState,
        resources::{Entry, ResourceList},
    },
    theme,
    time::{self, age, format},
    workspace::pane::Item,
};

const ROWS_SHOWN: usize = 50;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Overview,
    Data,
    Yaml,
    Events,
    Logs,
    Shell,
    /// A tab an extension adds, by its place among them.
    Extension(usize),
}

/// What the overview shows beneath an object's details, in place of a tab of its own.
#[derive(Clone, Copy, PartialEq)]
enum Below {
    /// The keys of a ConfigMap or Secret.
    Data,
    /// The manifest, for objects with nothing to show but their metadata.
    Yaml,
}

/// Everything about one object, in a tab of its own.
pub struct ObjectView {
    object: ObjectRef,
    detail: Option<Arc<ObjectDetail>>,
    error: Option<ServiceError>,
    deleted: bool,
    tab: Tab,
    pods: Option<(ResourceQuery, Entity<ResourceList>)>,
    revisions: Option<Entity<ResourceList>>,
    // Created when first looked at, then kept so that switching back loses nothing.
    events: Option<Entity<ResourceList>>,
    charts: Option<Entity<UsageCharts>>,
    yaml: Option<Entity<YamlView>>,
    data: Option<Entity<DataView>>,
    logs: Option<Entity<LogsView>>,
    terminal: Option<Entity<TerminalView>>,
    /// The views of extensions' tabs, by extension and view.
    extension_views: std::collections::HashMap<(String, String), Entity<ExtensionView>>,
    action: Option<(SharedString, Task<()>)>,
    action_error: Option<String>,
    scroll: ScrollHandle,
    scrollbar: ScrollbarState,
    focus_handle: FocusHandle,
    _updates: Task<()>,
    _ages: Task<()>,
}

pub fn key(object: &ObjectRef) -> String {
    let ObjectRef {
        context,
        kind,
        namespace,
        name,
        ..
    } = object;
    format!(
        "object:{context}/{}/{}/{namespace}/{name}",
        kind.group, kind.plural
    )
}

impl ObjectView {
    pub fn new(object: ObjectRef, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::get(cx).clone();
        let mut events = state.services.subscribe(Topic::Object {
            object: object.clone(),
        });
        let updates = cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this.update(cx, |this, cx| this.receive(event, cx)).is_err() {
                    break;
                }
            }
        });
        let charts = object
            .kind
            .runs_pods()
            .then(|| cx.new(|cx| UsageCharts::new(object.clone(), cx)));
        // For the cluster's display name, and for what the backend allows.
        cx.observe(&state.contexts, |_, _, cx| cx.notify()).detach();
        cx.observe(&state.capabilities, |_, _, cx| cx.notify())
            .detach();
        cx.observe(&state.extensions, |_, _, cx| cx.notify())
            .detach();
        Self {
            object,
            detail: None,
            error: None,
            deleted: false,
            tab: Tab::Overview,
            pods: None,
            revisions: None,
            events: None,
            charts,
            yaml: None,
            data: None,
            logs: None,
            terminal: None,
            extension_views: Default::default(),
            action: None,
            action_error: None,
            scroll: ScrollHandle::new(),
            scrollbar: ScrollbarState::default(),
            focus_handle: cx.focus_handle(),
            _updates: updates,
            _ages: time::keep_ages_current(cx, Self::newest),
        }
    }

    /// When the newest thing it shows an age for was created.
    fn newest(&self, cx: &App) -> Option<i64> {
        let detail = self.detail.as_ref()?;
        let lists = [
            self.pods.as_ref().map(|(_, list)| list),
            self.revisions.as_ref(),
            self.events.as_ref(),
        ];
        let listed = lists
            .into_iter()
            .flatten()
            .filter_map(|list| list.read(cx).newest());
        let conditions = detail.conditions.iter().map(|condition| condition.since);
        std::iter::once(detail.row.created)
            .chain(conditions)
            .chain(listed)
            .max()
    }

    #[cfg(test)]
    pub fn yaml(&self) -> Option<Entity<YamlView>> {
        self.yaml.clone()
    }

    #[doc(hidden)]
    pub fn data(&self) -> Option<Entity<DataView>> {
        self.data.clone()
    }

    #[cfg(test)]
    #[cfg(test)]
    pub fn logs(&self) -> Option<Entity<LogsView>> {
        self.logs.clone()
    }

    pub fn terminal(&self) -> Option<Entity<TerminalView>> {
        self.terminal.clone()
    }

    fn yaml_unsaved(&self, cx: &App) -> bool {
        self.yaml
            .as_ref()
            .is_some_and(|yaml| yaml.read(cx).has_unsaved_changes(cx))
    }

    fn data_unsaved(&self, cx: &App) -> bool {
        self.data
            .as_ref()
            .is_some_and(|data| data.read(cx).has_unsaved_changes(cx))
    }

    fn receive(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Object(detail) => {
                let detail = Arc::from(detail);
                self.error = None;
                self.deleted = false;
                self.watch_related(&detail, cx);
                if let Some(yaml) = &self.yaml {
                    yaml.update(cx, |yaml, cx| yaml.update(detail.clone(), cx));
                }
                if let Some(data) = &self.data {
                    data.update(cx, |data, cx| data.update(detail.clone(), cx));
                }
                self.detail = Some(detail);
            }
            Event::ObjectDeleted => self.deleted = true,
            Event::Failed(error) => self.error = Some(error),
            _ => return,
        }
        cx.notify();
    }

    fn watch_related(&mut self, detail: &ObjectDetail, cx: &mut Context<Self>) {
        let kind = &self.object.kind;
        let resources = AppState::get(cx).resources.clone();
        let query = |group: &str, plural: &str| ResourceQuery {
            namespace: Some(self.object.namespace.to_string()).filter(|name| !name.is_empty()),
            ..ResourceQuery::all(
                self.object.context.clone(),
                KindId::new(group, "v1", plural),
            )
        };
        let pods = if kind.is("", "nodes") {
            let fields = Some(format!("spec.nodeName={}", self.object.name));
            Some(ResourceQuery {
                fields,
                ..query("", "pods")
            })
        } else {
            let labels = detail.pod_selector.clone();
            labels.map(|labels| ResourceQuery {
                labels: Some(labels),
                ..query("", "pods")
            })
        };
        if let Some(pods) = pods
            && self
                .pods
                .as_ref()
                .is_none_or(|(current, _)| *current != pods)
        {
            let list = resources.update(cx, |resources, cx| resources.query(pods.clone(), cx));
            cx.observe(&list, |_, _, cx| cx.notify()).detach();
            self.pods = Some((pods, list));
            if kind.is("apps", "deployments") {
                let labels = detail.pod_selector.clone();
                let sets = ResourceQuery {
                    labels,
                    ..query("apps", "replicasets")
                };
                let list = resources.update(cx, |resources, cx| resources.query(sets, cx));
                cx.observe(&list, |_, _, cx| cx.notify()).detach();
                self.revisions = Some(list);
            }
        }
    }

    /// What goes beneath the details: a ConfigMap's or Secret's keys, or the manifest of an
    /// object the overview would otherwise have little to say about.
    fn below(&self) -> Option<Below> {
        let kind = &self.object.kind;
        if kind.is("", "configmaps") || kind.is("", "secrets") {
            return Some(Below::Data);
        }
        let detail = self.detail.as_ref()?;
        let more = kind.runs_pods()
            || self.charts.is_some()
            || self.pods.is_some()
            || !detail.containers.is_empty()
            || !detail.conditions.is_empty();
        (!more).then_some(Below::Yaml)
    }

    /// The tab that shows `tab`'s view, which is the overview for one shown beneath it.
    fn shown_in(&self, tab: Tab) -> Tab {
        match (tab, self.below()) {
            (Tab::Data, Some(Below::Data)) | (Tab::Yaml, Some(Below::Yaml)) => Tab::Overview,
            _ => tab,
        }
    }

    fn ensure_yaml(
        &mut self,
        detail: Arc<ObjectDetail>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.yaml.is_none() {
            let yaml = cx.new(|cx| YamlView::new(detail, window, cx));
            // Its tab shows when there are unsaved changes.
            cx.observe(&yaml, |_, _, cx| cx.notify()).detach();
            self.yaml = Some(yaml);
        }
    }

    fn ensure_data(
        &mut self,
        detail: Arc<ObjectDetail>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.data.is_none() {
            let data = cx.new(|cx| DataView::new(detail, window, cx));
            cx.observe(&data, |_, _, cx| cx.notify()).detach();
            self.data = Some(data);
        }
    }

    fn select(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.shown_in(tab);
        self.tab = tab;
        self.create_tab(window, cx);
        let focus = match tab {
            Tab::Yaml => self.yaml.as_ref().map(|view| view.focus_handle(cx)),
            Tab::Data => self.data.as_ref().map(|view| view.focus_handle(cx)),
            Tab::Logs => self.logs.as_ref().map(|view| view.focus_handle(cx)),
            Tab::Shell => self.terminal.as_ref().map(|view| view.focus_handle(cx)),
            Tab::Extension(_) => self
                .extension_view(tab, cx)
                .map(|_| self.focus_handle.clone()),
            Tab::Overview | Tab::Events => None,
        };
        window.focus(&focus.unwrap_or_else(|| self.focus_handle.clone()), cx);
        cx.notify();
    }

    fn create_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(detail) = self.detail.clone() else {
            return;
        };
        let containers = |init: bool| -> Vec<String> {
            let mut containers: Vec<_> = detail
                .containers
                .iter()
                .filter(|container| init || !container.init)
                .collect();
            containers.sort_by_key(|container| container.init);
            containers
                .into_iter()
                .map(|container| container.name.clone())
                .collect()
        };
        match self.tab {
            Tab::Overview => match self.below() {
                Some(Below::Data) => self.ensure_data(detail.clone(), window, cx),
                Some(Below::Yaml) => self.ensure_yaml(detail.clone(), window, cx),
                None => {}
            },
            Tab::Yaml => self.ensure_yaml(detail.clone(), window, cx),
            Tab::Data => self.ensure_data(detail.clone(), window, cx),
            Tab::Events if self.events.is_none() => {
                let ObjectRef {
                    context,
                    namespace,
                    name,
                    kind_name,
                    ..
                } = &self.object;
                let query = ResourceQuery {
                    namespace: Some(namespace.to_string()).filter(|name| !name.is_empty()),
                    fields: Some(format!(
                        "involvedObject.name={name},involvedObject.kind={kind_name}"
                    )),
                    ..ResourceQuery::all(context.clone(), KindId::new("", "v1", "events"))
                };
                let list = AppState::get(cx)
                    .resources
                    .clone()
                    .update(cx, |resources, cx| resources.query(query, cx));
                cx.observe(&list, |_, _, cx| cx.notify()).detach();
                self.events = Some(list);
            }
            Tab::Logs if self.logs.is_none() => {
                let object = self.object.clone();
                self.logs = Some(cx.new(|cx| LogsView::new(object, containers(true), window, cx)));
            }
            Tab::Shell if self.terminal.is_none() && self.object.kind.is("", "nodes") => {
                let node = self.object.clone();
                let terminal = cx.new(|cx| TerminalView::new(node, Vec::new(), window, cx));
                window.focus(&terminal.focus_handle(cx), cx);
                self.terminal = Some(terminal);
            }
            Tab::Shell if self.terminal.is_none() => {
                // A workload has no shell of its own: it opens in one of its pods, which can be
                // switched between.
                let pods = (!self.object.kind.is("", "pods"))
                    .then(|| self.pods.as_ref().map(|(_, list)| list.clone()))
                    .flatten();
                let pod = match &pods {
                    None => Some(self.object.clone()),
                    Some(pods) => running_pods(pods, cx).into_iter().next(),
                };
                if let Some(pod) = pod {
                    let containers = containers(false);
                    let terminal = cx.new(|cx| {
                        let view = TerminalView::new(pod, containers, window, cx);
                        match pods {
                            Some(pods) => view.with_pods(pods),
                            None => view,
                        }
                    });
                    // The shell can turn up after the tab was chosen, once there is a pod to
                    // open it in; the keyboard is meant for it either way.
                    window.focus(&terminal.focus_handle(cx), cx);
                    self.terminal = Some(terminal);
                }
            }
            _ => {}
        }
    }

    /// The view of an extension's tab, made the first time it is shown.
    fn extension_view(
        &mut self,
        tab: Tab,
        cx: &mut Context<Self>,
    ) -> Option<Entity<ExtensionView>> {
        let Tab::Extension(index) = tab else {
            return None;
        };
        let (extension, tab) = AppState::get(cx)
            .extensions
            .read(cx)
            .object_tabs(&self.object.kind)
            .into_iter()
            .nth(index)?;
        let key = (extension.clone(), tab.view.clone());
        let object = self.object.clone();
        let view = self.extension_views.entry(key).or_insert_with(|| {
            let place = Place {
                extension,
                context: object.context.clone(),
                object: Some(object),
                view: tab.view,
            };
            let view = cx.new(|cx| ExtensionView::new(place, cx));
            cx.observe(&view, |_, _, cx| cx.notify()).detach();
            view
        });
        Some(view.clone())
    }

    #[doc(hidden)]
    pub fn extension_views(&self) -> Vec<Entity<ExtensionView>> {
        self.extension_views.values().cloned().collect()
    }

    /// The buttons for the actions extensions add to this kind.
    fn extension_actions(&self, cx: &mut Context<Self>) -> Vec<Button> {
        let state = AppState::get(cx).clone();
        let edit = state.capabilities.read(cx).edit;
        let busy = self.action.as_ref().map(|(name, _)| name.clone());
        state
            .extensions
            .read(cx)
            .object_actions(&self.object.kind)
            .into_iter()
            .filter(|(_, action)| edit || !action.mutates)
            .map(|(extension, action)| {
                let title = SharedString::from(action.title.clone());
                Button::new(
                    SharedString::from(format!("extension {extension} {}", action.action)),
                    title.clone(),
                )
                .busy(busy.as_ref() == Some(&title))
                .disabled(busy.is_some())
                .on_click(cx.listener(move |this, _, window, cx| {
                    let call = services_api::ExtensionCall {
                        extension: extension.clone(),
                        context: this.object.context.clone(),
                        object: Some(this.object.clone()),
                        kind: services_api::CallKind::Invoke {
                            action: action.action.clone(),
                            input: serde_json::Value::Null,
                        },
                    };
                    let title = title.clone();
                    let run = move |this: &mut Self, cx: &mut Context<Self>| {
                        let name = title.clone();
                        this.perform_then(
                            title.clone(),
                            Request::Extension(call.clone()),
                            cx,
                            move |response, state, cx| {
                                let Response::Extension(answer) = response else {
                                    return;
                                };
                                if let services_api::CallAnswer::Done(
                                    services_api::ActionResult {
                                        message: Some(message),
                                        tone,
                                        ..
                                    },
                                ) = *answer
                                {
                                    state.notifications.update(cx, |notifications, cx| {
                                        notifications.push(tone, name, message, cx)
                                    });
                                }
                            },
                        );
                    };
                    match action.confirm.clone() {
                        None => run(this, cx),
                        Some(question) => {
                            let entity = cx.entity();
                            overlays::confirm(
                                format!("{}?", action.title),
                                question,
                                action.title.clone(),
                                window,
                                cx,
                                move |_, cx| entity.update(cx, |this, cx| run(this, cx)),
                            );
                        }
                    }
                }))
            })
            .collect()
    }

    /// Runs a change, reporting failure both here and in the notifications, since the tab may
    /// be gone by the time it fails.
    fn perform(&mut self, name: impl Into<SharedString>, request: Request, cx: &mut Context<Self>) {
        self.perform_then(name, request, cx, |_, _, _| {});
    }

    /// Like `perform`, with `done` given the answer once the change has been made. It runs
    /// even when the tab has been closed in the meantime.
    fn perform_then(
        &mut self,
        name: impl Into<SharedString>,
        request: Request,
        cx: &mut Context<Self>,
        done: impl FnOnce(Response, &AppState, &mut gpui::AsyncApp) + 'static,
    ) {
        let name = name.into();
        let state = AppState::get(cx).clone();
        let result = state.services.request(request);
        let title = format!("{name} failed for {}", self.object.name);
        self.action_error = None;
        let task = cx.spawn(async move |this, cx| {
            let result = result.await;
            let error = result.as_ref().err().map(|error| error.message.clone());
            this.update(cx, |this, cx| {
                this.action = None;
                this.action_error = error.clone();
                cx.notify();
            })
            .ok();
            match result {
                Ok(response) => done(response, &state, cx),
                Err(error) => {
                    state.notifications.update(cx, |notifications, cx| {
                        notifications.push(Tone::Error, title, error.message, cx)
                    });
                }
            }
        });
        self.action = Some((name, task));
        cx.notify();
    }

    fn render_actions(&self, detail: &ObjectDetail, cx: &mut Context<Self>) -> Vec<Button> {
        let kind = &self.object.kind;
        let label = AppState::get(cx)
            .contexts
            .read(cx)
            .label(&self.object.context, cx);
        let place = match &*self.object.namespace {
            "" => label,
            namespace => format!("{namespace} on {label}"),
        };
        let busy = self.action.as_ref().map(|(name, _)| name.clone());
        let button = |name: &'static str, icon: IconName| {
            Button::new(name, name)
                .icon(icon)
                .busy(busy.as_deref() == Some(name))
                .disabled(busy.is_some())
        };
        let mut buttons = Vec::new();
        let name = self.object.name.clone();
        if let Some(replicas) = detail.replicas.filter(|_| kind.scalable()) {
            let (name, place) = (name.clone(), place.clone());
            buttons.push(button("Scale", IconName::SplitDown).on_click(cx.listener(
                move |_, _, window, cx| {
                    let this = cx.entity();
                    overlays::prompt(
                        format!("Scale {name}"),
                        format!("How many pods should run in {place}? Now {replicas}."),
                        "Scale",
                        &replicas.to_string(),
                        window,
                        cx,
                        move |value, _, cx| {
                            this.update(cx, |this, cx| match value.trim().parse() {
                                Ok(replicas) => {
                                    let object = this.object.clone();
                                    this.perform("Scale", Request::Scale { object, replicas }, cx)
                                }
                                Err(_) => {
                                    this.action_error =
                                        Some(format!("\"{value}\" is not a number of pods"));
                                    cx.notify();
                                }
                            })
                        },
                    );
                },
            )));
        }
        if kind.restartable() {
            let (name, place) = (name.clone(), place.clone());
            buttons.push(button("Restart", IconName::Restart).on_click(cx.listener(
                move |_, _, window, cx| {
                    let this = cx.entity();
                    overlays::confirm(
                        format!("Restart {name}?"),
                        format!("Every pod in {place} is replaced, following its update strategy."),
                        "Restart",
                        window,
                        cx,
                        move |_, cx| {
                            this.update(cx, |this, cx| {
                                let object = this.object.clone();
                                this.perform("Restart", Request::Restart { object }, cx)
                            })
                        },
                    );
                },
            )));
        }
        if let Some(suspended) = detail.suspended {
            let (name, icon) = match suspended {
                true => ("Resume", IconName::Power),
                false => ("Suspend", IconName::Pause),
            };
            buttons.push(
                button(name, icon).on_click(cx.listener(move |this, _, _, cx| {
                    let object = this.object.clone();
                    this.perform(
                        name,
                        Request::SetSuspended {
                            object,
                            suspended: !suspended,
                        },
                        cx,
                    )
                })),
            );
        }
        if kind.triggerable() {
            let (name, place) = (name.clone(), place.clone());
            buttons.push(button("Run now", IconName::Play).on_click(cx.listener(
                move |_, _, window, cx| {
                    let this = cx.entity();
                    overlays::confirm(
                        format!("Run {name} now?"),
                        format!("This starts a Job in {place} from the CronJob's template, as its schedule would, and opens it."),
                        "Run now",
                        window,
                        cx,
                        move |window, cx| this.update(cx, |this, cx| this.trigger(window, cx)),
                    );
                },
            )));
        }
        if let Some(cordoned) = detail.unschedulable {
            let (name, icon) = match cordoned {
                true => ("Uncordon", IconName::Power),
                false => ("Cordon", IconName::Pause),
            };
            buttons.push(
                button(name, icon).on_click(cx.listener(move |this, _, _, cx| {
                    let object = this.object.clone();
                    this.perform(
                        name,
                        Request::SetCordoned {
                            object,
                            cordoned: !cordoned,
                        },
                        cx,
                    )
                })),
            );
            let node = self.object.name.clone();
            buttons.push(button("Drain", IconName::Drain).on_click(cx.listener(
                move |_, _, window, cx| {
                    let this = cx.entity();
                    overlays::confirm(
                        format!("Drain {node}?"),
                        "The node is cordoned and its pods are evicted, except those of DaemonSets. \
                         Disruption budgets are respected, and a pod they hold back is tried again \
                         for a minute. Pods that nothing manages are not recreated elsewhere.",
                        "Drain",
                        window,
                        cx,
                        move |_, cx| this.update(cx, |this, cx| this.drain(cx)),
                    );
                },
            )));
        }
        let kind_name = self.object.kind_name.clone();
        buttons.push(
            button("Delete", IconName::Trash)
                .danger()
                .on_click(cx.listener(move |_, _, window, cx| {
                    let this = cx.entity();
                    overlays::confirm(
                        format!("Delete {name}?"),
                        format!("This removes the {kind_name} from {place}. It can't be undone."),
                        "Delete",
                        window,
                        cx,
                        move |_, cx| {
                            this.update(cx, |this, cx| {
                                let object = this.object.clone();
                                this.perform("Delete", Request::Delete { object }, cx)
                            })
                        },
                    );
                })),
        );
        buttons
    }

    pub fn object(&self) -> &ObjectRef {
        &self.object
    }

    #[cfg(test)]
    pub fn charts(&self) -> Option<Entity<UsageCharts>> {
        self.charts.clone()
    }

    /// Starts a Job from this CronJob and opens it, where its pods and logs are.
    pub fn trigger(&mut self, window: &Window, cx: &mut Context<Self>) {
        let window = window.window_handle();
        let object = self.object.clone();
        let request = Request::Trigger { object };
        self.perform_then("Run now", request, cx, move |response, state, cx| {
            let Response::Applied(job) = response else {
                return;
            };
            let job = job.row.object.clone();
            state.notifications.update(cx, |notifications, cx| {
                notifications.push(Tone::Good, format!("Started {}", job.name), "Job", cx)
            });
            window
                .update(cx, |_, window, cx| shell::show_object(job, window, cx))
                .ok();
        });
    }

    /// Cordons this node and evicts its pods.
    pub fn drain(&mut self, cx: &mut Context<Self>) {
        let object = self.object.clone();
        let name = object.name.clone();
        self.perform_then(
            "Drain",
            Request::Drain { object },
            cx,
            move |_, state, cx| {
                let body = "Its pods have been evicted";
                state.notifications.update(cx, |notifications, cx| {
                    notifications.push(Tone::Good, format!("Drained {name}"), body, cx)
                });
            },
        );
    }

    fn forwardable(&self, cx: &App) -> bool {
        port_forward::allowed(cx) && port_forward::can_forward(&self.object.kind) && !self.deleted
    }

    /// Ports as chips that start forwarding them. `compact` ones, for narrow columns, show only
    /// the number, and the protocol when it isn't TCP; the rest is in the tooltip.
    fn port_chips(&self, group: &str, ports: Vec<String>, compact: bool) -> AnyElement {
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .children(ports.into_iter().enumerate().map(|(index, text)| {
                let object = self.object.clone();
                let port = port_forward::port_in(&text);
                let selector = text.clone();
                let shown = match compact {
                    true => {
                        let last = text.split_whitespace().last().unwrap_or(&text);
                        last.strip_suffix("/TCP").unwrap_or(last).to_string()
                    }
                    false => text.clone(),
                };
                let name = text.split_whitespace().rev().nth(1);
                let hint = match name {
                    Some(name) => format!(
                        "{name} · {}. Forward this port",
                        text.split_whitespace().last().unwrap_or_default()
                    ),
                    None => format!("{text}. Forward this port"),
                };
                div()
                    .id(SharedString::from(format!("{group} port {index}")))
                    .debug_selector(move || format!("forward port {selector}"))
                    .flex_none()
                    .h(px(20.))
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_1p5()
                    .rounded_sm()
                    .bg(theme::raised())
                    .font_family(theme::MONO)
                    .text_size(px(11.))
                    .cursor_pointer()
                    .hover(|this| this.bg(theme::selected()))
                    .child(shown)
                    .child(Icon::new(IconName::Network).size(10.).color(theme::faint()))
                    .tooltip(tooltip(hint))
                    .on_click(move |_, window, cx| {
                        port_forward::open(Some(object.clone()), port, window, cx)
                    })
            }))
            .into_any_element()
    }

    fn render_overview(&self, detail: &ObjectDetail, cx: &mut Context<Self>) -> AnyElement {
        let row = &detail.row;
        let fact = |label: &str, value: AnyElement| {
            div()
                .flex()
                .gap_3()
                .py_0p5()
                .child(
                    div()
                        .flex_none()
                        .w(px(130.))
                        .text_color(theme::muted())
                        .child(label.to_string()),
                )
                .child(div().flex_1().min_w_0().child(value))
        };
        let text = |value: String| {
            div()
                .copy_menu(value.clone())
                .child(value)
                .into_any_element()
        };
        let label = AppState::get(cx)
            .contexts
            .read(cx)
            .label(&self.object.context, cx);

        let mut facts = vec![fact("Cluster", text(label))];
        if !self.object.namespace.is_empty() {
            facts.push(fact("Namespace", text(self.object.namespace.to_string())));
        }
        let created = format!(
            "{} ({} ago)",
            format(row.created, "%e %b %Y, %H:%M"),
            age(row.created)
        );
        facts.push(fact("Created", text(created.trim_start().to_string())));
        if let Some((ready, wanted)) = row.pods {
            facts.push(fact(
                "Pods ready",
                pods_bar(ready, wanted).into_any_element(),
            ));
        }
        let keys_below = self.below() == Some(Below::Data);
        for (column, cell) in detail.columns.iter().zip(&row.cells) {
            // The list's Keys column, which the keys beneath show in full.
            if column.name == "Ports" && !cell.is_empty() && self.forwardable(cx) {
                let ports = cell
                    .split(',')
                    .map(|port| port.trim().to_string())
                    .collect();
                facts.push(fact(&column.name, self.port_chips("fact", ports, false)));
            } else if !cell.is_empty() && !(keys_below && column.name == "Keys") {
                facts.push(fact(&column.name, text(cell.clone())));
            }
        }
        for (name, value) in &detail.facts {
            facts.push(fact(name, text(value.clone())));
        }
        if !detail.owners.is_empty() {
            let owners = detail.owners.iter().enumerate().map(|(index, owner)| {
                object_link(
                    index,
                    owner.clone(),
                    format!("{} {}", owner.kind_name, owner.name),
                )
            });
            facts.push(fact(
                "Owned by",
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .children(owners)
                    .into_any_element(),
            ));
        }
        let tags = |values: Vec<String>| {
            div().flex().flex_wrap().gap_1().children(
                values
                    .into_iter()
                    .map(|value| tag(value.clone()).max_w_full().truncate().copy_menu(value)),
            )
        };
        if !detail.labels.is_empty() {
            let labels = detail
                .labels
                .iter()
                .map(|(key, value)| format!("{key}={value}"));
            facts.push(fact("Labels", tags(labels.collect()).into_any_element()));
        }
        if !detail.annotations.is_empty() {
            let annotations = detail
                .annotations
                .iter()
                .enumerate()
                .map(|(index, (key, value))| {
                    let line = format!("{key}={value}");
                    div()
                        .id(index)
                        .copy_menu(line.clone())
                        .truncate()
                        .font_family(theme::MONO)
                        .text_size(px(11.))
                        .text_color(theme::muted())
                        .child(line.replace('\n', " "))
                        .tooltip(tooltip(line.chars().take(1500).collect::<String>()))
                });
            facts.push(fact(
                "Annotations",
                div().children(annotations).into_any_element(),
            ));
        }
        // Listed in full beneath, when the keys are.
        if !detail.data_keys.is_empty() && self.below() != Some(Below::Data) {
            facts.push(fact(
                "Keys",
                tags(detail.data_keys.clone()).into_any_element(),
            ));
        }

        let mut sections = vec![div().children(facts)];
        if let Some(charts) = &self.charts {
            sections.push(section("Usage").child(charts.clone()));
        }
        if let Some((_, pods)) = &self.pods {
            let pods = pods.read(cx);
            let mut entries = pods.entries();
            // Trouble first.
            entries.sort_by(|a, b| {
                (a.row.status.tone, &a.row.object.name)
                    .cmp(&(b.row.status.tone, &b.row.object.name))
            });
            let title = format!("Pods ({})", entries.len());
            sections.push(section(title).child(if pods.is_loading() {
                loading()
            } else if entries.is_empty() {
                div().text_color(theme::muted()).child("None")
            } else {
                rows_table("pods", &entries, &pods.columns(), true)
            }));
        }
        if let Some(revisions) = &self.revisions {
            let revisions = revisions.read(cx);
            let number = |entry: &Entry| entry.cell("Revision").parse::<i64>().unwrap_or(0);
            // Old ones are kept for rollbacks but run nothing.
            let mut entries: Vec<_> = revisions
                .entries()
                .into_iter()
                .filter(|entry| entry.row.pods.is_none_or(|(_, wanted)| wanted > 0))
                .collect();
            entries.sort_by_key(|entry| std::cmp::Reverse(number(entry)));
            if !entries.is_empty() {
                sections.push(section("Active revisions").child(rows_table(
                    "revisions",
                    &entries,
                    &revisions.columns(),
                    true,
                )));
            }
        }
        if !detail.containers.is_empty() {
            let rows = detail.containers.iter().map(|container| {
                let pair = |request: Option<f64>, limit: Option<f64>, metric| {
                    let text = |amount: Option<f64>| {
                        amount.map_or("–".into(), |amount| amount_text(amount, metric))
                    };
                    format!("{} / {}", text(request), text(limit))
                };
                let name = match container.init {
                    true => format!("{} (init)", container.name),
                    false => container.name.clone(),
                };
                // Taller than one line when its ports need it, rather than cutting them off.
                table_row()
                    .h_auto()
                    .min_h(px(28.))
                    .py_1()
                    .child(cell(1.2).copy_menu(container.name.clone()).child(name))
                    .child(match &container.status {
                        Some(status) => status_label(cell(1.), status),
                        None => cell(1.),
                    })
                    .child(
                        cell(2.6)
                            .font_family(theme::MONO)
                            .copy_menu(container.image.clone())
                            .child(container.image.clone()),
                    )
                    .child(
                        div()
                            .flex_basis(relative(0.))
                            .flex_grow(1.4)
                            .min_w_0()
                            .child(match self.forwardable(cx) {
                                true => {
                                    self.port_chips(&container.name, container.ports.clone(), true)
                                }
                                false => div()
                                    .truncate()
                                    .child(container.ports.join(", "))
                                    .into_any_element(),
                            }),
                    )
                    .child(cell(1.).child(pair(
                        container.cpu_request,
                        container.cpu_limit,
                        Metric::Cpu,
                    )))
                    .child(cell(1.2).child(pair(
                        container.memory_request,
                        container.memory_limit,
                        Metric::Memory,
                    )))
                    .child(cell(0.6).when(self.object.kind.is("", "pods"), |this| {
                        this.child(container.restarts.to_string())
                    }))
            });
            let header = table_header(&[
                ("Name", 1.2),
                ("Status", 1.),
                ("Image", 2.6),
                ("Ports", 1.4),
                ("CPU request / limit", 1.),
                ("Memory request / limit", 1.2),
                ("Restarts", 0.6),
            ]);
            sections.push(section("Containers").child(table().child(header).children(rows)));
        }
        if !detail.conditions.is_empty() {
            let rows = detail.conditions.iter().map(|condition| {
                table_row()
                    .child(cell(1.2).child(condition.name.clone()))
                    .child(
                        cell(0.5)
                            .text_color(theme::tone(condition.tone))
                            .child(if condition.holds { "True" } else { "False" }),
                    )
                    .child(
                        cell(1.2)
                            .copy_menu(condition.reason.clone())
                            .child(condition.reason.clone()),
                    )
                    .child(
                        div()
                            .id(SharedString::from(condition.name.clone()))
                            .flex_basis(relative(0.))
                            .flex_grow(3.)
                            .min_w_0()
                            .truncate()
                            .copy_menu(condition.message.clone())
                            .child(condition.message.clone())
                            .tooltip(tooltip(condition.message.clone())),
                    )
                    .child(cell(0.5).child(age(condition.since)))
            });
            let header = table_header(&[
                ("Condition", 1.2),
                ("Holds", 0.5),
                ("Reason", 1.2),
                ("Message", 3.),
                ("Since", 0.5),
            ]);
            sections.push(section("Conditions").child(table().child(header).children(rows)));
        }

        let below: Option<AnyElement> = match self.below() {
            Some(Below::Data) => self.data.clone().map(|data| data.into_any_element()),
            Some(Below::Yaml) => self.yaml.clone().map(|yaml| yaml.into_any_element()),
            None => None,
        };
        let details = div()
            .id("overview")
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.scroll)
            .p_4()
            .flex()
            .flex_col()
            .gap_6()
            .children(sections.into_iter().map(|section| section.flex_none()));
        let scrollbar = scrollbar(&self.scroll, &self.scrollbar, gpui::Axis::Vertical);
        match below {
            // The details stay in view above it, scrolling on their own when there are many.
            Some(below) => div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .relative()
                        .flex_none()
                        .max_h(relative(0.4))
                        .flex()
                        .flex_col()
                        .child(details.min_h_0().flex_shrink(1.))
                        .child(scrollbar),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .border_t_1()
                        .border_color(theme::border())
                        .child(below),
                )
                .into_any_element(),
            None => div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(details.size_full())
                .child(scrollbar)
                .into_any_element(),
        }
    }

    fn render_events(&self, cx: &App) -> AnyElement {
        let Some(events) = self.events.as_ref().map(|events| events.read(cx)) else {
            return loading().into_any_element();
        };
        if let Some((_, error)) = events.errors().into_iter().next() {
            return banner(Tone::Error, error.message).into_any_element();
        }
        if events.is_loading() {
            return loading().p_4().into_any_element();
        }
        let mut entries = events.entries();
        if entries.is_empty() {
            let text = "No recent events. Clusters usually keep them for an hour.";
            return empty(text).into_any_element();
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.row.created));
        let rows = entries.iter().map(|entry| {
            let tone = entry.row.status.tone;
            div()
                .flex()
                .gap_3()
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(theme::row_border())
                .child(
                    div()
                        .flex_none()
                        .w(px(50.))
                        .text_color(theme::muted())
                        .child(age(entry.row.created)),
                )
                .child(
                    div()
                        .flex_none()
                        .w(px(160.))
                        .text_color(if tone == Tone::Warning {
                            theme::warning()
                        } else {
                            theme::text()
                        })
                        .child(entry.cell("Reason").to_string()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .copy_menu(entry.cell("Message").to_string())
                        .child(entry.cell("Message").to_string()),
                )
                .child(
                    div().flex_none().text_color(theme::faint()).children(
                        Some(entry.cell("Count"))
                            .filter(|count| !matches!(*count, "" | "0" | "1"))
                            .map(|count| format!("×{count}")),
                    ),
                )
        });
        div()
            .id("events")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .children(rows)
            .into_any_element()
    }
}

fn section(title: impl Into<SharedString>) -> Div {
    div().child(section_title(title).mb_2())
}

fn loading() -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .text_color(theme::muted())
        .child(spinner(12.))
        .child("Loading…")
}

fn table() -> Div {
    div()
        .border_1()
        .border_color(theme::border())
        .rounded_lg()
        .overflow_hidden()
        .text_size(px(12.))
}

fn table_row() -> Div {
    div()
        .flex()
        .items_center()
        .gap_3()
        .px_3()
        .h(px(28.))
        .border_t_1()
        .border_color(theme::row_border())
}

fn table_header(columns: &[(&'static str, f32)]) -> Div {
    table_row()
        .border_t_0()
        .bg(theme::panel())
        .text_color(theme::muted())
        .children(
            columns
                .iter()
                .map(|(name, width)| cell(*width).child(*name)),
        )
}

fn cell(width: f32) -> Div {
    div()
        .flex_basis(relative(0.))
        .flex_grow(width)
        .min_w_0()
        .truncate()
}

pub(crate) fn object_link(
    id: impl Into<gpui::ElementId>,
    object: ObjectRef,
    text: impl Into<SharedString>,
) -> impl IntoElement {
    let name = SharedString::from(object.name.clone());
    div()
        .id(id)
        .copy_menu(name)
        .truncate()
        .text_color(theme::accent())
        .cursor_pointer()
        .hover(|this| this.underline())
        .child(text.into())
        .on_click(move |_, window, cx| {
            shell::show_object(object.clone(), window, cx);
        })
}

fn rows_table(id: &'static str, entries: &[Entry], columns: &[Column], show_status: bool) -> Div {
    let width = |column: &Column| if column.numeric { 0.6 } else { 1.4 };
    let header = table_row()
        .border_t_0()
        .bg(theme::panel())
        .text_color(theme::muted())
        .child(cell(2.2).child("Name"))
        .when(show_status, |this| this.child(cell(1.).child("Status")))
        .children(
            columns
                .iter()
                .map(|column| cell(width(column)).child(column.name.clone())),
        )
        .child(cell(0.5).child("Age"));
    let hidden = entries.len().saturating_sub(ROWS_SHOWN);
    table()
        .child(header)
        .children(
            entries
                .iter()
                .take(ROWS_SHOWN)
                .enumerate()
                .map(|(index, entry)| {
                    let object = entry.row.object.clone();
                    let name = object.name.to_string();
                    table_row()
                        .child(cell(2.2).child(object_link((id, index), object, name)))
                        .when(show_status, |this| {
                            this.child(status_label(cell(1.), &entry.row.status))
                        })
                        .children(columns.iter().map(|column| {
                            let text = entry.cell(&column.name).to_string();
                            cell(width(column)).copy_menu(text.clone()).child(text)
                        }))
                        .child(cell(0.5).child(age(entry.row.created)))
                }),
        )
        .when(hidden > 0, |this| {
            this.child(
                table_row()
                    .text_color(theme::muted())
                    .child(format!("and {hidden} more")),
            )
        })
}

impl Focusable for ObjectView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for ObjectView {
    fn title(&self, _: &App) -> SharedString {
        SharedString::from(self.object.name.clone())
    }

    fn tag(&self, _: &App) -> Option<SharedString> {
        Some(SharedString::from(self.object.kind_name.clone()))
    }

    fn tooltip(&self, cx: &App) -> SharedString {
        let ObjectRef {
            context,
            kind_name,
            namespace,
            name,
            ..
        } = &self.object;
        let label = AppState::get(cx).contexts.read(cx).label(context, cx);
        match &**namespace {
            "" => format!("{kind_name} {name}\n{label}"),
            namespace => format!("{kind_name} {name}\n{namespace} on {label}"),
        }
        .into()
    }

    fn key(&self, _: &App) -> String {
        key(&self.object)
    }

    fn has_unsaved_changes(&self, cx: &App) -> bool {
        self.yaml_unsaved(cx) || self.data_unsaved(cx)
    }
}

impl Render for ObjectView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.create_tab(window, cx);
        let page = div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle);
        let Some(detail) = self.detail.clone() else {
            return page.child(match (&self.error, self.deleted) {
                (Some(error), _) => empty(error.message.clone()),
                (None, true) => empty("This object no longer exists."),
                (None, false) => empty("Loading…"),
            });
        };
        let capabilities = *AppState::get(cx).capabilities.read(cx);
        let kind = &self.object.kind;
        let below = self.below();
        let mut tabs: Vec<(Tab, SharedString)> = vec![(Tab::Overview, "Overview".into())];
        if below != Some(Below::Yaml) {
            tabs.push((Tab::Yaml, "YAML".into()));
        }
        tabs.push((Tab::Events, "Events".into()));
        if kind.runs_pods() {
            tabs.push((Tab::Logs, "Logs".into()));
        }
        let extension_tabs = AppState::get(cx).extensions.read(cx).object_tabs(kind);
        if let Tab::Extension(index) = self.tab
            && index >= extension_tabs.len()
        {
            // Its extension was taken away.
            self.tab = Tab::Overview;
        }
        tabs.extend(
            extension_tabs
                .into_iter()
                .enumerate()
                .map(|(index, (_, tab))| (Tab::Extension(index), tab.title.into())),
        );
        let node = kind.is("", "nodes");
        // A node's shell is opened from a pod made for it, which is a change.
        let shell = capabilities.shell && (kind.runs_pods() || node && capabilities.edit);
        if shell {
            tabs.push((Tab::Shell, "Shell".into()));
        }
        let (yaml_unsaved, data_unsaved) = (self.yaml_unsaved(cx), self.data_unsaved(cx));
        let mut actions = match capabilities.edit && !self.deleted {
            true => self.render_actions(&detail, cx),
            false => Vec::new(),
        };
        if !self.deleted {
            actions.extend(self.extension_actions(cx));
        }
        if port_forward::allowed(cx) && port_forward::can_forward(kind) && !self.deleted {
            let object = self.object.clone();
            actions.insert(
                0,
                Button::new("port-forward", "Forward port")
                    .icon(IconName::Network)
                    .tooltip("Reach one of its ports from this computer")
                    .on_click(move |_, window, cx| {
                        port_forward::open(Some(object.clone()), None, window, cx)
                    }),
            );
        }
        if shell && !self.deleted && self.tab != Tab::Shell {
            actions.insert(
                0,
                Button::new("open-shell", "Shell")
                    .icon(IconName::Terminal)
                    .tooltip(match node {
                        true => "Open a shell on the node",
                        false => "Open a shell in a container",
                    })
                    .on_click(
                        cx.listener(|this, _, window, cx| this.select(Tab::Shell, window, cx)),
                    ),
            );
        }
        let header = page_header(SharedString::from(self.object.name.clone()))
            .child(status_label(div(), &detail.row.status).flex_none())
            .child(div().flex_1())
            .child(div().flex_none().flex().gap_2().children(actions));
        let bar = page_tabs().children(tabs.into_iter().map(|(tab, label)| {
            page_tab(label.clone(), label, self.tab == tab)
                .when(
                    match self.shown_in(tab) {
                        Tab::Overview if tab == Tab::Overview => match below {
                            Some(Below::Data) => data_unsaved,
                            Some(Below::Yaml) => yaml_unsaved,
                            None => false,
                        },
                        Tab::Yaml => yaml_unsaved,
                        _ => false,
                    },
                    |this| this.child(div().size(px(6.)).rounded_full().bg(theme::accent())),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.select(tab, window, cx)))
        }));
        let body = match self.tab {
            Tab::Overview => self.render_overview(&detail, cx),
            Tab::Events => self.render_events(cx),
            Tab::Yaml => div()
                .flex_1()
                .min_h_0()
                .children(self.yaml.clone())
                .into_any_element(),
            Tab::Data => div()
                .flex_1()
                .min_h_0()
                .children(self.data.clone())
                .into_any_element(),
            Tab::Logs => div()
                .flex_1()
                .min_h_0()
                .children(self.logs.clone())
                .into_any_element(),
            Tab::Extension(_) => div()
                .flex_1()
                .min_h_0()
                .children(self.extension_view(self.tab, cx))
                .into_any_element(),
            Tab::Shell => match (&self.terminal, &self.pods) {
                (Some(terminal), _) => div()
                    .flex_1()
                    .min_h_0()
                    .child(terminal.clone().cached(crate::components::kept()))
                    .into_any_element(),
                (None, Some((_, pods))) if pods.read(cx).is_loading() => {
                    empty("Looking for a running pod…").into_any_element()
                }
                (None, _) => empty("No pod is running, so there is nowhere to open a shell.")
                    .into_any_element(),
            },
        };
        page.child(header)
            .child(bar)
            .when(self.deleted, |this| {
                this.child(banner(
                    Tone::Warning,
                    "This object was deleted. This is its last known state.",
                ))
            })
            .children(
                self.error
                    .as_ref()
                    .map(|error| banner(Tone::Error, error.message.clone())),
            )
            .children(
                self.action_error
                    .clone()
                    .map(|error| banner(Tone::Error, error)),
            )
            .child(div().flex_1().min_h_0().flex().flex_col().child(body))
    }
}

/// The pods in a list that a shell can be opened in.
pub fn running_pods(pods: &Entity<ResourceList>, cx: &App) -> Vec<ObjectRef> {
    pods.read(cx)
        .entries()
        .into_iter()
        .filter(|entry| &*entry.row.status.text == "Running")
        .map(|entry| entry.row.object.clone())
        .collect()
}

#[doc(hidden)]
pub fn show_tab(view: &Entity<ObjectView>, name: &str, window: &mut Window, cx: &mut App) {
    let tab = match name {
        "YAML" => Tab::Yaml,
        "Data" => Tab::Data,
        "Events" => Tab::Events,
        "Logs" => Tab::Logs,
        "Shell" => Tab::Shell,
        name => AppState::get(cx)
            .extensions
            .read(cx)
            .object_tabs(&view.read(cx).object.kind)
            .iter()
            .position(|(_, tab)| tab.title == name)
            .map_or(Tab::Overview, Tab::Extension),
    };
    view.update(cx, |view, cx| view.select(tab, window, cx));
}
